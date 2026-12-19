//! Подключение к серверу по QUIC.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use bytes::Bytes;
use quinn::crypto::rustls::QuicClientConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use vwf_proto::{
    ChatMessage, ClientMsg, PROTOCOL_VERSION, PeerId, PeerInfo, ServerMsg, VideoHeader,
};

use crate::known_servers::KnownServers;

/// Имя, которое клиент ожидает в сертификате сервера.
const SERVER_NAME: &str = "vwf-server";

/// Активное подключение к серверу.
pub struct Session {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    control_recv: quinn::RecvStream,
    control: Control,
    video: std::sync::OnceLock<VideoReceiver>,
    /// Адрес сервера (после разрешения имени).
    pub address: SocketAddr,
    /// Отпечаток сертификата сервера.
    pub fingerprint: String,
    /// Мы сами, как нас видит сервер (id, права хоста...).
    pub me: PeerInfo,
    /// Кто уже был в комнате в момент подключения.
    pub peers: Vec<PeerInfo>,
    /// Последние сообщения чата на момент подключения.
    pub chat: Vec<ChatMessage>,
}

/// Отправка управляющих сообщений серверу. Дешёво клонируется.
///
/// Сообщения пишет в поток отдельная задача. Когда все `Control` удалены,
/// она закрывает поток, и сервер понимает, что мы ушли.
#[derive(Clone)]
pub struct Control(tokio::sync::mpsc::UnboundedSender<ClientMsg>);

impl Control {
    pub fn send(&self, msg: ClientMsg) {
        // Ошибка означает, что соединение уже закрыто, — это заметит основной цикл.
        let _ = self.0.send(msg);
    }
}

/// Позволяет закрыть соединение, когда сама `Session` уже отдана другой задаче.
#[derive(Clone)]
pub struct Closer {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
}

impl Closer {
    /// Почему соединение закрылось, если оно уже закрыто.
    pub fn close_reason(&self) -> Option<String> {
        match self.conn.close_reason()? {
            quinn::ConnectionError::ApplicationClosed(close) => {
                let reason = String::from_utf8_lossy(&close.reason).into_owned();
                if reason.is_empty() { None } else { Some(reason) }
            }
            quinn::ConnectionError::TimedOut => Some("сервер перестал отвечать".to_string()),
            quinn::ConnectionError::Reset => Some("соединение сброшено сервером".to_string()),
            quinn::ConnectionError::ConnectionClosed(_) => {
                Some("соединение закрыто сервером".to_string())
            }
            quinn::ConnectionError::VersionMismatch => {
                Some("несовместимая версия протокола".to_string())
            }
            quinn::ConnectionError::TransportError(_) => {
                Some("ошибка транспорта при передаче данных".to_string())
            }
            quinn::ConnectionError::LocallyClosed => Some("соединение закрыто".to_string()),
            quinn::ConnectionError::CidsExhausted => {
                Some("ошибка идентификаторов соединения".to_string())
            }
        }
    }

    /// Сервер сам закрыл соединение (остановился, выгнал нас), а не связь
    /// пропала. После такого переподключаться не нужно.
    pub fn closed_by_server(&self) -> bool {
        matches!(
            self.conn.close_reason(),
            Some(
                quinn::ConnectionError::ApplicationClosed(_)
                    | quinn::ConnectionError::ConnectionClosed(_)
            )
        )
    }

    /// Из Drop можно закрыть QUIC сразу, даже без работающего Tokio runtime.
    pub(crate) fn close_now(&self) {
        self.conn.close(0u32.into(), b"bye");
    }

    pub async fn close(&self) {
        self.close_now();
        // Даём серверу узнать о закрытии, но не ждём вечно.
        let _ = tokio::time::timeout(Duration::from_secs(1), self.endpoint.wait_idle()).await;
    }
}

/// Отправка голоса. Дешёво клонируется и вызывается из потока кодера.
#[derive(Clone)]
pub struct VoiceSender(quinn::Connection);

impl VoiceSender {
    pub fn send(&self, seq: u32, opus: &[u8]) {
        let packet = Bytes::from(vwf_proto::encode_client_voice(seq, opus));
        // Ошибка означает, что соединение уже закрыто, — это заметит основной цикл.
        let _ = self.0.send_datagram(packet);
    }
}

/// Сколько кадров демонстрации может ждать отправки. Больше — сеть не
/// успевает, и показывающий пропускает кадры до опорного.
const VIDEO_SEND_QUEUE: usize = 3;

/// То же для камеры: кадры маленькие, но слоёв до трёх.
const CAMERA_SEND_QUEUE: usize = 6;

/// Отправка видеокадров (экрана или камеры): каждый кадр — отдельный
/// однонаправленный поток, по порядку. Создаётся внутри рантайма tokio.
#[derive(Clone)]
pub struct VideoSender(tokio::sync::mpsc::Sender<crate::screen::VideoFrame>);

fn encode_video_header(header: &VideoHeader) -> [u8; VideoHeader::LEN] {
    let mut head = [0u8; VideoHeader::LEN];
    head[0..4].copy_from_slice(&header.frame.to_le_bytes());
    head[4] = u8::from(header.keyframe);
    head[5..7].copy_from_slice(&header.width.to_le_bytes());
    head[7..9].copy_from_slice(&header.height.to_le_bytes());
    head[9] = match header.kind {
        vwf_proto::VideoKind::Screen => 0,
        vwf_proto::VideoKind::Camera => 1,
    };
    head[10] = header.layer;
    head
}

impl VideoSender {
    fn spawn(conn: quinn::Connection, queue: usize, priority: i32) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::screen::VideoFrame>(queue);
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    _ = conn.closed() => break,
                    frame = rx.recv() => match frame {
                        Some(frame) => frame,
                        None => break,
                    },
                };
                let head = encode_video_header(&frame.header);
                let mut stream = tokio::select! {
                    _ = conn.closed() => break,
                    res = conn.open_uni() => match res {
                        Ok(stream) => stream,
                        Err(_) => break,
                    },
                };
                // Голос (датаграммы) QUIC и так кладёт в пакет раньше потоков,
                // а приоритет ниже обычного пропускает вперёд управляющие
                // сообщения (чат, статусы). Камера важнее экрана.
                let _ = stream.set_priority(priority);
                let mut chunks = [Bytes::copy_from_slice(&head), Bytes::from(frame.data)];
                let result = tokio::select! {
                    _ = conn.closed() => break,
                    res = stream.write_all_chunks(&mut chunks) => res,
                };
                match result {
                    Ok(()) => {}
                    Err(quinn::WriteError::ConnectionLost(_)) => break,
                    Err(_) => continue, // Закрыт только поток этого кадра.
                }
                let _ = stream.finish();
            }
        });
        Self(tx)
    }

    /// Отдаёт кадр в сеть. `false` — очередь полна, кадр выброшен.
    /// Можно вызывать из любого потока.
    pub fn send(&self, frame: crate::screen::VideoFrame) -> bool {
        self.0.try_send(frame).is_ok()
    }
}

mod video;
pub use video::VideoReceiver;

/// Приём голоса.
pub struct VoiceReceiver(quinn::Connection);

impl VoiceReceiver {
    /// Ждёт следующий голосовой пакет: `(отправитель, seq, opus)`.
    /// `None` — соединение закрыто.
    pub async fn recv(&self) -> Option<(PeerId, u32, Bytes)> {
        loop {
            let data = self.0.read_datagram().await.ok()?;
            if let Some((from, seq, opus)) = vwf_proto::decode_server_voice(&data) {
                let offset = data.len() - opus.len();
                return Some((from, seq, data.slice(offset..)));
            }
        }
    }
}

/// Имя из адресной строки остаётся ключом доверия и при смене DNS-адреса.
fn normalize_server_key(server: &str) -> String {
    let server = server.trim();
    if let Ok(addr) = server.parse::<SocketAddr>() {
        return addr.to_string();
    }
    if let Ok(ip) = server.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>()
    {
        return SocketAddr::new(ip, vwf_proto::DEFAULT_PORT).to_string();
    }
    let (host, port) = server
        .rsplit_once(':')
        .and_then(|(h, p)| p.parse::<u16>().ok().map(|port| (h, port)))
        .unwrap_or((server, vwf_proto::DEFAULT_PORT));
    format!("{}:{port}", host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase())
}

/// Добавляет порт по умолчанию, если он не указан, и резолвит имя.
async fn resolve(server: &str) -> anyhow::Result<Vec<SocketAddr>> {
    let with_port = normalize_server_key(server);
    if let Ok(addr) = with_port.parse::<SocketAddr>() {
        return Ok(vec![addr]);
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&with_port)
        .await
        .with_context(|| format!("не удалось найти адрес {with_port}"))?
        .collect();
    if addrs.is_empty() {
        bail!("у {with_port} нет IP-адресов");
    }
    Ok(addrs)
}

async fn connect_first(
    addrs: &[SocketAddr],
    config: quinn::ClientConfig,
    wait: Duration,
) -> anyhow::Result<(quinn::Endpoint, quinn::Connection, SocketAddr)> {
    let mut attempts = tokio::task::JoinSet::new();
    for &addr in addrs {
        let config = config.clone();
        attempts.spawn(async move {
            let bind: SocketAddr = if addr.is_ipv6() {
                "[::]:0".parse().unwrap()
            } else {
                "0.0.0.0:0".parse().unwrap()
            };
            let endpoint = quinn::Endpoint::client(bind)
                .with_context(|| format!("не удалось открыть сокет для {addr}"))?;
            let connecting = endpoint
                .connect_with(config, addr, SERVER_NAME)
                .with_context(|| format!("не удалось подключиться к {addr}"))?;
            let conn = tokio::time::timeout(wait, connecting)
                .await
                .with_context(|| {
                    format!(
                        "сервер {addr} не отвечает. Проверьте, что сервер запущен (комната создана \
                         или работает poigrulkiny-server) и что UDP-порт {} не закрыт брандмауэром",
                        addr.port()
                    )
                })?
                .with_context(|| format!("не удалось подключиться к {addr}"))?;
            anyhow::Ok((endpoint, conn, addr))
        });
    }
    let mut last_err = None;
    while let Some(joined) = attempts.join_next().await {
        match joined {
            Ok(Ok(winner)) => {
                attempts.abort_all();
                while let Some(extra) = attempts.try_join_next() {
                    if let Ok(Ok((_, conn, _))) = extra {
                        conn.close(vwf_proto::PROBE_CLOSE_CODE.into(), b"cancelled");
                    }
                }
                return Ok(winner);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(_) => {}
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("не удалось подключиться к серверу")))
}

/// Как проверять сертификат сервера.
pub enum Trust<'a> {
    /// Принять любой (только для тестов и экспериментов).
    Any,
    /// Ожидаем ровно этот отпечаток (например, свой собственный сервер).
    Exact(&'a str),
    /// Запомнить при первом подключении, дальше сверять с запомненным.
    Known(&'a Mutex<KnownServers>),
}

/// Сертификат сервера не совпал с ожидаемым. Возможна подмена сервера —
/// или его честно переустановили. Решать пользователю.
#[derive(Debug, Clone)]
pub struct CertificateChanged {
    /// Адрес сервера, как он хранится в списке запомненных.
    pub address: String,
    pub known: String,
    pub presented: String,
}

impl std::fmt::Display for CertificateChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "сертификат сервера {} изменился: был код {}, теперь {}. Возможна подмена сервера, \
             или его переустановили — сверьте код с хостом",
            self.address,
            vwf_proto::short_fingerprint(&self.known),
            vwf_proto::short_fingerprint(&self.presented),
        )
    }
}

impl std::error::Error for CertificateChanged {}

static APP_VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Платформа и версия программы, которые видят остальные в комнате
/// (`PeerInfo::app`), например `android 0.1.42`. Задаётся один раз при запуске.
pub fn set_app_version(app: String) {
    let _ = APP_VERSION.set(app);
}

fn app_version() -> String {
    APP_VERSION.get().cloned().unwrap_or_else(|| format!("cli {}", env!("CARGO_PKG_VERSION")))
}

/// С чем входить в комнату: секрет хоста (если мы хост) и пароль комнаты.
#[derive(Clone, Copy, Default, Debug)]
pub struct Credentials<'a> {
    pub admin_token: Option<&'a str>,
    pub password: Option<&'a str>,
}

pub async fn connect(server: &str, name: &str) -> anyhow::Result<Session> {
    connect_with(server, name, None, Trust::Any).await
}

/// Подключение с секретом хоста (см. `vwf_server::Config::admin_token`).
pub async fn connect_with_token(
    server: &str,
    name: &str,
    admin_token: Option<&str>,
) -> anyhow::Result<Session> {
    connect_with(server, name, admin_token, Trust::Any).await
}

/// Подключение с проверкой сертификата сервера. Вместо адреса можно передать
/// код приглашения (`poi-...`) — тогда подключение идёт через пробивку NAT.
pub async fn connect_with(
    server: &str,
    name: &str,
    admin_token: Option<&str>,
    trust: Trust<'_>,
) -> anyhow::Result<Session> {
    connect_as(server, name, Credentials { admin_token, password: None }, trust).await
}

/// То же, с паролем комнаты.
pub async fn connect_as(
    server: &str,
    name: &str,
    credentials: Credentials<'_>,
    trust: Trust<'_>,
) -> anyhow::Result<Session> {
    if vwf_nat::invite::looks_like_invite(server) {
        let mailbox = vwf_nat::mailbox::Mailbox::from_env()?;
        return connect_invite_as(server, name, credentials, &mailbox).await;
    }
    let addrs = resolve(server).await?;
    let (endpoint, conn, _addr) = connect_first(&addrs, client_config()?, CONNECT_WAIT).await?;

    handshake(endpoint, conn, normalize_server_key(server), name, credentials, trust).await
}

/// Подключение по коду приглашения: встреча через почтовый ящик, пробивка
/// NAT, затем QUIC сразу на все известные адреса хоста — кто первый ответит.
/// Сертификат сверяется с отпечатком из кода: подменить сервер нельзя даже
/// при первом подключении.
pub async fn connect_invite(
    code: &str,
    name: &str,
    admin_token: Option<&str>,
    mailbox: &vwf_nat::mailbox::Mailbox,
) -> anyhow::Result<Session> {
    connect_invite_as(code, name, Credentials { admin_token, password: None }, mailbox).await
}

const MAX_INVITE_CANDIDATES: usize = 16;

fn is_valid_candidate(addr: SocketAddr) -> bool {
    addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast()
}

async fn connect_invite_as(
    code: &str,
    name: &str,
    credentials: Credentials<'_>,
    mailbox: &vwf_nat::mailbox::Mailbox,
) -> anyhow::Result<Session> {
    let invite = vwf_nat::invite::Invite::decode(code)?;
    let bind = if mailbox.is_loopback_only() { [127, 0, 0, 1] } else { [0, 0, 0, 0] };
    let socket = vwf_nat::socket::NatSocket::bind((bind, 0).into())?;
    let endpoint = socket.endpoint(None)?;
    // Подписываемся до встречи: «пробойники» хоста начнут приходить сразу.
    let mut punches = socket.watch_punches();
    let found =
        vwf_nat::rendezvous::find_host(&socket, mailbox, &invite.topic(), FIND_HOST_WAIT).await?;

    let config = client_config()?;
    let expected_fp = invite.fingerprint.clone();
    let mut attempts = tokio::task::JoinSet::new();
    let mut tried = std::collections::HashSet::new();
    let mut attempt = |attempts: &mut tokio::task::JoinSet<_>, addr: SocketAddr| {
        if !is_valid_candidate(addr) || tried.len() >= MAX_INVITE_CANDIDATES || !tried.insert(addr)
        {
            return;
        }
        let endpoint = endpoint.clone();
        let config = config.clone();
        let expected_fp = expected_fp.clone();
        attempts.spawn(async move {
            let attempt = async {
                let connecting = endpoint.connect_with(config, addr, SERVER_NAME)?;
                let conn = tokio::time::timeout(Duration::from_secs(10), connecting)
                    .await
                    .context("нет ответа")??;
                let presented = presented_fingerprint(&conn)?;
                if !vwf_proto::constant_time_eq(&presented, &expected_fp) {
                    conn.close(0u32.into(), b"certificate changed");
                    return Err(CertificateChanged {
                        address: addr.to_string(),
                        known: expected_fp,
                        presented,
                    }
                    .into());
                }
                anyhow::Ok(conn)
            };
            (addr, attempt.await)
        });
    };
    for addr in found.candidates.iter().copied() {
        attempt(&mut attempts, addr);
    }
    let mut failures = Vec::new();
    let mut cert_error: Option<CertificateChanged> = None;
    let (conn, addr) = loop {
        let joined = tokio::select! {
            joined = attempts.join_next() => joined,
            // Хост стучится не с того адреса, что назвал (например, STUN у него
            // ходит через VPN, а к нам — напрямую). Пробуем и этот адрес.
            Some(from) = punches.recv() => {
                attempt(&mut attempts, from);
                continue;
            }
        };
        match joined {
            Some(Ok((addr, Ok(conn)))) => break (conn, addr),
            Some(Ok((addr, Err(e)))) => {
                if let Some(changed) = e.downcast_ref::<CertificateChanged>() {
                    cert_error = Some(changed.clone());
                }
                failures.push(format!("{addr}: {e:#}"));
            }
            Some(Err(_)) => {}
            None => {
                if let Some(changed) = cert_error {
                    return Err(changed.into());
                }
                if found.me.symmetric {
                    bail!(
                        "не удалось пробить NAT: ваш роутер или оператор выдаёт для каждого \
                         собеседника новый внешний порт («симметричный» NAT, так бывает у мобильного \
                         интернета). Попробуйте другую сеть (например, домашний Wi-Fi) или Tailscale"
                    );
                }
                bail!(
                    "не удалось пробить NAT до хоста ({}). Похоже, роутер хоста или ваш \
                     такого не позволяет. Если у вас или у хоста включён VPN (на компьютере, \
                     телефоне или роутере), исключите из него Поигрулькины. Иначе остаётся \
                     Tailscale или сервер на VPS",
                    failures.join("; ")
                );
            }
        }
    };
    // Остальные попытки больше не нужны.
    attempts.abort_all();

    handshake(
        endpoint,
        conn,
        addr.to_string(),
        name,
        credentials,
        Trust::Exact(&invite.fingerprint),
    )
    .await
}

/// Запущена ли комната — для списка недавних комнат.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Online,
    Offline,
    /// Проверить не удалось (например, нет интернета у нас самих).
    Unknown,
}

/// Сколько ждать ответа на проверку по адресу. QUIC-рукопожатие с живым
/// сервером занимает доли секунды даже через интернет.
const PROBE_WAIT: Duration = Duration::from_millis(1500);
/// Сколько ждать ответа хоста через почтовый ящик: обычно 1–2 секунды.
const PROBE_INVITE_WAIT: Duration = Duration::from_secs(4);
/// Подключение по адресу: живой сервер отвечает за доли секунды, поэтому
/// не держим человека долго, если сервер не запущен.
const CONNECT_WAIT: Duration = Duration::from_secs(5);
/// Сколько ждать ответа хоста при входе по коду приглашения.
const FIND_HOST_WAIT: Duration = Duration::from_secs(10);

/// Быстро проверяет, запущена ли комната по адресу или коду приглашения, не
/// входя в неё: по адресу — только QUIC-рукопожатие, по коду — читает, что
/// хост недавно писал в почтовый ящик. `ask` — если хост давно молчит,
/// спросить его «ты тут?» (это сообщение из дневного лимита ntfy.sh, поэтому
/// только когда человек сам нажал на комнату).
pub async fn probe(server: &str, ask: bool) -> Availability {
    if vwf_nat::invite::looks_like_invite(server) {
        let Ok(mailbox) = vwf_nat::mailbox::Mailbox::from_env() else {
            return Availability::Unknown;
        };
        return probe_invite(server, &mailbox, ask, PROBE_INVITE_WAIT).await;
    }
    probe_address(server, PROBE_WAIT).await
}

pub async fn probe_address(server: &str, wait: Duration) -> Availability {
    let Ok(addrs) = resolve(server).await else { return Availability::Unknown };
    let Ok(config) = client_config() else { return Availability::Unknown };
    match connect_first(&addrs, config, wait).await {
        Ok((endpoint, conn, _)) => {
            conn.close(vwf_proto::PROBE_CLOSE_CODE.into(), b"probe");
            // Даём закрытию дойти до сервера, но ответ не задерживаем.
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
            });
            Availability::Online
        }
        Err(_) => Availability::Offline,
    }
}

pub async fn probe_invite(
    code: &str,
    mailbox: &vwf_nat::mailbox::Mailbox,
    ask: bool,
    wait: Duration,
) -> Availability {
    let Ok(invite) = vwf_nat::invite::Invite::decode(code) else { return Availability::Unknown };
    let topic = invite.topic();
    match vwf_nat::rendezvous::host_seen(mailbox, &topic).await {
        Ok(Some(true)) => return Availability::Online,
        Ok(Some(false)) => return Availability::Offline,
        Ok(None) if !ask => return Availability::Offline,
        Ok(None) => {}
        Err(_) => return Availability::Unknown,
    }
    match vwf_nat::rendezvous::ping_host(mailbox, &topic, wait).await {
        Ok(true) => Availability::Online,
        Ok(false) => Availability::Offline,
        Err(_) => Availability::Unknown,
    }
}

/// Общая часть подключения после того, как QUIC-соединение установлено.
async fn handshake(
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    address: String,
    name: &str,
    credentials: Credentials<'_>,
    trust: Trust<'_>,
) -> anyhow::Result<Session> {
    // Сверяем сертификат сразу после рукопожатия — до того, как отправить
    // серверу хоть что-то (имя, секрет хоста).
    let fingerprint = presented_fingerprint(&conn)?;
    let addr = conn.remote_address();
    let expected = match &trust {
        Trust::Any => None,
        Trust::Exact(fp) => Some(fp.to_string()),
        Trust::Known(store) => {
            let mut known = store.lock().unwrap();
            // До версии с пиннингом по имени в файле был только разрешённый IP.
            let expected =
                known.get(&address).or_else(|| known.get(&addr.to_string())).map(str::to_owned);
            if known.get(&address).is_none()
                && expected.as_ref().is_none_or(|fp| fp == &fingerprint)
            {
                known
                    .remember(&address, &fingerprint)
                    .context("не удалось сохранить сертификат сервера")?;
            }
            expected
        }
    };
    if let Some(known) = expected
        && !vwf_proto::constant_time_eq(&known, &fingerprint)
    {
        conn.close(0u32.into(), b"certificate changed");
        return Err(CertificateChanged { address, known, presented: fingerprint }.into());
    }

    let exchange = async {
        let (mut send, mut recv) = conn.open_bi().await?;
        vwf_proto::write_msg(
            &mut send,
            &ClientMsg::Hello {
                protocol: PROTOCOL_VERSION,
                name: name.to_string(),
                admin_token: credentials.admin_token.map(str::to_string),
            },
        )
        .await?;
        let password = credentials.password.unwrap_or_default().to_string();
        vwf_proto::write_msg(&mut send, &ClientMsg::Auth { password, app: app_version() }).await?;
        let reply = vwf_proto::read_msg(&mut recv)
            .await
            // Не разобрали ответ — у сервера почти наверняка другая версия
            // программы (новее или старее, чем у нас).
            .map_err(|e| {
                if e.root_cause().is::<postcard::Error>() {
                    anyhow::anyhow!(
                        "у сервера другая версия программы: обновите «Поигрулькиных» у всех \
                         до одной версии ({e})"
                    )
                } else {
                    e
                }
            })?;
        anyhow::Ok((send, recv, reply))
    };
    let (mut send, recv, reply) = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .context("сервер не ответил на приветствие")??;
    match reply {
        Some(ServerMsg::Welcome { you, peers, chat }) => {
            let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
            let closed_conn = conn.clone();
            tokio::spawn(async move {
                loop {
                    let msg = tokio::select! {
                        _ = closed_conn.closed() => return,
                        msg = control_rx.recv() => msg,
                    };
                    let Some(msg) = msg else { break };
                    tokio::select! {
                        _ = closed_conn.closed() => return,
                        res = vwf_proto::write_msg(&mut send, &msg) => {
                            if res.is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = send.finish();
            });
            Ok(Session {
                endpoint,
                conn,
                control_recv: recv,
                control: Control(control_tx),
                video: std::sync::OnceLock::new(),
                address: addr,
                fingerprint,
                me: you,
                peers,
                chat,
            })
        }
        Some(ServerMsg::Rejected { reason }) => bail!("сервер отказал: {reason}"),
        Some(other) => bail!("неожиданный ответ сервера: {other:?}"),
        None => bail!("сервер закрыл соединение"),
    }
}

impl Session {
    pub fn voice_sender(&self) -> VoiceSender {
        VoiceSender(self.conn.clone())
    }

    pub fn voice_receiver(&self) -> VoiceReceiver {
        VoiceReceiver(self.conn.clone())
    }

    /// Отправка кадров демонстрации (вызывать внутри рантайма tokio).
    pub fn video_sender(&self) -> VideoSender {
        VideoSender::spawn(self.conn.clone(), VIDEO_SEND_QUEUE, -2)
    }

    /// Отправка кадров камеры (вызывать внутри рантайма tokio).
    pub fn camera_sender(&self) -> VideoSender {
        VideoSender::spawn(self.conn.clone(), CAMERA_SEND_QUEUE, -1)
    }

    pub fn video_receiver(&self) -> VideoReceiver {
        self.video.get_or_init(|| VideoReceiver::start(self.conn.clone())).clone()
    }

    pub fn control(&self) -> Control {
        self.control.clone()
    }

    pub fn closer(&self) -> Closer {
        Closer { endpoint: self.endpoint.clone(), conn: self.conn.clone() }
    }

    /// Ждёт следующее событие от сервера. `Ok(None)` — сервер закрыл соединение.
    pub async fn next_event(&mut self) -> anyhow::Result<Option<ServerMsg>> {
        vwf_proto::read_msg(&mut self.control_recv).await
    }

    pub async fn close(self) {
        self.closer().close().await;
    }
}

/// Отпечаток сертификата, который предъявил сервер.
fn presented_fingerprint(conn: &quinn::Connection) -> anyhow::Result<String> {
    let certs = conn
        .peer_identity()
        .and_then(|identity| identity.downcast::<Vec<CertificateDer<'static>>>().ok())
        .context("сервер не предъявил сертификат")?;
    let cert = certs.first().context("сервер не предъявил сертификат")?;
    Ok(vwf_proto::cert_fingerprint(cert))
}

fn client_config() -> anyhow::Result<quinn::ClientConfig> {
    static CONFIG: std::sync::OnceLock<quinn::ClientConfig> = std::sync::OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let config = build_client_config()?;
    Ok(CONFIG.get_or_init(|| config).clone())
}

fn build_client_config() -> anyhow::Result<quinn::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert(provider)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![vwf_proto::ALPN.to_vec()];

    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(Duration::from_secs(20).try_into()?));
    transport.max_concurrent_uni_streams(vwf_proto::MAX_UNI_STREAMS.into());
    config.transport_config(Arc::new(transport));
    Ok(config)
}

/// Сервер использует самоподписанный сертификат, удостоверяющего центра нет,
/// поэтому на этапе рукопожатия принимаем любой. Настоящая проверка — сразу
/// после него: отпечаток сверяется с запомненным (см. `Trust`).
#[derive(Debug)]
struct AcceptAnyServerCert(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod server_key_tests {
    use super::*;

    #[tokio::test]
    async fn normalizes_server_names_and_bare_ipv6() {
        for (input, key) in [
            (" Example.COM ", "example.com:47777"),
            ("Example.COM:1234", "example.com:1234"),
            ("192.168.1.1", "192.168.1.1:47777"),
            ("::1", "[::1]:47777"),
            ("[::1]:47777", "[::1]:47777"),
        ] {
            assert_eq!(normalize_server_key(input), key);
        }
        for ip in ["::1", "2001:db8::abcd"] {
            assert_eq!(
                resolve(ip).await.unwrap(),
                vec![SocketAddr::new(ip.parse().unwrap(), vwf_proto::DEFAULT_PORT)]
            );
        }
    }

    #[tokio::test]
    async fn domain_pin_survives_address_change() {
        let known = Mutex::new(KnownServers::in_memory());
        let mut endpoints = Vec::new();
        for attempt in 0..2 {
            let server = vwf_server::Server::bind(vwf_server::Config {
                bind: "127.0.0.1:0".parse().unwrap(),
                echo: false,
                data_dir: None,
                name: "Тест".into(),
                discovery: None,
                admin_token: None,
            })
            .unwrap();
            let addr = server.local_addr().unwrap();
            endpoints.push(server.endpoint().clone());
            tokio::spawn(server.run());
            let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let conn = endpoint
                .connect_with(client_config().unwrap(), addr, SERVER_NAME)
                .unwrap()
                .await
                .unwrap();
            let key = normalize_server_key("Example.COM");
            let result = handshake(
                endpoint,
                conn,
                key.clone(),
                "Гость",
                Credentials::default(),
                Trust::Known(&known),
            )
            .await;
            if attempt == 0 {
                result.unwrap().close().await;
            } else {
                let error = result.err().unwrap();
                assert_eq!(error.downcast_ref::<CertificateChanged>().unwrap().address, key);
            }
        }
        for endpoint in endpoints {
            endpoint.close(0u32.into(), b"done");
        }
    }
}

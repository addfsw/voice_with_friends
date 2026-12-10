//! Сервер: принимает QUIC-подключения, держит одну общую комнату и пересылает
//! голосовые пакеты каждого участника всем остальным.
//!
//! Сервер звук не декодирует и не микширует — он просто «почтальон» (так устроены
//! и Mumble, и SFU в WebRTC). Поэтому нагрузка на процессор почти нулевая,
//! а качество звука определяется только клиентами.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use bytes::Bytes;
use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::{info, warn};
use vwf_proto::{
    Announcement, CAMERA_LAYERS, ChatMessage, ClientMsg, PROTOCOL_VERSION, PeerId, PeerInfo,
    ServerMsg, VideoHeader, VideoKind,
};

const MAX_NAME_CHARS: usize = 32;
const MAX_HANDSHAKES: usize = 32;
const MAX_HELLO_BYTES: usize = 4096;
const LOGIN_WINDOW: Duration = Duration::from_secs(10);
const MAX_LOGIN_FAILURES: u32 = 5;

pub struct Config {
    pub bind: SocketAddr,
    /// Возвращать отправителю его же голос. Удобно, чтобы проверить всю цепочку
    /// через сеть в одиночку.
    pub echo: bool,
    /// Где хранить сертификат и ключ. `None` — сгенерировать временные (для тестов).
    pub data_dir: Option<PathBuf>,
    /// Название сервера, которое видят клиенты при поиске в локальной сети.
    pub name: String,
    /// Где отвечать на поиск серверов (обычно `0.0.0.0:47778`); `None` — не отвечать.
    pub discovery: Option<SocketAddr>,
    /// Секрет, предъявив который при подключении, участник получает права хоста
    /// (заглушать и выгонять других). `None` — хоста нет.
    pub admin_token: Option<String>,
}

pub struct Server {
    endpoint: quinn::Endpoint,
    fingerprint: String,
    /// Режим эха можно переключать и на работающем сервере (см. `echo_switch`).
    echo: Arc<AtomicBool>,
    /// «Никого больше не пускать» (см. `lock_switch`).
    locked: Arc<AtomicBool>,
    /// Отвечать ли на поиск в локальной сети (см. `discovery_switch`).
    discoverable: Arc<AtomicBool>,
    /// Пароль и лимит участников (см. `access`).
    access: Arc<Access>,
    name: String,
    discovery: Option<std::net::UdpSocket>,
    admin_token: Option<String>,
}

impl Server {
    pub fn bind(config: Config) -> anyhow::Result<Self> {
        Self::bind_with_socket(config, None)
    }

    /// То же, но поверх готового сокета (`config.bind` тогда не используется).
    /// Так сервер работает на сокете с пробивкой NAT (см. `vwf-nat`).
    pub fn bind_with_socket(
        config: Config,
        socket: Option<Arc<dyn quinn::AsyncUdpSocket>>,
    ) -> anyhow::Result<Self> {
        let (cert, key) = match &config.data_dir {
            Some(dir) => load_or_create_cert(dir)?,
            None => generate_cert()?,
        };
        let fingerprint = vwf_proto::cert_fingerprint(&cert);

        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)?;
        tls.alpn_protocols = vec![vwf_proto::ALPN.to_vec()];

        let mut server_config =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        server_config.transport_config(Arc::new(transport_config()));

        let endpoint = match socket {
            Some(socket) => quinn::Endpoint::new_with_abstract_socket(
                quinn::EndpointConfig::default(),
                Some(server_config),
                socket,
                Arc::new(quinn::TokioRuntime),
            )?,
            None => quinn::Endpoint::server(server_config, config.bind)
                .with_context(|| format!("не удалось открыть UDP-порт {}", config.bind))?,
        };

        // Без поиска сервер прекрасно работает, поэтому ошибку здесь не считаем
        // фатальной: например, на одном компьютере запущены два сервера.
        let discovery = config.discovery.and_then(|addr| {
            match std::net::UdpSocket::bind(addr).and_then(|s| s.set_nonblocking(true).map(|_| s)) {
                Ok(socket) => Some(socket),
                Err(e) => {
                    warn!("поиск в локальной сети отключён: не удалось открыть UDP {addr}: {e}");
                    None
                }
            }
        });

        Ok(Self {
            endpoint,
            fingerprint,
            echo: Arc::new(AtomicBool::new(config.echo)),
            locked: Arc::new(AtomicBool::new(false)),
            discoverable: Arc::new(AtomicBool::new(true)),
            access: Arc::new(Access::default()),
            name: config.name,
            discovery,
            admin_token: config.admin_token.filter(|t| !t.is_empty()),
        })
    }

    /// Адрес, на котором сервер отвечает на поиск (если отвечает).
    pub fn discovery_addr(&self) -> Option<SocketAddr> {
        self.discovery.as_ref().and_then(|s| s.local_addr().ok())
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// SHA-256 отпечаток сертификата. Клиенты запоминают его при первом
    /// подключении и так замечают подмену сервера.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Принимает подключения, пока endpoint не закроют
    /// (`server.endpoint().close(...)` — так сервер и останавливают).
    pub async fn run(self) {
        let room = Arc::new(Mutex::new(Room::new()));

        let mut discovery_task = None;
        if let Some(socket) = self.discovery {
            match tokio::net::UdpSocket::from_std(socket) {
                Ok(socket) => {
                    let port = self.endpoint.local_addr().map(|a| a.port()).unwrap_or_default();
                    let announcement = Announcement {
                        instance: random_u64(),
                        name: self.name.clone(),
                        port,
                        protocol: PROTOCOL_VERSION,
                        users: 0,
                        password: false,
                    };
                    discovery_task = Some(tokio::spawn(answer_discovery(
                        socket,
                        room.clone(),
                        announcement,
                        self.discoverable.clone(),
                        self.access.clone(),
                    )));
                }
                Err(e) => warn!("поиск в локальной сети отключён: {e}"),
            }
        }

        let settings = Arc::new(RoomSettings {
            echo: self.echo,
            locked: self.locked,
            access: self.access,
            admin_token: self.admin_token,
            failed_logins: Mutex::default(),
        });
        let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
        while let Some(incoming) = self.endpoint.accept().await {
            let Ok(permit) = handshakes.clone().try_acquire_owned() else {
                incoming.refuse();
                continue;
            };
            let room = room.clone();
            let settings = settings.clone();
            tokio::spawn(async move {
                let remote = incoming.remote_address();
                if let Err(e) = handle_connection(incoming, room, settings, permit).await
                    && !is_probe(&e)
                {
                    warn!("{remote}: {e:#}");
                }
            });
        }
        // Сервер остановили: перестаём отвечать на поиск и дожидаемся, пока
        // задача завершится и закроет сокет, — тогда порт сразу свободен.
        if let Some(task) = discovery_task {
            task.abort();
            let _ = task.await;
        }
    }

    /// Переключатель режима эха; действует и после запуска `run`.
    pub fn echo_switch(&self) -> Arc<AtomicBool> {
        self.echo.clone()
    }

    /// Переключатель «никого больше не пускать»: пока включён, сервер
    /// отказывает новым участникам. Хост и те, кто только что был в комнате
    /// (переподключаются после обрыва связи), проходят.
    pub fn lock_switch(&self) -> Arc<AtomicBool> {
        self.locked.clone()
    }

    /// Переключатель видимости в локальной сети: выключен — сервер молчит
    /// на поиск, и в списке «В локальной сети» его нет.
    pub fn discovery_switch(&self) -> Arc<AtomicBool> {
        self.discoverable.clone()
    }

    /// Пароль комнаты и лимит участников; действуют и после запуска `run`.
    pub fn access(&self) -> Arc<Access> {
        self.access.clone()
    }

    pub fn endpoint(&self) -> &quinn::Endpoint {
        &self.endpoint
    }
}

/// Отвечает на поисковые запросы клиентов. Ответ уходит лично спросившему.
async fn answer_discovery(
    socket: tokio::net::UdpSocket,
    room: Arc<Mutex<Room>>,
    mut announcement: Announcement,
    discoverable: Arc<AtomicBool>,
    access: Arc<Access>,
) {
    let mut buf = [0u8; 64];
    loop {
        let (len, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            // На Windows recv_from на UDP-сокете может вернуть ошибку, если
            // какой-то из прошлых ответов не дошёл (ICMP «порт недоступен»).
            // Сокет при этом исправен — просто продолжаем.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        if &buf[..len] != vwf_proto::DISCOVERY_PROBE || !discoverable.load(Ordering::Relaxed) {
            continue;
        }
        announcement.users = room.lock().unwrap().peers.len() as u32;
        announcement.password = access.has_password();
        let _ = socket.send_to(&vwf_proto::encode_announcement(&announcement), from).await;
    }
}

/// Случайное число без отдельной библиотеки: хэш от времени и номера процесса.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    hasher.write_u32(std::process::id());
    hasher.finish()
}

/// Название компьютера — название сервера по умолчанию.
pub fn default_server_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Поигрулькины".to_string())
}

/// Общие настройки QUIC: регулярные keep-alive, чтобы NAT-роутеры не забывали
/// про соединение, пока все молчат, и быстрое обнаружение обрыва.
fn transport_config() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(5)));
    t.max_idle_timeout(Some(Duration::from_secs(20).try_into().expect("валидный таймаут")));
    // Каждый видеокадр — отдельный поток: камера со всеми слоями и экран
    // одновременно — это сотни коротких потоков в секунду.
    t.max_concurrent_uni_streams(vwf_proto::MAX_UNI_STREAMS.into());
    t
}

/// Приоритеты потоков кадров к зрителю (у управляющего канала — 0, голос
/// идёт датаграммами и обгоняет все потоки).
const CAMERA_PRIORITY: i32 = -1;
const SCREEN_PRIORITY: i32 = -2;

/// Отправляет зрителю кадры из очереди: каждый — отдельным потоком, по порядку.
async fn send_video(conn: quinn::Connection, mut queue: mpsc::Receiver<Bytes>, priority: i32) {
    while let Some(packet) = queue.recv().await {
        let Ok(mut stream) = conn.open_uni().await else { break };
        let _ = stream.set_priority(priority);
        match stream.write_all(&packet).await {
            Ok(()) => {}
            Err(quinn::WriteError::ConnectionLost(_)) => break,
            Err(_) => continue, // Закрыт только поток этого кадра.
        }
        let _ = stream.finish();
    }
}

/// Заголовки классифицируем в порядке открытия потоков. Тело одного слоя
/// не задерживает другую камеру или экран, а внутри слоя сохраняется порядок H.264.
async fn receive_video(conn: quinn::Connection, room: Arc<Mutex<Room>>, id: PeerId) {
    const MAX_IN_FLIGHT: usize = 8;
    let mut tasks = tokio::task::JoinSet::new();
    let mut previous = [const { None }; CAMERA_LAYERS + 1];
    loop {
        let mut stream = tokio::select! {
            stream = conn.accept_uni(), if tasks.len() < MAX_IN_FLIGHT => {
                let Ok(stream) = stream else { return };
                stream
            }
            _ = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut head = [0; VideoHeader::LEN];
        if !matches!(
            tokio::time::timeout_at(deadline, stream.read_exact(&mut head)).await,
            Ok(Ok(()))
        ) {
            continue;
        }
        let Some((header, _)) = VideoHeader::decode(&head) else { continue };
        let lane = match header.kind {
            VideoKind::Screen => 0,
            VideoKind::Camera => 1 + usize::from(header.layer),
        };
        let needed = {
            let room = room.lock().unwrap();
            room.peers.get(&id).is_some_and(|peer| {
                !peer.kicked
                    && match header.kind {
                        VideoKind::Screen => {
                            peer.info.sharing
                                && room.peers.values().any(|p| p.watching.contains(&id))
                        }
                        VideoKind::Camera => {
                            header.layer < peer.camera_layers
                                && peer.camera_viewers[usize::from(header.layer)] > 0
                        }
                    }
            })
        };
        if !needed {
            let _ = stream.stop(0u32.into());
            continue;
        }
        let (done, next) = tokio::sync::oneshot::channel::<()>();
        let preceding = previous[lane].replace(next);
        let room = room.clone();
        tasks.spawn(async move {
            if let Some(preceding) = preceding {
                let _ = preceding.await;
            }
            let read = read_video_packet(&mut stream, id, head);
            if let Ok(Some(packet)) = tokio::time::timeout_at(deadline, read).await {
                let mut room = room.lock().unwrap();
                match header.kind {
                    VideoKind::Screen => room.forward_video(id, header.keyframe, packet),
                    VideoKind::Camera => {
                        room.forward_camera(id, header.layer, header.keyframe, packet)
                    }
                }
            }
            let _ = done.send(());
        });
    }
}

/// Храним обычные сетевые сегменты по ссылке, чтобы после FIN выделить
/// итоговый пакет ровно один раз. Мелкие фрагменты объединяем: на них
/// приходится не больше двух дескрипторов Bytes на каждую полную 1 КиБ.
async fn read_video_packet(
    stream: &mut quinn::RecvStream,
    id: PeerId,
    head: [u8; VideoHeader::LEN],
) -> Option<Bytes> {
    let mut blocks = Vec::new();
    let mut small = Vec::new();
    let mut size = 0;
    while let Some(chunk) = stream.read_chunk(64 * 1024, true).await.ok()? {
        size += chunk.bytes.len();
        if size > vwf_proto::MAX_VIDEO_FRAME {
            return None;
        }
        if chunk.bytes.len() < 1024 {
            small.extend_from_slice(&chunk.bytes);
            if small.len() >= 8192 {
                blocks.push(Bytes::from(std::mem::take(&mut small)));
            }
        } else {
            if !small.is_empty() {
                blocks.push(Bytes::from(std::mem::take(&mut small)));
            }
            blocks.push(chunk.bytes);
        }
    }
    if size == 0 {
        return None;
    }
    let mut packet = Vec::with_capacity(4 + head.len() + size);
    packet.extend_from_slice(&id.to_le_bytes());
    packet.extend_from_slice(&head);
    for block in blocks {
        packet.extend_from_slice(&block);
    }
    packet.extend_from_slice(&small);
    Some(Bytes::from(packet))
}

struct Room {
    next_id: PeerId,
    peers: HashMap<PeerId, Peer>,
    /// На время обрыва связи запоминаем адрес входа вместе с именем участника.
    recently_left: HashMap<String, (IpAddr, Instant)>,
    /// Последние сообщения чата (старые — первыми).
    chat: VecDeque<ChatMessage>,
    next_message_id: u64,
}

struct RoomSettings {
    echo: Arc<AtomicBool>,
    locked: Arc<AtomicBool>,
    access: Arc<Access>,
    admin_token: Option<String>,
    failed_logins: Mutex<HashMap<IpAddr, RateWindow>>,
}

/// За одним адресом могут быть несколько участников: небольшую серию запросов пропускаем.
#[derive(Default)]
struct RateWindow {
    since: Option<Instant>,
    count: u32,
}

impl RateWindow {
    fn active(&self, now: Instant, window: Duration) -> bool {
        self.since.is_some_and(|start| now.duration_since(start) < window)
    }

    fn take(&mut self, now: Instant, window: Duration, limit: u32) -> bool {
        if !self.active(now, window) {
            self.since = Some(now);
            self.count = 0;
        }
        if self.count >= limit {
            return false;
        }
        self.count += 1;
        true
    }
}

impl RoomSettings {
    fn login_limited(&self, ip: IpAddr) -> bool {
        self.failed_logins.lock().unwrap().get(&ip).is_some_and(|w| {
            w.active(Instant::now(), LOGIN_WINDOW) && w.count >= MAX_LOGIN_FAILURES
        })
    }

    fn record_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut failures = self.failed_logins.lock().unwrap();
        failures.retain(|_, w| w.active(now, LOGIN_WINDOW));
        // Чередование адресов тоже не должно неограниченно увеличивать таблицу.
        if failures.len() >= 256
            && !failures.contains_key(&ip)
            && let Some((&oldest, _)) = failures.iter().min_by_key(|(_, w)| w.since)
        {
            failures.remove(&oldest);
        }
        failures.entry(ip).or_default().take(now, LOGIN_WINDOW, MAX_LOGIN_FAILURES);
    }
}

/// Кто может войти: пароль комнаты и наибольшее число участников. Меняется
/// и на работающем сервере (см. [`Server::access`]). Хост (с секретом хоста)
/// входит всегда.
#[derive(Default)]
pub struct Access {
    password: Mutex<Option<String>>,
    max_peers: AtomicU32,
}

impl Access {
    /// Пароль комнаты; пустой — входят без пароля.
    pub fn set_password(&self, password: &str) {
        *self.password.lock().unwrap() = Some(password.to_string()).filter(|p| !p.is_empty());
    }

    pub fn has_password(&self) -> bool {
        self.password.lock().unwrap().is_some()
    }

    /// Сколько человек (вместе с хостом) может быть в комнате; 0 — сколько угодно.
    pub fn set_max_peers(&self, max: u32) {
        self.max_peers.store(max, Ordering::Relaxed);
    }

    /// Подходит ли пароль. Сравнение без раннего выхода: по времени ответа
    /// пароль не подобрать.
    fn admits(&self, password: &str) -> bool {
        match self.password.lock().unwrap().as_deref() {
            None => true,
            Some(expected) => vwf_proto::constant_time_eq(expected, password),
        }
    }
}

/// Отказывает в подключении с понятной причиной и закрывает соединение.
async fn reject(
    send: &mut quinn::SendStream,
    conn: &quinn::Connection,
    reason: &str,
) -> anyhow::Result<()> {
    vwf_proto::write_msg(send, &ServerMsg::Rejected { reason: reason.to_string() }).await?;
    let _ = send.finish();
    // Даём сообщению дойти, прежде чем рвать соединение.
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    Ok(())
}

/// Кто ушёл из комнаты не дольше этого назад, может вернуться и в закрытую:
/// так переподключение после обрыва связи не упирается в замок.
const REJOIN_WINDOW: Duration = Duration::from_secs(180);
const MAX_RECENTLY_LEFT: usize = 256;

struct Peer {
    info: PeerInfo,
    ip: IpAddr,
    conn: quinn::Connection,
    /// Очередь управляющих сообщений этому участнику (пишет отдельная задача).
    control: mpsc::Sender<ServerMsg>,
    /// Когда участник отправлял последние сообщения в чат — против флуда.
    recent_chat: VecDeque<Instant>,
    status_updates: RateWindow,
    avatar_updates: RateWindow,
    /// Чьи экраны он смотрит.
    watching: HashSet<PeerId>,
    /// Чьи кадры ему сейчас нельзя слать до опорного: он пропустил кадр,
    /// и без опорного картинка у него развалится.
    waiting_keyframe: HashSet<PeerId>,
    /// Очередь кадров демонстрации ему (пишет отдельная задача).
    video: mpsc::Sender<Bytes>,
    /// Когда у него последний раз просили опорный кадр (если он показывает экран).
    keyframe_asked: Option<Instant>,
    /// Его выгнал хост: в закрытую комнату он не вернётся.
    kicked: bool,
    /// Аватарка (пустая — нет).
    avatar: Vec<u8>,
    /// Чьи камеры он смотрит и в каком качестве.
    cameras: HashMap<PeerId, CameraSub>,
    /// Очередь кадров камер ему — отдельно от экрана, чтобы тяжёлая
    /// демонстрация не забивала камеры.
    camera_video: mpsc::Sender<Bytes>,
    /// Сколько слоёв отдаёт его камера (0 — выключена).
    camera_layers: u8,
    /// Когда у его камеры последний раз просили опорный кадр каждого слоя.
    camera_keyframe_asked: [Option<Instant>; CAMERA_LAYERS],
    /// Последнее, что ему сообщили о зрителях его камеры по слоям.
    camera_viewers: [u32; CAMERA_LAYERS],
}

impl Peer {
    /// Клиент с закрытым или переполненным каналом больше не получит согласованное состояние.
    fn send_control(&self, message: ServerMsg) {
        enqueue_control(&self.control, message, || {
            self.conn.close(1u32.into(), "не удалось доставить события комнаты".as_bytes());
        });
    }
}

fn enqueue_control(queue: &mpsc::Sender<ServerMsg>, message: ServerMsg, close: impl FnOnce()) {
    if queue.try_send(message).is_err() {
        close();
    }
}

/// Подписка зрителя на камеру одного участника. Как в групповых звонках
/// Telegram: зритель просит качество под размер своей плитки, а сервер
/// снижает его, если канал зрителя не успевает, и потом пробует поднять.
#[derive(Debug, Clone)]
struct CameraSub {
    /// Какой слой просит зритель.
    wanted: u8,
    /// Потолок по сети: снижается, когда очередь зрителя переполняется.
    cap: u8,
    /// Какой слой сейчас пересылается (`None` — ещё ничего: ждём опорный).
    current: Option<u8>,
    /// Пропущен кадр текущего слоя: дальше только с опорного.
    waiting_keyframe: bool,
    /// Когда последний раз меняли потолок — поднимать не чаще [`CAMERA_RAISE_AFTER`].
    cap_changed: Instant,
}

impl CameraSub {
    fn new(wanted: u8) -> Self {
        Self {
            wanted,
            cap: CAMERA_LAYERS as u8 - 1,
            current: None,
            waiting_keyframe: false,
            cap_changed: Instant::now(),
        }
    }

    /// Какой слой зритель должен получать при камере с `layers` слоями.
    fn target(&self, layers: u8) -> u8 {
        self.wanted.min(self.cap).min(layers.saturating_sub(1))
    }

    /// Какие слои нужны этому зрителю: текущий и тот, на который переключаемся.
    fn needs(&self, layers: u8) -> impl Iterator<Item = u8> {
        let target = self.target(layers);
        self.current.into_iter().chain((self.current != Some(target)).then_some(target))
    }
}

/// Сколько кадров демонстрации может ждать отправки одному зрителю. Больше —
/// значит, его канал не успевает, и лишние кадры пропускаются до опорного.
const VIDEO_QUEUE: usize = 6;

/// То же для кадров камер (их маленькие, но много: до 7 камер по 15–30 к/с).
const CAMERA_QUEUE: usize = 24;

/// Через столько без переполнений очереди зрителю пробуют качество выше.
const CAMERA_RAISE_AFTER: Duration = Duration::from_secs(10);

/// Не чаще этого просить у показывающего опорный кадр (он тяжёлый).
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);

/// Не больше стольких сообщений в чат...
const CHAT_BURST: usize = 10;
/// ...за это время от одного участника. Лишние сервер молча отбрасывает.
const CHAT_WINDOW: Duration = Duration::from_secs(10);

impl Room {
    fn new() -> Self {
        Self {
            next_id: 0,
            peers: HashMap::new(),
            recently_left: HashMap::new(),
            chat: VecDeque::new(),
            // Номера сообщений начинаются со случайного числа: если сервер
            // перезапустят, новые сообщения не совпадут по номеру со старыми,
            // которые остались у клиентов на экране.
            next_message_id: random_u64() >> 16,
        }
    }

    fn send_to(&self, id: PeerId, msg: ServerMsg) {
        if let Some(peer) = self.peers.get(&id) {
            peer.send_control(msg);
        }
    }

    /// Просит показывающего `sharer` прислать опорный кадр (не слишком часто).
    fn ask_keyframe(&mut self, sharer: PeerId) {
        let Some(peer) = self.peers.get_mut(&sharer) else { return };
        if peer.keyframe_asked.is_some_and(|t| t.elapsed() < KEYFRAME_INTERVAL) {
            return;
        }
        peer.keyframe_asked = Some(Instant::now());
        peer.send_control(ServerMsg::KeyframeNeeded);
    }

    /// Сообщает показывающему, сколько у него зрителей.
    fn send_viewer_count(&self, sharer: PeerId) {
        let count = self.peers.values().filter(|p| p.watching.contains(&sharer)).count();
        self.send_to(sharer, ServerMsg::Viewers { count: count as u32 });
    }

    /// `viewer` начинает или перестаёт смотреть экран `sharer`.
    fn watch(&mut self, viewer: PeerId, sharer: PeerId, watch: bool) {
        let sharing = self.peers.get(&sharer).is_some_and(|p| p.info.sharing);
        let Some(peer) = self.peers.get_mut(&viewer) else { return };
        let changed = if watch && sharing {
            // Начинать показ можно только с опорного кадра.
            peer.waiting_keyframe.insert(sharer);
            peer.watching.insert(sharer)
        } else {
            peer.waiting_keyframe.remove(&sharer);
            peer.watching.remove(&sharer)
        };
        if watch && sharing {
            self.ask_keyframe(sharer);
        }
        if changed {
            self.send_viewer_count(sharer);
        }
    }

    /// Участник перестал показывать экран (или ушёл): зрители больше не смотрят.
    fn stop_sharing(&mut self, sharer: PeerId) {
        for peer in self.peers.values_mut() {
            peer.watching.remove(&sharer);
            peer.waiting_keyframe.remove(&sharer);
        }
    }

    /// Рассылает кадр демонстрации от `from` его зрителям. `packet` — уже
    /// готовый поток для зрителя: `[from][заголовок][H.264]`.
    fn forward_video(&mut self, from: PeerId, keyframe: bool, packet: Bytes) {
        if !self.peers.get(&from).is_some_and(|p| p.info.sharing) {
            return;
        }
        let mut lagging = false;
        let mut removed = false;
        for peer in self.peers.values_mut() {
            if !peer.watching.contains(&from) {
                continue;
            }
            if peer.waiting_keyframe.contains(&from) && !keyframe {
                continue;
            }
            match peer.video.try_send(packet.clone()) {
                Ok(()) => {
                    peer.waiting_keyframe.remove(&from);
                }
                // Зритель не успевает: пропускаем кадры до следующего опорного.
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    peer.watching.remove(&from);
                    peer.waiting_keyframe.remove(&from);
                    removed = true;
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    peer.waiting_keyframe.insert(from);
                    lagging = true;
                }
            }
        }
        if removed {
            self.send_viewer_count(from);
        }
        if lagging {
            self.ask_keyframe(from);
        }
    }

    /// Просит камеру `sharer` прислать опорный кадр слоя `layer` (не слишком часто).
    fn ask_camera_keyframe(&mut self, sharer: PeerId, layer: u8) {
        let Some(peer) = self.peers.get_mut(&sharer) else { return };
        let Some(asked) = peer.camera_keyframe_asked.get_mut(usize::from(layer)) else { return };
        if asked.is_some_and(|t| t.elapsed() < KEYFRAME_INTERVAL) {
            return;
        }
        *asked = Some(Instant::now());
        peer.send_control(ServerMsg::CameraKeyframeNeeded { layer });
    }

    /// Пересчитывает, сколько зрителей у каждого слоя камеры `sharer`, и
    /// сообщает ему, если изменилось: слои без зрителей он не кодирует.
    fn update_camera_viewers(&mut self, sharer: PeerId) {
        let Some(layers) = self.peers.get(&sharer).map(|p| p.camera_layers) else { return };
        let mut counts = [0u32; CAMERA_LAYERS];
        if layers > 0 {
            for peer in self.peers.values() {
                if let Some(sub) = peer.cameras.get(&sharer) {
                    for layer in sub.needs(layers) {
                        counts[usize::from(layer)] += 1;
                    }
                }
            }
        }
        let Some(peer) = self.peers.get_mut(&sharer) else { return };
        if peer.camera_viewers != counts {
            peer.camera_viewers = counts;
            peer.send_control(ServerMsg::CameraViewers { layers: counts });
        }
    }

    /// `viewer` смотрит камеру `sharer` в слое `layer` (`None` — перестаёт).
    fn watch_camera(&mut self, viewer: PeerId, sharer: PeerId, layer: Option<u8>) {
        let layers = self.peers.get(&sharer).map_or(0, |p| p.camera_layers);
        let Some(peer) = self.peers.get_mut(&viewer) else { return };
        let ask = match layer {
            Some(layer) if layers > 0 && viewer != sharer => {
                let wanted = layer.min(CAMERA_LAYERS as u8 - 1);
                let sub = peer.cameras.entry(sharer).or_insert_with(|| CameraSub::new(wanted));
                sub.wanted = wanted;
                let target = sub.target(layers);
                (sub.current != Some(target)).then_some(target)
            }
            _ => {
                peer.cameras.remove(&sharer);
                None
            }
        };
        if let Some(target) = ask {
            self.ask_camera_keyframe(sharer, target);
        }
        self.update_camera_viewers(sharer);
    }

    /// Камеру `sharer` выключили (или он ушёл): у зрителей её больше нет.
    fn stop_camera(&mut self, sharer: PeerId) {
        for peer in self.peers.values_mut() {
            peer.cameras.remove(&sharer);
        }
        if let Some(peer) = self.peers.get_mut(&sharer) {
            peer.camera_layers = 0;
            peer.camera_keyframe_asked = [None; CAMERA_LAYERS];
        }
        self.update_camera_viewers(sharer);
    }

    /// Рассылает кадр слоя `layer` камеры `from` тем зрителям, которым нужен
    /// этот слой. Переключение слоя — только на опорном кадре нового: до тех
    /// пор зритель получает прежний, так картинка не пропадает.
    fn forward_camera(&mut self, from: PeerId, layer: u8, keyframe: bool, packet: Bytes) {
        let layers = self.peers.get(&from).map_or(0, |p| p.camera_layers);
        if layer >= layers {
            return;
        }
        let mut ask = Vec::new();
        let mut changed = false;
        for peer in self.peers.values_mut() {
            let Some(sub) = peer.cameras.get_mut(&from) else { continue };
            // Давно без переполнений — пробуем качество на ступень выше.
            if sub.cap < sub.wanted && sub.cap_changed.elapsed() >= CAMERA_RAISE_AFTER {
                sub.cap += 1;
                sub.cap_changed = Instant::now();
                ask.push(sub.target(layers));
                changed = true;
            }
            let target = sub.target(layers);
            let send = if layer == target && sub.current != Some(target) {
                // Переключение (или начало): с первого опорного кадра нового слоя.
                keyframe
            } else {
                sub.current == Some(layer) && (keyframe || !sub.waiting_keyframe)
            };
            if !send {
                continue;
            }
            match peer.camera_video.try_send(packet.clone()) {
                Ok(()) => {
                    if sub.current != Some(layer) {
                        sub.current = Some(layer);
                        changed = true;
                    }
                    sub.waiting_keyframe = false;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    peer.cameras.remove(&from);
                    changed = true;
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Канал зрителя не успевает: качество на ступень ниже.
                    sub.waiting_keyframe = true;
                    let lower = layer.saturating_sub(1);
                    if sub.cap > lower || layer == 0 {
                        sub.cap = sub.cap.min(lower);
                        sub.cap_changed = Instant::now();
                        changed = true;
                    }
                    ask.push(sub.target(layers));
                }
            }
        }
        for layer in ask {
            self.ask_camera_keyframe(from, layer);
        }
        if changed {
            self.update_camera_viewers(from);
        }
    }

    /// Решение о входе и занятие места под одним замком исключают двойную выдачу места.
    fn join(&mut self, mut peer: Peer, settings: &RoomSettings) -> Result<PeerId, &'static str> {
        let locked = settings.locked.load(Ordering::Relaxed);
        let max = settings.access.max_peers.load(Ordering::Relaxed) as usize;
        let full = max > 0 && self.peers.len() >= max;
        if locked || full {
            let active = self.peers.values().find(|p| {
                !p.kicked
                    && p.info.name == peer.info.name
                    && p.ip == peer.ip
                    && p.info.admin == peer.info.admin
            });
            if !peer.info.admin
                && locked
                && active.is_none()
                && !self.may_rejoin(&peer.info.name, peer.ip)
            {
                return Err(vwf_proto::LOCKED_REASON);
            }
            if !peer.info.admin && full && active.is_none() {
                return Err(vwf_proto::ROOM_FULL_REASON);
            }
            if let Some(old) = active {
                let id = old.info.id;
                peer.info.server_muted = old.info.server_muted;
                old.conn.close(0u32.into(), "соединение заменено при переподключении".as_bytes());
                self.remove_peer(id, false);
            }
        }
        if self.recently_left.get(&peer.info.name).is_some_and(|(ip, _)| *ip == peer.ip) {
            self.recently_left.remove(&peer.info.name);
        }
        let id = self.next_id;
        self.next_id += 1;
        peer.info.id = id;
        let mut peers: Vec<PeerInfo> = self.peers.values().map(|p| p.info.clone()).collect();
        peers.sort_by_key(|p| p.id);
        // Welcome должен дойти до любых событий об участниках.
        let chat = self.chat.iter().cloned().collect();
        let welcome = ServerMsg::Welcome { you: peer.info.clone(), peers, chat };
        if !vwf_proto::fits_control_message(&welcome) {
            return Err("список участников слишком велик");
        }
        // Писатель запускается после входа. Проверяем место до объявления PeerJoined.
        let avatars = self.peers.iter().filter(|(_, p)| !p.avatar.is_empty());
        if avatars.clone().count() >= peer.control.capacity() {
            return Err("слишком много аватарок для подключения");
        }
        peer.send_control(welcome);
        for (&id, other) in avatars {
            peer.send_control(ServerMsg::Avatar { id, data: other.avatar.clone() });
        }
        self.broadcast(id, &ServerMsg::PeerJoined(peer.info.clone()));
        self.peers.insert(id, peer);
        Ok(id)
    }

    fn may_rejoin(&self, name: &str, ip: IpAddr) -> bool {
        self.recently_left
            .get(name)
            .is_some_and(|&(known_ip, at)| known_ip == ip && at.elapsed() < REJOIN_WINDOW)
    }

    fn remember_departure(&mut self, name: String, ip: IpAddr) {
        let now = Instant::now();
        self.recently_left.retain(|_, (_, at)| now.duration_since(*at) < REJOIN_WINDOW);
        self.recently_left.insert(name, (ip, now));
        if self.recently_left.len() > MAX_RECENTLY_LEFT
            && let Some((oldest, _)) = self.recently_left.iter().min_by_key(|(_, (_, at))| *at)
        {
            let oldest = oldest.clone();
            self.recently_left.remove(&oldest);
        }
    }

    /// Замена старого соединения и его последующее завершение оповещают комнату один раз.
    fn remove_peer(&mut self, id: PeerId, allow_return: bool) {
        let Some(peer) = self.peers.remove(&id) else { return };
        if allow_return && !peer.kicked {
            self.remember_departure(peer.info.name, peer.ip);
        }
        for sharer in peer.watching {
            self.send_viewer_count(sharer);
        }
        for sharer in peer.cameras.keys() {
            self.update_camera_viewers(*sharer);
        }
        self.stop_sharing(id);
        self.stop_camera(id);
        self.broadcast(id, &ServerMsg::PeerLeft { id });
    }

    /// Принимает сообщение в чат от участника `from` и рассылает всем.
    fn chat(&mut self, from: PeerId, text: &str) {
        let Some(peer) = self.peers.get_mut(&from) else { return };
        let text = sanitize_chat(text);
        if text.is_empty() {
            return;
        }
        let now = Instant::now();
        while peer.recent_chat.front().is_some_and(|t| now - *t > CHAT_WINDOW) {
            peer.recent_chat.pop_front();
        }
        if peer.recent_chat.len() >= CHAT_BURST {
            warn!("id {from}: слишком много сообщений в чат, пропускаю");
            return;
        }
        peer.recent_chat.push_back(now);

        let message = ChatMessage {
            id: self.next_message_id,
            from,
            name: peer.info.name.clone(),
            text,
            time_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        };
        self.next_message_id += 1;
        if self.chat.len() == vwf_proto::CHAT_HISTORY {
            self.chat.pop_front();
        }
        self.chat.push_back(message.clone());
        let msg = ServerMsg::Chat(message);
        for peer in self.peers.values() {
            peer.send_control(msg.clone());
        }
    }

    fn broadcast(&self, except: PeerId, msg: &ServerMsg) {
        for (id, peer) in &self.peers {
            if *id != except {
                peer.send_control(msg.clone());
            }
        }
    }

    /// Меняет статус участника и сообщает об этом всем, включая его самого.
    fn update(&mut self, id: PeerId, change: impl FnOnce(&mut PeerInfo)) {
        let Some(peer) = self.peers.get_mut(&id) else { return };
        let before = peer.info.clone();
        change(&mut peer.info);
        if peer.info != before {
            let msg = ServerMsg::PeerUpdated(peer.info.clone());
            for peer in self.peers.values() {
                peer.send_control(msg.clone());
            }
        }
    }

    /// Выполняет управляющую команду участника `from`.
    fn handle_command(&mut self, from: PeerId, msg: ClientMsg) {
        let Some(peer) = self.peers.get_mut(&from) else { return };
        let from_admin = peer.info.admin;
        let now = Instant::now();
        let allowed = match &msg {
            ClientMsg::SetAvatar { .. } => peer.avatar_updates.take(now, Duration::from_secs(5), 6),
            ClientMsg::SetStatus { .. }
            | ClientMsg::SetSharing { .. }
            | ClientMsg::SetCamera { .. }
            | ClientMsg::SetServerMute { .. } => {
                peer.status_updates.take(now, Duration::from_secs(2), 32)
            }
            _ => true,
        };
        if !allowed {
            peer.conn.close(1u32.into(), "слишком частые изменения профиля или статуса".as_bytes());
            return;
        }
        match msg {
            ClientMsg::Hello { .. } | ClientMsg::Auth { .. } => {}
            ClientMsg::SetStatus { muted, deafened } => self.update(from, |p| {
                p.muted = muted;
                p.deafened = deafened;
            }),
            ClientMsg::SetServerMute { id, muted } if from_admin => {
                self.update(id, |p| p.server_muted = muted);
            }
            ClientMsg::Chat { text } => self.chat(from, &text),
            ClientMsg::SetSharing { sharing } => {
                if !sharing {
                    self.stop_sharing(from);
                }
                self.update(from, |p| p.sharing = sharing);
                if sharing {
                    self.send_viewer_count(from);
                }
            }
            ClientMsg::Watch { id, watch } => self.watch(from, id, watch),
            ClientMsg::SetAvatar { data } if data.len() <= vwf_proto::MAX_AVATAR_BYTES => {
                let Some(peer) = self.peers.get_mut(&from) else { return };
                if peer.avatar != data {
                    peer.avatar = data.clone();
                    self.broadcast(from, &ServerMsg::Avatar { id: from, data });
                }
            }
            ClientMsg::RequestKeyframe { id } => {
                if self.peers.get(&from).is_some_and(|p| p.watching.contains(&id)) {
                    self.ask_keyframe(id);
                }
            }
            ClientMsg::SetCamera { layers } => {
                let layers = layers.min(CAMERA_LAYERS as u8);
                if layers == 0 {
                    self.stop_camera(from);
                } else if let Some(peer) = self.peers.get_mut(&from) {
                    let shrinking = peer.camera_layers > layers;
                    peer.camera_layers = layers;
                    if shrinking {
                        let mut needed = [false; CAMERA_LAYERS];
                        for viewer in self.peers.values_mut() {
                            if let Some(sub) = viewer.cameras.get_mut(&from)
                                && sub.current.is_none_or(|current| current >= layers)
                            {
                                sub.current = None;
                                sub.waiting_keyframe = false;
                                needed[usize::from(sub.target(layers))] = true;
                            }
                        }
                        for (layer, ask) in needed.into_iter().enumerate() {
                            if ask {
                                self.peers.get_mut(&from).unwrap().camera_keyframe_asked[layer] =
                                    None;
                                self.ask_camera_keyframe(from, layer as u8);
                            }
                        }
                    }
                }
                self.update(from, |p| p.camera = layers > 0);
                self.update_camera_viewers(from);
            }
            ClientMsg::WatchCamera { id, layer } => self.watch_camera(from, id, layer),
            ClientMsg::RequestCameraKeyframe { id } => {
                let layers = self.peers.get(&id).map_or(0, |p| p.camera_layers);
                let layer =
                    self.peers.get_mut(&from).and_then(|p| p.cameras.get_mut(&id)).map(|sub| {
                        // У зрителя сломалась картинка: дальше только с опорного.
                        sub.waiting_keyframe = true;
                        sub.current.unwrap_or_else(|| sub.target(layers))
                    });
                if let Some(layer) = layer {
                    self.ask_camera_keyframe(id, layer);
                }
            }
            ClientMsg::Kick { id } if from_admin && id != from => {
                if let Some(peer) = self.peers.get_mut(&id) {
                    peer.kicked = true;
                    self.recently_left.remove(&peer.info.name);
                    info!("хост выгнал {} (id {id})", peer.info.name);
                    // Остальное (удаление из комнаты, PeerLeft) сделает
                    // обработчик соединения этого участника, когда оно закроется.
                    peer.conn.close(1u32.into(), vwf_proto::KICKED_REASON.as_bytes());
                }
            }
            ClientMsg::SetAvatar { .. } => {} // Размер уже проверен; содержимое не пишем в журнал.
            ClientMsg::Kick { .. } | ClientMsg::SetServerMute { .. } => {}
        }
    }
}

/// Клиент только проверил, что сервер запущен, и сразу отключился.
fn is_probe(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<quinn::ConnectionError>(),
        Some(quinn::ConnectionError::ApplicationClosed(close))
            if close.error_code == vwf_proto::PROBE_CLOSE_CODE.into()
    )
}

async fn handle_connection(
    incoming: quinn::Incoming,
    room: Arc<Mutex<Room>>,
    settings: Arc<RoomSettings>,
    permit: OwnedSemaphorePermit,
) -> anyhow::Result<()> {
    let conn = tokio::time::timeout(Duration::from_secs(10), incoming)
        .await
        .context("не удалось установить соединение вовремя")??;
    let remote = conn.remote_address();

    // Клиент открывает управляющий поток и первым делом шлёт Hello.
    let (mut send, mut recv, hello) = tokio::time::timeout(Duration::from_secs(10), async {
        let (send, mut recv) = conn.accept_bi().await?;
        let hello = vwf_proto::read_msg_limited::<_, ClientMsg>(&mut recv, MAX_HELLO_BYTES).await?;
        anyhow::Ok((send, recv, hello))
    })
    .await
    .context("клиент не представился вовремя")??;
    let Some(ClientMsg::Hello { protocol, name, admin_token }) = hello else {
        anyhow::bail!("клиент закрыл поток, не представившись");
    };

    if protocol != PROTOCOL_VERSION {
        // Подсказываем, у кого брать новую программу: у хоста или ему.
        let advice = if protocol < PROTOCOL_VERSION {
            "у хоста программа новее — попросите у него новую версию"
        } else {
            "у хоста программа старее — отправьте ему новую версию"
        };
        let reason =
            format!("версия протокола клиента {protocol}, а сервера {PROTOCOL_VERSION}: {advice}");
        vwf_proto::write_msg(&mut send, &ServerMsg::Rejected { reason: reason.clone() }).await?;
        let _ = send.finish();
        // Даём сообщению дойти, прежде чем рвать соединение.
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        anyhow::bail!(reason);
    }
    // Сразу за Hello клиент присылает пароль комнаты (пустой, если не знает).
    let auth = tokio::time::timeout(
        Duration::from_secs(10),
        vwf_proto::read_msg_limited(&mut recv, MAX_HELLO_BYTES),
    )
    .await
    .context("клиент не прислал пароль")??;
    let Some(ClientMsg::Auth { password, app }) = auth else {
        anyhow::bail!("клиент не прислал пароль");
    };

    let name = sanitize_name(&name);
    if settings.login_limited(remote.ip()) {
        let reason = "слишком много попыток входа, попробуйте через несколько секунд";
        reject(&mut send, &conn, reason).await?;
        anyhow::bail!("{name}: {reason}");
    }
    let admin = settings
        .admin_token
        .as_deref()
        .zip(admin_token.as_deref())
        .is_some_and(|(expected, supplied)| vwf_proto::constant_time_eq(expected, supplied));
    let password_ok = admin || settings.access.admits(&password);
    if !password_ok || (!admin && admin_token.as_deref().is_some_and(|s| !s.is_empty())) {
        settings.record_failure(remote.ip());
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if !password_ok {
        let reason = if password.is_empty() {
            vwf_proto::PASSWORD_REQUIRED_REASON
        } else {
            vwf_proto::WRONG_PASSWORD_REASON
        };
        reject(&mut send, &conn, reason).await?;
        anyhow::bail!("{name}: {reason}");
    }
    let (control, mut control_rx) = mpsc::channel(256);
    let (video, video_rx) = mpsc::channel::<Bytes>(VIDEO_QUEUE);
    let (camera_video, camera_rx) = mpsc::channel::<Bytes>(CAMERA_QUEUE);
    let peer = Peer {
        info: PeerInfo { admin, app: sanitize_app(&app), ..PeerInfo::new(0, name.clone()) },
        ip: remote.ip(),
        conn: conn.clone(),
        control,
        recent_chat: VecDeque::new(),
        status_updates: RateWindow::default(),
        avatar_updates: RateWindow::default(),
        watching: HashSet::new(),
        waiting_keyframe: HashSet::new(),
        video,
        keyframe_asked: None,
        kicked: false,
        avatar: Vec::new(),
        cameras: HashMap::new(),
        camera_video,
        camera_layers: 0,
        camera_keyframe_asked: [None; CAMERA_LAYERS],
        camera_viewers: [0; CAMERA_LAYERS],
    };
    let joined = room.lock().unwrap().join(peer, &settings);
    let id = match joined {
        Ok(id) => id,
        Err(reason) => {
            reject(&mut send, &conn, reason).await?;
            anyhow::bail!("{name}: {reason}");
        }
    };
    let role = if admin { ", хост" } else { "" };
    drop(permit);
    info!("+ {name} (id {id}, {remote}{role})");

    // Писатель управляющих сообщений.
    let writer_conn = conn.clone();
    tokio::spawn(async move {
        while let Some(msg) = control_rx.recv().await {
            if vwf_proto::write_msg(&mut send, &msg).await.is_err() {
                writer_conn.close(1u32.into(), "не удалось доставить события комнаты".as_bytes());
                break;
            }
        }
    });

    // Кадры экрана и камер этому участнику: каждый — отдельным потоком, по
    // порядку. Камеры важнее экрана: при нехватке канала QUIC отдаёт их первыми.
    tokio::spawn(send_video(conn.clone(), video_rx, SCREEN_PRIORITY));
    tokio::spawn(send_video(conn.clone(), camera_rx, CAMERA_PRIORITY));

    tokio::spawn(receive_video(conn.clone(), room.clone(), id));

    // Читатель управляющих сообщений. Если клиент закрыл поток — значит, уходит.
    let reader_conn = conn.clone();
    let reader_room = room.clone();
    tokio::spawn(async move {
        while let Ok(Some(msg)) = vwf_proto::read_msg::<_, ClientMsg>(&mut recv).await {
            reader_room.lock().unwrap().handle_command(id, msg);
        }
        reader_conn.close(0u32.into(), b"bye");
    });

    // Основной цикл: голосовые датаграммы.
    let reason = loop {
        let data = match conn.read_datagram().await {
            Ok(data) => data,
            Err(e) => break e,
        };
        if vwf_proto::decode_client_voice(&data).is_none() {
            continue;
        }
        let packet = Bytes::from(vwf_proto::encode_server_voice(id, &data));
        let targets: Vec<quinn::Connection> = {
            let room = room.lock().unwrap();
            // Заглушённого хостом не пересылаем никому.
            if room.peers.get(&id).is_none_or(|p| p.info.server_muted) {
                continue;
            }
            let echo = settings.echo.load(Ordering::Relaxed);
            room.peers
                .iter()
                .filter(|(pid, _)| echo || **pid != id)
                .map(|(_, p)| p.conn.clone())
                .collect()
        };
        for target in targets {
            // Ошибку игнорируем: если у получателя проблемы, это его соединение,
            // и оно само закроется по таймауту.
            let _ = target.send_datagram(packet.clone());
        }
    };

    room.lock().unwrap().remove_peer(id, true);
    info!("- {name} (id {id}): {reason}");
    Ok(())
}

/// Убирает управляющие символы (кроме переноса строки и табуляции), пустые
/// строки по краям и обрезает слишком длинное сообщение.
fn sanitize_chat(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(vwf_proto::MAX_CHAT_CHARS)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// Версия программы участника: без управляющих символов и не длиннее
/// [`vwf_proto::MAX_APP_CHARS`].
fn sanitize_app(app: &str) -> String {
    app.trim().chars().filter(|c| !c.is_control()).take(vwf_proto::MAX_APP_CHARS).collect()
}

fn sanitize_name(name: &str) -> String {
    let name: String =
        name.trim().chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect();
    if name.is_empty() { "Аноним".to_string() } else { name }
}

type CertAndKey = (CertificateDer<'static>, PrivateKeyDer<'static>);

fn generate_cert() -> anyhow::Result<CertAndKey> {
    let certified = rcgen::generate_simple_self_signed(vec!["vwf-server".to_string()])?;
    let cert = certified.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()).into();
    Ok((cert, key))
}

/// Самоподписанный сертификат создаётся один раз и сохраняется, чтобы отпечаток
/// сервера не менялся между перезапусками.
fn load_or_create_cert(dir: &Path) -> anyhow::Result<CertAndKey> {
    use std::fs::File;
    use std::io::{Read, Write};

    let cert_path = dir.join("server_cert.der");
    let key_path = dir.join("server_key.der");
    if cert_path.exists() && key_path.exists() {
        let mut key = Vec::new();
        vwf_nat::open_private_file(&key_path, File::options().read(true))?.read_to_end(&mut key)?;
        let cert = CertificateDer::from(std::fs::read(&cert_path)?);
        return Ok((cert, PrivatePkcs8KeyDer::from(key).into()));
    }
    let certified = rcgen::generate_simple_self_signed(vec!["vwf-server".to_string()])?;
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&cert_path, certified.cert.der())?;
    vwf_nat::open_private_file(&key_path, File::options().write(true).create(true).truncate(true))?
        .write_all(&certified.signing_key.serialize_der())?;
    info!("создан новый сертификат сервера: {}", cert_path.display());
    load_or_create_cert(dir)
}

/// Адреса этого компьютера, по которым к серверу могут подключиться друзья
/// (локальная сеть, Tailscale/ZeroTier и т.п.).
pub fn reachable_addresses(port: u16) -> Vec<(String, SocketAddr)> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else { return Vec::new() };
    ifaces
        .into_iter()
        .filter(|i| i.ip().is_ipv4() && !i.is_loopback() && !i.is_link_local())
        .map(|i| (i.name.clone(), SocketAddr::new(i.ip(), port)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_window_restores_budget_at_boundary() {
        let start = Instant::now();
        let mut window = RateWindow::default();
        assert!(window.take(start, LOGIN_WINDOW, 2));
        assert!(window.take(start, LOGIN_WINDOW, 2));
        assert!(!window.take(start, LOGIN_WINDOW, 2));
        assert!(window.take(start + LOGIN_WINDOW, LOGIN_WINDOW, 2));
    }

    #[test]
    fn stalled_control_reader_triggers_close() {
        let (queue, mut reader) = mpsc::channel(1);
        enqueue_control(&queue, ServerMsg::KeyframeNeeded, || panic!("очередь пуста"));
        let mut closed = false;
        enqueue_control(&queue, ServerMsg::KeyframeNeeded, || closed = true);
        assert!(closed);
        assert_eq!(reader.try_recv().unwrap(), ServerMsg::KeyframeNeeded);
        assert!(reader.try_recv().is_err());
    }

    #[test]
    fn departures_prune_expired_entries_and_bound_history() {
        let mut room = Room::new();
        let ip = IpAddr::from([127, 0, 0, 1]);
        // Записи появляются и чистятся также в открытой комнате.
        room.recently_left.insert("Старый".into(), (ip, Instant::now() - REJOIN_WINDOW));
        room.remember_departure("Новый".into(), ip);
        assert!(!room.recently_left.contains_key("Старый"));
        assert!(room.may_rejoin("Новый", ip));
        assert!(!room.may_rejoin("Новый", IpAddr::from([127, 0, 0, 2])));
        for i in 0..MAX_RECENTLY_LEFT {
            room.remember_departure(i.to_string(), ip);
        }
        assert_eq!(room.recently_left.len(), MAX_RECENTLY_LEFT);
    }
}

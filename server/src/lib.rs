//! Сервер: принимает QUIC-подключения, держит одну общую комнату и пересылает
//! голосовые пакеты каждого участника всем остальным.
//!
//! Сервер звук не декодирует и не микширует — он просто «почтальон» (так устроены
//! и Mumble, и SFU в WebRTC). Поэтому нагрузка на процессор почти нулевая,
//! а качество звука определяется только клиентами.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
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
const MAX_CLIENT_MSG: usize = vwf_proto::MAX_AVATAR_BYTES + 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
const LOGIN_WINDOW: Duration = Duration::from_secs(10);
const MAX_LOGIN_FAILURES: u32 = 5;
const COMMAND_WINDOW: Duration = Duration::from_secs(2);
const MAX_COMMANDS: u32 = 128;
const WATCH_WINDOW: Duration = Duration::from_secs(2);
const MAX_WATCH_UPDATES: u32 = 64;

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

/// Готовый видеопакет для пересылки: заголовок и исходные чанки Quinn
/// хранятся по ссылкам, чтобы не копировать кадр для каждого зрителя.
#[derive(Clone)]
struct VideoPacket {
    prefix: Bytes,
    chunks: Arc<[Bytes]>,
    total_bytes: usize,
}

struct QueuedVideo {
    packet: VideoPacket,
    tracked: Arc<AtomicUsize>,
}

impl Drop for QueuedVideo {
    fn drop(&mut self) {
        self.tracked.fetch_sub(self.packet.total_bytes, Ordering::AcqRel);
    }
}

struct VideoQueue {
    tx: mpsc::Sender<QueuedVideo>,
    bytes: Arc<AtomicUsize>,
    limit: usize,
}

impl VideoQueue {
    fn try_send(&self, packet: VideoPacket) -> Result<(), mpsc::error::TrySendError<()>> {
        if self.tx.is_closed() {
            return Err(mpsc::error::TrySendError::Closed(()));
        }
        let size = packet.total_bytes;
        let mut current = self.bytes.load(Ordering::Acquire);
        loop {
            let Some(next) = current.checked_add(size).filter(|&n| n <= self.limit) else {
                return Err(mpsc::error::TrySendError::Full(()));
            };
            match self.bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        let queued = QueuedVideo { packet, tracked: self.bytes.clone() };
        match self.tx.try_send(queued) {
            Ok(()) => Ok(()),
            // При ошибке `queued` уничтожается здесь и сам уменьшает счётчик байтов.
            Err(mpsc::error::TrySendError::Full(_)) => Err(mpsc::error::TrySendError::Full(())),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(mpsc::error::TrySendError::Closed(())),
        }
    }
}

fn video_queues(
    video_cap: usize,
    camera_cap: usize,
) -> (VideoQueue, mpsc::Receiver<QueuedVideo>, VideoQueue, mpsc::Receiver<QueuedVideo>) {
    let bytes = Arc::new(AtomicUsize::new(0));
    let (video_tx, video_rx) = mpsc::channel(video_cap);
    let (camera_tx, camera_rx) = mpsc::channel(camera_cap);
    (
        VideoQueue { tx: video_tx, bytes: bytes.clone(), limit: MAX_PEER_VIDEO_BYTES },
        video_rx,
        VideoQueue { tx: camera_tx, bytes, limit: MAX_PEER_VIDEO_BYTES },
        camera_rx,
    )
}

struct LaneState {
    prev: Option<tokio::sync::oneshot::Receiver<()>>,
    last_forwarded: Option<u64>,
}

impl LaneState {
    const fn new() -> Self {
        Self { prev: None, last_forwarded: None }
    }
}

/// Отправляет зрителю кадры из очереди: каждый — отдельным потоком, по порядку.
async fn send_video(
    conn: quinn::Connection,
    mut queue: mpsc::Receiver<QueuedVideo>,
    priority: i32,
) {
    let mut bufs = Vec::new();
    while let Some(queued) = queue.recv().await {
        let Ok(mut stream) = conn.open_uni().await else { break };
        let _ = stream.set_priority(priority);
        bufs.reserve(1 + queued.packet.chunks.len());
        bufs.push(queued.packet.prefix.clone());
        bufs.extend(queued.packet.chunks.iter().cloned());
        let result = stream.write_all_chunks(&mut bufs).await;
        // Освобождаем ссылки на чанки сразу, даже при ошибке записи потока,
        // иначе они останутся в памяти до следующего кадра.
        bufs.clear();
        match result {
            Ok(()) => {}
            Err(quinn::WriteError::ConnectionLost(_)) => break,
            Err(_) => continue, // Закрыт только поток этого кадра.
        }
        let _ = stream.finish();
    }
}

/// Чтение заголовка и тела каждого потока вынесено из цикла `accept_uni()`,
/// чтобы один подвисший поток не морозил остальные дорожки. Внутри дорожки
/// тела скачиваются параллельно, а пересылка идёт строго по порядку.
async fn receive_video(conn: quinn::Connection, room: Arc<Mutex<Room>>, id: PeerId) {
    const MAX_IN_FLIGHT: usize = 8;
    let mut tasks = tokio::task::JoinSet::new();
    let lanes = Arc::new(Mutex::new([const { LaneState::new() }; CAMERA_LAYERS + 1]));
    loop {
        let mut stream = tokio::select! {
            stream = conn.accept_uni(), if tasks.len() < MAX_IN_FLIGHT => {
                let Ok(stream) = stream else { return };
                stream
            }
            _ = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let stream_id = stream.id().index();
        let room = room.clone();
        let lanes = lanes.clone();
        tasks.spawn(async move {
            let mut head = [0; VideoHeader::LEN];
            if !matches!(
                tokio::time::timeout_at(deadline, stream.read_exact(&mut head)).await,
                Ok(Ok(()))
            ) {
                return;
            }
            let Some((header, _)) = VideoHeader::decode(&head) else { return };
            let (lane, max_bytes) = match header.kind {
                VideoKind::Screen => (0, vwf_proto::MAX_VIDEO_FRAME),
                VideoKind::Camera => (1 + usize::from(header.layer), MAX_CAMERA_FRAME),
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
                return;
            }
            let (done, next) = tokio::sync::oneshot::channel::<()>();
            let preceding = lanes.lock().unwrap()[lane].prev.replace(next);
            let read = read_video_packet(&mut stream, id, head, max_bytes);
            let packet = tokio::time::timeout_at(deadline, read).await.ok().flatten();
            if let Some(preceding) = preceding {
                let _ = preceding.await;
            }
            if let Some(packet) = packet {
                let should_forward = {
                    let mut lanes = lanes.lock().unwrap();
                    let state = &mut lanes[lane];
                    if !header.keyframe && state.last_forwarded.is_some_and(|last| stream_id < last)
                    {
                        false
                    } else {
                        state.last_forwarded =
                            Some(state.last_forwarded.map_or(stream_id, |l| l.max(stream_id)));
                        true
                    }
                };
                if should_forward {
                    let mut room = room.lock().unwrap();
                    match header.kind {
                        VideoKind::Screen => room.forward_video(id, header.keyframe, packet),
                        VideoKind::Camera => {
                            room.forward_camera(id, header.layer, header.keyframe, packet)
                        }
                    }
                }
            }
            let _ = done.send(());
        });
    }
}

/// Храним обычные сетевые сегменты по ссылке без повторного копирования кадра.
/// Мелкие фрагменты объединяем: на них приходится не больше двух дескрипторов
/// Bytes на каждую полную 1 КиБ.
async fn read_video_packet(
    stream: &mut quinn::RecvStream,
    id: PeerId,
    head: [u8; VideoHeader::LEN],
    max_bytes: usize,
) -> Option<VideoPacket> {
    let mut blocks = Vec::new();
    let mut small = Vec::new();
    let mut size = 0;
    while let Some(chunk) = stream.read_chunk(64 * 1024, true).await.ok()? {
        size += chunk.bytes.len();
        if size > max_bytes {
            let _ = stream.stop(0u32.into());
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
    if !small.is_empty() {
        blocks.push(Bytes::from(small));
    }
    let mut prefix = [0u8; 4 + VideoHeader::LEN];
    prefix[..4].copy_from_slice(&id.to_le_bytes());
    prefix[4..].copy_from_slice(&head);
    let prefix = Bytes::copy_from_slice(&prefix);
    let total_bytes = prefix.len() + size;
    Some(VideoPacket { prefix, chunks: Arc::from(blocks), total_bytes })
}

struct Room {
    next_id: PeerId,
    peers: HashMap<PeerId, Peer>,
    /// На время обрыва связи запоминаем имя и адрес входа участника.
    recently_left: HashMap<(String, IpAddr), Instant>,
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
async fn reject(send: &mut quinn::SendStream, conn: &quinn::Connection, reason: &str) {
    let sent = tokio::time::timeout(Duration::from_secs(2), async {
        vwf_proto::write_msg(send, &ServerMsg::Rejected { reason: reason.to_string() }).await?;
        let _ = send.finish();
        // Даём сообщению дойти, прежде чем рвать соединение.
        conn.closed().await;
        anyhow::Ok(())
    })
    .await;
    if !matches!(sent, Ok(Ok(()))) {
        conn.close(1u32.into(), reason.as_bytes());
    }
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
    control: mpsc::Sender<Arc<ServerMsg>>,
    /// Когда участник отправлял последние сообщения в чат — против флуда.
    recent_chat: VecDeque<Instant>,
    commands: RateWindow,
    status_updates: RateWindow,
    avatar_updates: RateWindow,
    watch_updates: RateWindow,
    /// Чьи экраны он смотрит.
    watching: HashSet<PeerId>,
    /// Чьи кадры ему сейчас нельзя слать до опорного: он пропустил кадр,
    /// и без опорного картинка у него развалится.
    waiting_keyframe: HashSet<PeerId>,
    /// Очередь кадров демонстрации ему (пишет отдельная задача).
    video: VideoQueue,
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
    camera_video: VideoQueue,
    /// Сколько слоёв отдаёт его камера (0 — выключена).
    camera_layers: u8,
    /// Когда у его камеры последний раз просили опорный кадр каждого слоя.
    camera_keyframe_asked: [Option<Instant>; CAMERA_LAYERS],
    /// Последнее, что ему сообщили о зрителях его камеры по слоям.
    camera_viewers: [u32; CAMERA_LAYERS],
}

impl Peer {
    /// Клиент с закрытым или переполненным каналом больше не получит согласованное состояние.
    fn send_control(&self, message: Arc<ServerMsg>) {
        enqueue_control(&self.control, message, || {
            self.conn.close(1u32.into(), "не удалось доставить события комнаты".as_bytes());
        });
    }
}

fn enqueue_control(
    queue: &mpsc::Sender<Arc<ServerMsg>>,
    message: Arc<ServerMsg>,
    close: impl FnOnce(),
) {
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

/// Максимальный размер одного кадра камеры.
const MAX_CAMERA_FRAME: usize = 1024 * 1024;

/// Общий лимит байтов в видеоочередях (экран + камеры) на одного зрителя.
const MAX_PEER_VIDEO_BYTES: usize = 16 * 1024 * 1024;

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
            peer.send_control(Arc::new(msg));
        }
    }

    /// Просит показывающего `sharer` прислать опорный кадр (не слишком часто).
    fn ask_keyframe(&mut self, sharer: PeerId) {
        let Some(peer) = self.peers.get_mut(&sharer) else { return };
        if peer.keyframe_asked.is_some_and(|t| t.elapsed() < KEYFRAME_INTERVAL) {
            return;
        }
        peer.keyframe_asked = Some(Instant::now());
        peer.send_control(Arc::new(ServerMsg::KeyframeNeeded));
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
    fn forward_video(&mut self, from: PeerId, keyframe: bool, packet: VideoPacket) {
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
        peer.send_control(Arc::new(ServerMsg::CameraKeyframeNeeded { layer }));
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
            peer.send_control(Arc::new(ServerMsg::CameraViewers { layers: counts }));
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
    fn forward_camera(&mut self, from: PeerId, layer: u8, keyframe: bool, packet: VideoPacket) {
        let layers = self.peers.get(&from).map_or(0, |p| p.camera_layers);
        if layer >= layers {
            return;
        }
        let now = Instant::now();
        let max_layer = layers.saturating_sub(1);
        let mut ask = Vec::new();
        let mut changed = false;
        for peer in self.peers.values_mut() {
            let Some(sub) = peer.cameras.get_mut(&from) else { continue };
            // Давно без переполнений — пробуем качество на ступень выше.
            if sub.cap < sub.wanted.min(max_layer)
                && now.duration_since(sub.cap_changed) >= CAMERA_RAISE_AFTER
            {
                sub.cap += 1;
                sub.cap_changed = now;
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
                    // Если не удалось отправить новый слой, текущий продолжает идти.
                    if sub.current == Some(layer) {
                        sub.waiting_keyframe = true;
                    }
                    let lower = layer.saturating_sub(1);
                    if sub.cap > lower || layer == 0 {
                        sub.cap = sub.cap.min(lower);
                        sub.cap_changed = now;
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
        let mut replacing = None;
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
                replacing = Some((old.info.id, old.info.server_muted));
            }
        }
        let replaced_id = replacing.map(|(id, _)| id);
        if let Some((_, server_muted)) = replacing {
            peer.info.server_muted = server_muted;
        }
        let id = self.next_id;
        peer.info.id = id;
        let mut peers: Vec<PeerInfo> = self
            .peers
            .values()
            .filter(|p| Some(p.info.id) != replaced_id)
            .map(|p| p.info.clone())
            .collect();
        peers.sort_by_key(|p| p.id);
        // Welcome должен дойти до любых событий об участниках.
        let chat = self.chat.iter().cloned().collect();
        let welcome = ServerMsg::Welcome { you: peer.info.clone(), peers, chat };
        if !vwf_proto::fits_control_message(&welcome) {
            return Err("список участников слишком велик");
        }
        // Писатель запускается после входа. Проверяем место до объявления PeerJoined
        // и до закрытия старого соединения.
        let avatar_count = self
            .peers
            .iter()
            .filter(|(pid, p)| Some(**pid) != replaced_id && !p.avatar.is_empty())
            .count();
        if avatar_count >= peer.control.capacity() {
            return Err("слишком много аватарок для подключения");
        }
        if let Some(old_id) = replaced_id {
            if let Some(old) = self.peers.get(&old_id) {
                old.conn.close(0u32.into(), "соединение заменено при переподключении".as_bytes());
            }
            self.remove_peer(old_id, false);
        }
        self.recently_left.remove(&(peer.info.name.clone(), peer.ip));
        self.next_id += 1;
        peer.send_control(Arc::new(welcome));
        for (&other_id, other) in &self.peers {
            if !other.avatar.is_empty() {
                peer.send_control(Arc::new(ServerMsg::Avatar {
                    id: other_id,
                    data: other.avatar.clone(),
                }));
            }
        }
        let joined = Arc::new(ServerMsg::PeerJoined(peer.info.clone()));
        self.broadcast(id, &joined);
        self.peers.insert(id, peer);
        Ok(id)
    }

    fn may_rejoin(&self, name: &str, ip: IpAddr) -> bool {
        self.recently_left
            .get(&(name.to_string(), ip))
            .is_some_and(|at| at.elapsed() < REJOIN_WINDOW)
    }

    fn remember_departure(&mut self, name: String, ip: IpAddr) {
        let now = Instant::now();
        self.recently_left.retain(|_, at| now.duration_since(*at) < REJOIN_WINDOW);
        self.recently_left.insert((name, ip), now);
        if self.recently_left.len() > MAX_RECENTLY_LEFT
            && let Some((oldest, _)) = self.recently_left.iter().min_by_key(|(_, at)| **at)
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
        let left = Arc::new(ServerMsg::PeerLeft { id });
        self.broadcast(id, &left);
    }

    /// Принимает сообщение в чат от участника `from` и рассылает всем.
    fn chat(&mut self, from: PeerId, text: &str) {
        let Some(peer) = self.peers.get_mut(&from) else { return };
        let now = Instant::now();
        while peer.recent_chat.front().is_some_and(|t| now.duration_since(*t) > CHAT_WINDOW) {
            peer.recent_chat.pop_front();
        }
        if peer.recent_chat.len() >= CHAT_BURST {
            return;
        }
        let text = sanitize_chat(text);
        if text.is_empty() {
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
        let msg = Arc::new(ServerMsg::Chat(message));
        for peer in self.peers.values() {
            peer.send_control(Arc::clone(&msg));
        }
    }

    fn broadcast(&self, except: PeerId, msg: &Arc<ServerMsg>) {
        for (id, peer) in &self.peers {
            if *id != except {
                peer.send_control(Arc::clone(msg));
            }
        }
    }

    /// Меняет статус участника и сообщает об этом всем, включая его самого.
    fn update(&mut self, id: PeerId, change: impl FnOnce(&mut PeerInfo)) {
        let Some(peer) = self.peers.get_mut(&id) else { return };
        let before = peer.info.clone();
        change(&mut peer.info);
        if peer.info != before {
            let msg = Arc::new(ServerMsg::PeerUpdated(peer.info.clone()));
            for peer in self.peers.values() {
                peer.send_control(Arc::clone(&msg));
            }
        }
    }

    /// Выполняет управляющую команду участника `from`. Возвращает `false`,
    /// если участник отключён за спам или уже покинул комнату.
    fn handle_command(&mut self, from: PeerId, msg: ClientMsg) -> bool {
        let Some(peer) = self.peers.get_mut(&from) else { return false };
        let from_admin = peer.info.admin;
        let now = Instant::now();
        let allowed = peer.commands.take(now, COMMAND_WINDOW, MAX_COMMANDS)
            && match &msg {
                ClientMsg::SetAvatar { .. } => {
                    peer.avatar_updates.take(now, Duration::from_secs(5), 6)
                }
                ClientMsg::SetStatus { .. }
                | ClientMsg::SetSharing { .. }
                | ClientMsg::SetCamera { .. }
                | ClientMsg::SetServerMute { .. } => {
                    peer.status_updates.take(now, Duration::from_secs(2), 32)
                }
                ClientMsg::Watch { .. } | ClientMsg::WatchCamera { .. } => {
                    peer.watch_updates.take(now, WATCH_WINDOW, MAX_WATCH_UPDATES)
                }
                _ => true,
            };
        if !allowed {
            peer.conn.close(1u32.into(), "слишком частые команды".as_bytes());
            return false;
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
                let Some(peer) = self.peers.get_mut(&from) else { return false };
                if peer.avatar != data {
                    peer.avatar = data.clone();
                    let msg = Arc::new(ServerMsg::Avatar { id: from, data });
                    self.broadcast(from, &msg);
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
                    self.recently_left.remove(&(peer.info.name.clone(), peer.ip));
                    info!("хост выгнал {} (id {id})", peer.info.name);
                    // Остальное (удаление из комнаты, PeerLeft) сделает
                    // обработчик соединения этого участника, когда оно закроется.
                    peer.conn.close(1u32.into(), vwf_proto::KICKED_REASON.as_bytes());
                }
            }
            ClientMsg::SetAvatar { .. } => {} // Размер уже проверен; содержимое не пишем в журнал.
            ClientMsg::Kick { .. } | ClientMsg::SetServerMute { .. } => {}
        }
        true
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
    let (conn, remote, mut send, mut recv, mut control_rx, video_rx, camera_rx, id, name, admin) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let conn = incoming.await.context("не удалось установить соединение вовремя")?;
            let remote = conn.remote_address();

            // Клиент открывает управляющий поток и первым делом шлёт Hello.
            let (mut send, mut recv) =
                conn.accept_bi().await.context("клиент не представился вовремя")?;
            let hello = vwf_proto::read_msg_limited::<_, ClientMsg>(&mut recv, MAX_HELLO_BYTES)
                .await
                .context("клиент не представился вовремя")?;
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
                let reason = format!(
                    "версия протокола клиента {protocol}, а сервера {PROTOCOL_VERSION}: {advice}"
                );
                reject(&mut send, &conn, &reason).await;
                anyhow::bail!(reason);
            }
            // Сразу за Hello клиент присылает пароль комнаты (пустой, если не знает).
            let auth = vwf_proto::read_msg_limited(&mut recv, MAX_HELLO_BYTES)
                .await
                .context("клиент не прислал пароль")?;
            let Some(ClientMsg::Auth { password, app }) = auth else {
                anyhow::bail!("клиент не прислал пароль");
            };

            let name = sanitize_name(&name);
            if settings.login_limited(remote.ip()) {
                let reason = "слишком много попыток входа, попробуйте через несколько секунд";
                reject(&mut send, &conn, reason).await;
                anyhow::bail!("{name}: {reason}");
            }
            let admin = settings.admin_token.as_deref().zip(admin_token.as_deref()).is_some_and(
                |(expected, supplied)| vwf_proto::constant_time_eq(expected, supplied),
            );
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
                reject(&mut send, &conn, reason).await;
                anyhow::bail!("{name}: {reason}");
            }
            let (control, control_rx) = mpsc::channel(256);
            let (video, video_rx, camera_video, camera_rx) =
                video_queues(VIDEO_QUEUE, CAMERA_QUEUE);
            let peer = Peer {
                info: PeerInfo { admin, app: sanitize_app(&app), ..PeerInfo::new(0, name.clone()) },
                ip: remote.ip(),
                conn: conn.clone(),
                control,
                recent_chat: VecDeque::new(),
                commands: RateWindow::default(),
                status_updates: RateWindow::default(),
                avatar_updates: RateWindow::default(),
                watch_updates: RateWindow::default(),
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
                    reject(&mut send, &conn, reason).await;
                    anyhow::bail!("{name}: {reason}");
                }
            };
            anyhow::Ok((conn, remote, send, recv, control_rx, video_rx, camera_rx, id, name, admin))
        })
        .await
        .context("время подключения истекло")??;
    let role = if admin { ", хост" } else { "" };
    drop(permit);
    info!("+ {name} (id {id}, {remote}{role})");

    // Писатель управляющих сообщений.
    let writer_conn = conn.clone();
    tokio::spawn(async move {
        while let Some(msg) = control_rx.recv().await {
            if vwf_proto::write_msg(&mut send, msg.as_ref()).await.is_err() {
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
        loop {
            match vwf_proto::read_msg_limited::<_, ClientMsg>(&mut recv, MAX_CLIENT_MSG).await {
                Ok(Some(msg)) => {
                    if !reader_room.lock().unwrap().handle_command(id, msg) {
                        break;
                    }
                }
                Ok(None) => {
                    reader_conn.close(0u32.into(), b"bye");
                    break;
                }
                Err(_) => {
                    reader_conn.close(
                        1u32.into(),
                        "некорректное или слишком большое сообщение".as_bytes(),
                    );
                    break;
                }
            }
        }
    });

    // Основной цикл: голосовые датаграммы.
    let mut targets: Vec<quinn::Connection> = Vec::new();
    let reason = loop {
        let data = match conn.read_datagram().await {
            Ok(data) => data,
            Err(e) => break e,
        };
        if vwf_proto::decode_client_voice(&data).is_none() {
            continue;
        }
        targets.clear();
        {
            let room = room.lock().unwrap();
            // Заглушённого хостом не пересылаем никому.
            if room.peers.get(&id).is_none_or(|p| p.info.server_muted) {
                continue;
            }
            let echo = settings.echo.load(Ordering::Relaxed);
            targets.extend(
                room.peers
                    .iter()
                    .filter(|(pid, _)| echo || **pid != id)
                    .map(|(_, p)| p.conn.clone()),
            );
        }
        if targets.is_empty() {
            continue;
        }
        let packet = Bytes::from(vwf_proto::encode_server_voice(id, &data));
        for target in targets.drain(..) {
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

    async fn loopback_connection() -> (quinn::Connection, quinn::Connection, Vec<quinn::Endpoint>) {
        let (cert, key) = generate_cert().unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut server_tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        server_tls.alpn_protocols = vec![vwf_proto::ALPN.to_vec()];
        let server_cfg = quinn::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(server_tls).unwrap(),
        ));
        let server_ep =
            quinn::Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server_ep.local_addr().unwrap();

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let mut client_tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_tls.alpn_protocols = vec![vwf_proto::ALPN.to_vec()];
        let mut client_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client_ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_tls).unwrap(),
        )));

        let (server_conn, client_conn) =
            tokio::join!(async { server_ep.accept().await.unwrap().await.unwrap() }, async {
                client_ep.connect(addr, "vwf-server").unwrap().await.unwrap()
            },);
        (server_conn, client_conn, vec![server_ep, client_ep])
    }

    fn test_video_packet(body: &'static [u8]) -> VideoPacket {
        let prefix = Bytes::from_static(&[0; 4 + VideoHeader::LEN]);
        let chunk = Bytes::from_static(body);
        let total_bytes = prefix.len() + chunk.len();
        VideoPacket { prefix, chunks: Arc::from([chunk]), total_bytes }
    }

    async fn test_peer(
        id: PeerId,
        name: &str,
        ip: IpAddr,
        admin: bool,
    ) -> (
        Peer,
        mpsc::Receiver<Arc<ServerMsg>>,
        mpsc::Receiver<QueuedVideo>,
        mpsc::Receiver<QueuedVideo>,
        quinn::Connection,
        Vec<quinn::Endpoint>,
    ) {
        let (server_conn, client_conn, eps) = loopback_connection().await;
        let (control, control_rx) = mpsc::channel(256);
        let (video, video_rx, camera_video, camera_rx) = video_queues(VIDEO_QUEUE, CAMERA_QUEUE);
        let peer = Peer {
            info: PeerInfo { admin, ..PeerInfo::new(id, name) },
            ip,
            conn: server_conn,
            control,
            recent_chat: VecDeque::new(),
            commands: RateWindow::default(),
            status_updates: RateWindow::default(),
            avatar_updates: RateWindow::default(),
            watch_updates: RateWindow::default(),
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
        (peer, control_rx, video_rx, camera_rx, client_conn, eps)
    }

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
        let msg = Arc::new(ServerMsg::KeyframeNeeded);
        enqueue_control(&queue, Arc::clone(&msg), || panic!("очередь пуста"));
        let mut closed = false;
        enqueue_control(&queue, msg, || closed = true);
        assert!(closed);
        assert_eq!(reader.try_recv().unwrap().as_ref(), &ServerMsg::KeyframeNeeded);
        assert!(reader.try_recv().is_err());
    }

    #[test]
    fn departures_prune_expired_entries_and_bound_history() {
        let mut room = Room::new();
        let ip = IpAddr::from([127, 0, 0, 1]);
        // Записи появляются и чистятся также в открытой комнате.
        room.recently_left.insert(("Старый".into(), ip), Instant::now() - REJOIN_WINDOW);
        room.remember_departure("Новый".into(), ip);
        assert!(!room.recently_left.contains_key(&("Старый".into(), ip)));
        assert!(room.may_rejoin("Новый", ip));
        assert!(!room.may_rejoin("Новый", IpAddr::from([127, 0, 0, 2])));
        for i in 0..MAX_RECENTLY_LEFT {
            room.remember_departure(i.to_string(), ip);
        }
        assert_eq!(room.recently_left.len(), MAX_RECENTLY_LEFT);
    }

    #[test]
    fn video_queue_enforces_byte_budget_and_tracks_drops() {
        let (video, mut video_rx, camera, mut camera_rx) = video_queues(VIDEO_QUEUE, CAMERA_QUEUE);
        let shared = video.bytes.clone();
        let half = MAX_PEER_VIDEO_BYTES / 2;
        let pkt = |size| VideoPacket {
            prefix: Bytes::new(),
            chunks: Arc::from([Bytes::from(vec![0u8; size])]),
            total_bytes: size,
        };
        video.try_send(pkt(half)).unwrap();
        camera.try_send(pkt(half)).unwrap();
        assert_eq!(shared.load(Ordering::Acquire), MAX_PEER_VIDEO_BYTES);
        assert!(matches!(camera.try_send(pkt(1)), Err(mpsc::error::TrySendError::Full(()))));
        assert_eq!(shared.load(Ordering::Acquire), MAX_PEER_VIDEO_BYTES);
        drop(video_rx.try_recv().unwrap());
        assert_eq!(shared.load(Ordering::Acquire), half);
        drop(camera_rx.try_recv().unwrap());
        assert_eq!(shared.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn watch_spam_is_rate_limited_and_keeps_sharer_connected() {
        let mut room = Room::new();
        let ip = IpAddr::from([127, 0, 0, 1]);
        let (mut sharer, _sharer_ctrl, _sv, _sc, _sharer_client, _e1) =
            test_peer(0, "Ведущий", ip, false).await;
        sharer.info.sharing = true;
        sharer.camera_layers = 3;
        let (guest, _guest_ctrl, _gv, _gc, _guest_client, _e2) =
            test_peer(1, "Гость", ip, false).await;
        room.peers.insert(0, sharer);
        room.peers.insert(1, guest);

        for i in 0..350u32 {
            let watch = i % 2 == 0;
            room.handle_command(1, ClientMsg::Watch { id: 0, watch });
            room.handle_command(1, ClientMsg::WatchCamera { id: 0, layer: watch.then_some(0) });
        }

        assert!(
            room.peers[&0].conn.close_reason().is_none(),
            "спам Watch/WatchCamera не должен отключать показывающего"
        );
        assert!(
            room.peers[&1].conn.close_reason().is_some(),
            "спамящего гостя должно отключить ограничение частоты"
        );
    }

    #[tokio::test]
    async fn failed_camera_layer_upgrade_keeps_current_layer_flowing() {
        let mut room = Room::new();
        let ip = IpAddr::from([127, 0, 0, 1]);
        let (mut sharer, _sharer_ctrl, _sv, _sc, _sharer_client, _e1) =
            test_peer(0, "Камера", ip, false).await;
        sharer.camera_layers = 3;
        let (mut viewer, _viewer_ctrl, _vv, _viewer_cam_rx, _viewer_client, _e2) =
            test_peer(1, "Зритель", ip, false).await;
        viewer.cameras.insert(
            0,
            CameraSub {
                wanted: 2,
                cap: 2,
                current: Some(0),
                waiting_keyframe: false,
                cap_changed: Instant::now(),
            },
        );
        for _ in 0..CAMERA_QUEUE {
            viewer.camera_video.try_send(test_video_packet(b"fill")).unwrap();
        }
        room.peers.insert(0, sharer);
        room.peers.insert(1, viewer);

        room.forward_camera(0, 2, true, test_video_packet(b"layer2-idr"));

        let sub = &room.peers[&1].cameras[&0];
        assert!(
            !sub.waiting_keyframe,
            "неудачное повышение до слоя 2 не должно останавливать текущий слой 0"
        );
    }

    #[tokio::test]
    async fn one_layer_camera_does_not_request_spurious_keyframes() {
        let mut room = Room::new();
        let ip = IpAddr::from([127, 0, 0, 1]);
        let (mut sharer, mut sharer_ctrl, _sv, _sc, _sharer_client, _e1) =
            test_peer(0, "Камера", ip, false).await;
        sharer.camera_layers = 1;
        let (mut viewer, _viewer_ctrl, _vv, _vc, _viewer_client, _e2) =
            test_peer(1, "Зритель", ip, false).await;
        viewer.cameras.insert(
            0,
            CameraSub {
                wanted: 2,
                cap: 0,
                current: Some(0),
                waiting_keyframe: false,
                cap_changed: Instant::now() - CAMERA_RAISE_AFTER - Duration::from_secs(1),
            },
        );
        room.peers.insert(0, sharer);
        room.peers.insert(1, viewer);

        room.forward_camera(0, 0, false, test_video_packet(b"frame"));

        assert_eq!(room.peers[&1].cameras[&0].cap, 0);
        assert!(sharer_ctrl.try_recv().is_err(), "однослойная камера не должна получать запрос");
    }

    #[tokio::test]
    async fn recently_left_tracks_name_and_ip_separately() {
        let mut room = Room::new();
        let ip1 = IpAddr::from([10, 0, 0, 1]);
        let ip2 = IpAddr::from([10, 0, 0, 2]);
        let (admin, _ac, _av, _aca, _admin_client, _e0) =
            test_peer(0, "Хост", IpAddr::from([10, 0, 0, 9]), true).await;
        let (peer1, _p1c, _p1v, _p1ca, _p1_client, _e1) = test_peer(1, "Аноним", ip1, false).await;
        room.peers.insert(0, admin);
        room.peers.insert(1, peer1);

        room.remember_departure("Аноним".into(), ip1);
        room.remember_departure("Аноним".into(), ip2);
        assert!(room.may_rejoin("Аноним", ip1));
        assert!(room.may_rejoin("Аноним", ip2));

        room.handle_command(0, ClientMsg::Kick { id: 1 });
        assert!(!room.may_rejoin("Аноним", ip1));
        assert!(
            room.may_rejoin("Аноним", ip2),
            "выгон участника с другого IP не должен удалять запись второго"
        );
    }
}

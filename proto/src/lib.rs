//! Протокол общения клиента и сервера.
//!
//! Всё идёт поверх одного QUIC-соединения:
//! - **управляющий канал** — один двунаправленный QUIC-поток, который открывает клиент.
//!   В нём ходят сообщения [`ClientMsg`] / [`ServerMsg`], каждое закодировано postcard'ом
//!   и предварено длиной (u32 LE). Этот канал надёжный и упорядоченный.
//! - **голос** — QUIC-датаграммы (ненадёжные, как обычный UDP, но зашифрованные).
//!   Потерянный голосовой пакет переотправлять бессмысленно: пока он дойдёт,
//!   его время проигрывания уже пройдёт.
//! - **демонстрация экрана** — каждый кадр (H.264) идёт отдельным
//!   однонаправленным QUIC-потоком: кадр большой и должен дойти целиком, но
//!   опоздавший кадр не задерживает следующие (см. [`VideoHeader`]).
//! - **камера** — так же, кадрами в отдельных потоках, но сразу в нескольких
//!   качествах ([`CAMERA_LAYERS`] слоёв): сервер каждому зрителю пересылает
//!   один слой — какой нужен его плитке и тянет его сеть.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Версия протокола. Сервер отказывает клиентам с другой версией.
/// 2 — `seq` голосовых пакетов растёт и в тишине (см. ниже).
/// 3 — статус участников (микрофон/звук) и права хоста.
/// 4 — текстовый чат.
/// 5 — демонстрация экрана.
/// 6 — аватарки.
/// 7 — пароль комнаты (`ClientMsg::Auth` сразу после `Hello`), лимит участников.
/// 8 — версия программы участника (`Auth::app`, `PeerInfo::app`).
/// 9 — камера: `PeerInfo::camera`, слои, вид потока в [`VideoHeader`].
pub const PROTOCOL_VERSION: u32 = 9;

/// Сколько качеств (слоёв) у видео с камеры: 0 — маленькое для плиток,
/// 1 — среднее, 2 — на весь экран.
pub const CAMERA_LAYERS: usize = 3;

/// Сколько однонаправленных потоков (видеокадров) одновременно разрешают
/// друг другу клиент и сервер.
pub const MAX_UNI_STREAMS: u32 = 512;

/// Максимальная длина строки с версией программы ([`PeerInfo::app`]).
pub const MAX_APP_CHARS: usize = 40;

/// ALPN-идентификатор для TLS-рукопожатия QUIC.
pub const ALPN: &[u8] = b"vwf/1";

/// Причина закрытия соединений, когда сервер останавливают. Клиенты показывают
/// её пользователю, поэтому по-русски.
pub const SERVER_STOPPED_REASON: &str = "сервер остановлен";

/// Почему сервер не пускает нового участника: хост закрыл вход.
pub const LOCKED_REASON: &str = "хост закрыл вход в комнату";

/// Причины отказа, по которым программа просит ввести пароль комнаты.
pub const PASSWORD_REQUIRED_REASON: &str = "в эту комнату входят по паролю";
pub const WRONG_PASSWORD_REASON: &str = "неверный пароль комнаты";

/// Причина отказа: в комнате уже столько участников, сколько разрешил хост.
pub const ROOM_FULL_REASON: &str = "комната заполнена";

/// Причина закрытия соединения у участника, которого выгнал хост.
pub const KICKED_REASON: &str = "хост отключил вас от комнаты";

/// Порт сервера по умолчанию (UDP).
pub const DEFAULT_PORT: u16 = 47777;

/// Частота дискретизации всего «сетевого» звука. Opus внутри работает на 48 кГц,
/// поэтому всё, что приходит со звуковой карты, приводится к этой частоте.
pub const SAMPLE_RATE: u32 = 48_000;

/// Длительность одного голосового кадра. 20 мс — стандарт для VoIP:
/// компромисс между задержкой и накладными расходами на заголовки пакетов.
pub const FRAME_MS: u32 = 20;

/// Количество сэмплов (моно) в одном кадре: 48000 * 0.020 = 960.
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE * FRAME_MS / 1000) as usize;

/// Максимальный размер управляющего сообщения — защита от мусора в канале.
/// Самое большое — `Welcome` с историей чата.
const MAX_CONTROL_MSG: usize = 1024 * 1024;

/// Максимальная длина сообщения в чате, символов.
pub const MAX_CHAT_CHARS: usize = 2000;

/// Наибольший размер аватарки (картинка JPEG, PNG или WebP). Программа
/// сжимает выбранную картинку до 160×160 — это 5–20 КБ.
pub const MAX_AVATAR_BYTES: usize = 64 * 1024;

/// Сколько последних сообщений чата сервер помнит и показывает новичкам.
pub const CHAT_HISTORY: usize = 100;

/// Идентификатор участника, который выдаёт сервер.
pub type PeerId = u32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: PeerId,
    pub name: String,
    /// Хост комнаты: может заглушать и выгонять других.
    pub admin: bool,
    /// Сам выключил микрофон.
    pub muted: bool,
    /// Сам выключил звук.
    pub deafened: bool,
    /// Хост заглушил его для всех: сервер не пересылает его голос.
    pub server_muted: bool,
    /// Показывает свой экран.
    pub sharing: bool,
    /// Платформа и версия его программы, например `android 0.1.42`
    /// (пусто — неизвестно). По ней видно, у кого программа новее.
    pub app: String,
    /// Включил камеру.
    pub camera: bool,
}

impl PeerInfo {
    pub fn new(id: PeerId, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            admin: false,
            muted: false,
            deafened: false,
            server_muted: false,
            sharing: false,
            app: String::new(),
            camera: false,
        }
    }
}

/// Код, с которым клиент закрывает соединение-проверку «сервер запущен?»
/// (см. `vwf_client::net::probe`). Сервер такие соединения не считает ошибкой.
pub const PROBE_CLOSE_CODE: u32 = 0x7072;

// ---------------------------------------------------------------------------
// Поиск серверов в локальной сети.
//
// Клиент шлёт широковещательный UDP-пакет `DISCOVERY_PROBE` на порт
// `DISCOVERY_PORT`, и все серверы в сети отвечают ему лично пакетом
// `[DISCOVERY_REPLY_MAGIC][postcard(Announcement)]`. Широковещательные пакеты
// не выходят за пределы локальной сети (и не проходят через Tailscale),
// поэтому через интернет адрес по-прежнему вводится вручную.
// ---------------------------------------------------------------------------

/// UDP-порт, на котором серверы отвечают на поиск.
pub const DISCOVERY_PORT: u16 = 47778;

/// Запрос «есть тут серверы?».
pub const DISCOVERY_PROBE: &[u8] = b"VWF-DISCOVER-1";

const DISCOVERY_REPLY_MAGIC: &[u8] = b"VWF-HERE-1";

/// Ответ сервера на поиск.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    /// Случайный номер запуска сервера: по нему клиент понимает, что ответы,
    /// пришедшие через разные сетевые интерфейсы, — от одного и того же сервера.
    pub instance: u64,
    /// Название сервера (по умолчанию — имя компьютера).
    pub name: String,
    /// UDP-порт QUIC, к которому подключаться.
    pub port: u16,
    pub protocol: u32,
    /// Сколько человек сейчас в комнате.
    pub users: u32,
    /// Вход по паролю (в списке комнат — замок).
    pub password: bool,
}

pub fn encode_announcement(announcement: &Announcement) -> Vec<u8> {
    postcard::to_extend(announcement, DISCOVERY_REPLY_MAGIC.to_vec())
        .expect("сериализация в память не падает")
}

pub fn decode_announcement(data: &[u8]) -> Option<Announcement> {
    postcard::from_bytes(data.strip_prefix(DISCOVERY_REPLY_MAGIC)?).ok()
}

// ---------------------------------------------------------------------------
// Отпечаток сертификата сервера.
//
// Сертификат сервера самоподписанный, удостоверяющего центра у нас нет.
// Поэтому клиент запоминает отпечаток (SHA-256) при первом подключении и
// при следующих сверяет: изменился — возможна подмена сервера.
// ---------------------------------------------------------------------------

/// Полный отпечаток сертификата: SHA-256 в виде `4E:ED:5F:...` (95 символов).
pub fn cert_fingerprint(cert_der: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(cert_der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// Короткий код для сверки глазами: первые 64 бита отпечатка, `4EED-5FD8-DCCD-3EE3`.
/// Подобрать сертификат с тем же кодом практически невозможно.
pub fn short_fingerprint(fingerprint: &str) -> String {
    let hex: Vec<char> = fingerprint.chars().filter(char::is_ascii_hexdigit).take(16).collect();
    hex.chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("-")
}

/// Сообщения клиент → сервер. `Hello` всегда первый (номер 0), новые
/// варианты — только в конец (см. [`ServerMsg`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// Первое сообщение после подключения. `admin_token` даёт права хоста,
    /// если совпадает с токеном, заданным серверу при запуске.
    Hello { protocol: u32, name: String, admin_token: Option<String> },
    /// Мы выключили или включили микрофон/звук — пусть остальные видят.
    SetStatus { muted: bool, deafened: bool },
    /// Только хост: заглушить участника для всех или вернуть ему голос.
    SetServerMute { id: PeerId, muted: bool },
    /// Только хост: отключить участника от комнаты.
    Kick { id: PeerId },
    /// Сообщение в чат (не длиннее [`MAX_CHAT_CHARS`]).
    Chat { text: String },
    /// Начали или закончили показывать свой экран.
    SetSharing { sharing: bool },
    /// Смотреть экран участника `id` (или перестать).
    Watch { id: PeerId, watch: bool },
    /// Картинка от `id` сломалась (потерялся кадр): попросить у него опорный кадр.
    RequestKeyframe { id: PeerId },
    /// Своя аватарка (не больше [`MAX_AVATAR_BYTES`]); пустая — убрать.
    SetAvatar { data: Vec<u8> },
    /// Сразу после `Hello`: пароль комнаты (пустой, если его не знаем) и
    /// платформа с версией программы (см. [`PeerInfo::app`]). Отдельно от
    /// `Hello`, потому что сервер читает его, только когда версии протокола
    /// совпали.
    Auth { password: String, app: String },
    /// Включили камеру, которая отдаёт `layers` слоёв (от самого маленького;
    /// не больше [`CAMERA_LAYERS`]), или выключили её (`layers = 0`).
    SetCamera { layers: u8 },
    /// Смотреть камеру участника `id` в качестве `layer` (меньше
    /// [`CAMERA_LAYERS`]); `None` — перестать.
    WatchCamera { id: PeerId, layer: Option<u8> },
    /// Видео с камеры `id` сломалось: попросить опорный кадр того слоя,
    /// который сервер нам сейчас пересылает.
    RequestCameraKeyframe { id: PeerId },
}

/// Сообщение в чате комнаты.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Номер сообщения, уникальный в пределах работы сервера.
    pub id: u64,
    pub from: PeerId,
    /// Имя автора на момент отправки: он мог уже уйти из комнаты.
    pub name: String,
    pub text: String,
    /// Когда сервер получил сообщение: Unix-время в миллисекундах.
    pub time_ms: u64,
}

/// Сообщения сервер → клиент.
///
/// postcard кодирует вариант его номером по порядку. `Welcome` (0) и
/// `Rejected` (4) понимают все версии программы — так клиент любой версии
/// узнаёт «обновите программу», а не получает ошибку разбора. Поэтому новые
/// варианты добавляются только в конец, а эти два не двигаются.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    /// Ответ на `Hello`: сведения о нас самих, кто уже в комнате и последние
    /// сообщения чата (старые — первыми).
    Welcome {
        you: PeerInfo,
        peers: Vec<PeerInfo>,
        chat: Vec<ChatMessage>,
    },
    PeerJoined(PeerInfo),
    PeerLeft {
        id: PeerId,
    },
    /// У участника (возможно, у нас самих) изменился статус.
    PeerUpdated(PeerInfo),
    /// Сервер отказал в подключении (после этого соединение закрывается).
    /// Должен оставаться пятым (номер 4), см. выше.
    Rejected {
        reason: String,
    },
    /// Новое сообщение в чате (и наше собственное тоже).
    Chat(ChatMessage),
    /// Тому, кто показывает экран: пришли опорный кадр (новый зритель или
    /// у кого-то потерялись кадры).
    KeyframeNeeded,
    /// Тому, кто показывает экран: сколько человек сейчас смотрят.
    Viewers {
        count: u32,
    },
    /// Аватарка участника `id` (пустая — убрал). Новичок получает аватарки
    /// всех, кто уже в комнате, сразу после `Welcome`.
    Avatar {
        id: PeerId,
        data: Vec<u8>,
    },
    /// Тому, у кого включена камера: пришли опорный кадр слоя `layer`.
    CameraKeyframeNeeded {
        layer: u8,
    },
    /// Тому, у кого включена камера: сколько зрителей получают каждый слой.
    /// Слой без зрителей можно не кодировать.
    CameraViewers {
        layers: [u32; CAMERA_LAYERS],
    },
}

/// При входе сервер проверяет, что снимок комнаты поместится в одно приветствие.
pub fn fits_control_message<M: Serialize>(msg: &M) -> bool {
    postcard::experimental::serialized_size(msg).is_ok_and(|n| n <= MAX_CONTROL_MSG)
}

/// Сравнение отпечатков фиксированной длины не прерывается на первом отличии.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    Sha256::digest(a.as_bytes()).ct_eq(&Sha256::digest(b.as_bytes())).into()
}

/// Записывает сообщение в поток: `[длина u32 LE][postcard]`.
pub async fn write_msg<W, M>(w: &mut W, msg: &M) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
    M: Serialize,
{
    let mut buf = postcard::to_extend(msg, vec![0u8; 4])?;
    let body_len = buf.len() - 4;
    anyhow::ensure!(body_len <= MAX_CONTROL_MSG, "управляющее сообщение слишком большое");
    buf[..4].copy_from_slice(&(body_len as u32).to_le_bytes());
    w.write_all(&buf).await?;
    Ok(())
}

/// Читает одно сообщение из потока. `Ok(None)` — поток аккуратно закрыт.
pub async fn read_msg<R, M>(r: &mut R) -> anyhow::Result<Option<M>>
where
    R: AsyncRead + Unpin,
    M: for<'de> Deserialize<'de>,
{
    read_msg_limited(r, MAX_CONTROL_MSG).await
}

/// До входа в комнату клиенту достаточно короткого приветствия и пароля.
pub async fn read_msg_limited<R, M>(r: &mut R, max_len: usize) -> anyhow::Result<Option<M>>
where
    R: AsyncRead + Unpin,
    M: for<'de> Deserialize<'de>,
{
    let mut len = [0u8; 4];
    if r.read(&mut len[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut len[1..]).await?;
    let len = u32::from_le_bytes(len) as usize;
    anyhow::ensure!(
        len <= max_len.min(MAX_CONTROL_MSG),
        "управляющее сообщение слишком большое: {len} байт"
    );
    let mut body = Vec::with_capacity(len.min(4096));
    if r.take(len as u64).read_to_end(&mut body).await? != len {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
    }
    Ok(Some(postcard::from_bytes(&body)?))
}

// ---------------------------------------------------------------------------
// Голосовые датаграммы. Формат простой и бинарный, без сериализатора:
// клиент → сервер: [seq u32 LE][opus...]
// сервер → клиент: [отправитель u32 LE][seq u32 LE][opus...]
// `seq` — номер 20-мс кадра у отправителя. Он растёт на 1 каждые 20 мс, даже
// когда отправитель молчит и пакеты не шлёт (с версии протокола 2). По нему
// получатель восстанавливает порядок, замечает потери и измеряет джиттер.
// ---------------------------------------------------------------------------

/// Голосовой пакет от клиента к серверу.
pub fn encode_client_voice(seq: u32, opus: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4 + opus.len());
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(opus);
    buf
}

/// Разбирает пакет клиента: `(seq, opus)`.
pub fn decode_client_voice(data: &[u8]) -> Option<(u32, &[u8])> {
    let (seq, opus) = data.split_first_chunk::<4>()?;
    Some((u32::from_le_bytes(*seq), opus))
}

/// Пересылаемый сервером пакет: к пакету клиента добавляется id отправителя.
pub fn encode_server_voice(from: PeerId, client_packet: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4 + client_packet.len());
    buf.extend_from_slice(&from.to_le_bytes());
    buf.extend_from_slice(client_packet);
    buf
}

/// Разбирает пакет сервера: `(отправитель, seq, opus)`.
pub fn decode_server_voice(data: &[u8]) -> Option<(PeerId, u32, &[u8])> {
    let (from, rest) = data.split_first_chunk::<4>()?;
    let (seq, opus) = decode_client_voice(rest)?;
    Some((PeerId::from_le_bytes(*from), seq, opus))
}

/// Самый большой кадр демонстрации, который принимают сервер и клиенты.
pub const MAX_VIDEO_FRAME: usize = 8 * 1024 * 1024;

/// Что за видео в кадре.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VideoKind {
    /// Демонстрация экрана.
    #[default]
    Screen,
    /// Камера (слой — в [`VideoHeader::layer`]).
    Camera,
}

/// Заголовок видеокадра. Поток клиента: `[заголовок][H.264]`;
/// поток сервера зрителю: `[id отправителя u32][заголовок][H.264]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoHeader {
    /// Номер кадра у отправителя (свой счёт у каждого вида и слоя).
    pub frame: u32,
    /// Опорный кадр (IDR): с него можно начать показ.
    pub keyframe: bool,
    pub width: u16,
    pub height: u16,
    pub kind: VideoKind,
    /// Слой камеры (0 — самый маленький); у экрана всегда 0.
    pub layer: u8,
}

impl VideoHeader {
    pub const LEN: usize = 11;

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.frame.to_le_bytes());
        out.push(u8::from(self.keyframe));
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.push(match self.kind {
            VideoKind::Screen => 0,
            VideoKind::Camera => 1,
        });
        out.push(self.layer);
    }

    /// Разбирает заголовок; возвращает его и остаток (H.264).
    pub fn decode(data: &[u8]) -> Option<(Self, &[u8])> {
        let (head, rest) = data.split_first_chunk::<{ Self::LEN }>()?;
        let kind = match head[9] {
            0 => VideoKind::Screen,
            1 => VideoKind::Camera,
            _ => return None,
        };
        let layer = head[10];
        if kind == VideoKind::Camera && usize::from(layer) >= CAMERA_LAYERS {
            return None;
        }
        let header = Self {
            frame: u32::from_le_bytes(head[0..4].try_into().ok()?),
            keyframe: head[4] != 0,
            width: u16::from_le_bytes(head[5..7].try_into().ok()?),
            height: u16::from_le_bytes(head[7..9].try_into().ok()?),
            kind,
            layer,
        };
        Some((header, rest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_secret_digests() {
        assert!(constant_time_eq("пароль", "пароль"));
        assert!(!constant_time_eq("а", "аб"));
        assert!(!constant_time_eq("аб", "ав"));
    }

    #[tokio::test]
    async fn control_limits_and_partial_eof() {
        assert!(read_msg::<_, ClientMsg>(&mut &[][..]).await.unwrap().is_none());
        for bytes in [&[1u8][..], &[1, 0], &[1, 0, 0], &[1, 0, 0, 0]] {
            let error = read_msg::<_, ClientMsg>(&mut &bytes[..]).await.unwrap_err();
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
        assert!(read_msg_limited::<_, ClientMsg>(&mut &5u32.to_le_bytes()[..], 4).await.is_err());
        let mut out = Vec::new();
        assert!(write_msg(&mut out, &vec![0u8; MAX_CONTROL_MSG + 1]).await.is_err());
        assert!(out.is_empty());
    }

    /// Номера `Hello`, `Welcome` и `Rejected` нельзя менять: по ним разные
    /// версии программы понимают друг друга при подключении.
    #[test]
    fn handshake_messages_keep_their_numbers() {
        let hello = ClientMsg::Hello { protocol: 1, name: String::new(), admin_token: None };
        assert_eq!(postcard::to_allocvec(&hello).unwrap()[0], 0);
        let rejected = ServerMsg::Rejected { reason: "обновите программу".into() };
        let bytes = postcard::to_allocvec(&rejected).unwrap();
        assert_eq!(bytes[0], 4);
        // Именно так отказ закодирован в версиях 1–3 протокола.
        let mut v3 = vec![4, "обновите программу".len() as u8];
        v3.extend_from_slice("обновите программу".as_bytes());
        assert_eq!(postcard::from_bytes::<ServerMsg>(&v3).unwrap(), rejected);
    }

    #[test]
    fn video_header_roundtrip() {
        let header = VideoHeader {
            frame: 77,
            keyframe: true,
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        let mut buf = Vec::new();
        header.encode(&mut buf);
        buf.extend_from_slice(b"h264");
        assert_eq!(VideoHeader::decode(&buf), Some((header, &b"h264"[..])));
        assert_eq!(VideoHeader::decode(&buf[..5]), None);

        let camera = VideoHeader {
            frame: 3,
            width: 320,
            height: 180,
            kind: VideoKind::Camera,
            layer: 2,
            ..Default::default()
        };
        let mut buf = Vec::new();
        camera.encode(&mut buf);
        assert_eq!(VideoHeader::decode(&buf), Some((camera, &[][..])));
        // Несуществующий слой или вид — не кадр.
        buf[10] = CAMERA_LAYERS as u8;
        assert_eq!(VideoHeader::decode(&buf), None);
        buf[10] = 0;
        buf[9] = 7;
        assert_eq!(VideoHeader::decode(&buf), None);
    }

    #[test]
    fn voice_roundtrip() {
        let client = encode_client_voice(42, b"opus");
        assert_eq!(decode_client_voice(&client), Some((42, &b"opus"[..])));
        let server = encode_server_voice(7, &client);
        assert_eq!(decode_server_voice(&server), Some((7, 42, &b"opus"[..])));
        assert_eq!(decode_server_voice(&[1, 2, 3]), None);
    }

    #[test]
    fn fingerprints() {
        let full = cert_fingerprint(b"certificate");
        assert_eq!(full.len(), 32 * 3 - 1);
        assert_eq!(full, cert_fingerprint(b"certificate"));
        assert_ne!(full, cert_fingerprint(b"other"));
        let short = short_fingerprint(&full);
        assert_eq!(short.len(), 19);
        assert_eq!(short.replace('-', ""), full.replace(':', "")[..16]);
    }

    #[test]
    fn announcement_roundtrip() {
        let a = Announcement {
            instance: 42,
            name: "Комната".into(),
            port: DEFAULT_PORT,
            protocol: PROTOCOL_VERSION,
            users: 3,
            password: true,
        };
        assert_eq!(decode_announcement(&encode_announcement(&a)), Some(a));
        assert_eq!(decode_announcement(DISCOVERY_PROBE), None);
        assert_eq!(decode_announcement(b"VWF-HERE-1garbage"), None);
    }

    #[tokio::test]
    async fn control_roundtrip() {
        let msg = ServerMsg::Welcome {
            you: PeerInfo::new(3, "Боб"),
            peers: vec![PeerInfo { admin: true, ..PeerInfo::new(1, "Алиса") }],
            chat: vec![ChatMessage {
                id: 7,
                from: 1,
                name: "Алиса".into(),
                text: "привет 👋\nкак дела?".into(),
                time_ms: 1_700_000_000_000,
            }],
        };
        let mut buf = Vec::new();
        write_msg(&mut buf, &msg).await.unwrap();
        let mut rd = &buf[..];
        let back: Option<ServerMsg> = read_msg(&mut rd).await.unwrap();
        assert_eq!(back, Some(msg));
        let eof: Option<ServerMsg> = read_msg(&mut rd).await.unwrap();
        assert_eq!(eof, None);
    }
}

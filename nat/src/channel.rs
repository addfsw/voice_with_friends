//! Приватные каналы со сквозным шифрованием (E2EE) поверх «почтового ящика»
//! (`ntfy.sh`) без отдельных серверов.
//!
//! Из 32-байтного секрета канала (`ChannelSecret`) через HKDF-SHA256 отдельно
//! выводятся:
//! - тема в `ntfy.sh` (`poich-<hex>`), чтобы случайные пользователи не знали,
//!   что происходит внутри;
//! - локальный идентификатор канала (`channel_id`), не раскрывающий тему;
//! - ключ шифрования `ChaCha20-Poly1305` (AEAD) с привязкой к теме через AAD.
//!
//! Таким образом публичный `ntfy.sh` видит только случайную тему и шифротекст.

use std::fmt;
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::{aead, hkdf};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::mpsc;

use crate::mailbox::{Mailbox, MailboxEvent};

/// Размер секрета канала в байтах.
pub const SECRET_BYTES: usize = 32;

/// Текущая версия зашифрованного конверта канала.
pub const ENVELOPE_VERSION: u8 = 1;

/// Максимальная длина текстового сообщения канала (в символах), чтобы даже
/// 100% кириллица с метаданными, AEAD-тегом и base64 помещалась в лимит `ntfy.sh`.
pub const MAX_TEXT_CHARS: usize = 1000;

/// Максимальная длина закодированного сообщения для публикации в `ntfy.sh`.
pub const MAX_WIRE_BYTES: usize = 3800;

/// Ограничение на входящий размер строки из сети для защиты от мусора.
const MAX_INCOMING_WIRE_BYTES: usize = 8192;

/// Префикс приглашения в приватный канал.
pub const CHANNEL_INVITE_PREFIX: &str = "poich-";

/// Префикс приглашения для переноса профиля и каналов на второе своё устройство.
pub const DEVICE_SYNC_PREFIX: &str = "poidev-";

/// Диплинк Android/приложения для приглашения в канал.
pub const CHANNEL_DEEPLINK_PREFIX: &str = "poigrulkiny://channel/";

const WIRE_PREFIX: &str = "v1.";
const NONCE_BYTES: usize = 12;
const HKDF_SALT: &[u8] = b"poigrulkiny-channel-v1";

struct KeyLen(usize);

impl hkdf::KeyType for KeyLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// 32-байтный общий секрет приватного канала.
#[derive(Clone, PartialEq, Eq)]
pub struct ChannelSecret([u8; SECRET_BYTES]);

impl fmt::Debug for ChannelSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChannelSecret([REDACTED])")
    }
}

impl Serialize for ChannelSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for ChannelSecret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .map_err(|_| serde::de::Error::custom("некорректный base64 секрета канала"))?;
        let array: [u8; SECRET_BYTES] = bytes
            .try_into()
            .map_err(|_| serde::de::Error::custom("секрет канала должен быть ровно 32 байта"))?;
        Ok(Self(array))
    }
}

impl ChannelSecret {
    /// Генерирует новый случайный секрет канала.
    pub fn generate() -> Self {
        Self(crate::random_bytes::<SECRET_BYTES>())
    }

    /// Создаёт секрет из 32 байт.
    pub fn from_bytes(bytes: [u8; SECRET_BYTES]) -> Self {
        Self(bytes)
    }

    /// Возвращает исходные байты секрета.
    pub fn as_bytes(&self) -> &[u8; SECRET_BYTES] {
        &self.0
    }

    fn derive(&self, info: &[u8], out: &mut [u8]) {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, HKDF_SALT);
        let prk = salt.extract(&self.0);
        let info = [info];
        let okm = prk
            .expand(&info, KeyLen(out.len()))
            .expect("HKDF expand для корректной длины не падает");
        okm.fill(out).expect("заполнение буфера HKDF не падает");
    }

    /// Тема в `ntfy.sh` (`poich-<32 hex>`).
    pub fn topic(&self) -> String {
        let mut raw = [0u8; 16];
        self.derive(b"topic", &mut raw);
        format!("{CHANNEL_INVITE_PREFIX}{}", hex(&raw))
    }

    /// Локальный идентификатор канала (не совпадает с темой `ntfy.sh`).
    pub fn channel_id(&self) -> String {
        let mut raw = [0u8; 16];
        self.derive(b"channel-id", &mut raw);
        hex(&raw)
    }

    fn aead_key(&self) -> aead::LessSafeKey {
        let mut raw = [0u8; 32];
        self.derive(b"aead-chacha20poly1305", &mut raw);
        let unbound = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &raw)
            .expect("длина ключа ChaCha20-Poly1305 ровно 32 байта");
        aead::LessSafeKey::new(unbound)
    }

    /// Шифрует конверт канала в компактную строку `v1.<base64url>` для `ntfy.sh`.
    pub fn seal(&self, envelope: &ChannelEnvelope) -> anyhow::Result<String> {
        ChannelCipher::new(self).seal(envelope)
    }

    /// Проверяет подлинность, расшифровывает и разбирает конверт канала.
    pub fn open(&self, wire: &str) -> anyhow::Result<ChannelEnvelope> {
        ChannelCipher::new(self).open(wire)
    }
}

/// Кэшированные тема и AEAD-ключ канала для серии операций шифрования/расшифровки.
pub struct ChannelCipher {
    topic: String,
    key: aead::LessSafeKey,
}

impl ChannelCipher {
    pub fn new(secret: &ChannelSecret) -> Self {
        Self { topic: secret.topic(), key: secret.aead_key() }
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// Шифрует конверт канала в компактную строку `v1.<base64url>` без лишних копий.
    pub fn seal(&self, envelope: &ChannelEnvelope) -> anyhow::Result<String> {
        anyhow::ensure!(
            envelope.v == ENVELOPE_VERSION,
            "неподдерживаемая версия конверта канала: {}",
            envelope.v
        );
        if let ChannelPayload::Text { text } = &envelope.payload {
            anyhow::ensure!(
                text.chars().count() <= MAX_TEXT_CHARS,
                "сообщение слишком длинное (максимум {MAX_TEXT_CHARS} символов)"
            );
        }

        let nonce_bytes = crate::random_bytes::<NONCE_BYTES>();
        let tag_len = aead::CHACHA20_POLY1305.tag_len();
        let mut buf = Vec::with_capacity(NONCE_BYTES + 256 + tag_len);
        buf.extend_from_slice(&nonce_bytes);
        serde_json::to_writer(&mut buf, envelope)?;

        let tag = self
            .key
            .seal_in_place_separate_tag(
                aead::Nonce::assume_unique_for_key(nonce_bytes),
                aead::Aad::from(self.topic.as_bytes()),
                &mut buf[NONCE_BYTES..],
            )
            .map_err(|_| anyhow::anyhow!("не удалось зашифровать сообщение канала"))?;
        buf.extend_from_slice(tag.as_ref());

        let wire = format!("{WIRE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&buf));
        anyhow::ensure!(
            wire.len() <= MAX_WIRE_BYTES,
            "сообщение слишком большое для отправки через почтовый ящик"
        );
        Ok(wire)
    }

    /// Проверяет подлинность, расшифровывает и разбирает конверт канала.
    pub fn open(&self, wire: &str) -> anyhow::Result<ChannelEnvelope> {
        let wire = wire.trim();
        anyhow::ensure!(
            wire.len() <= MAX_INCOMING_WIRE_BYTES,
            "получено слишком большое сообщение канала"
        );
        let encoded = wire
            .strip_prefix(WIRE_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("неизвестный формат сообщения канала"))?;
        let mut raw = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| anyhow::anyhow!("повреждённое сообщение канала"))?;
        let min_len = NONCE_BYTES + aead::CHACHA20_POLY1305.tag_len();
        anyhow::ensure!(raw.len() >= min_len, "сообщение канала обрезано");

        let nonce_bytes: [u8; NONCE_BYTES] =
            raw[..NONCE_BYTES].try_into().expect("длина nonce проверена");
        let plaintext = self
            .key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce_bytes),
                aead::Aad::from(self.topic.as_bytes()),
                &mut raw[NONCE_BYTES..],
            )
            .map_err(|_| anyhow::anyhow!("не удалось расшифровать сообщение канала"))?;

        let envelope: ChannelEnvelope =
            serde_json::from_slice(plaintext).context("некорректное содержимое конверта канала")?;
        anyhow::ensure!(
            envelope.v == ENVELOPE_VERSION,
            "неподдерживаемая версия конверта канала: {}",
            envelope.v
        );
        Ok(envelope)
    }
}

/// Зашифрованный конверт сообщения или сигнала внутри канала.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelEnvelope {
    pub v: u8,
    pub id: u64,
    pub sender_id: String,
    pub device_id: String,
    pub sender_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device_label: String,
    pub time_ms: u64,
    #[serde(flatten)]
    pub payload: ChannelPayload,
}

impl ChannelEnvelope {
    /// Создаёт новый конверт текущей версии со случайным JS-безопасным `id`.
    pub fn new(
        sender_id: impl Into<String>,
        device_id: impl Into<String>,
        sender_name: impl Into<String>,
        device_label: impl Into<String>,
        time_ms: u64,
        payload: ChannelPayload,
    ) -> Self {
        Self {
            v: ENVELOPE_VERSION,
            id: random_js_id(),
            sender_id: sender_id.into(),
            device_id: device_id.into(),
            sender_name: sender_name.into(),
            device_label: device_label.into(),
            time_ms,
            payload,
        }
    }
}

/// Одно сообщение истории, пересылаемое при досинхронизации после долгого офлайна.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncMessage {
    pub id: u64,
    pub sender_id: String,
    pub device_id: String,
    pub sender_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device_label: String,
    pub time_ms: u64,
    pub text: String,
}

/// Полезная нагрузка конверта канала.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ChannelPayload {
    Text {
        text: String,
    },
    Ack {
        ids: Vec<u64>,
    },
    SyncReq {
        since_ms: u64,
    },
    SyncBatch {
        messages: Vec<SyncMessage>,
    },
    CallOffer {
        call_id: u64,
        video: bool,
        host_invite: String,
        #[serde(default)]
        symmetric_nat: bool,
        #[serde(default)]
        on_wifi: bool,
    },
    CallHostSwitch {
        call_id: u64,
        host_invite: String,
    },
    CallAnswered {
        call_id: u64,
    },
    CallDecline {
        call_id: u64,
    },
    CallEnd {
        call_id: u64,
    },
}

/// Максимум байт JSON для `SyncBatch`, чтобы с `nonce` (12), тегом (16),
/// base64url и префиксом `v1.` длина гарантированно не превысила `MAX_WIRE_BYTES`.
const MAX_SYNC_JSON_BYTES: usize = 2819;
const MAX_JS_ID: u64 = (1u64 << 53) - 1;

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_len<T: Serialize>(value: &T) -> anyhow::Result<usize> {
    let mut writer = CountingWriter(0);
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.0)
}

/// Разбивает список сообщений `messages` на минимальное число конвертов `SyncBatch`,
/// каждый из которых гарантированно проходит `secret.seal(...) <= MAX_WIRE_BYTES`.
pub fn pack_sync_batches(
    _secret: &ChannelSecret,
    template: &ChannelEnvelope,
    messages: &[SyncMessage],
) -> anyhow::Result<Vec<ChannelEnvelope>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let make_envelope = |msgs: Vec<SyncMessage>| ChannelEnvelope {
        v: ENVELOPE_VERSION,
        id: random_js_id(),
        sender_id: template.sender_id.clone(),
        device_id: template.device_id.clone(),
        sender_name: template.sender_name.clone(),
        device_label: template.device_label.clone(),
        time_ms: template.time_ms,
        payload: ChannelPayload::SyncBatch { messages: msgs },
    };

    // Считаем размер по наихудшему 16-значному `id`, чтобы случайный `id` никогда
    // не вывел зашифрованную строку за `MAX_WIRE_BYTES`.
    let base_len = json_len(&ChannelEnvelope {
        v: ENVELOPE_VERSION,
        id: MAX_JS_ID,
        sender_id: template.sender_id.clone(),
        device_id: template.device_id.clone(),
        sender_name: template.sender_name.clone(),
        device_label: template.device_label.clone(),
        time_ms: template.time_ms,
        payload: ChannelPayload::SyncBatch { messages: Vec::new() },
    })?;
    let mut current_len = base_len;

    for msg in messages {
        let msg_len = json_len(msg)?;
        let sep = usize::from(!current.is_empty());
        if current_len + sep + msg_len <= MAX_SYNC_JSON_BYTES {
            current.push(msg.clone());
            current_len += sep + msg_len;
            continue;
        }
        if !current.is_empty() {
            batches.push(make_envelope(std::mem::take(&mut current)));
            current_len = base_len;
        }
        // Если сообщение само по себе превышает лимит, пропускаем его.
        if base_len + msg_len <= MAX_SYNC_JSON_BYTES {
            current.push(msg.clone());
            current_len = base_len + msg_len;
        }
    }

    if !current.is_empty() {
        batches.push(make_envelope(current));
    }
    Ok(batches)
}

fn default_v1() -> u8 {
    ENVELOPE_VERSION
}

/// Приглашение в приватный канал (`poich-...` или `poigrulkiny://channel/poich-...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelInvite {
    #[serde(default = "default_v1")]
    pub v: u8,
    pub name: String,
    pub secret: ChannelSecret,
    #[serde(default)]
    pub simple: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub inviter: String,
}

impl ChannelInvite {
    /// Кодирует приглашение в строку `poich-<base64url>`.
    pub fn encode(&self) -> String {
        let mut normalized = self.clone();
        normalized.group = false;
        let json = serde_json::to_vec(&normalized).expect("сериализация приглашения не падает");
        format!("{CHANNEL_INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// Возвращает диплинк `poigrulkiny://channel/poich-...`.
    pub fn deep_link(&self) -> String {
        format!("{CHANNEL_DEEPLINK_PREFIX}{}", self.encode())
    }

    /// Извлекает и проверяет приглашение из кода, диплинка или текста из мессенджера.
    pub fn decode(input: &str) -> anyhow::Result<Self> {
        let mut last_err = None;
        for token in extract_token(input, CHANNEL_INVITE_PREFIX) {
            match Self::decode_token(token) {
                Ok(invite) => return Ok(invite),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("в тексте нет кода приглашения в канал")))
    }

    fn decode_token(token: &str) -> anyhow::Result<Self> {
        let body = token
            .strip_prefix(CHANNEL_INVITE_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("неверный формат приглашения в канал"))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| anyhow::anyhow!("код приглашения повреждён — скопируйте его целиком"))?;
        let mut invite: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("код приглашения повреждён или устарел"))?;
        anyhow::ensure!(
            invite.v == ENVELOPE_VERSION,
            "версия приглашения не поддерживается — обновите программу"
        );
        invite.name = clean_name(&invite.name)?;
        invite.inviter = clean_optional_name(&invite.inviter);
        invite.group = false;
        Ok(invite)
    }

    /// Название канала для принявшего приглашение: в 1-на-1 чатах всегда
    /// предпочитается имя пригласившего (например, «Иван» вместо «Мама»).
    pub fn display_name_for_joiner(&self) -> String {
        if !self.inviter.is_empty() { self.inviter.clone() } else { self.name.clone() }
    }
}

/// Проверяет, похоже ли содержимое текста или ссылки на приглашение в канал.
pub fn looks_like_channel_invite(text: &str) -> bool {
    extract_token(text, CHANNEL_INVITE_PREFIX).next().is_some()
}

/// Описание канала внутри переноса профиля на второе устройство.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedChannel {
    pub name: String,
    pub secret: ChannelSecret,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group: bool,
}

/// Приглашение для переноса своего профиля и всех каналов на второе устройство (`poidev-...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSyncInvite {
    #[serde(default = "default_v1")]
    pub v: u8,
    pub user_id: String,
    pub name: String,
    pub channels: Vec<SyncedChannel>,
}

impl DeviceSyncInvite {
    /// Кодирует перенос профиля в строку `poidev-<base64url>`.
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("сериализация переноса профиля не падает");
        format!("{DEVICE_SYNC_PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// Разбирает код переноса профиля на второе устройство.
    pub fn decode(input: &str) -> anyhow::Result<Self> {
        let mut last_err = None;
        for token in extract_token(input, DEVICE_SYNC_PREFIX) {
            match Self::decode_token(token) {
                Ok(invite) => return Ok(invite),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("в тексте нет кода подключения устройства")))
    }

    fn decode_token(token: &str) -> anyhow::Result<Self> {
        let body = token
            .strip_prefix(DEVICE_SYNC_PREFIX)
            .ok_or_else(|| anyhow::anyhow!("неверный формат кода устройства"))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| anyhow::anyhow!("код устройства повреждён — скопируйте его целиком"))?;
        let mut invite: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("код устройства повреждён или устарел"))?;
        anyhow::ensure!(
            invite.v == ENVELOPE_VERSION,
            "версия кода устройства не поддерживается — обновите программу"
        );
        invite.user_id = invite.user_id.trim().to_string();
        anyhow::ensure!(!invite.user_id.is_empty(), "в коде устройства не указан профиль");
        invite.name = clean_optional_name(&invite.name);
        for ch in &mut invite.channels {
            ch.name = clean_name(&ch.name)?;
        }
        Ok(invite)
    }
}

/// Проверяет, содержит ли текст код переноса профиля на второе устройство.
pub fn looks_like_device_sync(text: &str) -> bool {
    extract_token(text, DEVICE_SYNC_PREFIX).next().is_some()
}

/// Событие подписки на зашифрованный канал.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelEvent {
    Open,
    Envelope(ChannelEnvelope),
}

/// Шифрует конверт ключом канала и публикует в `ntfy.sh` / тестовый ящик.
pub async fn publish_envelope(
    mailbox: &Mailbox,
    secret: &ChannelSecret,
    envelope: &ChannelEnvelope,
) -> anyhow::Result<()> {
    let cipher = ChannelCipher::new(secret);
    let wire = cipher.seal(envelope)?;
    mailbox.publish(cipher.topic(), &wire).await
}

/// Читает недавние сообщения канала и возвращает все валидно расшифрованные конверты.
/// Битые, чужие или нерасшифровываемые строки пропускаются.
pub async fn recent_envelopes(
    mailbox: &Mailbox,
    secret: &ChannelSecret,
    window: Duration,
) -> anyhow::Result<Vec<ChannelEnvelope>> {
    let cipher = ChannelCipher::new(secret);
    let messages = mailbox.recent(cipher.topic(), window).await?;
    Ok(messages.into_iter().filter_map(|wire| cipher.open(&wire).ok()).collect())
}

/// Подписывается на тему канала и выдаёт `Open` и расшифрованные конверты.
pub fn subscribe_channel(
    mailbox: &Mailbox,
    secret: &ChannelSecret,
) -> mpsc::UnboundedReceiver<ChannelEvent> {
    let cipher = ChannelCipher::new(secret);
    let mut rx = mailbox.subscribe(cipher.topic());
    let (tx, out) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                () = tx.closed() => break,
                event = rx.recv() => match event {
                    Some(event) => event,
                    None => break,
                },
            };
            let mapped = match event {
                MailboxEvent::Open => ChannelEvent::Open,
                MailboxEvent::Message(wire) => match cipher.open(&wire) {
                    Ok(env) => ChannelEvent::Envelope(env),
                    Err(_) => continue,
                },
            };
            if tx.send(mapped).is_err() {
                break;
            }
        }
    });
    out
}

fn random_js_id() -> u64 {
    loop {
        let id = u64::from_le_bytes(crate::random_bytes()) & MAX_JS_ID;
        if id != 0 {
            return id;
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn extract_token<'a>(input: &'a str, prefix: &'a str) -> impl Iterator<Item = &'a str> {
    input.match_indices(prefix).filter_map(move |(start, _)| {
        let rest = &input[start..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        let token = &rest[..end];
        (token.len() > prefix.len()).then_some(token)
    })
}

fn clean_name(name: &str) -> anyhow::Result<String> {
    let cleaned = clean_optional_name(name);
    anyhow::ensure!(!cleaned.is_empty(), "название не может быть пустым");
    Ok(cleaned)
}

fn clean_optional_name(name: &str) -> String {
    name.trim().chars().filter(|c| !c.is_control()).take(40).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_envelope(payload: ChannelPayload) -> ChannelEnvelope {
        ChannelEnvelope::new("user-1", "dev-pc", "Иван", "с ПК", 1_700_000_000_000, payload)
    }

    #[test]
    fn hkdf_derives_distinct_ids_and_redacts_debug() {
        let s1 = ChannelSecret::from_bytes([1u8; SECRET_BYTES]);
        let s2 = ChannelSecret::from_bytes([2u8; SECRET_BYTES]);

        assert_ne!(s1.topic(), s2.topic());
        assert_ne!(s1.channel_id(), s2.channel_id());
        assert_ne!(s1.topic().trim_start_matches(CHANNEL_INVITE_PREFIX), s1.channel_id());
        assert!(s1.topic().starts_with(CHANNEL_INVITE_PREFIX));
        assert_eq!(s1.channel_id().len(), 32);

        let dbg = format!("{s1:?}");
        assert_eq!(dbg, "ChannelSecret([REDACTED])");
        assert!(!dbg.contains("01"));
    }

    #[test]
    fn seal_and_open_roundtrip_for_all_payloads() {
        let secret = ChannelSecret::generate();
        let payloads = vec![
            ChannelPayload::Text { text: "Привет, мама! Как дела? 👋".into() },
            ChannelPayload::Ack { ids: vec![1, 2, 3] },
            ChannelPayload::SyncReq { since_ms: 1_700_000_000_000 },
            ChannelPayload::SyncBatch {
                messages: vec![SyncMessage {
                    id: 42,
                    sender_id: "user-1".into(),
                    device_id: "dev-1".into(),
                    sender_name: "Иван".into(),
                    device_label: "с ПК".into(),
                    time_ms: 1_700_000_001_000,
                    text: "Сообщение из синхронизации".into(),
                }],
            },
            ChannelPayload::CallOffer {
                call_id: 99,
                video: true,
                host_invite: "poi-abc123".into(),
                symmetric_nat: false,
                on_wifi: true,
            },
            ChannelPayload::CallHostSwitch { call_id: 99, host_invite: "poi-xyz789".into() },
            ChannelPayload::CallAnswered { call_id: 99 },
            ChannelPayload::CallDecline { call_id: 99 },
            ChannelPayload::CallEnd { call_id: 99 },
        ];

        for payload in payloads {
            let env = sample_envelope(payload);
            let wire = secret.seal(&env).unwrap();
            assert!(wire.starts_with(WIRE_PREFIX));
            assert!(wire.len() <= MAX_WIRE_BYTES);
            let opened = secret.open(&wire).unwrap();
            assert_eq!(opened, env);
        }
    }

    #[test]
    fn open_rejects_wrong_key_tampering_and_oversized_text() {
        let s1 = ChannelSecret::generate();
        let s2 = ChannelSecret::generate();

        let env =
            sample_envelope(ChannelPayload::Text { text: "Секретный текст".into() });
        let wire = s1.seal(&env).unwrap();

        assert!(s2.open(&wire).is_err(), "чужой ключ не должен расшифровывать");

        // Искажаем последний символ шифротекста.
        let mut tampered = wire.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(s1.open(&tampered).is_err(), "искажённый шифротекст должен отклоняться");

        // Проверяем имитацию пересылки шифротекста с другим AAD (поддельный префикс/формат).
        assert!(s1.open(&format!("v2.{}", &wire[3..])).is_err());

        // Превышение MAX_TEXT_CHARS отклоняется.
        let too_long = "я".repeat(MAX_TEXT_CHARS + 1);
        let bad_env = sample_envelope(ChannelPayload::Text { text: too_long });
        assert!(s1.seal(&bad_env).is_err());

        // 1000 символов кириллицы гарантированно влезают в лимит ntfy.sh.
        let max_cyrillic = "я".repeat(MAX_TEXT_CHARS);
        let ok_env = sample_envelope(ChannelPayload::Text { text: max_cyrillic });
        let ok_wire = s1.seal(&ok_env).unwrap();
        assert!(ok_wire.len() <= MAX_WIRE_BYTES);
    }

    #[test]
    fn channel_invite_roundtrip_and_extract() {
        let invite = ChannelInvite {
            v: ENVELOPE_VERSION,
            name: "  Мама\n".into(),
            secret: ChannelSecret::generate(),
            simple: true,
            group: false,
            inviter: "Иван".into(),
        };
        let code = invite.encode();
        let link = invite.deep_link();
        assert!(code.starts_with(CHANNEL_INVITE_PREFIX));
        assert!(link.starts_with(CHANNEL_DEEPLINK_PREFIX));
        assert!(looks_like_channel_invite(&code));
        assert!(looks_like_channel_invite(&link));

        let from_code = ChannelInvite::decode(&code).unwrap();
        assert_eq!(from_code.name, "Мама");
        assert_eq!(from_code.display_name_for_joiner(), "Иван");
        assert!(from_code.simple);

        let wrapped = format!("Привет! Открой ссылку в приложении: ({link})");
        let from_wrapped = ChannelInvite::decode(&wrapped).unwrap();
        assert_eq!(from_wrapped.secret, invite.secret);

        // Старые групповые коды в 1-на-1 чатах тоже показывают имя пригласившего.
        let group_invite =
            ChannelInvite { group: true, name: "Семья".into(), ..invite.clone() };
        assert_eq!(
            ChannelInvite::decode(&group_invite.encode()).unwrap().display_name_for_joiner(),
            "Иван"
        );

        assert!(ChannelInvite::decode("poich-broken").is_err());
        assert!(ChannelInvite::decode("poi-roomcode").is_err());
    }

    #[test]
    fn device_sync_invite_roundtrip_and_validation() {
        let sync = DeviceSyncInvite {
            v: ENVELOPE_VERSION,
            user_id: "u-12345".into(),
            name: "Иван".into(),
            channels: vec![
                SyncedChannel {
                    name: "Мама".into(),
                    secret: ChannelSecret::generate(),
                    group: false,
                },
                SyncedChannel {
                    name: "Семья".into(),
                    secret: ChannelSecret::generate(),
                    group: true,
                },
            ],
        };
        let code = sync.encode();
        assert!(code.starts_with(DEVICE_SYNC_PREFIX));
        assert!(looks_like_device_sync(&code));

        let decoded = DeviceSyncInvite::decode(&format!("  {code}\n")).unwrap();
        assert_eq!(decoded, sync);

        let invalid = DeviceSyncInvite { user_id: "   ".into(), ..sync };
        assert!(DeviceSyncInvite::decode(&invalid.encode()).is_err());
    }

    #[test]
    fn pack_sync_batches_splits_and_seals_all_batches() {
        let secret = ChannelSecret::generate();
        let template = sample_envelope(ChannelPayload::SyncReq { since_ms: 0 });
        let messages: Vec<SyncMessage> = (0..30)
            .map(|i| SyncMessage {
                id: i + 1,
                sender_id: "user-1".into(),
                device_id: "dev-pc".into(),
                sender_name: "Иван".into(),
                device_label: "с ПК".into(),
                time_ms: 1_700_000_000_000 + i,
                text: format!("Сообщение №{i}: {}", "Привет мама! ".repeat(15)),
            })
            .collect();

        let batches = pack_sync_batches(&secret, &template, &messages).unwrap();
        assert!(batches.len() > 1, "должно разбиться на несколько пакетов");

        let mut unpacked = Vec::new();
        for batch in batches {
            let wire = secret.seal(&batch).unwrap();
            assert!(wire.len() <= MAX_WIRE_BYTES);
            let opened = secret.open(&wire).unwrap();
            match opened.payload {
                ChannelPayload::SyncBatch { messages } => unpacked.extend(messages),
                other => panic!("неожиданная нагрузка: {other:?}"),
            }
        }
        assert_eq!(unpacked.len(), messages.len());
        assert_eq!(unpacked, messages);
    }

    #[tokio::test]
    async fn mailbox_publish_recent_and_subscribe_filter_garbage() {
        let mailbox = Mailbox::memory();
        let secret = ChannelSecret::generate();
        let other_secret = ChannelSecret::generate();

        let mut sub = subscribe_channel(&mailbox, &secret);
        assert_eq!(sub.recv().await, Some(ChannelEvent::Open));

        let msg1 = sample_envelope(ChannelPayload::Text {
            text: "Первое сообщение".into()
        });
        publish_envelope(&mailbox, &secret, &msg1).await.unwrap();

        // Подмешиваем мусор и сообщение чужого ключа прямо в ту же тему.
        mailbox.publish(&secret.topic(), "not-encrypted-garbage").await.unwrap();
        let foreign = sample_envelope(ChannelPayload::Text { text: "Чужое".into() });
        mailbox.publish(&secret.topic(), &other_secret.seal(&foreign).unwrap()).await.unwrap();

        let msg2 = sample_envelope(ChannelPayload::CallOffer {
            call_id: 777,
            video: true,
            host_invite: "poi-test".into(),
            symmetric_nat: false,
            on_wifi: true,
        });
        publish_envelope(&mailbox, &secret, &msg2).await.unwrap();

        assert_eq!(sub.recv().await, Some(ChannelEvent::Envelope(msg1.clone())));
        assert_eq!(sub.recv().await, Some(ChannelEvent::Envelope(msg2.clone())));

        let recent = recent_envelopes(&mailbox, &secret, Duration::from_secs(60)).await.unwrap();
        assert_eq!(recent, vec![msg1, msg2]);
    }

    #[test]
    fn pack_sync_batches_respects_wire_limit_at_boundary() {
        let secret = ChannelSecret::generate();
        let template = sample_envelope(ChannelPayload::SyncReq { since_ms: 0 });
        let base_json = serde_json::to_vec(&ChannelEnvelope {
            v: ENVELOPE_VERSION,
            id: (1u64 << 53) - 1,
            sender_id: template.sender_id.clone(),
            device_id: template.device_id.clone(),
            sender_name: template.sender_name.clone(),
            device_label: template.device_label.clone(),
            time_ms: template.time_ms,
            payload: ChannelPayload::SyncBatch { messages: Vec::new() },
        })
        .unwrap()
        .len();
        let make_msg_of_total_size = |target_total: usize| {
            let mut msg = SyncMessage {
                id: 1,
                sender_id: "user-1".into(),
                device_id: "dev-pc".into(),
                sender_name: "Иван".into(),
                device_label: "с ПК".into(),
                time_ms: 1_700_000_000_000,
                text: String::new(),
            };
            let empty_msg = serde_json::to_vec(&msg).unwrap().len();
            msg.text = "a".repeat(target_total - base_json - empty_msg);
            assert_eq!(base_json + serde_json::to_vec(&msg).unwrap().len(), target_total);
            msg
        };

        let boundary_messages = [2818, 2819, 2820, 2821].map(make_msg_of_total_size);
        for _ in 0..100 {
            let batches = pack_sync_batches(&secret, &template, &boundary_messages).unwrap();
            for batch in batches {
                let wire = secret
                    .seal(&batch)
                    .expect("каждый пакет SyncBatch должен влезать в MAX_WIRE_BYTES");
                assert!(wire.len() <= MAX_WIRE_BYTES);
            }
        }
        // Пакет ровно на границе 2819 байт должен сохраняться, а 2820 — отбрасываться.
        let exact = pack_sync_batches(&secret, &template, &[make_msg_of_total_size(2819)]).unwrap();
        assert_eq!(exact.len(), 1);
        assert!(secret.seal(&exact[0]).unwrap().len() <= MAX_WIRE_BYTES);
        let over = pack_sync_batches(&secret, &template, &[make_msg_of_total_size(2820)]).unwrap();
        assert!(over.is_empty());
    }

    #[test]
    fn extract_token_skips_earlier_false_prefix() {
        let invite = ChannelInvite {
            v: ENVELOPE_VERSION,
            name: "Мама".into(),
            secret: ChannelSecret::generate(),
            simple: false,
            group: false,
            inviter: "Иван".into(),
        };
        let wrapped =
            format!("Старый префикс poich- (или poich-bad), реальный: {}", invite.encode());
        let decoded = ChannelInvite::decode(&wrapped).unwrap();
        assert_eq!(decoded.secret, invite.secret);
    }

    #[tokio::test]
    async fn subscribe_channel_stops_promptly_on_receiver_drop() {
        let mailbox = Mailbox::memory();
        let secret = ChannelSecret::generate();
        let topic = secret.topic();
        let mut out = subscribe_channel(&mailbox, &secret);
        assert_eq!(out.recv().await, Some(ChannelEvent::Open));
        drop(out);

        let closed = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                if mailbox.memory_receiver_count(&topic) == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(closed.is_ok(), "подписка на канал не закрылась после drop получателя");
    }

    #[test]
    fn legacy_group_invite_uses_inviter_name_for_1on1() {
        let secret = ChannelSecret::generate();
        let secret_b64 = URL_SAFE_NO_PAD.encode(secret.as_bytes());
        let legacy_json = format!(
            r#"{{"v":1,"name":"Семья","secret":"{secret_b64}","group":true,"inviter":"Иван"}}"#
        );
        let code = format!("{CHANNEL_INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(legacy_json));
        let decoded = ChannelInvite::decode(&code).unwrap();
        assert_eq!(decoded.display_name_for_joiner(), "Иван");
        let reencoded = serde_json::to_string(&decoded).unwrap();
        assert!(!reencoded.contains(r#""group":true"#));
    }
}

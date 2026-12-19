//! Приватные каналы (чаты и видеозвонки) без отдельных серверов.
//!
//! У каждого канала есть локальная история переписки (`channels/<id>.jsonl`),
//! общий 32-байтный секрет и зашифрованный обмен через `vwf_nat::channel`.
//! Доставка квитанций (`Ack`) группируется раз в 3 секунды, чтобы не тратить
//! дневной лимит `ntfy.sh`.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tracing::{debug, warn};
use vwf_nat::channel::{
    ChannelEnvelope, ChannelEvent, ChannelInvite, ChannelPayload, ChannelSecret, DeviceSyncInvite,
    ENVELOPE_VERSION, MAX_TEXT_CHARS, SyncMessage, SyncedChannel, pack_sync_batches,
    publish_envelope, recent_envelopes, subscribe_channel,
};
use vwf_nat::mailbox::Mailbox;

use crate::host::HostedServer;
use crate::profile::{Profile, ProfileStore};
use crate::{AppState, CallParams, CmdResult, Joined, err};

const MAX_MEMORY_MESSAGES: usize = 500;
const RECENT_WINDOW: Duration = Duration::from_secs(12 * 3600);
const ACK_FLUSH_INTERVAL: Duration = Duration::from_secs(3);
const SYNC_REPLY_COOLDOWN: Duration = Duration::from_secs(15);
const OFFER_TTL_MS: u64 = 90_000;
const MAX_SYNC_REPLY_MESSAGES: usize = 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredChannel {
    pub id: String,
    pub name: String,
    pub secret: ChannelSecret,
    #[serde(default)]
    pub group: bool,
    #[serde(default)]
    pub unread: u32,
    #[serde(default)]
    pub last_sync_ms: u64,
    #[serde(default)]
    pub created_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredMessage {
    pub id: u64,
    pub channel_id: String,
    pub sender_id: String,
    pub device_id: String,
    pub sender_name: String,
    #[serde(default)]
    pub device_label: String,
    pub time_ms: u64,
    pub text: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveChannelCall {
    pub call_id: u64,
    pub channel_id: String,
    pub channel_name: String,
    pub video: bool,
    pub host_invite: String,
    pub caller_id: String,
    pub caller_name: String,
    pub symmetric_nat: bool,
    pub on_wifi: bool,
    pub started_ms: u64,
    pub answered: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelSummary {
    pub id: String,
    pub name: String,
    pub group: bool,
    pub unread: u32,
    pub last_text: Option<String>,
    pub last_time_ms: Option<u64>,
    pub active_call: Option<ActiveChannelCall>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelInvitePayload {
    pub channel: ChannelSummary,
    pub invite_code: String,
    pub deep_link: String,
    pub qr_svg: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSyncPayload {
    pub code: String,
    pub qr_svg: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinChannelResult {
    pub channel: ChannelSummary,
    pub simple_mode: bool,
    pub needs_wizard: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplySyncResult {
    pub profile: Profile,
    pub added_channels: usize,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelCallStarted {
    pub call_id: u64,
    pub channel_id: String,
    pub channel_name: String,
    pub video: bool,
    pub hosting: bool,
    pub joined: Joined,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AckEvent {
    channel_id: String,
    ids: Vec<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncedEvent {
    channel_id: String,
    added: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostSwitchEvent {
    channel_id: String,
    call_id: u64,
    host_invite: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CallEndedEvent {
    channel_id: String,
    call_id: u64,
    reason: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresenceConfig<'a> {
    user_id: &'a str,
    signal_url: String,
    channels: Vec<PresenceChannel<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresenceChannel<'a> {
    id: &'a str,
    name: &'a str,
    topic: String,
    secret: &'a ChannelSecret,
}

enum BgTask {
    #[cfg(test)]
    Tokio(tokio::task::JoinHandle<()>),
    #[cfg(not(test))]
    Tauri(tauri::async_runtime::JoinHandle<()>),
}

impl BgTask {
    fn spawn(fut: impl Future<Output = ()> + Send + 'static) -> Self {
        #[cfg(test)]
        {
            Self::Tokio(tokio::spawn(fut))
        }
        #[cfg(not(test))]
        {
            Self::Tauri(tauri::async_runtime::spawn(fut))
        }
    }

    fn abort(&self) {
        match self {
            #[cfg(test)]
            Self::Tokio(h) => h.abort(),
            #[cfg(not(test))]
            Self::Tauri(h) => h.abort(),
        }
    }
}

type EventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;
type IncomingCallHook = Arc<dyn Fn() + Send + Sync>;

struct InnerState {
    data_dir: PathBuf,
    profile: ProfileStore,
    channels: Vec<StoredChannel>,
    messages: HashMap<String, Vec<StoredMessage>>,
    seen_ids: HashMap<String, HashSet<u64>>,
    pending_acks: HashMap<String, Vec<u64>>,
    active_calls: HashMap<String, ActiveChannelCall>,
    last_sync_reply: HashMap<String, Instant>,
    running: bool,
    tasks: HashMap<String, BgTask>,
    ack_task: Option<BgTask>,
}

pub struct ChannelManager {
    mailbox: Mailbox,
    event_sink: Mutex<Option<EventSink>>,
    on_incoming_call: Mutex<Option<IncomingCallHook>>,
    inner: Mutex<InnerState>,
}

impl ChannelManager {
    /// Загружает профиль, список каналов и историю сообщений из `data_dir`.
    pub fn new(data_dir: PathBuf, mailbox: Mailbox) -> Self {
        let profile = ProfileStore::load(&data_dir);
        let channels = load_channels(&data_dir);
        let mut messages = HashMap::new();
        let mut seen_ids = HashMap::new();
        for ch in &channels {
            let msgs = load_messages(&data_dir, &ch.id);
            let ids = msgs.iter().map(|m| m.id).collect();
            messages.insert(ch.id.clone(), msgs);
            seen_ids.insert(ch.id.clone(), ids);
        }
        Self {
            mailbox,
            event_sink: Mutex::new(None),
            on_incoming_call: Mutex::new(None),
            inner: Mutex::new(InnerState {
                data_dir,
                profile,
                channels,
                messages,
                seen_ids,
                pending_acks: HashMap::new(),
                active_calls: HashMap::new(),
                last_sync_reply: HashMap::new(),
                running: false,
                tasks: HashMap::new(),
                ack_task: None,
            }),
        }
    }

    pub fn set_event_sink(&self, f: impl Fn(&str, serde_json::Value) + Send + Sync + 'static) {
        *self.event_sink.lock().unwrap() = Some(Arc::new(f));
    }

    #[cfg_attr(mobile, allow(dead_code))]
    pub fn set_on_incoming_call(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.on_incoming_call.lock().unwrap() = Some(Arc::new(f));
    }

    /// Запускает фоновые подписки на все каналы и батчер квитанций.
    pub fn start_all(self: &Arc<Self>) {
        let to_spawn: Vec<(String, ChannelSecret)> = {
            let mut inner = self.inner.lock().unwrap();
            if inner.running {
                return;
            }
            inner.running = true;
            if inner.ack_task.is_none() {
                let mgr = Arc::clone(self);
                inner.ack_task = Some(BgTask::spawn(ack_batch_loop(mgr)));
            }
            inner
                .channels
                .iter()
                .filter(|ch| !inner.tasks.contains_key(&ch.id))
                .map(|ch| (ch.id.clone(), ch.secret.clone()))
                .collect()
        };

        for (id, secret) in to_spawn {
            self.spawn_subscription(id, secret);
        }
    }

    /// Останавливает все фоновые подписки и батчер квитанций.
    #[cfg_attr(mobile, allow(dead_code))]
    pub fn stop_all(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.running = false;
        if let Some(task) = inner.ack_task.take() {
            task.abort();
        }
        for (_, task) in inner.tasks.drain() {
            task.abort();
        }
    }

    /// При закрытии окна пытается коротко отправить `CallEnd` для активных звонков.
    #[cfg_attr(mobile, allow(dead_code))]
    pub async fn end_active_calls_best_effort(&self) {
        let outgoing: Vec<(ChannelSecret, ChannelEnvelope)> = {
            let mut inner = self.inner.lock().unwrap();
            let profile = inner.profile.get();
            let active: Vec<(String, u64)> =
                inner.active_calls.drain().map(|(cid, call)| (cid, call.call_id)).collect();
            active
                .into_iter()
                .filter_map(|(channel_id, call_id)| {
                    let ch = inner.channels.iter().find(|c| c.id == channel_id)?;
                    let env = ChannelEnvelope::new(
                        profile.user_id.clone(),
                        profile.device_id.clone(),
                        profile.name.clone(),
                        profile.device_label.clone(),
                        now_ms(),
                        ChannelPayload::CallEnd { call_id },
                    );
                    Some((ch.secret.clone(), env))
                })
                .collect()
        };
        for (secret, env) in outgoing {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                publish_envelope(&self.mailbox, &secret, &env),
            )
            .await;
        }
    }

    fn spawn_subscription(self: &Arc<Self>, id: String, secret: ChannelSecret) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.running || inner.tasks.contains_key(&id) {
            return;
        }
        let mgr = Arc::clone(self);
        let id_clone = id.clone();
        let handle = BgTask::spawn(async move {
            run_channel_subscription(mgr, id_clone, secret).await;
        });
        inner.tasks.insert(id, handle);
    }

    fn emit<S: Serialize>(&self, event: &str, payload: S) {
        let Ok(value) = serde_json::to_value(payload) else { return };
        let sink = self.event_sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            sink(event, value);
        }
    }

    pub fn profile(&self) -> Profile {
        self.inner.lock().unwrap().profile.get()
    }

    pub fn update_profile(
        &self,
        name: Option<String>,
        simple_mode: Option<bool>,
        background_enabled: Option<bool>,
    ) -> anyhow::Result<Profile> {
        let mut inner = self.inner.lock().unwrap();
        inner.profile.update(|p| {
            if let Some(name) = name {
                p.name = name;
            }
            if let Some(simple) = simple_mode {
                p.simple_mode = simple;
            }
            if let Some(bg) = background_enabled {
                p.background_enabled = bg;
            }
        })
    }

    pub fn list_summaries(&self) -> Vec<ChannelSummary> {
        let inner = self.inner.lock().unwrap();
        inner.channels.iter().map(|ch| summary_from(&inner, ch)).collect()
    }

    pub fn messages(&self, channel_id: &str) -> Vec<StoredMessage> {
        self.inner.lock().unwrap().messages.get(channel_id).cloned().unwrap_or_default()
    }

    pub fn mark_read(&self, channel_id: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let Some(ch) = inner.channels.iter_mut().find(|c| c.id == channel_id) else {
            anyhow::bail!("канал не найден");
        };
        if ch.unread != 0 {
            ch.unread = 0;
            save_channels(&inner.data_dir, &inner.channels)?;
        }
        Ok(())
    }

    pub fn create_channel(
        self: &Arc<Self>,
        name: &str,
        group: bool,
        simple: bool,
    ) -> anyhow::Result<ChannelInvitePayload> {
        let name = clean_channel_name(name)?;
        let secret = ChannelSecret::generate();
        let id = secret.channel_id();
        let channel = StoredChannel {
            id: id.clone(),
            name: name.clone(),
            secret: secret.clone(),
            group,
            unread: 0,
            last_sync_ms: 0,
            created_ms: now_ms(),
        };
        let (summary, inviter) = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.channels.iter().any(|c| c.id == id) {
                inner.channels.push(channel.clone());
                inner.messages.entry(id.clone()).or_default();
                inner.seen_ids.entry(id.clone()).or_default();
                save_channels(&inner.data_dir, &inner.channels)?;
            }
            (summary_from(&inner, &channel), inner.profile.get().name)
        };
        self.spawn_subscription(id, secret.clone());

        let invite = ChannelInvite { v: ENVELOPE_VERSION, name, secret, simple, group, inviter };
        let invite_code = invite.encode();
        let deep_link = invite.deep_link();
        let qr_svg = crate::qr::render_svg(&invite_code)?;
        Ok(ChannelInvitePayload { channel: summary, invite_code, deep_link, qr_svg })
    }

    pub fn channel_invite(
        &self,
        channel_id: &str,
        simple: bool,
    ) -> anyhow::Result<ChannelInvitePayload> {
        let (summary, invite) = {
            let inner = self.inner.lock().unwrap();
            let ch =
                inner.channels.iter().find(|c| c.id == channel_id).context("канал не найден")?;
            let invite = ChannelInvite {
                v: ENVELOPE_VERSION,
                name: ch.name.clone(),
                secret: ch.secret.clone(),
                simple,
                group: ch.group,
                inviter: inner.profile.get().name,
            };
            (summary_from(&inner, ch), invite)
        };
        let invite_code = invite.encode();
        let deep_link = invite.deep_link();
        let qr_svg = crate::qr::render_svg(&invite_code)?;
        Ok(ChannelInvitePayload { channel: summary, invite_code, deep_link, qr_svg })
    }

    pub fn device_sync_invite(&self) -> anyhow::Result<DeviceSyncPayload> {
        let invite = {
            let inner = self.inner.lock().unwrap();
            let profile = inner.profile.get();
            DeviceSyncInvite {
                v: ENVELOPE_VERSION,
                user_id: profile.user_id,
                name: profile.name,
                channels: inner
                    .channels
                    .iter()
                    .map(|c| SyncedChannel {
                        name: c.name.clone(),
                        secret: c.secret.clone(),
                        group: c.group,
                    })
                    .collect(),
            }
        };
        let code = invite.encode();
        let qr_svg = crate::qr::render_svg(&code)?;
        Ok(DeviceSyncPayload { code, qr_svg })
    }

    pub fn join_channel_invite(self: &Arc<Self>, raw: &str) -> anyhow::Result<JoinChannelResult> {
        let invite = ChannelInvite::decode(raw)?;
        let display_name = invite.display_name_for_joiner();
        let id = invite.secret.channel_id();

        let (summary, simple_mode, needs_wizard, is_new) = {
            let mut inner = self.inner.lock().unwrap();
            let is_new = !inner.channels.iter().any(|c| c.id == id);
            if is_new {
                let channel = StoredChannel {
                    id: id.clone(),
                    name: display_name,
                    secret: invite.secret.clone(),
                    group: invite.group,
                    unread: 0,
                    last_sync_ms: 0,
                    created_ms: now_ms(),
                };
                inner.channels.push(channel);
                inner.messages.entry(id.clone()).or_default();
                inner.seen_ids.entry(id.clone()).or_default();
                save_channels(&inner.data_dir, &inner.channels)?;
            }
            let was_simple = inner.profile.get().simple_mode;
            let profile = if invite.simple && !was_simple {
                inner.profile.update(|p| p.simple_mode = true)?
            } else {
                inner.profile.get()
            };
            let ch = inner.channels.iter().find(|c| c.id == id).expect("только что добавлен");
            (summary_from(&inner, ch), profile.simple_mode, invite.simple, is_new)
        };

        if is_new {
            self.spawn_subscription(id, invite.secret);
        }
        Ok(JoinChannelResult { channel: summary, simple_mode, needs_wizard })
    }

    pub fn apply_device_sync(self: &Arc<Self>, raw: &str) -> anyhow::Result<ApplySyncResult> {
        let invite = DeviceSyncInvite::decode(raw)?;
        let (profile, added, to_spawn) = {
            let mut inner = self.inner.lock().unwrap();
            let profile = inner
                .profile
                .update(|p| p.adopt_user(invite.user_id.clone(), invite.name.clone()))?;
            let mut added = 0usize;
            let mut to_spawn = Vec::new();
            for item in invite.channels {
                let id = item.secret.channel_id();
                if !inner.channels.iter().any(|c| c.id == id) {
                    inner.channels.push(StoredChannel {
                        id: id.clone(),
                        name: item.name,
                        secret: item.secret.clone(),
                        group: item.group,
                        unread: 0,
                        last_sync_ms: 0,
                        created_ms: now_ms(),
                    });
                    inner.messages.entry(id.clone()).or_default();
                    inner.seen_ids.entry(id.clone()).or_default();
                    to_spawn.push((id, item.secret));
                    added += 1;
                }
            }
            if added > 0 {
                save_channels(&inner.data_dir, &inner.channels)?;
            }
            (profile, added, to_spawn)
        };

        for (id, secret) in to_spawn {
            self.spawn_subscription(id, secret);
        }
        Ok(ApplySyncResult { profile, added_channels: added })
    }

    pub fn delete_channel(&self, channel_id: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.channels.len();
        inner.channels.retain(|c| c.id != channel_id);
        anyhow::ensure!(inner.channels.len() < before, "канал не найден");
        inner.messages.remove(channel_id);
        inner.seen_ids.remove(channel_id);
        inner.pending_acks.remove(channel_id);
        inner.active_calls.remove(channel_id);
        inner.last_sync_reply.remove(channel_id);
        if let Some(task) = inner.tasks.remove(channel_id) {
            task.abort();
        }
        let _ = std::fs::remove_file(messages_file(&inner.data_dir, channel_id));
        save_channels(&inner.data_dir, &inner.channels)
    }

    pub async fn send_message(
        &self,
        channel_id: &str,
        text: &str,
    ) -> anyhow::Result<StoredMessage> {
        let text = text.trim();
        anyhow::ensure!(!text.is_empty(), "сообщение не может быть пустым");
        anyhow::ensure!(
            text.chars().count() <= MAX_TEXT_CHARS,
            "сообщение слишком длинное (максимум {MAX_TEXT_CHARS} символов)"
        );

        let (secret, env, stored) = {
            let mut inner = self.inner.lock().unwrap();
            let secret = inner
                .channels
                .iter()
                .find(|c| c.id == channel_id)
                .context("канал не найден")?
                .secret
                .clone();
            let profile = inner.profile.get();
            let sender_name =
                if profile.name.is_empty() { "Я".to_string() } else { profile.name.clone() };
            let time_ms = now_ms();
            let env = ChannelEnvelope::new(
                profile.user_id,
                profile.device_id,
                sender_name,
                profile.device_label,
                time_ms,
                ChannelPayload::Text { text: text.to_string() },
            );
            let stored = StoredMessage {
                id: env.id,
                channel_id: channel_id.to_string(),
                sender_id: env.sender_id.clone(),
                device_id: env.device_id.clone(),
                sender_name: env.sender_name.clone(),
                device_label: env.device_label.clone(),
                time_ms,
                text: text.to_string(),
                status: "sent".to_string(),
            };
            push_message_locked(&mut inner, channel_id, stored.clone(), false)?;
            (secret, env, stored)
        };

        publish_envelope(&self.mailbox, &secret, &env).await?;
        Ok(stored)
    }

    pub fn channel_secret_and_name(
        &self,
        channel_id: &str,
    ) -> anyhow::Result<(ChannelSecret, String)> {
        let inner = self.inner.lock().unwrap();
        let ch = inner.channels.iter().find(|c| c.id == channel_id).context("канал не найден")?;
        Ok((ch.secret.clone(), ch.name.clone()))
    }

    pub fn active_call(&self, channel_id: &str) -> Option<ActiveChannelCall> {
        self.inner.lock().unwrap().active_calls.get(channel_id).cloned()
    }

    pub fn set_active_call(&self, call: ActiveChannelCall) {
        self.inner.lock().unwrap().active_calls.insert(call.channel_id.clone(), call);
    }

    pub fn clear_active_call(&self, channel_id: &str, call_id: Option<u64>) {
        let mut inner = self.inner.lock().unwrap();
        let should_remove = match (inner.active_calls.get(channel_id), call_id) {
            (Some(active), Some(id)) => active.call_id == id,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_remove {
            inner.active_calls.remove(channel_id);
        }
    }

    pub fn presence_config_json(&self) -> anyhow::Result<String> {
        let signal_url = std::env::var("VWF_SIGNAL_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| vwf_nat::mailbox::DEFAULT_URL.to_string());
        let inner = self.inner.lock().unwrap();
        let profile = inner.profile.get();
        let channels = inner
            .channels
            .iter()
            .map(|c| PresenceChannel {
                id: &c.id,
                name: &c.name,
                topic: c.secret.topic(),
                secret: &c.secret,
            })
            .collect();
        let config = PresenceConfig {
            user_id: &profile.user_id,
            signal_url: signal_url.trim_end_matches('/').to_string(),
            channels,
        };
        Ok(serde_json::to_string(&config)?)
    }

    pub async fn apply_envelope(&self, channel_id: &str, env: ChannelEnvelope, live: bool) {
        match env.payload.clone() {
            ChannelPayload::Text { text } => {
                let outcome = {
                    let mut inner = self.inner.lock().unwrap();
                    let is_mine = env.sender_id == inner.profile.get().user_id;
                    let msg = StoredMessage {
                        id: env.id,
                        channel_id: channel_id.to_string(),
                        sender_id: env.sender_id,
                        device_id: env.device_id,
                        sender_name: env.sender_name,
                        device_label: env.device_label,
                        time_ms: env.time_ms,
                        text,
                        status: "delivered".to_string(),
                    };
                    match push_message_locked(&mut inner, channel_id, msg.clone(), live && !is_mine)
                    {
                        Ok(true) => {
                            if !is_mine {
                                inner
                                    .pending_acks
                                    .entry(channel_id.to_string())
                                    .or_default()
                                    .push(msg.id);
                            }
                            Some(msg)
                        }
                        Ok(false) => None,
                        Err(e) => {
                            warn!("не удалось сохранить сообщение канала {channel_id}: {e:#}");
                            None
                        }
                    }
                };
                if let Some(msg) = outcome {
                    self.emit("channel-message", msg);
                }
            }
            ChannelPayload::Ack { ids } => {
                let updated_ids = {
                    let mut inner = self.inner.lock().unwrap();
                    mark_delivered_locked(&mut inner, channel_id, &ids)
                };
                if !updated_ids.is_empty() {
                    self.emit(
                        "channel-ack",
                        AckEvent { channel_id: channel_id.to_string(), ids: updated_ids },
                    );
                }
            }
            ChannelPayload::SyncReq { since_ms } => {
                if !live {
                    return;
                }
                let plan = {
                    let mut inner = self.inner.lock().unwrap();
                    let profile = inner.profile.get();
                    if env.device_id == profile.device_id {
                        return;
                    }
                    let now_inst = Instant::now();
                    if inner
                        .last_sync_reply
                        .get(channel_id)
                        .is_some_and(|at| now_inst.duration_since(*at) < SYNC_REPLY_COOLDOWN)
                    {
                        return;
                    }
                    let Some(ch) = inner.channels.iter().find(|c| c.id == channel_id) else {
                        return;
                    };
                    let secret = ch.secret.clone();
                    let msgs: Vec<SyncMessage> = inner
                        .messages
                        .get(channel_id)
                        .into_iter()
                        .flatten()
                        .filter(|m| m.time_ms > since_ms)
                        .rev()
                        .take(MAX_SYNC_REPLY_MESSAGES)
                        .cloned()
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .map(|m| SyncMessage {
                            id: m.id,
                            sender_id: m.sender_id,
                            device_id: m.device_id,
                            sender_name: m.sender_name,
                            device_label: m.device_label,
                            time_ms: m.time_ms,
                            text: m.text,
                        })
                        .collect();
                    if msgs.is_empty() {
                        return;
                    }
                    inner.last_sync_reply.insert(channel_id.to_string(), now_inst);
                    let template = ChannelEnvelope::new(
                        profile.user_id,
                        profile.device_id,
                        profile.name,
                        profile.device_label,
                        now_ms(),
                        ChannelPayload::SyncReq { since_ms },
                    );
                    (secret, template, msgs)
                };
                let (secret, template, msgs) = plan;
                if let Ok(batches) = pack_sync_batches(&secret, &template, &msgs) {
                    for batch in batches {
                        if let Err(e) = publish_envelope(&self.mailbox, &secret, &batch).await {
                            debug!("не удалось отправить пакет синхронизации: {e:#}");
                            break;
                        }
                    }
                }
            }
            ChannelPayload::SyncBatch { messages } => {
                let added = {
                    let mut inner = self.inner.lock().unwrap();
                    merge_sync_batch_locked(&mut inner, channel_id, messages)
                };
                if added > 0 {
                    self.emit(
                        "channel-synced",
                        SyncedEvent { channel_id: channel_id.to_string(), added },
                    );
                }
            }
            ChannelPayload::CallOffer { call_id, video, host_invite, symmetric_nat, on_wifi } => {
                if now_ms().saturating_sub(env.time_ms) > OFFER_TTL_MS {
                    return;
                }
                let offer = {
                    let mut inner = self.inner.lock().unwrap();
                    let profile = inner.profile.get();
                    if env.device_id == profile.device_id {
                        return;
                    }
                    let Some(ch) = inner.channels.iter().find(|c| c.id == channel_id) else {
                        return;
                    };
                    let offer = ActiveChannelCall {
                        call_id,
                        channel_id: channel_id.to_string(),
                        channel_name: ch.name.clone(),
                        video,
                        host_invite,
                        caller_id: env.sender_id,
                        caller_name: if env.sender_name.is_empty() {
                            ch.name.clone()
                        } else {
                            env.sender_name
                        },
                        symmetric_nat,
                        on_wifi,
                        started_ms: env.time_ms,
                        answered: false,
                    };
                    inner.active_calls.insert(channel_id.to_string(), offer.clone());
                    offer
                };
                if live {
                    let hook = self.on_incoming_call.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                    self.emit("channel-call-incoming", offer);
                }
            }
            ChannelPayload::CallHostSwitch { call_id, host_invite } => {
                let should_emit = {
                    let mut inner = self.inner.lock().unwrap();
                    if let Some(active) =
                        inner.active_calls.get_mut(channel_id).filter(|c| c.call_id == call_id)
                    {
                        active.host_invite = host_invite.clone();
                        true
                    } else {
                        false
                    }
                };
                if should_emit {
                    self.emit(
                        "channel-call-host-switch",
                        HostSwitchEvent {
                            channel_id: channel_id.to_string(),
                            call_id,
                            host_invite,
                        },
                    );
                }
            }
            ChannelPayload::CallAnswered { call_id } => {
                let answered_elsewhere = {
                    let mut inner = self.inner.lock().unwrap();
                    let profile = inner.profile.get();
                    if let Some(active) =
                        inner.active_calls.get_mut(channel_id).filter(|c| c.call_id == call_id)
                    {
                        active.answered = true;
                    }
                    env.sender_id == profile.user_id && env.device_id != profile.device_id
                };
                if answered_elsewhere {
                    self.emit(
                        "channel-call-answered-elsewhere",
                        CallEndedEvent {
                            channel_id: channel_id.to_string(),
                            call_id,
                            reason: "отвечено с другого устройства".into(),
                        },
                    );
                }
            }
            ChannelPayload::CallDecline { call_id } => {
                let cleared = {
                    let mut inner = self.inner.lock().unwrap();
                    let profile = inner.profile.get();
                    if env.device_id == profile.device_id {
                        false
                    } else {
                        let is_group = inner
                            .channels
                            .iter()
                            .find(|c| c.id == channel_id)
                            .is_some_and(|c| c.group);
                        if !is_group
                            && inner
                                .active_calls
                                .get(channel_id)
                                .is_some_and(|c| c.call_id == call_id)
                        {
                            inner.active_calls.remove(channel_id);
                            true
                        } else {
                            false
                        }
                    }
                };
                if cleared {
                    self.emit(
                        "channel-call-ended",
                        CallEndedEvent {
                            channel_id: channel_id.to_string(),
                            call_id,
                            reason: "собеседник отклонил звонок".into(),
                        },
                    );
                }
            }
            ChannelPayload::CallEnd { call_id } => {
                let cleared = {
                    let mut inner = self.inner.lock().unwrap();
                    if inner.active_calls.get(channel_id).is_some_and(|c| c.call_id == call_id) {
                        inner.active_calls.remove(channel_id);
                        true
                    } else {
                        false
                    }
                };
                if cleared {
                    self.emit(
                        "channel-call-ended",
                        CallEndedEvent {
                            channel_id: channel_id.to_string(),
                            call_id,
                            reason: "звонок завершён".into(),
                        },
                    );
                }
            }
        }
    }
}

async fn run_channel_subscription(
    mgr: Arc<ChannelManager>,
    channel_id: String,
    secret: ChannelSecret,
) {
    if let Ok(recent) = recent_envelopes(&mgr.mailbox, &secret, RECENT_WINDOW).await {
        for env in recent {
            mgr.apply_envelope(&channel_id, env, false).await;
        }
    }

    let sync_req = {
        let inner = mgr.inner.lock().unwrap();
        let since_ms =
            inner.channels.iter().find(|c| c.id == channel_id).map(|c| c.last_sync_ms).unwrap_or(0);
        if since_ms > 0 {
            let profile = inner.profile.get();
            Some(ChannelEnvelope::new(
                profile.user_id,
                profile.device_id,
                profile.name,
                profile.device_label,
                now_ms(),
                ChannelPayload::SyncReq { since_ms },
            ))
        } else {
            None
        }
    };
    if let Some(req) = sync_req {
        let _ = publish_envelope(&mgr.mailbox, &secret, &req).await;
    }

    let mut rx = subscribe_channel(&mgr.mailbox, &secret);
    while let Some(event) = rx.recv().await {
        if let ChannelEvent::Envelope(env) = event {
            mgr.apply_envelope(&channel_id, env, true).await;
        }
    }
}

async fn ack_batch_loop(mgr: Arc<ChannelManager>) {
    let mut tick = tokio::time::interval(ACK_FLUSH_INTERVAL);
    loop {
        tick.tick().await;
        let pending: Vec<(ChannelSecret, ChannelEnvelope)> = {
            let mut inner = mgr.inner.lock().unwrap();
            let profile = inner.profile.get();
            let mut out = Vec::new();
            let drain: Vec<(String, Vec<u64>)> =
                inner.pending_acks.drain().filter(|(_, ids)| !ids.is_empty()).collect();
            for (channel_id, mut ids) in drain {
                ids.sort_unstable();
                ids.dedup();
                if let Some(ch) = inner.channels.iter().find(|c| c.id == channel_id) {
                    let env = ChannelEnvelope::new(
                        profile.user_id.clone(),
                        profile.device_id.clone(),
                        profile.name.clone(),
                        profile.device_label.clone(),
                        now_ms(),
                        ChannelPayload::Ack { ids },
                    );
                    out.push((ch.secret.clone(), env));
                }
            }
            out
        };

        for (secret, env) in pending {
            if let Err(e) = publish_envelope(&mgr.mailbox, &secret, &env).await {
                debug!("не удалось отправить подтверждение доставки: {e:#}");
            }
        }
    }
}

fn summary_from(inner: &InnerState, ch: &StoredChannel) -> ChannelSummary {
    let last = inner.messages.get(&ch.id).and_then(|list| list.last());
    ChannelSummary {
        id: ch.id.clone(),
        name: ch.name.clone(),
        group: ch.group,
        unread: ch.unread,
        last_text: last.map(|m| m.text.clone()),
        last_time_ms: last.map(|m| m.time_ms),
        active_call: inner.active_calls.get(&ch.id).cloned(),
    }
}

fn push_message_locked(
    inner: &mut InnerState,
    channel_id: &str,
    msg: StoredMessage,
    increment_unread: bool,
) -> anyhow::Result<bool> {
    if !inner.channels.iter().any(|c| c.id == channel_id) {
        return Ok(false);
    }
    let seen = inner.seen_ids.entry(channel_id.to_string()).or_default();
    if !seen.insert(msg.id) {
        return Ok(false);
    }
    let list = inner.messages.entry(channel_id.to_string()).or_default();
    list.push(msg.clone());
    if list.len() > MAX_MEMORY_MESSAGES {
        let excess = list.len() - MAX_MEMORY_MESSAGES;
        list.drain(..excess);
    }
    append_message(&inner.data_dir, channel_id, &msg)?;

    if let Some(ch) = inner.channels.iter_mut().find(|c| c.id == channel_id) {
        ch.last_sync_ms = ch.last_sync_ms.max(msg.time_ms);
        if increment_unread {
            ch.unread = ch.unread.saturating_add(1);
        }
        save_channels(&inner.data_dir, &inner.channels)?;
    }
    Ok(true)
}

fn mark_delivered_locked(inner: &mut InnerState, channel_id: &str, ids: &[u64]) -> Vec<u64> {
    let id_set: HashSet<u64> = ids.iter().copied().collect();
    let mut changed = Vec::new();
    if let Some(list) = inner.messages.get_mut(channel_id) {
        for msg in list.iter_mut() {
            if id_set.contains(&msg.id) && msg.status != "delivered" {
                msg.status = "delivered".to_string();
                changed.push(msg.id);
            }
        }
        if !changed.is_empty() {
            let snapshot = list.clone();
            let _ = rewrite_messages(&inner.data_dir, channel_id, &snapshot);
        }
    }
    changed
}

fn merge_sync_batch_locked(
    inner: &mut InnerState,
    channel_id: &str,
    messages: Vec<SyncMessage>,
) -> usize {
    if !inner.channels.iter().any(|c| c.id == channel_id) {
        return 0;
    }
    let seen = inner.seen_ids.entry(channel_id.to_string()).or_default();
    let list = inner.messages.entry(channel_id.to_string()).or_default();
    let mut added = 0usize;
    let mut max_time = 0u64;

    for m in messages {
        if !seen.insert(m.id) {
            continue;
        }
        max_time = max_time.max(m.time_ms);
        list.push(StoredMessage {
            id: m.id,
            channel_id: channel_id.to_string(),
            sender_id: m.sender_id,
            device_id: m.device_id,
            sender_name: m.sender_name,
            device_label: m.device_label,
            time_ms: m.time_ms,
            text: m.text,
            status: "delivered".to_string(),
        });
        added += 1;
    }

    if added > 0 {
        list.sort_by_key(|m| (m.time_ms, m.id));
        if list.len() > MAX_MEMORY_MESSAGES {
            let excess = list.len() - MAX_MEMORY_MESSAGES;
            list.drain(..excess);
        }
        let snapshot = list.clone();
        let _ = rewrite_messages(&inner.data_dir, channel_id, &snapshot);
        if let Some(ch) = inner.channels.iter_mut().find(|c| c.id == channel_id) {
            ch.last_sync_ms = ch.last_sync_ms.max(max_time);
            let _ = save_channels(&inner.data_dir, &inner.channels);
        }
    }
    added
}

fn channels_file(data_dir: &Path) -> PathBuf {
    data_dir.join("channels.json")
}

fn messages_file(data_dir: &Path, channel_id: &str) -> PathBuf {
    data_dir.join("channels").join(format!("{channel_id}.jsonl"))
}

fn load_channels(data_dir: &Path) -> Vec<StoredChannel> {
    std::fs::read(channels_file(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<StoredChannel>>(&bytes).ok())
        .unwrap_or_default()
}

fn save_channels(data_dir: &Path, channels: &[StoredChannel]) -> anyhow::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let data = serde_json::to_vec_pretty(channels)?;
    std::fs::write(channels_file(data_dir), data).context("не удалось сохранить список каналов")
}

fn load_messages(data_dir: &Path, channel_id: &str) -> Vec<StoredMessage> {
    let Ok(text) = std::fs::read_to_string(messages_file(data_dir, channel_id)) else {
        return Vec::new();
    };
    let mut msgs: Vec<StoredMessage> =
        text.lines().filter_map(|line| serde_json::from_str::<StoredMessage>(line).ok()).collect();
    if msgs.len() > MAX_MEMORY_MESSAGES {
        let excess = msgs.len() - MAX_MEMORY_MESSAGES;
        msgs.drain(..excess);
    }
    msgs
}

fn append_message(data_dir: &Path, channel_id: &str, msg: &StoredMessage) -> anyhow::Result<()> {
    let path = messages_file(data_dir, channel_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    let line = serde_json::to_string(msg)?;
    writeln!(file, "{line}")?;
    Ok(())
}

fn rewrite_messages(
    data_dir: &Path,
    channel_id: &str,
    msgs: &[StoredMessage],
) -> anyhow::Result<()> {
    let path = messages_file(data_dir, channel_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = String::new();
    for m in msgs {
        out.push_str(&serde_json::to_string(m)?);
        out.push('\n');
    }
    std::fs::write(path, out)?;
    Ok(())
}

fn clean_channel_name(name: &str) -> anyhow::Result<String> {
    let cleaned: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    anyhow::ensure!(!cleaned.is_empty(), "у чата должно быть название");
    Ok(cleaned)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn random_call_id() -> u64 {
    loop {
        let id = u64::from_le_bytes(vwf_nat::random_bytes()) & ((1u64 << 53) - 1);
        if id != 0 {
            return id;
        }
    }
}

// ---------------------------------------------------------------------------
// Tauri-команды
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_profile(mgr: State<'_, Arc<ChannelManager>>) -> Profile {
    mgr.profile()
}

#[tauri::command]
pub fn update_profile(
    mgr: State<'_, Arc<ChannelManager>>,
    name: Option<String>,
    simple_mode: Option<bool>,
    background_enabled: Option<bool>,
) -> CmdResult<Profile> {
    mgr.update_profile(name, simple_mode, background_enabled).map_err(err)
}

#[tauri::command]
pub fn list_channels(mgr: State<'_, Arc<ChannelManager>>) -> Vec<ChannelSummary> {
    mgr.list_summaries()
}

#[tauri::command]
pub fn get_channel_messages(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
) -> Vec<StoredMessage> {
    mgr.messages(&channel_id)
}

#[tauri::command]
pub fn mark_channel_read(mgr: State<'_, Arc<ChannelManager>>, channel_id: String) -> CmdResult<()> {
    mgr.mark_read(&channel_id).map_err(err)
}

#[tauri::command]
pub fn create_channel(
    mgr: State<'_, Arc<ChannelManager>>,
    name: String,
    group: bool,
    simple: bool,
) -> CmdResult<ChannelInvitePayload> {
    mgr.create_channel(&name, group, simple).map_err(err)
}

#[tauri::command]
pub fn channel_invite(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    simple: bool,
) -> CmdResult<ChannelInvitePayload> {
    mgr.channel_invite(&channel_id, simple).map_err(err)
}

#[tauri::command]
pub fn device_sync_invite(mgr: State<'_, Arc<ChannelManager>>) -> CmdResult<DeviceSyncPayload> {
    mgr.device_sync_invite().map_err(err)
}

#[tauri::command]
pub fn join_channel_invite(
    mgr: State<'_, Arc<ChannelManager>>,
    code: String,
) -> CmdResult<JoinChannelResult> {
    mgr.join_channel_invite(&code).map_err(err)
}

#[tauri::command]
pub fn apply_device_sync(
    mgr: State<'_, Arc<ChannelManager>>,
    code: String,
) -> CmdResult<ApplySyncResult> {
    mgr.apply_device_sync(&code).map_err(err)
}

#[tauri::command]
pub fn delete_channel(mgr: State<'_, Arc<ChannelManager>>, channel_id: String) -> CmdResult<()> {
    mgr.delete_channel(&channel_id).map_err(err)
}

#[tauri::command]
pub async fn send_channel_message(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    text: String,
) -> CmdResult<StoredMessage> {
    mgr.send_message(&channel_id, &text).await.map_err(err)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn start_channel_call(
    app: AppHandle,
    state: State<'_, AppState>,
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    video: bool,
    on_wifi: Option<bool>,
    input: Option<String>,
    output: Option<String>,
) -> CmdResult<ChannelCallStarted> {
    let (secret, channel_name) = mgr.channel_secret_and_name(&channel_id).map_err(err)?;
    crate::shutdown(&app).await;

    let data_dir = tauri::Manager::path(&app).app_data_dir().map_err(err)?;
    let (server, host_invite) =
        HostedServer::start_ephemeral(channel_name.clone(), data_dir).await.map_err(err)?;

    // Даём до 1.8 с на определение внешнего адреса/типа NAT (STUN/UPnP).
    let mut internet = server.internet_status();
    for _ in 0..18 {
        if internet.public.is_some() || internet.mapped.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        internet = server.internet_status();
    }

    let local_addr = server.local_address();
    *state.host.lock().await = Some(server);

    let call_id = random_call_id();
    let profile = mgr.profile();
    let caller_name =
        if profile.name.is_empty() { "Звонок".to_string() } else { profile.name };
    let on_wifi = on_wifi.unwrap_or(!cfg!(mobile));
    let started_ms = now_ms();

    let offer = ChannelEnvelope::new(
        profile.user_id.clone(),
        profile.device_id.clone(),
        caller_name.clone(),
        profile.device_label.clone(),
        started_ms,
        ChannelPayload::CallOffer {
            call_id,
            video,
            host_invite: host_invite.clone(),
            symmetric_nat: internet.symmetric,
            on_wifi,
        },
    );
    if let Err(e) = publish_envelope(&mgr.mailbox, &secret, &offer).await {
        crate::shutdown(&app).await;
        return Err(err(e));
    }

    mgr.set_active_call(ActiveChannelCall {
        call_id,
        channel_id: channel_id.clone(),
        channel_name: channel_name.clone(),
        video,
        host_invite,
        caller_id: profile.user_id,
        caller_name: caller_name.clone(),
        symmetric_nat: internet.symmetric,
        on_wifi,
        started_ms,
        answered: true,
    });

    match connect_call_params(&app, &state, local_addr, caller_name, input, output).await {
        Ok(joined) => Ok(ChannelCallStarted {
            call_id,
            channel_id,
            channel_name,
            video,
            hosting: true,
            joined,
        }),
        Err(msg) => {
            mgr.clear_active_call(&channel_id, Some(call_id));
            crate::shutdown(&app).await;
            Err(msg)
        }
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn answer_channel_call(
    app: AppHandle,
    state: State<'_, AppState>,
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    call_id: u64,
    video: Option<bool>,
    on_wifi: Option<bool>,
    input: Option<String>,
    output: Option<String>,
) -> CmdResult<ChannelCallStarted> {
    let (secret, channel_name) = mgr.channel_secret_and_name(&channel_id).map_err(err)?;
    let offer = mgr
        .active_call(&channel_id)
        .filter(|c| c.call_id == call_id)
        .ok_or_else(|| "звонок уже завершён".to_string())?;

    crate::shutdown(&app).await;

    let profile = mgr.profile();
    let my_name =
        if profile.name.is_empty() { "Участник".to_string() } else { profile.name };
    let answered_env = ChannelEnvelope::new(
        profile.user_id.clone(),
        profile.device_id.clone(),
        my_name.clone(),
        profile.device_label.clone(),
        now_ms(),
        ChannelPayload::CallAnswered { call_id },
    );
    let _ = publish_envelope(&mgr.mailbox, &secret, &answered_env).await;

    let on_wifi = on_wifi.unwrap_or(!cfg!(mobile));
    let take_host = offer.symmetric_nat && on_wifi;
    let video = video.unwrap_or(offer.video);

    if take_host {
        let data_dir = tauri::Manager::path(&app).app_data_dir().map_err(err)?;
        let (server, new_invite) =
            HostedServer::start_ephemeral(channel_name.clone(), data_dir).await.map_err(err)?;
        let local_addr = server.local_address();
        *state.host.lock().await = Some(server);

        let switch_env = ChannelEnvelope::new(
            profile.user_id,
            profile.device_id,
            my_name.clone(),
            profile.device_label,
            now_ms(),
            ChannelPayload::CallHostSwitch { call_id, host_invite: new_invite },
        );
        if let Err(e) = publish_envelope(&mgr.mailbox, &secret, &switch_env).await {
            crate::shutdown(&app).await;
            return Err(err(e));
        }

        let joined = connect_call_params(&app, &state, local_addr, my_name, input, output).await?;
        Ok(ChannelCallStarted { call_id, channel_id, channel_name, video, hosting: true, joined })
    } else {
        let joined =
            connect_call_params(&app, &state, offer.host_invite, my_name, input, output).await?;
        Ok(ChannelCallStarted { call_id, channel_id, channel_name, video, hosting: false, joined })
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn switch_channel_call_host(
    app: AppHandle,
    state: State<'_, AppState>,
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    call_id: u64,
    host_invite: String,
    input: Option<String>,
    output: Option<String>,
) -> CmdResult<Joined> {
    let still_active = mgr.active_call(&channel_id).is_some_and(|c| c.call_id == call_id);
    if !still_active {
        return Err("звонок уже завершён".into());
    }
    crate::shutdown(&app).await;
    let profile = mgr.profile();
    let my_name =
        if profile.name.is_empty() { "Участник".to_string() } else { profile.name };
    connect_call_params(&app, &state, host_invite, my_name, input, output).await
}

#[tauri::command]
pub async fn decline_channel_call(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    call_id: u64,
) -> CmdResult<()> {
    let (secret, _) = mgr.channel_secret_and_name(&channel_id).map_err(err)?;
    let profile = mgr.profile();
    let env = ChannelEnvelope::new(
        profile.user_id,
        profile.device_id,
        profile.name,
        profile.device_label,
        now_ms(),
        ChannelPayload::CallDecline { call_id },
    );
    mgr.clear_active_call(&channel_id, Some(call_id));
    publish_envelope(&mgr.mailbox, &secret, &env).await.map_err(err)
}

#[tauri::command]
pub async fn end_channel_call(
    app: AppHandle,
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    call_id: u64,
) -> CmdResult<()> {
    if let Ok((secret, _)) = mgr.channel_secret_and_name(&channel_id) {
        let profile = mgr.profile();
        let env = ChannelEnvelope::new(
            profile.user_id,
            profile.device_id,
            profile.name,
            profile.device_label,
            now_ms(),
            ChannelPayload::CallEnd { call_id },
        );
        let _ = publish_envelope(&mgr.mailbox, &secret, &env).await;
    }
    mgr.clear_active_call(&channel_id, Some(call_id));
    crate::shutdown(&app).await;
    Ok(())
}

#[tauri::command]
pub fn channels_presence_config(mgr: State<'_, Arc<ChannelManager>>) -> CmdResult<String> {
    mgr.presence_config_json().map_err(err)
}

async fn connect_call_params(
    app: &AppHandle,
    state: &AppState,
    server: String,
    name: String,
    input: Option<String>,
    output: Option<String>,
) -> CmdResult<Joined> {
    let non_empty = |s: Option<String>| s.filter(|s| !s.trim().is_empty());
    let params = CallParams {
        server,
        name,
        input: non_empty(input),
        output: non_empty(output),
        password: None,
    };
    let generation = state.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    *state.params.lock().unwrap() = Some(params.clone());
    let test = state.mic_test.lock().unwrap().take();
    drop(test);

    crate::start_call(app, state, &params, generation).await.map_err(|e| match e {
        crate::ConnectError::Message { message } => message,
        crate::ConnectError::CertificateChanged { .. } => {
            "сертификат звонка не совпал — попробуйте перезвонить".into()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vwf-channels-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn two_managers_exchange_messages_acks_sync_and_call_signals() {
        let mailbox = Mailbox::memory();
        let dir_ivan = temp_dir("ivan");
        let dir_mom = temp_dir("mom");

        let ivan = Arc::new(ChannelManager::new(dir_ivan.clone(), mailbox.clone()));
        let mom = Arc::new(ChannelManager::new(dir_mom.clone(), mailbox.clone()));

        ivan.update_profile(Some("Иван".into()), None, None).unwrap();
        mom.update_profile(Some("Мама".into()), None, None).unwrap();

        ivan.start_all();
        mom.start_all();

        // Иван создаёт канал с включённым простым режимом, мама входит по приглашению.
        let created = ivan.create_channel("Мама", false, true).unwrap();
        assert!(created.qr_svg.starts_with("<svg "));
        let joined = mom.join_channel_invite(&created.invite_code).unwrap();
        assert_eq!(joined.channel.name, "Иван");
        assert!(joined.simple_mode);
        assert!(joined.needs_wizard);

        tokio::time::sleep(Duration::from_millis(80)).await;

        // Иван отправляет сообщение, мама получает и шлёт Ack.
        let sent = ivan.send_message(&created.channel.id, "Привет, мам!").await.unwrap();
        assert_eq!(sent.status, "sent");

        // Ждём доставку сообщения маме и батч Ack обратно (ACK_FLUSH_INTERVAL = 3s).
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let mom_msgs = mom.messages(&joined.channel.id);
            let ivan_msgs = ivan.messages(&created.channel.id);
            if mom_msgs.len() == 1 && ivan_msgs.first().is_some_and(|m| m.status == "delivered") {
                break;
            }
            if Instant::now() >= deadline {
                panic!("не дождались доставки/Ack: mom={:?}, ivan={:?}", mom_msgs, ivan_msgs);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let mom_summary = mom.list_summaries();
        assert_eq!(mom_summary[0].unread, 1);
        mom.mark_read(&joined.channel.id).unwrap();
        assert_eq!(mom.list_summaries()[0].unread, 0);

        // Второе устройство Ивана переносит профиль по poidev- и не получает unread на свои сообщения.
        let dir_ivan_phone = temp_dir("ivan-phone");
        let ivan_phone = Arc::new(ChannelManager::new(dir_ivan_phone.clone(), mailbox.clone()));
        ivan_phone.start_all();
        let sync_payload = ivan.device_sync_invite().unwrap();
        let applied = ivan_phone.apply_device_sync(&sync_payload.code).unwrap();
        assert_eq!(applied.added_channels, 1);

        tokio::time::sleep(Duration::from_millis(80)).await;
        ivan.send_message(&created.channel.id, "Пишу с ПК").await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if ivan_phone.messages(&created.channel.id).iter().any(|m| m.text == "Пишу с ПК")
            {
                break;
            }
            if Instant::now() >= deadline {
                panic!("второе устройство не получило сообщение");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            ivan_phone.list_summaries()[0].unread,
            0,
            "сообщение со своего второго устройства не должно создавать непрочитанное"
        );

        // Проверка сигналинга звонка через apply_envelope.
        let secret = ivan.channel_secret_and_name(&created.channel.id).unwrap().0;
        let p_ivan = ivan.profile();
        let offer = ChannelEnvelope::new(
            p_ivan.user_id,
            p_ivan.device_id,
            "Иван",
            "с ПК",
            now_ms(),
            ChannelPayload::CallOffer {
                call_id: 555,
                video: true,
                host_invite: "poi-fake".into(),
                symmetric_nat: false,
                on_wifi: true,
            },
        );
        publish_envelope(&mailbox, &secret, &offer).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if mom.active_call(&joined.channel.id).is_some_and(|c| c.call_id == 555) {
                break;
            }
            if Instant::now() >= deadline {
                panic!("мама не получила входящий звонок");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        ivan.stop_all();
        mom.stop_all();
        ivan_phone.stop_all();
        let _ = std::fs::remove_dir_all(&dir_ivan);
        let _ = std::fs::remove_dir_all(&dir_mom);
        let _ = std::fs::remove_dir_all(&dir_ivan_phone);
    }
}

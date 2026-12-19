//! Приватные личные чаты (1-на-1) и видеозвонки без отдельных серверов.
//!
//! У каждого чата есть локальная история переписки (`channels/<id>.jsonl`),
//! общий 32-байтный секрет и зашифрованный обмен через `vwf_nat::channel`.
//! Доставка квитанций (`Ack`) группируется раз в 3 секунды, чтобы не тратить
//! дневной лимит `ntfy.sh`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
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
const MAX_SEEN_IDS: usize = MAX_MEMORY_MESSAGES * 2;
const RECENT_WINDOW: Duration = Duration::from_secs(12 * 3600);
const ACK_FLUSH_INTERVAL: Duration = Duration::from_secs(3);
const SYNC_REPLY_COOLDOWN: Duration = Duration::from_secs(15);
const OFFER_TTL_MS: u64 = 90_000;
const ACTIVE_CALL_TTL_MS: u64 = 120_000;
const MAX_SYNC_REPLY_MESSAGES: usize = 60;
const BEST_EFFORT_PUBLISH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredChannel {
    pub id: String,
    pub name: String,
    pub secret: ChannelSecret,
    #[serde(default)]
    pub unread: u32,
    #[serde(default)]
    pub last_sync_ms: u64,
    #[serde(default)]
    pub needs_sync: bool,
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
    pub qr_svg: Option<String>,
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
pub struct AckEvent {
    pub channel_id: String,
    pub ids: Vec<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedEvent {
    pub channel_id: String,
    pub added: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSwitchEvent {
    pub channel_id: String,
    pub call_id: u64,
    pub host_invite: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallEndedEvent {
    pub channel_id: String,
    pub call_id: u64,
    pub reason: String,
}

/// Типизированные события каналов для прямой отправки в Tauri IPC без двойной сериализации JSON.
#[derive(Debug, Clone)]
pub enum ChannelEventMsg {
    Message(StoredMessage),
    Ack(AckEvent),
    Synced(SyncedEvent),
    CallIncoming(ActiveChannelCall),
    CallHostSwitch(HostSwitchEvent),
    CallGlareJoin(ActiveChannelCall),
    CallAnsweredElsewhere(CallEndedEvent),
    CallEnded(CallEndedEvent),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresenceConfig<'a> {
    user_id: &'a str,
    device_id: &'a str,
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

type EventSink = Arc<dyn Fn(ChannelEventMsg) + Send + Sync>;
type IncomingCallHook = Arc<dyn Fn() + Send + Sync>;

struct InnerState {
    data_dir: PathBuf,
    profile: ProfileStore,
    channels: Vec<StoredChannel>,
    messages: HashMap<String, Vec<StoredMessage>>,
    seen_ids: HashMap<String, HashSet<u64>>,
    seen_order: HashMap<String, VecDeque<u64>>,
    pending_acks: HashMap<String, Vec<u64>>,
    active_calls: HashMap<String, ActiveChannelCall>,
    outgoing_call: Option<(String, u64)>,
    joined_call: Option<(String, u64)>,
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
        let mut seen_order = HashMap::new();
        for ch in &channels {
            let msgs = load_messages(&data_dir, &ch.id);
            let mut ids = HashSet::with_capacity(msgs.len());
            let mut order = VecDeque::with_capacity(msgs.len());
            for m in &msgs {
                if ids.insert(m.id) {
                    order.push_back(m.id);
                }
            }
            messages.insert(ch.id.clone(), msgs);
            seen_ids.insert(ch.id.clone(), ids);
            seen_order.insert(ch.id.clone(), order);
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
                seen_order,
                pending_acks: HashMap::new(),
                active_calls: HashMap::new(),
                outgoing_call: None,
                joined_call: None,
                last_sync_reply: HashMap::new(),
                running: false,
                tasks: HashMap::new(),
                ack_task: None,
            }),
        }
    }

    pub fn set_event_sink(&self, f: impl Fn(ChannelEventMsg) + Send + Sync + 'static) {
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

    /// При закрытии окна пытается коротко отправить `CallEnd` только для звонков,
    /// начатых или принятых этим устройством.
    #[cfg_attr(mobile, allow(dead_code))]
    pub async fn end_active_calls_best_effort(&self) {
        let outgoing: Vec<(ChannelSecret, ChannelEnvelope)> = {
            let mut inner = self.inner.lock().unwrap();
            prune_expired_calls(&mut inner, now_ms());
            let mut owned: Vec<(String, u64)> = Vec::new();
            for call in [inner.outgoing_call.take(), inner.joined_call.take()].into_iter().flatten()
            {
                if !owned.contains(&call) {
                    owned.push(call);
                }
            }
            let profile = inner.profile.get();
            owned
                .into_iter()
                .filter_map(|(channel_id, call_id)| {
                    if inner.active_calls.get(&channel_id).is_some_and(|c| c.call_id == call_id) {
                        inner.active_calls.remove(&channel_id);
                    }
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
                BEST_EFFORT_PUBLISH_TIMEOUT,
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

    fn emit(&self, event: ChannelEventMsg) {
        let sink = self.event_sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            sink(event);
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
        let mut inner = self.inner.lock().unwrap();
        prune_expired_calls(&mut inner, now_ms());
        inner.channels.iter().map(|ch| summary_from(&inner, ch)).collect()
    }

    pub fn messages(&self, channel_id: &str) -> Vec<StoredMessage> {
        self.inner.lock().unwrap().messages.get(channel_id).cloned().unwrap_or_default()
    }

    pub fn mark_read(&self, channel_id: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let Some(ch_idx) = inner.channels.iter().position(|c| c.id == channel_id) else {
            anyhow::bail!("канал не найден");
        };
        let prev = inner.channels[ch_idx].unread;
        if prev != 0 {
            inner.channels[ch_idx].unread = 0;
            if let Err(e) = save_channels(&inner.data_dir, &inner.channels) {
                inner.channels[ch_idx].unread = prev;
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn create_channel(
        self: &Arc<Self>,
        name: &str,
        simple: bool,
    ) -> anyhow::Result<ChannelInvitePayload> {
        let name = clean_channel_name(name)?;
        let secret = ChannelSecret::generate();
        let id = secret.channel_id();
        let channel = StoredChannel {
            id: id.clone(),
            name: name.clone(),
            secret: secret.clone(),
            unread: 0,
            last_sync_ms: 0,
            needs_sync: false,
            created_ms: now_ms(),
        };
        let (summary, inviter) = {
            let mut inner = self.inner.lock().unwrap();
            prune_expired_calls(&mut inner, now_ms());
            if !inner.channels.iter().any(|c| c.id == id) {
                let mut next = inner.channels.clone();
                next.push(channel.clone());
                save_channels(&inner.data_dir, &next)?;
                inner.channels = next;
                inner.messages.entry(id.clone()).or_default();
                inner.seen_ids.entry(id.clone()).or_default();
                inner.seen_order.entry(id.clone()).or_default();
            }
            (summary_from(&inner, &channel), inner.profile.get().name)
        };
        self.spawn_subscription(id, secret.clone());

        let invite =
            ChannelInvite { v: ENVELOPE_VERSION, name, secret, simple, group: false, inviter };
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
            let mut inner = self.inner.lock().unwrap();
            prune_expired_calls(&mut inner, now_ms());
            let ch =
                inner.channels.iter().find(|c| c.id == channel_id).context("канал не найден")?;
            let invite = ChannelInvite {
                v: ENVELOPE_VERSION,
                name: ch.name.clone(),
                secret: ch.secret.clone(),
                simple,
                group: false,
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
                        group: false,
                    })
                    .collect(),
            }
        };
        let code = invite.encode();
        let qr_svg = crate::qr::render_svg_optional(&code);
        Ok(DeviceSyncPayload { code, qr_svg })
    }

    pub fn join_channel_invite(self: &Arc<Self>, raw: &str) -> anyhow::Result<JoinChannelResult> {
        let invite = ChannelInvite::decode(raw)?;
        let display_name = invite.display_name_for_joiner();
        let id = invite.secret.channel_id();

        let (summary, simple_mode, needs_wizard, is_new) = {
            let mut inner = self.inner.lock().unwrap();
            prune_expired_calls(&mut inner, now_ms());
            let is_new = !inner.channels.iter().any(|c| c.id == id);
            if is_new {
                let channel = StoredChannel {
                    id: id.clone(),
                    name: display_name,
                    secret: invite.secret.clone(),
                    unread: 0,
                    last_sync_ms: 0,
                    needs_sync: true,
                    created_ms: now_ms(),
                };
                let mut next = inner.channels.clone();
                next.push(channel);
                save_channels(&inner.data_dir, &next)?;
                inner.channels = next;
                inner.messages.entry(id.clone()).or_default();
                inner.seen_ids.entry(id.clone()).or_default();
                inner.seen_order.entry(id.clone()).or_default();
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
            let mut next = inner.channels.clone();
            let mut added = 0usize;
            let mut to_spawn = Vec::new();
            for item in invite.channels {
                let id = item.secret.channel_id();
                if !next.iter().any(|c| c.id == id) {
                    next.push(StoredChannel {
                        id: id.clone(),
                        name: item.name,
                        secret: item.secret.clone(),
                        unread: 0,
                        last_sync_ms: 0,
                        needs_sync: true,
                        created_ms: now_ms(),
                    });
                    to_spawn.push((id, item.secret));
                    added += 1;
                }
            }
            if added > 0 {
                save_channels(&inner.data_dir, &next)?;
                inner.channels = next;
                for (id, _) in &to_spawn {
                    inner.messages.entry(id.clone()).or_default();
                    inner.seen_ids.entry(id.clone()).or_default();
                    inner.seen_order.entry(id.clone()).or_default();
                }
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
        let Some(pos) = inner.channels.iter().position(|c| c.id == channel_id) else {
            anyhow::bail!("канал не найден");
        };
        let mut next = inner.channels.clone();
        next.remove(pos);
        save_channels(&inner.data_dir, &next)?;
        inner.channels = next;
        inner.messages.remove(channel_id);
        inner.seen_ids.remove(channel_id);
        inner.seen_order.remove(channel_id);
        inner.pending_acks.remove(channel_id);
        inner.active_calls.remove(channel_id);
        if inner.outgoing_call.as_ref().is_some_and(|(cid, _)| cid == channel_id) {
            inner.outgoing_call = None;
        }
        if inner.joined_call.as_ref().is_some_and(|(cid, _)| cid == channel_id) {
            inner.joined_call = None;
        }
        inner.last_sync_reply.remove(channel_id);
        if let Some(task) = inner.tasks.remove(channel_id) {
            task.abort();
        }
        let _ = std::fs::remove_file(messages_file(&inner.data_dir, channel_id));
        Ok(())
    }

    fn prepare_message(
        &self,
        channel_id: &str,
        text: &str,
    ) -> anyhow::Result<(ChannelSecret, ChannelEnvelope, StoredMessage)> {
        let text = text.trim();
        anyhow::ensure!(!text.is_empty(), "сообщение не может быть пустым");
        anyhow::ensure!(
            text.chars().count() <= MAX_TEXT_CHARS,
            "сообщение слишком длинное (максимум {MAX_TEXT_CHARS} символов)"
        );

        let inner = self.inner.lock().unwrap();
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
        Ok((secret, env, stored))
    }

    fn commit_sent_message(&self, channel_id: &str, stored: StoredMessage) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        push_message_locked(&mut inner, channel_id, stored, false)?;
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn send_message(
        &self,
        channel_id: &str,
        text: &str,
    ) -> anyhow::Result<StoredMessage> {
        let (secret, env, stored) = self.prepare_message(channel_id, text)?;
        publish_envelope(&self.mailbox, &secret, &env).await?;
        self.commit_sent_message(channel_id, stored.clone())?;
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
        let mut inner = self.inner.lock().unwrap();
        prune_expired_calls(&mut inner, now_ms());
        inner.active_calls.get(channel_id).cloned()
    }

    pub fn set_active_call(&self, call: ActiveChannelCall) {
        let mut inner = self.inner.lock().unwrap();
        prune_expired_calls(&mut inner, now_ms());
        inner.active_calls.insert(call.channel_id.clone(), call);
    }

    pub fn set_outgoing_call(&self, channel_id: String, call_id: u64) {
        self.inner.lock().unwrap().outgoing_call = Some((channel_id, call_id));
    }

    pub fn set_joined_call(&self, channel_id: String, call_id: u64) {
        self.inner.lock().unwrap().joined_call = Some((channel_id, call_id));
    }

    pub fn mark_call_answered(&self, channel_id: &str, call_id: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(active) =
            inner.active_calls.get_mut(channel_id).filter(|c| c.call_id == call_id)
        {
            active.answered = true;
        }
        if inner.outgoing_call.as_ref().is_some_and(|(cid, id)| cid == channel_id && *id == call_id)
        {
            inner.outgoing_call = None;
        }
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
        let clear_outgoing = match (inner.outgoing_call.as_ref(), call_id) {
            (Some((cid, id)), Some(target)) => cid == channel_id && *id == target,
            (Some((cid, _)), None) => cid == channel_id,
            (None, _) => false,
        };
        if clear_outgoing {
            inner.outgoing_call = None;
        }
        let clear_joined = match (inner.joined_call.as_ref(), call_id) {
            (Some((cid, id)), Some(target)) => cid == channel_id && *id == target,
            (Some((cid, _)), None) => cid == channel_id,
            (None, _) => false,
        };
        if clear_joined {
            inner.joined_call = None;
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
            device_id: &profile.device_id,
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
                        status: if is_mine { "sent" } else { "delivered" }.to_string(),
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
                    self.emit(ChannelEventMsg::Message(msg));
                }
            }
            ChannelPayload::Ack { ids } => {
                let updated_ids = {
                    let mut inner = self.inner.lock().unwrap();
                    mark_delivered_locked(&mut inner, channel_id, &ids)
                };
                if !updated_ids.is_empty() {
                    self.emit(ChannelEventMsg::Ack(AckEvent {
                        channel_id: channel_id.to_string(),
                        ids: updated_ids,
                    }));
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
                let mailbox = self.mailbox.clone();
                tokio::spawn(async move {
                    if let Ok(batches) = pack_sync_batches(&secret, &template, &msgs) {
                        for batch in batches {
                            if let Err(e) = publish_envelope(&mailbox, &secret, &batch).await {
                                debug!("не удалось отправить пакет синхронизации: {e:#}");
                                break;
                            }
                        }
                    }
                });
            }
            ChannelPayload::SyncBatch { messages } => {
                let added = {
                    let mut inner = self.inner.lock().unwrap();
                    merge_sync_batch_locked(&mut inner, channel_id, messages)
                };
                if added > 0 {
                    self.emit(ChannelEventMsg::Synced(SyncedEvent {
                        channel_id: channel_id.to_string(),
                        added,
                    }));
                }
            }
            ChannelPayload::CallOffer { call_id, video, host_invite, symmetric_nat, on_wifi } => {
                let now = now_ms();
                if now.saturating_sub(env.time_ms) > OFFER_TTL_MS {
                    return;
                }
                enum OfferOutcome {
                    Ignore,
                    Incoming(ActiveChannelCall),
                    GlareJoin(ActiveChannelCall),
                }
                let outcome = {
                    let mut inner = self.inner.lock().unwrap();
                    prune_expired_calls(&mut inner, now);
                    let profile = inner.profile.get();
                    if env.device_id == profile.device_id || env.sender_id == profile.user_id {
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
                        caller_id: env.sender_id.clone(),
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
                    let outgoing =
                        inner.outgoing_call.as_ref().filter(|(cid, _)| cid == channel_id).cloned();
                    if let Some(out) = outgoing {
                        if live && profile.user_id > env.sender_id {
                            // Встречный звонок: сторона с большим user_id уступает и
                            // присоединяется к предложению собеседника.
                            inner.outgoing_call = None;
                            if inner.joined_call.as_ref() == Some(&out) {
                                inner.joined_call = None;
                            }
                            inner.active_calls.insert(channel_id.to_string(), offer.clone());
                            OfferOutcome::GlareJoin(offer)
                        } else {
                            // Меньший user_id остаётся хостом своего вызова; при !live-повторе
                            // не трогаем живой исходящий звонок без уведомления UI.
                            OfferOutcome::Ignore
                        }
                    } else if !live
                        && inner.active_calls.get(channel_id).is_some_and(|c| c.call_id == call_id)
                    {
                        OfferOutcome::Ignore
                    } else {
                        inner.active_calls.insert(channel_id.to_string(), offer.clone());
                        if live { OfferOutcome::Incoming(offer) } else { OfferOutcome::Ignore }
                    }
                };
                match outcome {
                    OfferOutcome::Ignore => {}
                    OfferOutcome::Incoming(offer) => {
                        let hook = self.on_incoming_call.lock().unwrap().clone();
                        if let Some(hook) = hook {
                            hook();
                        }
                        self.emit(ChannelEventMsg::CallIncoming(offer));
                    }
                    OfferOutcome::GlareJoin(offer) => {
                        self.emit(ChannelEventMsg::CallGlareJoin(offer));
                    }
                }
            }
            ChannelPayload::CallHostSwitch { call_id, host_invite } => {
                let should_emit = {
                    let mut inner = self.inner.lock().unwrap();
                    prune_expired_calls(&mut inner, now_ms());
                    let profile = inner.profile.get();
                    if env.device_id == profile.device_id {
                        false
                    } else if let Some(active) =
                        inner.active_calls.get_mut(channel_id).filter(|c| c.call_id == call_id)
                    {
                        let changed = active.host_invite != host_invite;
                        if changed {
                            active.host_invite = host_invite.clone();
                        }
                        live && changed
                    } else {
                        false
                    }
                };
                if should_emit {
                    self.emit(ChannelEventMsg::CallHostSwitch(HostSwitchEvent {
                        channel_id: channel_id.to_string(),
                        call_id,
                        host_invite,
                    }));
                }
            }
            ChannelPayload::CallAnswered { call_id } => {
                let answered_elsewhere = {
                    let mut inner = self.inner.lock().unwrap();
                    prune_expired_calls(&mut inner, now_ms());
                    let profile = inner.profile.get();
                    if let Some(active) =
                        inner.active_calls.get_mut(channel_id).filter(|c| c.call_id == call_id)
                    {
                        active.answered = true;
                    }
                    if inner
                        .outgoing_call
                        .as_ref()
                        .is_some_and(|(cid, id)| cid == channel_id && *id == call_id)
                    {
                        inner.outgoing_call = None;
                    }
                    env.sender_id == profile.user_id && env.device_id != profile.device_id
                };
                if answered_elsewhere {
                    self.emit(ChannelEventMsg::CallAnsweredElsewhere(CallEndedEvent {
                        channel_id: channel_id.to_string(),
                        call_id,
                        reason: "отвечено с другого устройства".into(),
                    }));
                }
            }
            ChannelPayload::CallDecline { call_id } => {
                let cleared = {
                    let mut inner = self.inner.lock().unwrap();
                    prune_expired_calls(&mut inner, now_ms());
                    let profile = inner.profile.get();
                    if env.device_id == profile.device_id {
                        false
                    } else {
                        let removed_active = if inner
                            .active_calls
                            .get(channel_id)
                            .is_some_and(|c| c.call_id == call_id)
                        {
                            inner.active_calls.remove(channel_id);
                            true
                        } else {
                            false
                        };
                        let removed_outgoing = if inner
                            .outgoing_call
                            .as_ref()
                            .is_some_and(|(cid, id)| cid == channel_id && *id == call_id)
                        {
                            inner.outgoing_call = None;
                            true
                        } else {
                            false
                        };
                        let removed_joined = if inner
                            .joined_call
                            .as_ref()
                            .is_some_and(|(cid, id)| cid == channel_id && *id == call_id)
                        {
                            inner.joined_call = None;
                            true
                        } else {
                            false
                        };
                        removed_active || removed_outgoing || removed_joined
                    }
                };
                if cleared {
                    self.emit(ChannelEventMsg::CallEnded(CallEndedEvent {
                        channel_id: channel_id.to_string(),
                        call_id,
                        reason: "собеседник отклонил звонок".into(),
                    }));
                }
            }
            ChannelPayload::CallEnd { call_id } => {
                let cleared = {
                    let mut inner = self.inner.lock().unwrap();
                    prune_expired_calls(&mut inner, now_ms());
                    let removed_active =
                        if inner.active_calls.get(channel_id).is_some_and(|c| c.call_id == call_id)
                        {
                            inner.active_calls.remove(channel_id);
                            true
                        } else {
                            false
                        };
                    let removed_outgoing = if inner
                        .outgoing_call
                        .as_ref()
                        .is_some_and(|(cid, id)| cid == channel_id && *id == call_id)
                    {
                        inner.outgoing_call = None;
                        true
                    } else {
                        false
                    };
                    let removed_joined = if inner
                        .joined_call
                        .as_ref()
                        .is_some_and(|(cid, id)| cid == channel_id && *id == call_id)
                    {
                        inner.joined_call = None;
                        true
                    } else {
                        false
                    };
                    removed_active || removed_outgoing || removed_joined
                };
                if cleared {
                    self.emit(ChannelEventMsg::CallEnded(CallEndedEvent {
                        channel_id: channel_id.to_string(),
                        call_id,
                        reason: "звонок завершён".into(),
                    }));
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
    // Сначала подписываемся и ждём Open, чтобы не потерять сообщения между
    // загрузкой истории и открытием потока (и повторять catch-up на переподключениях).
    let mut rx = subscribe_channel(&mgr.mailbox, &secret);
    while let Some(event) = rx.recv().await {
        match event {
            ChannelEvent::Open => {
                sync_channel_catchup(&mgr, &channel_id, &secret).await;
            }
            ChannelEvent::Envelope(env) => {
                mgr.apply_envelope(&channel_id, env, true).await;
            }
        }
    }
}

async fn sync_channel_catchup(mgr: &Arc<ChannelManager>, channel_id: &str, secret: &ChannelSecret) {
    if let Ok(recent) = recent_envelopes(&mgr.mailbox, secret, RECENT_WINDOW).await {
        for env in recent {
            mgr.apply_envelope(channel_id, env, false).await;
        }
    }

    let sync_req = {
        let inner = mgr.inner.lock().unwrap();
        let Some(ch) = inner.channels.iter().find(|c| c.id == channel_id) else {
            return;
        };
        if ch.last_sync_ms > 0 || ch.needs_sync {
            let since_ms = if ch.needs_sync { 0 } else { ch.last_sync_ms };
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
        let mailbox = mgr.mailbox.clone();
        let secret = secret.clone();
        tokio::spawn(async move {
            let _ = publish_envelope(&mailbox, &secret, &req).await;
        });
    }
}

async fn ack_batch_loop(mgr: Arc<ChannelManager>) {
    let mut tick = tokio::time::interval(ACK_FLUSH_INTERVAL);
    loop {
        tick.tick().await;
        let pending: Vec<(ChannelSecret, ChannelEnvelope)> = {
            let mut inner = mgr.inner.lock().unwrap();
            prune_expired_calls(&mut inner, now_ms());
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

fn prune_expired_calls(inner: &mut InnerState, now: u64) {
    let outgoing = inner.outgoing_call.as_ref().map(|(cid, id)| (cid.as_str(), *id));
    let joined = inner.joined_call.as_ref().map(|(cid, id)| (cid.as_str(), *id));
    let mut clear_outgoing = false;
    let mut clear_joined = false;
    inner.active_calls.retain(|cid, call| {
        let keep = call.answered || now.saturating_sub(call.started_ms) <= ACTIVE_CALL_TTL_MS;
        if !keep {
            if outgoing == Some((cid.as_str(), call.call_id)) {
                clear_outgoing = true;
            }
            if joined == Some((cid.as_str(), call.call_id)) {
                clear_joined = true;
            }
        }
        keep
    });
    if clear_outgoing {
        inner.outgoing_call = None;
    }
    if clear_joined {
        inner.joined_call = None;
    }
}

fn summary_from(inner: &InnerState, ch: &StoredChannel) -> ChannelSummary {
    let last = inner.messages.get(&ch.id).and_then(|list| list.last());
    ChannelSummary {
        id: ch.id.clone(),
        name: ch.name.clone(),
        unread: ch.unread,
        last_text: last.map(|m| m.text.clone()),
        last_time_ms: last.map(|m| m.time_ms),
        active_call: inner.active_calls.get(&ch.id).cloned(),
    }
}

fn trim_seen_locked(
    seen: &mut HashSet<u64>,
    order: &mut VecDeque<u64>,
    keep_list: &[StoredMessage],
) {
    if seen.len() <= MAX_SEEN_IDS {
        return;
    }
    let mut checked = 0usize;
    let limit = order.len();
    while seen.len() > MAX_SEEN_IDS && checked < limit {
        let Some(id) = order.pop_front() else { break };
        checked += 1;
        if keep_list.iter().any(|m| m.id == id) {
            order.push_back(id);
        } else {
            seen.remove(&id);
        }
    }
}

fn push_message_locked(
    inner: &mut InnerState,
    channel_id: &str,
    msg: StoredMessage,
    increment_unread: bool,
) -> anyhow::Result<bool> {
    let Some(ch_idx) = inner.channels.iter().position(|c| c.id == channel_id) else {
        return Ok(false);
    };
    if inner.seen_ids.get(channel_id).is_some_and(|s| s.contains(&msg.id)) {
        return Ok(false);
    }

    let existing = inner.messages.get(channel_id).map(Vec::as_slice).unwrap_or(&[]);
    let skip = (existing.len() + 1).saturating_sub(MAX_MEMORY_MESSAGES);
    let bytes = serialize_messages_jsonl(existing[skip..].iter().chain(std::iter::once(&msg)))?;
    crate::storage::write_private_atomic(&messages_file(&inner.data_dir, channel_id), &bytes)?;

    let prev_sync = inner.channels[ch_idx].last_sync_ms;
    let prev_unread = inner.channels[ch_idx].unread;
    inner.channels[ch_idx].last_sync_ms = prev_sync.max(msg.time_ms);
    if increment_unread {
        inner.channels[ch_idx].unread = prev_unread.saturating_add(1);
    }
    if let Err(e) = save_channels(&inner.data_dir, &inner.channels) {
        inner.channels[ch_idx].last_sync_ms = prev_sync;
        inner.channels[ch_idx].unread = prev_unread;
        return Err(e);
    }

    let msg_id = msg.id;
    let list = inner.messages.entry(channel_id.to_string()).or_default();
    list.push(msg);
    if list.len() > MAX_MEMORY_MESSAGES {
        let excess = list.len() - MAX_MEMORY_MESSAGES;
        list.drain(..excess);
    }
    let seen = inner.seen_ids.entry(channel_id.to_string()).or_default();
    let order = inner.seen_order.entry(channel_id.to_string()).or_default();
    if seen.insert(msg_id) {
        order.push_back(msg_id);
    }
    trim_seen_locked(seen, order, list);
    Ok(true)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeliveredMessageView<'a> {
    id: u64,
    channel_id: &'a str,
    sender_id: &'a str,
    device_id: &'a str,
    sender_name: &'a str,
    device_label: &'a str,
    time_ms: u64,
    text: &'a str,
    status: &'static str,
}

fn mark_delivered_locked(inner: &mut InnerState, channel_id: &str, ids: &[u64]) -> Vec<u64> {
    let id_set: HashSet<u64> = ids.iter().copied().collect();
    let Some(list) = inner.messages.get_mut(channel_id) else {
        return Vec::new();
    };
    let mut changed = Vec::new();
    for msg in list.iter() {
        if id_set.contains(&msg.id) && msg.status != "delivered" {
            changed.push(msg.id);
        }
    }
    if changed.is_empty() {
        return changed;
    }

    let mut bytes = Vec::with_capacity(list.len() * 160);
    for msg in list.iter() {
        let serialized = if id_set.contains(&msg.id) && msg.status != "delivered" {
            serde_json::to_writer(
                &mut bytes,
                &DeliveredMessageView {
                    id: msg.id,
                    channel_id: &msg.channel_id,
                    sender_id: &msg.sender_id,
                    device_id: &msg.device_id,
                    sender_name: &msg.sender_name,
                    device_label: &msg.device_label,
                    time_ms: msg.time_ms,
                    text: &msg.text,
                    status: "delivered",
                },
            )
        } else {
            serde_json::to_writer(&mut bytes, msg)
        };
        if let Err(e) = serialized {
            warn!("не удалось сериализовать квитанции канала {channel_id}: {e:#}");
            return Vec::new();
        }
        bytes.push(b'\n');
    }

    if let Err(e) =
        crate::storage::write_private_atomic(&messages_file(&inner.data_dir, channel_id), &bytes)
    {
        warn!("не удалось сохранить квитанции канала {channel_id}: {e:#}");
        return Vec::new();
    }

    for msg in list.iter_mut() {
        if id_set.contains(&msg.id) && msg.status != "delivered" {
            msg.status = "delivered".to_string();
        }
    }
    changed
}

fn merge_sync_batch_locked(
    inner: &mut InnerState,
    channel_id: &str,
    messages: Vec<SyncMessage>,
) -> usize {
    let Some(ch_idx) = inner.channels.iter().position(|c| c.id == channel_id) else {
        return 0;
    };
    let had_needs_sync = inner.channels[ch_idx].needs_sync;
    let existing_seen = inner.seen_ids.get(channel_id);
    let mut batch_seen = HashSet::new();
    let mut pending = Vec::new();
    let mut max_time = 0u64;

    for m in messages {
        if existing_seen.is_some_and(|s| s.contains(&m.id)) || !batch_seen.insert(m.id) {
            continue;
        }
        max_time = max_time.max(m.time_ms);
        pending.push(StoredMessage {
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
    }

    if pending.is_empty() {
        if had_needs_sync {
            inner.channels[ch_idx].needs_sync = false;
            if let Err(e) = save_channels(&inner.data_dir, &inner.channels) {
                inner.channels[ch_idx].needs_sync = true;
                warn!("не удалось обновить флаг синхронизации канала {channel_id}: {e:#}");
            }
        }
        return 0;
    }

    let existing = inner.messages.get(channel_id).map(Vec::as_slice).unwrap_or(&[]);
    let mut merged: Vec<&StoredMessage> = existing.iter().chain(pending.iter()).collect();
    merged.sort_by_key(|m| (m.time_ms, m.id));
    let skip = merged.len().saturating_sub(MAX_MEMORY_MESSAGES);
    let bytes = match serialize_messages_jsonl(merged[skip..].iter().copied()) {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!("не удалось сериализовать синхронизацию канала {channel_id}: {e:#}");
            return 0;
        }
    };
    if let Err(e) =
        crate::storage::write_private_atomic(&messages_file(&inner.data_dir, channel_id), &bytes)
    {
        warn!("не удалось сохранить синхронизацию канала {channel_id}: {e:#}");
        return 0;
    }

    let prev_sync = inner.channels[ch_idx].last_sync_ms;
    inner.channels[ch_idx].last_sync_ms = prev_sync.max(max_time);
    inner.channels[ch_idx].needs_sync = false;
    if let Err(e) = save_channels(&inner.data_dir, &inner.channels) {
        inner.channels[ch_idx].last_sync_ms = prev_sync;
        inner.channels[ch_idx].needs_sync = had_needs_sync;
        warn!("не удалось сохранить список каналов при синхронизации {channel_id}: {e:#}");
        return 0;
    }

    pending.sort_by_key(|m| (m.time_ms, m.id));
    let added = pending.len();
    let new_ids: Vec<u64> = pending.iter().map(|m| m.id).collect();
    let list = inner.messages.entry(channel_id.to_string()).or_default();
    list.extend(pending);
    list.sort_by_key(|m| (m.time_ms, m.id));
    if list.len() > MAX_MEMORY_MESSAGES {
        let excess = list.len() - MAX_MEMORY_MESSAGES;
        list.drain(..excess);
    }
    let seen = inner.seen_ids.entry(channel_id.to_string()).or_default();
    let order = inner.seen_order.entry(channel_id.to_string()).or_default();
    for id in new_ids {
        if seen.insert(id) {
            order.push_back(id);
        }
    }
    trim_seen_locked(seen, order, list);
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
    let data = serde_json::to_vec_pretty(channels)?;
    crate::storage::write_private_atomic(&channels_file(data_dir), &data)
        .context("не удалось сохранить список каналов")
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

fn serialize_messages_jsonl<'a>(
    msgs: impl Iterator<Item = &'a StoredMessage>,
) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    for m in msgs {
        serde_json::to_writer(&mut out, m)?;
        out.push(b'\n');
    }
    Ok(out)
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

async fn run_blocking<T: Send + 'static>(
    f: impl FnOnce() -> CmdResult<T> + Send + 'static,
) -> CmdResult<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(err)?
}

async fn replace_host(state: &AppState, server: HostedServer) {
    let mut slot = state.host.lock().await;
    if let Some(prev) = slot.take() {
        prev.stop().await;
    }
    *slot = Some(server);
}

async fn publish_call_end_best_effort(mgr: &ChannelManager, channel_id: &str, call_id: u64) {
    let Ok((secret, _)) = mgr.channel_secret_and_name(channel_id) else { return };
    let profile = mgr.profile();
    let env = ChannelEnvelope::new(
        profile.user_id,
        profile.device_id,
        profile.name,
        profile.device_label,
        now_ms(),
        ChannelPayload::CallEnd { call_id },
    );
    let _ = tokio::time::timeout(
        BEST_EFFORT_PUBLISH_TIMEOUT,
        publish_envelope(&mgr.mailbox, &secret, &env),
    )
    .await;
}

// ---------------------------------------------------------------------------
// Tauri-команды
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_profile(mgr: State<'_, Arc<ChannelManager>>) -> Profile {
    mgr.profile()
}

#[tauri::command]
pub async fn update_profile(
    mgr: State<'_, Arc<ChannelManager>>,
    name: Option<String>,
    simple_mode: Option<bool>,
    background_enabled: Option<bool>,
) -> CmdResult<Profile> {
    let mgr = Arc::clone(&*mgr);
    run_blocking(move || mgr.update_profile(name, simple_mode, background_enabled).map_err(err))
        .await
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
pub async fn mark_channel_read(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
) -> CmdResult<()> {
    let mgr = Arc::clone(&*mgr);
    run_blocking(move || mgr.mark_read(&channel_id).map_err(err)).await
}

#[tauri::command]
pub async fn create_channel(
    mgr: State<'_, Arc<ChannelManager>>,
    name: String,
    simple_mode: Option<bool>,
) -> CmdResult<ChannelInvitePayload> {
    let mgr = Arc::clone(&*mgr);
    let simple = simple_mode.unwrap_or(false);
    run_blocking(move || mgr.create_channel(&name, simple).map_err(err)).await
}

#[tauri::command]
pub async fn channel_invite(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    simple: bool,
) -> CmdResult<ChannelInvitePayload> {
    let mgr = Arc::clone(&*mgr);
    run_blocking(move || mgr.channel_invite(&channel_id, simple).map_err(err)).await
}

#[tauri::command]
pub async fn device_sync_invite(
    mgr: State<'_, Arc<ChannelManager>>,
) -> CmdResult<DeviceSyncPayload> {
    let mgr = Arc::clone(&*mgr);
    run_blocking(move || mgr.device_sync_invite().map_err(err)).await
}

#[tauri::command]
pub async fn join_channel_invite(
    mgr: State<'_, Arc<ChannelManager>>,
    code: String,
) -> CmdResult<JoinChannelResult> {
    let mgr = Arc::clone(&*mgr);
    run_blocking(move || mgr.join_channel_invite(&code).map_err(err)).await
}

#[tauri::command]
pub async fn apply_device_sync(
    mgr: State<'_, Arc<ChannelManager>>,
    code: String,
) -> CmdResult<ApplySyncResult> {
    let mgr = Arc::clone(&*mgr);
    run_blocking(move || mgr.apply_device_sync(&code).map_err(err)).await
}

#[tauri::command]
pub async fn delete_channel(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
) -> CmdResult<()> {
    let mgr = Arc::clone(&*mgr);
    run_blocking(move || mgr.delete_channel(&channel_id).map_err(err)).await
}

#[tauri::command]
pub async fn send_channel_message(
    mgr: State<'_, Arc<ChannelManager>>,
    channel_id: String,
    text: String,
) -> CmdResult<StoredMessage> {
    let (secret, env, stored) = mgr.prepare_message(&channel_id, &text).map_err(err)?;
    publish_envelope(&mgr.mailbox, &secret, &env).await.map_err(err)?;
    let mgr = Arc::clone(&*mgr);
    let stored_for_commit = stored.clone();
    run_blocking(move || mgr.commit_sent_message(&channel_id, stored_for_commit).map_err(err))
        .await?;
    Ok(stored)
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

    // Ждём до 1.8 с определения внешнего адреса/типа NAT (STUN/UPnP) по watch-каналу.
    let internet = server.wait_internet_ready(Duration::from_millis(1800)).await;
    let local_addr = server.local_address();
    replace_host(&state, server).await;
    state.begin_direct_tx_override();

    let call_id = random_call_id();
    let profile = mgr.profile();
    let caller_name =
        if profile.name.is_empty() { "Звонок".to_string() } else { profile.name };
    let on_wifi = on_wifi.unwrap_or(!cfg!(mobile));
    let started_ms = now_ms();

    mgr.set_active_call(ActiveChannelCall {
        call_id,
        channel_id: channel_id.clone(),
        channel_name: channel_name.clone(),
        video,
        host_invite: host_invite.clone(),
        caller_id: profile.user_id.clone(),
        caller_name: caller_name.clone(),
        symmetric_nat: internet.symmetric,
        on_wifi,
        started_ms,
        answered: false,
    });
    mgr.set_outgoing_call(channel_id.clone(), call_id);
    mgr.set_joined_call(channel_id.clone(), call_id);

    let offer = ChannelEnvelope::new(
        profile.user_id,
        profile.device_id,
        caller_name.clone(),
        profile.device_label,
        started_ms,
        ChannelPayload::CallOffer {
            call_id,
            video,
            host_invite,
            symmetric_nat: internet.symmetric,
            on_wifi,
        },
    );
    if let Err(e) = publish_envelope(&mgr.mailbox, &secret, &offer).await {
        mgr.clear_active_call(&channel_id, Some(call_id));
        crate::shutdown(&app).await;
        return Err(err(e));
    }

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
            publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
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
    let mut offer = mgr.active_call(&channel_id).filter(|c| c.call_id == call_id);
    // При холодном старте с уведомления подписка могла ещё не загрузить историю.
    if offer.is_none() {
        if let Ok(recent) = recent_envelopes(&mgr.mailbox, &secret, RECENT_WINDOW).await {
            for env in recent {
                mgr.apply_envelope(&channel_id, env, false).await;
            }
        }
        offer = mgr.active_call(&channel_id).filter(|c| c.call_id == call_id);
    }
    let offer = offer.ok_or_else(|| "звонок уже завершён".to_string())?;

    crate::shutdown(&app).await;
    state.begin_direct_tx_override();
    mgr.mark_call_answered(&channel_id, call_id);
    mgr.set_joined_call(channel_id.clone(), call_id);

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
        let data_dir = match tauri::Manager::path(&app).app_data_dir() {
            Ok(dir) => dir,
            Err(e) => {
                publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
                mgr.clear_active_call(&channel_id, Some(call_id));
                crate::shutdown(&app).await;
                return Err(err(e));
            }
        };
        let (server, new_invite) =
            match HostedServer::start_ephemeral(channel_name.clone(), data_dir).await {
                Ok(started) => started,
                Err(e) => {
                    publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
                    mgr.clear_active_call(&channel_id, Some(call_id));
                    crate::shutdown(&app).await;
                    return Err(err(e));
                }
            };
        let local_addr = server.local_address();
        replace_host(&state, server).await;

        let switch_env = ChannelEnvelope::new(
            profile.user_id,
            profile.device_id,
            my_name.clone(),
            profile.device_label,
            now_ms(),
            ChannelPayload::CallHostSwitch { call_id, host_invite: new_invite },
        );
        if let Err(e) = publish_envelope(&mgr.mailbox, &secret, &switch_env).await {
            publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
            mgr.clear_active_call(&channel_id, Some(call_id));
            crate::shutdown(&app).await;
            return Err(err(e));
        }

        match connect_call_params(&app, &state, local_addr, my_name, input, output).await {
            Ok(joined) => Ok(ChannelCallStarted {
                call_id,
                channel_id,
                channel_name,
                video,
                hosting: true,
                joined,
            }),
            Err(msg) => {
                publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
                mgr.clear_active_call(&channel_id, Some(call_id));
                crate::shutdown(&app).await;
                Err(msg)
            }
        }
    } else {
        match connect_call_params(&app, &state, offer.host_invite, my_name, input, output).await {
            Ok(joined) => Ok(ChannelCallStarted {
                call_id,
                channel_id,
                channel_name,
                video,
                hosting: false,
                joined,
            }),
            Err(msg) => {
                publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
                mgr.clear_active_call(&channel_id, Some(call_id));
                crate::shutdown(&app).await;
                Err(msg)
            }
        }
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
    mgr.set_joined_call(channel_id.clone(), call_id);
    crate::shutdown(&app).await;
    state.begin_direct_tx_override();
    let profile = mgr.profile();
    let my_name =
        if profile.name.is_empty() { "Участник".to_string() } else { profile.name };
    match connect_call_params(&app, &state, host_invite, my_name, input, output).await {
        Ok(joined) => Ok(joined),
        Err(msg) => {
            publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
            mgr.clear_active_call(&channel_id, Some(call_id));
            crate::shutdown(&app).await;
            Err(msg)
        }
    }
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
    publish_call_end_best_effort(&mgr, &channel_id, call_id).await;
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
    if let Some(test) = test {
        let _ = tauri::async_runtime::spawn_blocking(move || drop(test)).await;
    }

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

    async fn failing_http_mailbox() -> Mailbox {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                let resp = b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, resp).await;
            }
        });
        Mailbox::Ntfy { client: vwf_nat::http_client().unwrap(), base: format!("http://{addr}") }
    }

    fn write_profile(dir: &Path, user_id: &str, device_id: &str, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let profile = Profile {
            user_id: user_id.into(),
            device_id: device_id.into(),
            name: name.into(),
            simple_mode: false,
            background_enabled: true,
            device_label: "тест".into(),
        };
        std::fs::write(dir.join("profile.json"), serde_json::to_vec_pretty(&profile).unwrap())
            .unwrap();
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

        // Иван создаёт чат с включённым простым режимом, мама входит по приглашению.
        let created = ivan.create_channel("Мама", true).unwrap();
        assert!(created.qr_svg.starts_with("<svg "));
        let presence: serde_json::Value =
            serde_json::from_str(&ivan.presence_config_json().unwrap()).unwrap();
        assert_eq!(presence["deviceId"], ivan.profile().device_id);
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

    #[tokio::test]
    async fn call_host_switch_ignores_own_device_echo() {
        let dir = temp_dir("host-switch-echo");
        let mgr = Arc::new(ChannelManager::new(dir.clone(), Mailbox::memory()));
        let events = Arc::new(Mutex::new(Vec::<ChannelEventMsg>::new()));
        let sink_events = Arc::clone(&events);
        mgr.set_event_sink(move |event| {
            sink_events.lock().unwrap().push(event);
        });

        let created = mgr.create_channel("Мама", false).unwrap();
        let ch_id = created.channel.id;
        let profile = mgr.profile();
        mgr.set_active_call(ActiveChannelCall {
            call_id: 77,
            channel_id: ch_id.clone(),
            channel_name: "Мама".into(),
            video: false,
            host_invite: "poi-original".into(),
            caller_id: "u-remote".into(),
            caller_name: "Мама".into(),
            symmetric_nat: true,
            on_wifi: false,
            started_ms: now_ms(),
            answered: true,
        });

        let env = ChannelEnvelope::new(
            profile.user_id,
            profile.device_id,
            "Иван",
            "с ПК",
            now_ms(),
            ChannelPayload::CallHostSwitch { call_id: 77, host_invite: "poi-self-echo".into() },
        );
        mgr.apply_envelope(&ch_id, env, true).await;

        assert!(
            !events.lock().unwrap().iter().any(|e| matches!(e, ChannelEventMsg::CallHostSwitch(_))),
            "CallHostSwitch от собственного устройства не должен вызывать событие переключения"
        );
        assert_eq!(mgr.active_call(&ch_id).unwrap().host_invite, "poi-original");

        // Повторная доставка (!live) обновляет адрес хоста, но не переподключает живой звонок.
        let replay = ChannelEnvelope::new(
            "u-remote",
            "d-remote",
            "Мама",
            "с телефона",
            now_ms(),
            ChannelPayload::CallHostSwitch { call_id: 77, host_invite: "poi-replayed".into() },
        );
        mgr.apply_envelope(&ch_id, replay.clone(), false).await;
        assert!(
            events.lock().unwrap().is_empty(),
            "CallHostSwitch при !live-повторе не должен переизлучать событие"
        );
        assert_eq!(mgr.active_call(&ch_id).unwrap().host_invite, "poi-replayed");

        // Тот же самый host_invite, пришедший повторно live, также не переизлучается.
        mgr.apply_envelope(&ch_id, replay, true).await;
        assert!(
            events.lock().unwrap().is_empty(),
            "CallHostSwitch с неизменившимся host_invite не должен переизлучать событие"
        );

        // Новый live host_invite обновляет состояние и излучает событие один раз.
        let live_new = ChannelEnvelope::new(
            "u-remote",
            "d-remote",
            "Мама",
            "с телефона",
            now_ms(),
            ChannelPayload::CallHostSwitch { call_id: 77, host_invite: "poi-live-new".into() },
        );
        mgr.apply_envelope(&ch_id, live_new, true).await;
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            match &ev[0] {
                ChannelEventMsg::CallHostSwitch(sw) => assert_eq!(sw.host_invite, "poi-live-new"),
                other => panic!("ожидалось CallHostSwitch, получено {other:?}"),
            }
        }
        assert_eq!(mgr.active_call(&ch_id).unwrap().host_invite, "poi-live-new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn own_text_echo_stores_sent_status_until_ack() {
        let dir = temp_dir("own-text-echo");
        let mgr = Arc::new(ChannelManager::new(dir.clone(), Mailbox::memory()));
        let created = mgr.create_channel("Мама", false).unwrap();
        let ch_id = created.channel.id;
        let profile = mgr.profile();

        let env = ChannelEnvelope::new(
            profile.user_id,
            profile.device_id,
            "Иван",
            "с ПК",
            now_ms(),
            ChannelPayload::Text {
                text: "Эхо собственного сообщения".into()
            },
        );
        mgr.apply_envelope(&ch_id, env, true).await;

        let msgs = mgr.messages(&ch_id);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].status, "sent", "собственное эхо не должно помечаться как delivered");
        assert_eq!(mgr.list_summaries()[0].unread, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn own_user_call_offer_does_not_ring_second_device() {
        let dir = temp_dir("own-user-offer");
        let mgr = Arc::new(ChannelManager::new(dir.clone(), Mailbox::memory()));
        let events = Arc::new(Mutex::new(Vec::<ChannelEventMsg>::new()));
        let sink_events = Arc::clone(&events);
        mgr.set_event_sink(move |event| {
            sink_events.lock().unwrap().push(event);
        });

        let created = mgr.create_channel("Мама", false).unwrap();
        let ch_id = created.channel.id;
        let profile = mgr.profile();

        let env = ChannelEnvelope::new(
            profile.user_id,
            "d-other-device",
            "Иван",
            "с телефона",
            now_ms(),
            ChannelPayload::CallOffer {
                call_id: 88,
                video: true,
                host_invite: "poi-other".into(),
                symmetric_nat: false,
                on_wifi: true,
            },
        );
        mgr.apply_envelope(&ch_id, env, true).await;

        assert!(
            !events.lock().unwrap().iter().any(|e| matches!(e, ChannelEventMsg::CallIncoming(_))),
            "CallOffer от того же user_id с другого устройства не должен звонить"
        );
        assert!(mgr.active_call(&ch_id).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_message_failure_does_not_persist_or_advance_last_sync() {
        let dir = temp_dir("send-fail");
        let mailbox = failing_http_mailbox().await;
        let mgr = Arc::new(ChannelManager::new(dir.clone(), mailbox));
        let created = mgr.create_channel("Мама", false).unwrap();
        let ch_id = created.channel.id;

        let res = mgr.send_message(&ch_id, "Не должно сохраниться").await;
        assert!(res.is_err(), "ожидалась ошибка публикации");
        assert!(mgr.messages(&ch_id).is_empty(), "история в памяти должна остаться пустой");

        let stored = load_channels(&dir);
        let ch = stored.iter().find(|c| c.id == ch_id).unwrap();
        assert_eq!(ch.last_sync_ms, 0, "last_sync_ms не должен сдвигаться при ошибке отправки");
        assert!(load_messages(&dir, &ch_id).is_empty(), "сообщение не должно попасть на диск");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_group_channel_loads_cleanly_as_direct() {
        let dir = temp_dir("legacy-group");
        std::fs::create_dir_all(&dir).unwrap();
        let secret = ChannelSecret::generate();
        let id = secret.channel_id();
        let legacy_json = serde_json::json!([{
            "id": id,
            "name": "Семейная группа",
            "secret": secret,
            "group": true,
            "unread": 2,
            "lastSyncMs": 12345,
            "createdMs": 12300
        }]);
        std::fs::write(channels_file(&dir), serde_json::to_vec_pretty(&legacy_json).unwrap())
            .unwrap();

        let mgr = ChannelManager::new(dir.clone(), Mailbox::memory());
        let list = mgr.list_summaries();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
        assert_eq!(list[0].name, "Семейная группа");
        assert_eq!(list[0].unread, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn glare_tie_breaker_emits_glare_join_only_for_higher_user_id() {
        let mailbox = Mailbox::memory();
        let dir_low = temp_dir("glare-low");
        let dir_high = temp_dir("glare-high");
        write_profile(&dir_low, "u-aaa", "d-low", "Алексей");
        write_profile(&dir_high, "u-bbb", "d-high", "Борис");

        let low = Arc::new(ChannelManager::new(dir_low.clone(), mailbox.clone()));
        let high = Arc::new(ChannelManager::new(dir_high.clone(), mailbox));

        let low_events = Arc::new(Mutex::new(Vec::<ChannelEventMsg>::new()));
        let high_events = Arc::new(Mutex::new(Vec::<ChannelEventMsg>::new()));
        let low_sink = Arc::clone(&low_events);
        let high_sink = Arc::clone(&high_events);
        low.set_event_sink(move |e| low_sink.lock().unwrap().push(e));
        high.set_event_sink(move |e| high_sink.lock().unwrap().push(e));

        let created = low.create_channel("Борис", false).unwrap();
        let ch_id = created.channel.id;
        high.join_channel_invite(&created.invite_code).unwrap();

        let now = now_ms();
        low.set_active_call(ActiveChannelCall {
            call_id: 101,
            channel_id: ch_id.clone(),
            channel_name: "Борис".into(),
            video: false,
            host_invite: "poi-low".into(),
            caller_id: "u-aaa".into(),
            caller_name: "Алексей".into(),
            symmetric_nat: false,
            on_wifi: true,
            started_ms: now,
            answered: false,
        });
        low.set_outgoing_call(ch_id.clone(), 101);

        high.set_active_call(ActiveChannelCall {
            call_id: 202,
            channel_id: ch_id.clone(),
            channel_name: "Алексей".into(),
            video: true,
            host_invite: "poi-high".into(),
            caller_id: "u-bbb".into(),
            caller_name: "Борис".into(),
            symmetric_nat: false,
            on_wifi: true,
            started_ms: now,
            answered: false,
        });
        high.set_outgoing_call(ch_id.clone(), 202);

        let low_offer = ChannelEnvelope::new(
            "u-aaa",
            "d-low",
            "Алексей",
            "тест",
            now,
            ChannelPayload::CallOffer {
                call_id: 101,
                video: false,
                host_invite: "poi-low".into(),
                symmetric_nat: false,
                on_wifi: true,
            },
        );
        let high_offer = ChannelEnvelope::new(
            "u-bbb",
            "d-high",
            "Борис",
            "тест",
            now,
            ChannelPayload::CallOffer {
                call_id: 202,
                video: true,
                host_invite: "poi-high".into(),
                symmetric_nat: false,
                on_wifi: true,
            },
        );

        // Повтор (!live) не должен сбрасывать активный исходящий вызов без события в UI.
        high.apply_envelope(&ch_id, low_offer.clone(), false).await;
        assert!(high_events.lock().unwrap().is_empty());
        assert_eq!(high.active_call(&ch_id).unwrap().call_id, 202);
        assert_eq!(high.inner.lock().unwrap().outgoing_call, Some((ch_id.clone(), 202)));

        low.apply_envelope(&ch_id, high_offer, true).await;
        high.apply_envelope(&ch_id, low_offer, true).await;

        assert!(low_events.lock().unwrap().is_empty(), "меньший user_id должен остаться хостом");
        assert_eq!(low.active_call(&ch_id).unwrap().call_id, 101);

        let high_ev = high_events.lock().unwrap();
        assert_eq!(high_ev.len(), 1);
        match &high_ev[0] {
            ChannelEventMsg::CallGlareJoin(offer) => {
                assert_eq!(offer.call_id, 101);
                assert_eq!(offer.caller_id, "u-aaa");
                assert_eq!(offer.host_invite, "poi-low");
            }
            other => panic!("ожидалось CallGlareJoin, получено {other:?}"),
        }
        assert_eq!(high.active_call(&ch_id).unwrap().call_id, 101);

        let _ = std::fs::remove_dir_all(&dir_low);
        let _ = std::fs::remove_dir_all(&dir_high);
    }

    #[test]
    fn active_call_expires_after_ttl() {
        let dir = temp_dir("call-ttl");
        let mgr = Arc::new(ChannelManager::new(dir.clone(), Mailbox::memory()));
        let created = mgr.create_channel("Мама", false).unwrap();
        let ch_id = created.channel.id;
        mgr.set_active_call(ActiveChannelCall {
            call_id: 999,
            channel_id: ch_id.clone(),
            channel_name: "Мама".into(),
            video: false,
            host_invite: "poi-stale".into(),
            caller_id: "u-mom".into(),
            caller_name: "Мама".into(),
            symmetric_nat: false,
            on_wifi: true,
            started_ms: now_ms().saturating_sub(ACTIVE_CALL_TTL_MS + 5_000),
            answered: false,
        });

        assert!(
            mgr.active_call(&ch_id).is_none(),
            "устаревший неотвеченный звонок должен удаляться по TTL"
        );
        assert!(mgr.list_summaries()[0].active_call.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn end_active_calls_best_effort_skips_incoming_and_remote_device_calls() {
        let mailbox = Mailbox::memory();
        let dir = temp_dir("close-skips-foreign");
        write_profile(&dir, "u-ivan", "d-pc", "Иван");
        let mgr = Arc::new(ChannelManager::new(dir.clone(), mailbox.clone()));
        let ch_incoming = mgr.create_channel("Мама", false).unwrap();
        let ch_remote = mgr.create_channel("Брат", false).unwrap();
        let secret_incoming = mgr.channel_secret_and_name(&ch_incoming.channel.id).unwrap().0;
        let secret_remote = mgr.channel_secret_and_name(&ch_remote.channel.id).unwrap().0;
        let now = now_ms();

        // 1) Неотвеченный входящий CallOffer.
        mgr.apply_envelope(
            &ch_incoming.channel.id,
            ChannelEnvelope::new(
                "u-mom",
                "d-mom-phone",
                "Мама",
                "с телефона",
                now,
                ChannelPayload::CallOffer {
                    call_id: 1001,
                    video: true,
                    host_invite: "poi-mom".into(),
                    symmetric_nat: false,
                    on_wifi: true,
                },
            ),
            true,
        )
        .await;

        // 2) Входящий звонок, на который уже ответил телефон этого же пользователя.
        mgr.apply_envelope(
            &ch_remote.channel.id,
            ChannelEnvelope::new(
                "u-brother",
                "d-brother",
                "Брат",
                "с телефона",
                now,
                ChannelPayload::CallOffer {
                    call_id: 1002,
                    video: false,
                    host_invite: "poi-brother".into(),
                    symmetric_nat: false,
                    on_wifi: true,
                },
            ),
            true,
        )
        .await;
        mgr.apply_envelope(
            &ch_remote.channel.id,
            ChannelEnvelope::new(
                "u-ivan",
                "d-ivan-phone",
                "Иван",
                "с телефона",
                now,
                ChannelPayload::CallAnswered { call_id: 1002 },
            ),
            true,
        )
        .await;

        assert!(!mgr.active_call(&ch_incoming.channel.id).unwrap().answered);
        assert!(mgr.active_call(&ch_remote.channel.id).unwrap().answered);

        mgr.end_active_calls_best_effort().await;

        assert!(
            recent_envelopes(&mailbox, &secret_incoming, RECENT_WINDOW).await.unwrap().is_empty()
        );
        assert!(
            recent_envelopes(&mailbox, &secret_remote, RECENT_WINDOW).await.unwrap().is_empty()
        );
        assert_eq!(mgr.active_call(&ch_incoming.channel.id).unwrap().call_id, 1001);
        assert_eq!(mgr.active_call(&ch_remote.channel.id).unwrap().call_id, 1002);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn end_active_calls_best_effort_ends_only_owned_call() {
        let mailbox = Mailbox::memory();
        let dir = temp_dir("close-ends-owned");
        write_profile(&dir, "u-ivan", "d-pc", "Иван");
        let mgr = Arc::new(ChannelManager::new(dir.clone(), mailbox.clone()));
        let ch_incoming = mgr.create_channel("Мама", false).unwrap();
        let ch_owned = mgr.create_channel("Брат", false).unwrap();
        let secret_incoming = mgr.channel_secret_and_name(&ch_incoming.channel.id).unwrap().0;
        let secret_owned = mgr.channel_secret_and_name(&ch_owned.channel.id).unwrap().0;
        let now = now_ms();

        // Неотвеченный входящий звонок в другом чате не должен завершиться.
        mgr.apply_envelope(
            &ch_incoming.channel.id,
            ChannelEnvelope::new(
                "u-mom",
                "d-mom-phone",
                "Мама",
                "с телефона",
                now,
                ChannelPayload::CallOffer {
                    call_id: 2001,
                    video: false,
                    host_invite: "poi-mom".into(),
                    symmetric_nat: false,
                    on_wifi: true,
                },
            ),
            true,
        )
        .await;

        // Случай A: принятый на этом устройстве звонок (joined_call без outgoing_call).
        mgr.set_active_call(ActiveChannelCall {
            call_id: 2002,
            channel_id: ch_owned.channel.id.clone(),
            channel_name: "Брат".into(),
            video: true,
            host_invite: "poi-brother".into(),
            caller_id: "u-brother".into(),
            caller_name: "Брат".into(),
            symmetric_nat: false,
            on_wifi: true,
            started_ms: now,
            answered: true,
        });
        mgr.set_joined_call(ch_owned.channel.id.clone(), 2002);
        // Поздний clear_active_call от старого call_id не должен снимать новый звонок.
        mgr.clear_active_call(&ch_owned.channel.id, Some(9999));

        mgr.end_active_calls_best_effort().await;

        assert!(
            recent_envelopes(&mailbox, &secret_incoming, RECENT_WINDOW).await.unwrap().is_empty()
        );
        assert_eq!(mgr.active_call(&ch_incoming.channel.id).unwrap().call_id, 2001);
        assert!(mgr.active_call(&ch_owned.channel.id).is_none());
        let owned_envs = recent_envelopes(&mailbox, &secret_owned, RECENT_WINDOW).await.unwrap();
        assert_eq!(owned_envs.len(), 1);
        assert!(matches!(owned_envs[0].payload, ChannelPayload::CallEnd { call_id: 2002 }));

        // Случай B: исходящий звонок (outgoing_call + joined_call) — только один CallEnd.
        mgr.set_active_call(ActiveChannelCall {
            call_id: 2003,
            channel_id: ch_owned.channel.id.clone(),
            channel_name: "Брат".into(),
            video: false,
            host_invite: "poi-self".into(),
            caller_id: "u-ivan".into(),
            caller_name: "Иван".into(),
            symmetric_nat: false,
            on_wifi: true,
            started_ms: now,
            answered: false,
        });
        mgr.set_outgoing_call(ch_owned.channel.id.clone(), 2003);
        mgr.set_joined_call(ch_owned.channel.id.clone(), 2003);
        // Собеседник ответил — outgoing_call сброшен, но joined_call остаётся.
        mgr.apply_envelope(
            &ch_owned.channel.id,
            ChannelEnvelope::new(
                "u-brother",
                "d-brother",
                "Брат",
                "с ПК",
                now,
                ChannelPayload::CallAnswered { call_id: 2003 },
            ),
            true,
        )
        .await;
        assert!(mgr.inner.lock().unwrap().outgoing_call.is_none());

        mgr.end_active_calls_best_effort().await;

        let owned_envs = recent_envelopes(&mailbox, &secret_owned, RECENT_WINDOW).await.unwrap();
        let end_ids: Vec<u64> = owned_envs
            .iter()
            .filter_map(|e| match e.payload {
                ChannelPayload::CallEnd { call_id } => Some(call_id),
                _ => None,
            })
            .collect();
        assert_eq!(end_ids, vec![2002, 2003]);
        assert_eq!(mgr.active_call(&ch_incoming.channel.id).unwrap().call_id, 2001);
        assert!(
            recent_envelopes(&mailbox, &secret_incoming, RECENT_WINDOW).await.unwrap().is_empty()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Встреча хоста и гостя через почтовый ящик и пробивка NAT.
//!
//! 1. Каждый узнаёт у STUN-сервера свой внешний адрес.
//! 2. Гость кладёт в ящик «я тут: адрес такой-то», хост отвечает своим адресом.
//! 3. Хост несколько секунд шлёт гостю «пробивные» пакеты, а гость сразу
//!    стучится к хосту по QUIC. Свой роутер каждый «открывает» исходящими
//!    пакетами, а встречные пакеты чужой роутер принимает за ответы.
//!
//! Не сработает, если роутер «симметричный» (для каждого собеседника выдаёт
//! новый внешний порт) — такое бывает у мобильных операторов и части провайдеров.
//! Тогда нужен посредник: Tailscale или сервер на VPS.
//!
//! В помощь пробивке каждый заодно просит свой роутер пробросить порт по UPnP
//! (см. `upnp`) и сообщает и этот адрес. А гость пробует подключиться и к тому
//! адресу, откуда к нему на самом деле пришли «пробойники» хоста.

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

use crate::mailbox::{Mailbox, MailboxEvent};
use crate::socket::{NatSocket, PUNCH};
use crate::stun;
use crate::upnp::PortMapping;

const PUNCH_COUNT: u32 = 20;
const PUNCH_INTERVAL: Duration = Duration::from_millis(200);
/// Короче 3-секундного повтора гостя, чтобы повторный `Join` получал новый ответ.
const ANSWERED_TTL: Duration = Duration::from_secs(2);
/// Как часто хост обновляет внешний адрес. Заодно запрос к STUN не даёт
/// роутеру забыть открытый порт, пока никто не разговаривает.
const HOST_REFRESH: Duration = Duration::from_secs(25);
/// Как часто открытая комната напоминает о себе в ящике (`Alive`). Гости
/// узнают, открыта ли комната, читая ящик, — это не тратит их лимит сообщений
/// ntfy.sh, а хосту стоит не больше 4 сообщений в час.
const ALIVE_EVERY: Duration = Duration::from_secs(15 * 60);
/// Сколько гость верит последнему сигналу хоста: интервал `Alive` с запасом.
pub const ALIVE_WINDOW: Duration = Duration::from_secs(17 * 60);
/// Несколько гостей спросили «ты тут?» почти одновременно — хватит одного ответа.
const PONG_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// Срок проброса порта у хоста. Продлеваем вдвое чаще, а если роутер не ответил,
/// пробуем снова через `UPNP_RETRY`.
const HOST_UPNP_LEASE: Duration = Duration::from_secs(40 * 60);
const UPNP_RETRY: Duration = Duration::from_secs(5 * 60);
/// Гостю проброс нужен только на время входа: дальше соединение уже идёт.
const GUEST_UPNP_LEASE: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Signal {
    Join {
        id: u64,
        public: SocketAddr,
        local: Vec<SocketAddr>,
        /// Порт, проброшенный на роутере по UPnP. Старые версии поля не знают
        /// и не присылают.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mapped: Option<SocketAddr>,
    },
    Host {
        reply_to: u64,
        public: SocketAddr,
        local: Vec<SocketAddr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mapped: Option<SocketAddr>,
    },
    /// «Комната открыта?» — проверка из списка недавних, без пробивки NAT.
    Ping {
        id: u64,
    },
    Pong {
        reply_to: u64,
    },
    /// «Комната открыта» — хост повторяет раз в `ALIVE_EVERY`.
    Alive,
    /// «Комната закрыта» — хост закрыл её сам.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatInfo {
    pub public: SocketAddr,
    /// Разные STUN-серверы видят нас с разных портов — NAT «симметричный».
    pub symmetric: bool,
}

/// Узнаёт внешний адрес у двух STUN-серверов одновременно и заодно тип NAT.
pub async fn discover(socket: &NatSocket) -> anyhow::Result<NatInfo> {
    let mut pending: Vec<_> = stun::servers()
        .into_iter()
        .map(|server| {
            Box::pin(async move {
                let addr = tokio::time::timeout(Duration::from_millis(1500), resolve_v4(&server))
                    .await
                    .ok()??;
                match socket.stun(addr, Duration::from_millis(1500)).await {
                    Ok(public) => Some((addr, public)),
                    Err(e) => {
                        debug!("{e:#}");
                        None
                    }
                }
            })
        })
        .collect();
    let mut seen: Vec<(SocketAddr, SocketAddr)> = Vec::new();
    while !pending.is_empty() && seen.len() < 2 {
        let next = std::future::poll_fn(|cx| {
            for idx in 0..pending.len() {
                if let std::task::Poll::Ready(result) = pending[idx].as_mut().poll(cx) {
                    drop(pending.swap_remove(idx));
                    return std::task::Poll::Ready(result);
                }
            }
            std::task::Poll::Pending
        })
        .await;
        if let Some((addr, public)) = next
            && !seen.iter().any(|&(seen_addr, _)| seen_addr == addr)
        {
            seen.push((addr, public));
        }
    }
    let Some(&(_, public)) = seen.first() else {
        bail!(
            "не удалось узнать внешний адрес: STUN-серверы не отвечают \
             (нет интернета или исходящий UDP закрыт)"
        );
    };
    Ok(NatInfo { public, symmetric: seen.len() == 2 && seen[0].1 != seen[1].1 })
}

async fn resolve_v4(server: &str) -> Option<SocketAddr> {
    tokio::net::lookup_host(server).await.ok()?.find(SocketAddr::is_ipv4)
}

/// Адреса этого компьютера в локальных сетях — на случай, если гость окажется
/// в той же сети, что и хост.
fn local_addrs(port: u16) -> Vec<SocketAddr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.ip().is_ipv4() && !i.is_loopback() && !i.is_link_local())
        .map(|i| SocketAddr::new(i.ip(), port))
        .take(8)
        .collect()
}

/// Слабая ссылка освобождает порт сразу после завершения комнаты.
async fn punch(socket: std::sync::Weak<NatSocket>, to: Option<SocketAddr>) {
    let Some(to) = to else { return };
    for _ in 0..PUNCH_COUNT {
        let Some(socket) = socket.upgrade() else { return };
        socket.send_raw(to, PUNCH);
        drop(socket);
        tokio::time::sleep(PUNCH_INTERVAL).await;
    }
}

/// Интернет-ящику доверяем только глобальные IPv4. У локального тестового
/// транспорта оба конца привязаны к loopback, другие назначения ему запрещены.
fn reachable(addr: SocketAddr, loopback_only: bool) -> bool {
    let SocketAddr::V4(v4) = addr else { return false };
    v4.port() != 0
        && if loopback_only { v4.ip().is_loopback() } else { crate::upnp::is_public(*v4.ip()) }
}

// ---------------------------------------------------------------------------
// Хост
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct HostStatus {
    pub public: Option<SocketAddr>,
    /// Порт, проброшенный на роутере по UPnP.
    pub mapped: Option<SocketAddr>,
    pub symmetric: bool,
    /// Последняя ошибка (нет интернета, ящик недоступен…).
    pub error: Option<String>,
    /// Сколько раз гости стучались.
    pub guests: u32,
}

/// Работающая «встреча» на стороне хоста; останавливается при удалении.
pub struct HostRendezvous {
    status: Arc<Mutex<HostStatus>>,
    changes: watch::Receiver<()>,
    task: JoinHandle<()>,
    workers: JoinSet<()>,
    stop: Option<oneshot::Sender<()>>,
    closed: bool,
    mailbox: Mailbox,
    topic: String,
}

impl HostRendezvous {
    pub fn start(socket: Arc<NatSocket>, mailbox: Mailbox, topic: String) -> Self {
        let status = Arc::new(Mutex::new(HostStatus::default()));
        let port = socket.local_addr().map(|a| a.port()).unwrap_or_default();
        let (changed, updates) = watch::channel(());
        let changes = updates.clone();
        let (stop, stopped) = oneshot::channel();
        let mut workers = JoinSet::new();
        let loopback = mailbox.is_loopback_only();
        if !loopback {
            workers.spawn(host_upnp_loop(port, status.clone(), changed.clone()));
        }
        let bound = socket.local_addr();
        if !loopback || bound.is_ok_and(|addr| addr.ip().is_loopback()) {
            workers.spawn(host_discovery_loop(socket.clone(), status.clone(), changed, loopback));
        }
        let sub = mailbox.subscribe(&topic);
        let task = tokio::spawn(host_loop(
            socket,
            mailbox.clone(),
            topic.clone(),
            status.clone(),
            updates,
            sub,
            stopped,
        ));
        Self { status, changes, task, workers, mailbox, topic, stop: Some(stop), closed: false }
    }

    /// Ждём остановки публикаций, чтобы последним сигналом комнаты остался Closed.
    pub async fn shutdown(mut self) {
        self.workers.shutdown().await;
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = (&mut self.task).await;
        match tokio::time::timeout(
            Duration::from_secs(2),
            publish(&self.mailbox, &self.topic, Signal::Closed),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("не удалось сообщить о закрытии комнаты: {e:#}"),
            Err(_) => warn!("сервис обмена адресами не подтвердил закрытие комнаты вовремя"),
        }
        self.closed = true;
    }

    pub fn status(&self) -> HostStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn subscribe_changes(&self) -> watch::Receiver<()> {
        self.changes.clone()
    }
}

impl Drop for HostRendezvous {
    fn drop(&mut self) {
        self.task.abort();
        self.workers.abort_all();
        if !self.closed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let (mailbox, topic) = (self.mailbox.clone(), self.topic.clone());
            runtime.spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    publish(&mailbox, &topic, Signal::Closed),
                )
                .await;
            });
        }
    }
}

/// Медленный ответ STUN не задерживает чтение подписки.
async fn host_discovery_loop(
    socket: Arc<NatSocket>,
    status: Arc<Mutex<HostStatus>>,
    changed: watch::Sender<()>,
    loopback: bool,
) {
    let mut refresh = tokio::time::interval(HOST_REFRESH);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        refresh.tick().await;
        let info = discover(&socket).await.and_then(|info| {
            anyhow::ensure!(
                reachable(info.public, loopback),
                "STUN сообщил недоступный внешний адрес"
            );
            Ok(info)
        });
        let mut status = status.lock().unwrap();
        match info {
            Ok(info) => {
                if status.public != Some(info.public) {
                    info!("внешний адрес: {} (NAT симметричный: {})", info.public, info.symmetric);
                }
                status.public = Some(info.public);
                status.symmetric = info.symmetric;
                status.error = None;
            }
            Err(e) => {
                warn!("{e:#}");
                status.public = None;
                status.error = Some(format!("{e:#}"));
            }
        }
        changed.send_replace(());
    }
}

/// Держит проброшенный порт хоста, пока комната открыта для интернета.
async fn host_upnp_loop(port: u16, status: Arc<Mutex<HostStatus>>, changed: watch::Sender<()>) {
    let mut mapping: Option<PortMapping> = None;
    loop {
        if let Some(m) = &mut mapping {
            if let Err(e) = m.renew(HOST_UPNP_LEASE).await {
                warn!("не удалось продлить проброс порта: {e:#}");
                mapping = None;
                status.lock().unwrap().mapped = None;
                changed.send_replace(());
                continue;
            }
            status.lock().unwrap().mapped = Some(m.public);
            changed.send_replace(());
            tokio::time::sleep(HOST_UPNP_LEASE / 2).await;
            continue;
        }
        match PortMapping::open(port, HOST_UPNP_LEASE).await {
            Ok(m) => {
                info!("роутер пробросил порт: {}", m.public);
                status.lock().unwrap().mapped = Some(m.public);
                changed.send_replace(());
                mapping = Some(m);
                tokio::time::sleep(HOST_UPNP_LEASE / 2).await;
            }
            Err(e) => {
                debug!("UPnP: {e:#}");
                tokio::time::sleep(UPNP_RETRY).await;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ReplyKind {
    Alive,
    Pong,
    Join(u64),
}

/// Незавершённый Join занимает место в очереди, а кредит тратится только
/// после публикации. Поэтому ошибка освобождает место даже при одновременных входах.
struct ReplySchedule {
    next_credit: Instant,
    next_alive: Instant,
    sending_alive: bool,
}

impl ReplySchedule {
    fn new(now: Instant) -> Self {
        Self { next_credit: now, next_alive: now, sending_alive: false }
    }

    const REFILL: Duration = Duration::from_secs(20);
    const BURST: usize = 10;

    fn can_join(&self, now: Instant, pending: usize) -> bool {
        pending < Self::BURST
            && self.next_credit <= now + Self::REFILL * (Self::BURST - 1 - pending) as u32
    }

    fn completed(&mut self, reply: ReplyKind, successful: bool, now: Instant) {
        if matches!(reply, ReplyKind::Alive) {
            self.sending_alive = false;
            if !successful {
                // Другой ответ мог успешно сообщить о комнате, пока Alive был в пути.
                self.next_alive = self.next_alive.max(now + Duration::from_secs(60));
            }
        }
        if successful {
            self.next_alive = now + ALIVE_EVERY;
            if matches!(reply, ReplyKind::Join(_)) {
                self.next_credit = self.next_credit.max(now) + Self::REFILL;
            }
        }
    }
}

async fn host_loop(
    socket: Arc<NatSocket>,
    mailbox: Mailbox,
    topic: String,
    status: Arc<Mutex<HostStatus>>,
    mut updated: watch::Receiver<()>,
    mut sub: mpsc::UnboundedReceiver<MailboxEvent>,
    mut stop: oneshot::Receiver<()>,
) {
    let Ok(bind) = socket.local_addr() else { return };
    let loopback = mailbox.is_loopback_only();
    if loopback && !bind.ip().is_loopback() {
        return;
    }

    let mut schedule = ReplySchedule::new(Instant::now());
    let mut last_pong: Option<Instant> = None;
    const MAX_JOBS: usize = 12;
    let mut jobs = JoinSet::<(ReplyKind, bool)>::new();
    let mut active = HashSet::new();
    let mut answered: VecDeque<(u64, Instant)> = VecDeque::new();

    loop {
        let ready = {
            let status = status.lock().unwrap();
            status.public.or(status.mapped).is_some()
        };
        let signal = tokio::select! {
            _ = &mut stop => break,
            job = jobs.join_next(), if !jobs.is_empty() => {
                if let Some(Ok((reply, successful))) = job {
                    let now = Instant::now();
                    schedule.completed(reply, successful, now);
                    if let ReplyKind::Join(id) = reply {
                        active.remove(&id);
                        if successful { answered.push_back((id, now)); }
                    }
                }
                continue;
            }
            _ = tokio::time::sleep_until(schedule.next_alive),
                if ready && !schedule.sending_alive && jobs.len() < MAX_JOBS => None,
            change = updated.changed() => {
                if change.is_err() { break }
                let s = status.lock().unwrap();
                if s.public.or(s.mapped).is_none() { schedule.next_alive = Instant::now(); }
                continue;
            }
            event = sub.recv() => {
                let Some(event) = event else { break };
                let MailboxEvent::Message(text) = event else { continue };
                let Ok(signal) = serde_json::from_str::<Signal>(&text) else { continue };
                Some(signal)
            }
        };
        let (public, mapped) = {
            let s = status.lock().unwrap();
            (s.public, s.mapped)
        };
        let Some(me) = public.or(mapped) else { continue };
        if jobs.len() >= MAX_JOBS {
            continue;
        }
        let now = Instant::now();
        let mut guest = None;
        let mut guest_mapping = None;
        let (reply, kind) = match signal {
            None => {
                schedule.sending_alive = true;
                (Signal::Alive, ReplyKind::Alive)
            }
            Some(Signal::Ping { id })
                if last_pong.is_none_or(|at| now - at >= PONG_MIN_INTERVAL) =>
            {
                last_pong = Some(now);
                (Signal::Pong { reply_to: id }, ReplyKind::Pong)
            }
            Some(Signal::Join { id, public, mapped: other_mapped, .. }) => {
                answered.retain(|(_, answered_at)| now - *answered_at < ANSWERED_TTL);
                if !reachable(public, loopback)
                    || active.contains(&id)
                    || answered.iter().any(|&(old, _)| old == id)
                    || !schedule.can_join(now, active.len())
                {
                    continue;
                }
                active.insert(id);
                guest = Some(public);
                guest_mapping = other_mapped.filter(|&a| a != public && reachable(a, loopback));
                info!("гость стучится с {public} (проброшенный порт: {guest_mapping:?})");
                status.lock().unwrap().guests += 1;
                // На тестовом сокете доступны только loopback-адреса.
                let local = if loopback { Vec::new() } else { local_addrs(bind.port()) };
                (Signal::Host { reply_to: id, public: me, local, mapped }, ReplyKind::Join(id))
            }
            _ => continue,
        };
        let (mailbox, topic) = (mailbox.clone(), topic.clone());
        let socket = Arc::downgrade(&socket);
        jobs.spawn(async move {
            if guest.is_some() || guest_mapping.is_some() {
                let socket_a = socket.clone();
                let socket_b = socket;
                tokio::spawn(async move {
                    tokio::join!(punch(socket_a, guest), punch(socket_b, guest_mapping));
                });
            }
            let result = publish(&mailbox, &topic, reply).await;
            if let Err(e) = &result {
                warn!("не удалось ответить гостю: {e:#}");
            }
            (kind, result.is_ok())
        });
    }
    jobs.shutdown().await;
}

async fn publish(mailbox: &Mailbox, topic: &str, reply: Signal) -> anyhow::Result<()> {
    let text = serde_json::to_string(&reply)?;
    mailbox.publish(topic, &text).await
}

// ---------------------------------------------------------------------------
// Гость
// ---------------------------------------------------------------------------

/// Что гость узнал о хосте и о себе.
#[derive(Debug, Clone)]
pub struct FoundHost {
    /// Адреса хоста в том порядке, в каком их стоит пробовать.
    pub candidates: Vec<SocketAddr>,
    /// Наш собственный NAT.
    pub me: NatInfo,
    /// Наш порт, проброшенный на роутере (если роутер умеет UPnP).
    pub mapped: Option<SocketAddr>,
}

/// Что о комнате говорят последние сообщения хоста в ящике, без единого
/// своего сообщения. `None` — хост за `ALIVE_WINDOW` ничего не писал: комната
/// закрыта или у хоста старая версия программы, которая не шлёт `Alive`.
pub async fn host_seen(mailbox: &Mailbox, topic: &str) -> anyhow::Result<Option<bool>> {
    let messages = mailbox.recent(topic, ALIVE_WINDOW).await?;
    Ok(messages.iter().rev().find_map(|text| match serde_json::from_str(text) {
        Ok(Signal::Alive | Signal::Pong { .. } | Signal::Host { .. }) => Some(true),
        Ok(Signal::Closed) => Some(false),
        _ => None,
    }))
}

/// Открыта ли комната с этой темой: хост, если он запущен и слушает ящик,
/// отвечает на `Ping` за секунду-две. `Ok(false)` — за `wait` ответа не было;
/// ошибка — сам ящик недоступен (например, нет интернета), и тогда про
/// комнату ничего сказать нельзя. Тратит сообщение из дневного лимита ntfy.sh —
/// сначала стоит спросить `host_seen`.
pub async fn ping_host(mailbox: &Mailbox, topic: &str, wait: Duration) -> anyhow::Result<bool> {
    let deadline = Instant::now() + wait;
    let mut sub = mailbox.subscribe(topic);
    loop {
        match tokio::time::timeout_at(deadline, sub.recv()).await {
            Ok(Some(MailboxEvent::Open)) => break,
            Ok(Some(_)) => continue,
            _ => bail!("сервис обмена адресами недоступен — проверьте интернет"),
        }
    }

    // Одно сообщение на проверку: у ntfy.sh дневной лимит сообщений, и он
    // же нужен для входа по коду. Подписка уже открыта — ответ не потеряется.
    let id = u64::from_le_bytes(crate::random_bytes());
    let ping = serde_json::to_string(&Signal::Ping { id }).expect("сериализация не падает");
    tokio::time::timeout_at(deadline, mailbox.publish(topic, &ping))
        .await
        .context("хост не ответил вовремя")?
        .context("не удалось связаться с хостом")?;
    loop {
        match tokio::time::timeout_at(deadline, sub.recv()).await {
            Ok(Some(MailboxEvent::Message(text))) => {
                // Любой ответ хоста подходит: на почти одновременные «ты тут?»
                // от нескольких гостей он отвечает один раз.
                if let Ok(Signal::Pong { .. } | Signal::Alive) = serde_json::from_str(&text) {
                    return Ok(true);
                }
            }
            Ok(Some(MailboxEvent::Open)) => {}
            Ok(None) | Err(_) => return Ok(false),
        }
    }
}

fn resolve_guest_nat(
    stun_result: anyhow::Result<NatInfo>,
    mapped: Option<SocketAddr>,
    loopback: bool,
) -> anyhow::Result<NatInfo> {
    match stun_result {
        Ok(info) => Ok(info),
        Err(err) => {
            if let Some(addr) = mapped.filter(|&a| reachable(a, loopback)) {
                warn!("STUN не ответил ({err:#}); используем адрес от роутера (UPnP): {addr}");
                Ok(NatInfo { public: addr, symmetric: false })
            } else {
                Err(err)
            }
        }
    }
}

/// Находит хоста через почтовый ящик и начинает пробивку.
pub async fn find_host(
    socket: &Arc<NatSocket>,
    mailbox: &Mailbox,
    topic: &str,
    wait: Duration,
) -> anyhow::Result<FoundHost> {
    let deadline = Instant::now() + wait;
    let bind = socket.local_addr()?;
    let port = bind.port();
    let loopback = mailbox.is_loopback_only();
    anyhow::ensure!(
        !loopback || bind.ip().is_loopback(),
        "тестовый транспорт требует локальный сокет"
    );
    // Роутер спрашиваем одновременно со STUN-серверами, в пределах срока самого входа.
    let mapping = async {
        if loopback {
            return None;
        }
        match tokio::time::timeout(
            Duration::from_secs(3),
            PortMapping::open(port, GUEST_UPNP_LEASE),
        )
        .await
        {
            Ok(Ok(mapping)) => Some(mapping.public),
            Ok(Err(e)) => {
                debug!("UPnP: {e:#}");
                None
            }
            Err(_) => {
                debug!("роутер не ответил по UPnP вовремя");
                None
            }
        }
    };
    let (me, mapped) =
        tokio::time::timeout_at(deadline, async { tokio::join!(discover(socket), mapping) })
            .await
            .context("не удалось вовремя определить адрес для входа")?;
    let me = resolve_guest_nat(me, mapped, loopback)?;
    if let Some(addr) = mapped
        && addr.ip() != me.public.ip()
    {
        info!(
            "роутер видит нас как {addr}, а STUN — как {}: часть трафика идёт через VPN",
            me.public
        );
    }
    if me.symmetric {
        warn!("у вас «симметричный» NAT: пробивка может не получиться");
    }
    let mut sub = mailbox.subscribe(topic);
    // Ждём, пока подписка установится, — иначе можно пропустить ответ хоста.
    loop {
        match tokio::time::timeout_at(deadline, sub.recv()).await {
            Ok(Some(MailboxEvent::Open)) => break,
            Ok(Some(_)) => continue,
            _ => bail!("сервис обмена адресами недоступен — проверьте интернет"),
        }
    }

    let id = u64::from_le_bytes(crate::random_bytes());
    let our_public = if reachable(me.public, loopback) {
        me.public
    } else {
        mapped
            .filter(|&a| reachable(a, loopback))
            .context("не удалось получить доступный внешний адрес")?
    };
    let join = serde_json::to_string(&Signal::Join {
        id,
        public: our_public,
        local: if loopback { Vec::new() } else { local_addrs(port) },
        mapped,
    })
    .expect("сериализация не падает");
    let mut resend = tokio::time::interval(Duration::from_secs(3));

    resend.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let host = loop {
        tokio::select! {
            _ = resend.tick() => {
                // Хост мог пропустить первое сообщение — повторяем.
                tokio::time::timeout_at(deadline, mailbox.publish(topic, &join)).await
                    .context("хост не ответил вовремя")?.context("не удалось связаться с хостом")?;
            }
            event = tokio::time::timeout_at(deadline, sub.recv()) => match event {
                Ok(Some(MailboxEvent::Message(text))) => {
                    if let Ok(Signal::Host { reply_to, public, local, mapped }) =
                        serde_json::from_str(&text)
                        && reply_to == id && reachable(public, loopback)
                    {
                        break (public, local, mapped);
                    }
                }
                Ok(Some(MailboxEvent::Open)) => {}
                Ok(None) | Err(_) => bail!(
                    "хост не ответил: комната не создана, у хоста выключен доступ через \
                     интернет или у него нет интернета"
                ),
            },
        }
    };

    let (public, local, host_mapped) = host;
    tokio::spawn(punch(Arc::downgrade(socket), Some(public)));
    let candidates = host_candidates(our_public, public, host_mapped, local, loopback);
    Ok(FoundHost { candidates, me, mapped })
}

/// За одним роутером сначала пробуем адреса LAN: не всякий роутер умеет
/// развернуть пакет на свой внешний адрес обратно внутрь.
fn host_candidates(
    me: SocketAddr,
    public: SocketAddr,
    mapped: Option<SocketAddr>,
    local: Vec<SocketAddr>,
    loopback: bool,
) -> Vec<SocketAddr> {
    let mapped = mapped.filter(|&addr| reachable(addr, loopback));
    let local = local
        .into_iter()
        .filter(|addr| {
            let SocketAddr::V4(v4) = addr else { return false };
            v4.port() != 0
                && if loopback {
                    v4.ip().is_loopback()
                } else {
                    let [a, b, ..] = v4.ip().octets();
                    // Tailscale и другие mesh-сети выдают адреса из 100.64.0.0/10.
                    v4.ip().is_private()
                        || (a == 100 && (b & 0xc0) == 64)
                        || crate::upnp::is_public(*v4.ip())
                }
        })
        .take(8);
    let mut candidates = Vec::new();
    if me.ip() == public.ip() {
        candidates.extend(local);
        candidates.extend(mapped);
        candidates.push(public);
    } else {
        candidates.extend(mapped);
        candidates.push(public);
        candidates.extend(local);
    }
    let mut seen = HashSet::new();
    candidates.retain(|a| seen.insert(*a));
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_address_is_only_a_local_candidate() {
        let public = SocketAddr::from(([8, 8, 8, 8], 47777));
        let mesh = SocketAddr::from(([100, 100, 1, 2], 47777));
        let mut local = vec![mesh];
        local.extend(
            [
                "127.0.0.1:47777",
                "169.254.1.1:47777",
                "0.0.0.0:47777",
                "224.0.0.1:47777",
                "100.100.1.2:0",
            ]
            .map(|s| s.parse::<SocketAddr>().unwrap()),
        );
        assert_eq!(host_candidates(public, public, None, local, false), [mesh, public]);
        assert_eq!(host_candidates(public, public, Some(mesh), vec![], false), [public]);
        assert!(!reachable(mesh, false));
    }

    #[test]
    fn join_budget_reserves_ten_places_and_refunds_failure() {
        let now = Instant::now();
        let mut schedule = ReplySchedule::new(now);
        for pending in 0..10 {
            assert!(schedule.can_join(now, pending));
        }
        assert!(!schedule.can_join(now, 10));
        // Первые восемь публикаций подтверждены, ещё две идут.
        for id in 0..8 {
            schedule.completed(ReplyKind::Join(id), true, now);
        }
        assert!(!schedule.can_join(now, 2));
        schedule.completed(ReplyKind::Join(9), false, now);
        assert!(schedule.can_join(now, 1));
        // На освобождённом месте проходит повтор. Позднее подтверждение другого
        // гостя сохраняет общий лимит: следующий вход возможен ровно через 20 с.
        schedule.completed(ReplyKind::Join(9), true, now);
        schedule.completed(ReplyKind::Join(8), true, now);
        assert!(!schedule.can_join(now + Duration::from_secs(19), 0));
        assert!(schedule.can_join(now + Duration::from_secs(20), 0));
    }

    #[test]
    fn failed_alive_retries_in_a_minute_unless_another_reply_succeeded() {
        let now = Instant::now();
        let mut schedule = ReplySchedule::new(now);
        schedule.sending_alive = true;
        schedule.completed(ReplyKind::Alive, false, now);
        assert!(!schedule.sending_alive);
        assert_eq!(schedule.next_alive, now + Duration::from_secs(60));
        let retry = schedule.next_alive;
        schedule.sending_alive = true;
        schedule.completed(ReplyKind::Pong, true, retry);
        schedule.completed(ReplyKind::Alive, false, retry + Duration::from_secs(1));
        assert_eq!(schedule.next_alive, retry + ALIVE_EVERY);
        schedule.completed(ReplyKind::Alive, true, retry + ALIVE_EVERY);
        assert_eq!(schedule.next_alive, retry + ALIVE_EVERY * 2);
    }

    #[test]
    fn same_network_keeps_forwarded_port_and_limits_local_candidates() {
        let me = "8.8.8.8:1000".parse().unwrap();
        let public = "8.8.8.8:1001".parse().unwrap();
        let mapped = "8.8.8.8:1002".parse().unwrap();
        let mut local = vec!["127.0.0.1:4".parse().unwrap(), "192.168.1.1:0".parse().unwrap()];
        local.extend((1..=12).map(|n| SocketAddr::from(([192, 168, 1, n], 4040))));
        let candidates = host_candidates(me, public, Some(mapped), local, false);
        assert_eq!(candidates.len(), 10);
        assert_eq!(&candidates[8..], &[mapped, public]);
        assert_eq!(candidates[0], SocketAddr::from(([192, 168, 1, 1], 4040)));
    }

    /// Стенд подаёт параметры сети прямо циклу, без обращений к роутеру и STUN.
    fn memory_host() -> (HostRendezvous, watch::Sender<()>) {
        let socket = NatSocket::bind(([127, 0, 0, 1], 0).into()).unwrap();
        let mailbox = Mailbox::memory();
        let topic = "fixture".to_owned();
        let status = Arc::new(Mutex::new(HostStatus::default()));
        let (changed, updates) = watch::channel(());
        let changes = updates.clone();
        let (stop, stopped) = oneshot::channel();
        let sub = mailbox.subscribe(&topic);
        let task = tokio::spawn(host_loop(
            socket,
            mailbox.clone(),
            topic.clone(),
            status.clone(),
            updates,
            sub,
            stopped,
        ));
        (
            HostRendezvous {
                status,
                changes,
                task,
                workers: JoinSet::new(),
                mailbox,
                topic,
                stop: Some(stop),
                closed: false,
            },
            changed,
        )
    }

    #[tokio::test]
    async fn shutdown_publishes_closed_before_return() {
        let (host, _updates) = memory_host();
        let (mailbox, topic) = (host.mailbox.clone(), host.topic.clone());
        host.shutdown().await;
        let history = mailbox.recent(&topic, ALIVE_WINDOW).await.unwrap();
        assert_eq!(history.len(), 1);
        assert!(matches!(serde_json::from_str(&history[0]), Ok(Signal::Closed)));
    }

    #[tokio::test]
    async fn host_requires_an_address_and_rejects_invalid_join() {
        let (host, updated) = memory_host();
        let (mailbox, topic) = (&host.mailbox, &host.topic);
        let mut replies = mailbox.subscribe(topic);
        async fn pong(sub: &mut mpsc::UnboundedReceiver<MailboxEvent>) -> Option<u64> {
            while let Some(event) = sub.recv().await {
                if let MailboxEvent::Message(text) = event
                    && let Ok(Signal::Pong { reply_to }) = serde_json::from_str(&text)
                {
                    return Some(reply_to);
                }
            }
            None
        }
        publish(mailbox, topic, Signal::Ping { id: 1 }).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(50), pong(&mut replies)).await.is_err());
        assert!(host_seen(mailbox, topic).await.unwrap().is_none());
        host.status.lock().unwrap().mapped = Some("8.8.8.8:5000".parse().unwrap());
        updated.send_replace(());
        for (id, public) in ["127.0.0.1:12", "8.8.8.8:0"].iter().enumerate() {
            publish(
                mailbox,
                topic,
                Signal::Join {
                    id: id as u64,
                    public: public.parse().unwrap(),
                    mapped: None,
                    local: Vec::new(),
                },
            )
            .await
            .unwrap();
        }
        publish(mailbox, topic, Signal::Ping { id: 2 }).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), pong(&mut replies)).await.unwrap(),
            Some(2)
        );
        assert_eq!(host.status().guests, 0);
        host.shutdown().await;
    }

    #[tokio::test]
    async fn host_status_watch_notifies_without_polling() {
        let (host, updated) = memory_host();
        let mut rx = host.subscribe_changes();
        let addr: SocketAddr = "8.8.8.8:5000".parse().unwrap();
        host.status.lock().unwrap().public = Some(addr);
        updated.send_replace(());

        tokio::time::timeout(Duration::from_millis(200), rx.changed())
            .await
            .expect("изменение статуса должно уведомлять watch без поллинга")
            .expect("канал уведомлений не должен быть закрыт");
        assert_eq!(host.status().public, Some(addr));
        host.shutdown().await;
    }

    #[test]
    fn find_host_falls_back_to_upnp_when_stun_fails() {
        let mapped: SocketAddr = "8.8.8.8:47777".parse().unwrap();
        let info = resolve_guest_nat(Err(anyhow::anyhow!("STUN timeout")), Some(mapped), false)
            .expect("при ошибке STUN должен использоваться доступный UPnP-адрес");
        assert_eq!(info, NatInfo { public: mapped, symmetric: false });

        let private_mapped: SocketAddr = "192.168.1.5:47777".parse().unwrap();
        assert!(
            resolve_guest_nat(Err(anyhow::anyhow!("STUN timeout")), Some(private_mapped), false)
                .is_err(),
            "недоступный из интернета UPnP-адрес не должен использоваться"
        );
        assert!(resolve_guest_nat(Err(anyhow::anyhow!("STUN timeout")), None, false).is_err());
    }
}

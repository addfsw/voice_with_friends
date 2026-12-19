//! Сервер внутри приложения: свои комнаты на этом компьютере.
//!
//! Это тот же `vwf-server`, что и отдельная программа, только запущенный
//! в процессе приложения. Хост сам подключается к нему как обычный клиент.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::bail;
use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tokio::sync::{mpsc, oneshot};
use vwf_nat::invite::{Invite, load_or_create_room};
use vwf_nat::mailbox::Mailbox;
use vwf_nat::rendezvous::HostRendezvous;
use vwf_nat::socket::NatSocket;
use vwf_proto::{DEFAULT_PORT, DISCOVERY_PORT};

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct HostAddress {
    /// Сетевой интерфейс: «Ethernet», «Wi-Fi», «Tailscale»…
    pub interface: String,
    /// Адрес, который нужно сказать друзьям.
    pub address: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    /// Какая из своих комнат открыта (см. `rooms.rs`).
    pub room_id: String,
    pub name: String,
    pub port: u16,
    pub addresses: Vec<HostAddress>,
    /// Короткий код сертификата, чтобы друзья могли его сверить.
    pub code: String,
}

/// Состояние доступа через интернет (пробивка NAT) для интерфейса.
#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct InternetStatus {
    pub enabled: bool,
    /// Код приглашения для друзей.
    pub invite: String,
    /// Внешний адрес, если уже известен.
    pub public: Option<String>,
    /// Порт, проброшенный на роутере по UPnP.
    pub mapped: Option<String>,
    pub symmetric: bool,
    pub error: Option<String>,
    pub guests: u32,
}

pub struct HostedServer {
    endpoint: quinn::Endpoint,
    internet: Option<InternetAccess>,
    task: Option<JoinHandle<()>>,
    stopped: bool,
    /// Секрет хоста: с ним наше собственное подключение получает права
    /// заглушать и выгонять. Каждый запуск комнаты — новый.
    admin_token: String,
    fingerprint: String,
    locked: Arc<AtomicBool>,
    lan: Arc<AtomicBool>,
    access: Arc<vwf_server::Access>,
    pub info: HostInfo,
}

/// Один обработчик на открытие комнаты. Он держит сокет вплоть до публикации
/// Closed, в том числе если комната тут же открывается заново на том же порту.
struct InternetAccess {
    invite: Invite,
    active: Arc<Mutex<Option<HostRendezvous>>>,
    changes: mpsc::UnboundedSender<InternetChange>,
}

struct InternetChange {
    mailbox: Option<Mailbox>,
    completed: oneshot::Sender<InternetStatus>,
}

impl InternetAccess {
    fn new(socket: Arc<NatSocket>, invite: Invite) -> Self {
        let active = Arc::new(Mutex::new(None));
        let (changes, mut pending) = mpsc::unbounded_channel::<InternetChange>();
        let current = active.clone();
        let room = invite.clone();
        tokio::spawn(async move {
            while let Some(change) = pending.recv().await {
                if let Some(mailbox) = change.mailbox {
                    current.lock().unwrap().get_or_insert_with(|| {
                        HostRendezvous::start(socket.clone(), mailbox, room.topic())
                    });
                } else {
                    let host = current.lock().unwrap().take();
                    if let Some(host) = host {
                        host.shutdown().await;
                    }
                }
                let _ = change.completed.send(Self::status(&room, &current));
            }
            let host = current.lock().unwrap().take();
            if let Some(host) = host {
                host.shutdown().await;
            }
        });
        Self { invite, active, changes }
    }

    fn change(
        &self,
        mailbox: Option<Mailbox>,
    ) -> anyhow::Result<oneshot::Receiver<InternetStatus>> {
        let (completed, receive) = oneshot::channel();
        self.changes
            .send(InternetChange { mailbox, completed })
            .map_err(|_| anyhow::anyhow!("комната уже закрыта"))?;
        Ok(receive)
    }

    fn status(invite: &Invite, active: &Mutex<Option<HostRendezvous>>) -> InternetStatus {
        let mut status = InternetStatus { invite: invite.encode(), ..InternetStatus::default() };
        if let Some(rendezvous) = active.lock().unwrap().as_ref() {
            let host = rendezvous.status();
            status.enabled = true;
            status.public = host.public.map(|a| a.to_string());
            status.mapped = host.mapped.map(|a| a.to_string());
            status.symmetric = host.symmetric;
            status.error = host.error;
            status.guests = host.guests;
        }
        status
    }
}

impl HostedServer {
    /// Открывает комнату `room`. `data_dir` — где хранить сертификат сервера,
    /// чтобы он не менялся между запусками; `room_file` — номер комнаты для
    /// её кода приглашения.
    pub async fn start(
        room: &crate::rooms::RoomConfig,
        room_file: PathBuf,
        data_dir: PathBuf,
    ) -> anyhow::Result<Self> {
        let room_bytes = tokio::task::spawn_blocking(move || load_or_create_room(&room_file))
            .await
            .map_err(|e| anyhow::anyhow!("ошибка чтения кода комнаты: {e}"))??;
        Self::start_inner(
            room.id.clone(),
            room.name.clone(),
            room.lan,
            &room.password,
            room.max_peers,
            room_bytes,
            Some(SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT))),
            false,
            data_dir,
        )
        .await
    }

    /// Открывает временную комнату для звонка из приватного канала.
    /// Если основной порт занят, автоматически выбирает свободный эфемерный порт
    /// и сразу включает доступ через интернет, возвращая `poi-` приглашение.
    pub async fn start_ephemeral(
        name: String,
        data_dir: PathBuf,
    ) -> anyhow::Result<(Self, String)> {
        let server = Self::start_inner(
            "channel-call".into(),
            name,
            false,
            "",
            2,
            vwf_nat::new_room_id(),
            None,
            true,
            data_dir,
        )
        .await?;
        server
            .set_internet(true)?
            .await
            .map_err(|_| anyhow::anyhow!("не удалось открыть звонок"))?;
        let invite = server.invite_code();
        Ok((server, invite))
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_inner(
        room_id: String,
        name: String,
        lan_visible: bool,
        password: &str,
        max_peers: u32,
        room_bytes: [u8; 16],
        discovery: Option<SocketAddr>,
        fallback_ephemeral_port: bool,
        data_dir: PathBuf,
    ) -> anyhow::Result<Self> {
        let admin_token = random_token();
        let bind_on = |port: u16| {
            let data_dir = data_dir.clone();
            let name = name.clone();
            let admin_token = admin_token.clone();
            let handle = tokio::runtime::Handle::current();
            async move {
                tokio::task::spawn_blocking(move || {
                    let _guard = handle.enter();
                    let config = vwf_server::Config {
                        bind: SocketAddr::from(([0, 0, 0, 0], port)),
                        echo: false,
                        data_dir: Some(data_dir),
                        name,
                        discovery,
                        admin_token: Some(admin_token),
                    };
                    let socket = NatSocket::bind(SocketAddr::from(([0, 0, 0, 0], port)))?;
                    let server =
                        vwf_server::Server::bind_with_socket(config, Some(socket.clone() as _))?;
                    anyhow::Ok((server, socket))
                })
                .await
                .map_err(|e| anyhow::anyhow!("ошибка запуска сервера: {e}"))?
            }
        };

        // Если комнату только что закрыли, порт освобождается не мгновенно
        // (десятки миллисекунд), поэтому немного подождём.
        let started = Instant::now();
        let (server, socket) = loop {
            match bind_on(DEFAULT_PORT).await {
                Ok(bound) => break bound,
                Err(e) if is_addr_in_use(&e) => {
                    if fallback_ephemeral_port {
                        break bind_on(0).await?;
                    }
                    if started.elapsed() > Duration::from_secs(1) {
                        bail!(
                            "порт {DEFAULT_PORT} занят: похоже, на этом компьютере уже запущен \
                             poigrulkiny-server или ещё одна копия программы с комнатой"
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        };

        let port = server.local_addr()?.port();
        let fingerprint = server.fingerprint().to_string();
        let invite = Invite::new(room_bytes, &fingerprint);
        let code = vwf_proto::short_fingerprint(&fingerprint);
        let endpoint = server.endpoint().clone();
        let locked = server.lock_switch();
        let lan = server.discovery_switch();
        lan.store(lan_visible, Ordering::Relaxed);
        let access = server.access();
        access.set_password(password);
        access.set_max_peers(max_peers);
        let task = tauri::async_runtime::spawn(server.run());
        let addresses = tokio::task::spawn_blocking(move || vwf_server::reachable_addresses(port))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(interface, addr)| HostAddress {
                interface,
                address: if port == DEFAULT_PORT {
                    addr.ip().to_string()
                } else {
                    addr.to_string()
                },
            })
            .collect();
        Ok(Self {
            endpoint,
            internet: Some(InternetAccess::new(socket, invite)),
            task: Some(task),
            stopped: false,
            admin_token,
            fingerprint,
            locked,
            lan,
            access,
            info: HostInfo { room_id, name, port, addresses, code },
        })
    }

    /// Если `server` — адрес нашего собственного сервера: секрет хоста
    /// и отпечаток сертификата, который он должен предъявить.
    pub fn own(&self, server: &str) -> Option<(String, String)> {
        (server == self.local_address())
            .then(|| (self.admin_token.clone(), self.fingerprint.clone()))
    }

    /// Включает или выключает доступ через интернет. Пока он включён, программа
    /// обращается к STUN-серверам и к почтовому ящику (ntfy.sh).
    pub fn set_internet(&self, enabled: bool) -> anyhow::Result<oneshot::Receiver<InternetStatus>> {
        let internet =
            self.internet.as_ref().ok_or_else(|| anyhow::anyhow!("комната уже закрыта"))?;
        internet.change(enabled.then(Mailbox::from_env).transpose()?)
    }

    pub fn internet_status(&self) -> InternetStatus {
        match self.internet.as_ref() {
            Some(internet) => InternetAccess::status(&internet.invite, &internet.active),
            None => InternetStatus::default(),
        }
    }

    #[allow(dead_code)]
    pub fn subscribe_internet(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        let internet = self.internet.as_ref()?;
        internet.active.lock().unwrap().as_ref().map(HostRendezvous::subscribe_changes)
    }

    /// Ждёт, пока STUN или UPnP определят внешний адрес (или истечёт `timeout`).
    #[allow(dead_code)]
    pub async fn wait_internet_ready(&self, timeout: Duration) -> InternetStatus {
        let mut rx = self.subscribe_internet();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let status = self.internet_status();
            if status.public.is_some() || status.mapped.is_some() || !status.enabled {
                return status;
            }
            let Some(ref mut rx) = rx else {
                return status;
            };
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return status;
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => return self.internet_status(),
            }
        }
    }

    pub fn invite_code(&self) -> String {
        self.internet.as_ref().map(|i| i.invite.encode()).unwrap_or_default()
    }

    /// «Никого больше не пускать»: новые участники получают отказ.
    pub fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::Relaxed);
    }

    /// Видна ли комната в списке «В локальной сети».
    pub fn set_lan(&self, visible: bool) {
        self.lan.store(visible, Ordering::Relaxed);
    }

    /// Пароль и лимит участников — сразу, для следующих входящих.
    pub fn set_access(&self, password: &str, max_peers: u32) {
        self.access.set_password(password);
        self.access.set_max_peers(max_peers);
    }

    /// Адрес, по которому к серверу подключается сам хост.
    pub fn local_address(&self) -> String {
        format!("127.0.0.1:{}", self.info.port)
    }

    /// Останавливает сервер: все участники получат «сервер остановлен».
    pub async fn stop(mut self) {
        // Сначала перестаём отвечать гостям, потом закрываем сервер.
        if let Some(internet) = self.internet.take() {
            if let Ok(closed) = internet.change(None) {
                let _ = closed.await;
            }
            drop(internet);
        }
        self.endpoint.close(0u32.into(), vwf_proto::SERVER_STOPPED_REASON.as_bytes());
        let _ = tokio::time::timeout(Duration::from_secs(1), self.endpoint.wait_idle()).await;
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.stopped = true;
    }
}

impl Drop for HostedServer {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.endpoint.close(0u32.into(), vwf_proto::SERVER_STOPPED_REASON.as_bytes());
        if let Some(task) = self.task.take() {
            task.abort();
        }
        drop(self.internet.take());
    }
}

/// Секрет хоста для входа в собственную комнату.
fn random_token() -> String {
    format!("{:032x}", u128::from_le_bytes(vwf_nat::random_bytes()))
}

fn is_addr_in_use(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reopen_waits_for_previous_room_close() {
        let mailbox = Mailbox::loopback_for_tests();
        // На wildcard-сокете тестовый транспорт пропускает STUN и внешние публикации.
        let socket = NatSocket::bind(([0, 0, 0, 0], 0).into()).unwrap();
        let invite = Invite::new([1; 16], "");
        let topic = invite.topic();
        let access = InternetAccess::new(socket, invite);
        assert!(access.change(Some(mailbox.clone())).unwrap().await.unwrap().enabled);
        let closing = access.change(None).unwrap();
        let reopened = access.change(Some(mailbox.clone())).unwrap();
        assert!(reopened.await.unwrap().enabled);
        assert!(!closing.await.unwrap().enabled);
        let messages = mailbox.recent(&topic, Duration::from_secs(10)).await.unwrap();
        assert_eq!(messages, [r#"{"t":"closed"}"#]);
        assert!(!access.change(None).unwrap().await.unwrap().enabled);
    }

    #[tokio::test]
    async fn dropping_hosted_server_releases_port() {
        let dir = tempfile::tempdir().unwrap();
        let server = HostedServer::start_inner(
            "test-drop".into(),
            "Тест".into(),
            false,
            "",
            2,
            [2; 16],
            None,
            true,
            dir.path().to_path_buf(),
        )
        .await
        .unwrap();
        let port = server.info.port;
        drop(server);
        let mut rebound = false;
        for _ in 0..50 {
            if std::net::UdpSocket::bind(("0.0.0.0", port)).is_ok() {
                rebound = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(rebound, "порт {port} не освободился после drop(HostedServer)");
    }
}

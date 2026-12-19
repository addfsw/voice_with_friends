//! «Почтовый ящик» для обмена адресами перед пробивкой NAT.
//!
//! Используется бесплатный сервис ntfy.sh (без регистрации): сообщение,
//! отправленное в «тему», получают все, кто на неё подписан. Тема — длинная
//! случайная строка из кода приглашения, угадать её нельзя. Через ящик идут
//! только адреса (несколько сотен байт), голос — напрямую между участниками.
//!
//! Адрес сервиса можно заменить переменной `VWF_SIGNAL_URL` (например, на свой
//! ntfy-сервер или на испытательный стенд).
//!
//! Лимиты ntfy.sh на один IP: 250 сообщений в сутки (обнуляются в полночь по
//! UTC, это 3:00 по Москве), запросы — 60 сразу и дальше один в 5 секунд.
//! Сообщение — это только `publish`; чтение (`subscribe`, `recent`) лимит
//! сообщений не тратит. Поэтому всё частое (проверка, открыта ли комната)
//! сделано чтением, а сообщения остаются для входа в комнату.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};
use tracing::debug;

pub const DEFAULT_URL: &str = "https://ntfy.sh";

/// ntfy.sh присылает keep-alive раз в 45 секунд; если дольше тишина —
/// соединение умерло, переподключаемся.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(90);
const HEALTHY_MIN_LIFETIME: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Вычисляет `(пауза, следующий backoff)` по времени жизни потока **до** сна,
/// чтобы сам сон не превращал короткий обрыв в «здоровое» соединение.
fn reconnect_backoff(current: Duration, healthy: bool, lived: Duration) -> (Duration, Duration) {
    let was_healthy = healthy && lived >= HEALTHY_MIN_LIFETIME;
    if was_healthy {
        let base = Duration::from_secs(1);
        (base, base)
    } else {
        (current, (current * 2).min(MAX_BACKOFF))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailboxEvent {
    /// Подписка установлена: с этого момента сообщения не потеряются.
    Open,
    Message(String),
}

#[derive(Clone)]
pub enum Mailbox {
    Ntfy {
        client: reqwest::Client,
        base: String,
    },
    /// Ящик в памяти процесса — для тестов.
    Memory {
        topics: Arc<Mutex<HashMap<String, MemoryTopic>>>,
        loopback_only: bool,
    },
}

/// Тема ящика в памяти: подписчики и недавние сообщения (как кэш ntfy).
pub struct MemoryTopic {
    tx: broadcast::Sender<String>,
    history: Vec<(Instant, String)>,
}

impl Mailbox {
    /// ntfy.sh или сервис из `VWF_SIGNAL_URL`.
    pub fn from_env() -> anyhow::Result<Self> {
        let base = std::env::var("VWF_SIGNAL_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_URL.to_string());
        let client = crate::http_client()?;
        Ok(Mailbox::Ntfy { client, base: base.trim_end_matches('/').to_string() })
    }

    pub fn memory() -> Self {
        Mailbox::Memory { topics: Arc::default(), loopback_only: false }
    }

    /// Замкнутый на loopback транспорт для интеграционных тестов с локальным STUN.
    pub fn loopback_for_tests() -> Self {
        Mailbox::Memory { topics: Arc::default(), loopback_only: true }
    }

    pub fn is_loopback_only(&self) -> bool {
        matches!(self, Self::Memory { loopback_only: true, .. })
    }

    #[cfg(test)]
    pub(crate) fn memory_receiver_count(&self, topic: &str) -> usize {
        match self {
            Mailbox::Memory { topics, .. } => {
                topics.lock().unwrap().get(topic).map_or(0, |t| t.tx.receiver_count())
            }
            Mailbox::Ntfy { .. } => 0,
        }
    }

    pub async fn publish(&self, topic: &str, text: &str) -> anyhow::Result<()> {
        match self {
            Mailbox::Ntfy { client, base } => {
                let response = client
                    .post(format!("{base}/{topic}"))
                    .body(text.to_string())
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .with_context(|| format!("сервис обмена адресами ({base}) недоступен"))?;
                check_status(response.status())
            }
            Mailbox::Memory { topics, .. } => {
                let mut topics = topics.lock().unwrap();
                let entry = memory_topic(&mut topics, topic);
                entry.history.push((Instant::now(), text.to_string()));
                let _ = entry.tx.send(text.to_string());
                Ok(())
            }
        }
    }

    /// Сообщения темы за последние `window`, от старых к новым. Ничего не
    /// публикует, поэтому дневной лимит сообщений ntfy.sh не тратит.
    pub async fn recent(&self, topic: &str, window: Duration) -> anyhow::Result<Vec<String>> {
        match self {
            Mailbox::Ntfy { client, base } => {
                let mut response = client
                    .get(format!("{base}/{topic}/json?poll=1&since={}s", window.as_secs()))
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    .with_context(|| format!("сервис обмена адресами ({base}) недоступен"))?;
                check_status(response.status())?;
                const LIMIT: usize = 512 * 1024;
                anyhow::ensure!(
                    response.content_length().is_none_or(|n| n <= LIMIT as u64),
                    "слишком большой ответ сервиса обмена адресами"
                );
                let mut body = Vec::new();
                while let Some(chunk) =
                    response.chunk().await.context("сервис обмена адресами оборвал ответ")?
                {
                    anyhow::ensure!(
                        chunk.len() <= LIMIT - body.len(),
                        "слишком большой ответ сервиса обмена адресами"
                    );
                    body.extend_from_slice(&chunk);
                }
                Ok(body
                    .split(|&b| b == b'\n')
                    .filter_map(|line| serde_json::from_slice::<NtfyLine>(line).ok())
                    .filter(|line| line.event == "message")
                    .map(|line| line.message.unwrap_or_default())
                    .collect())
            }
            Mailbox::Memory { topics, .. } => {
                let mut topics = topics.lock().unwrap();
                let entry = memory_topic(&mut topics, topic);
                Ok(entry
                    .history
                    .iter()
                    .filter(|(at, _)| at.elapsed() <= window)
                    .map(|(_, text)| text.clone())
                    .collect())
            }
        }
    }

    /// Подписывается на тему. Первым придёт `Open`, затем новые сообщения.
    /// Обрыв соединения переживает сам: переподключается и не теряет сообщений.
    pub fn subscribe(&self, topic: &str) -> mpsc::UnboundedReceiver<MailboxEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        match self {
            Mailbox::Ntfy { client, base } => {
                let url = format!("{base}/{topic}/json");
                tokio::spawn(ntfy_subscription(client.clone(), url, tx));
            }
            Mailbox::Memory { topics, .. } => {
                let mut sub = memory_topic(&mut topics.lock().unwrap(), topic).tx.subscribe();
                let _ = tx.send(MailboxEvent::Open);
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            () = tx.closed() => break,
                            event = sub.recv() => match event {
                                Ok(text) => if tx.send(MailboxEvent::Message(text)).is_err() { break },
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                });
            }
        }
        rx
    }
}

fn memory_topic<'a>(
    topics: &'a mut HashMap<String, MemoryTopic>,
    topic: &str,
) -> &'a mut MemoryTopic {
    topics
        .entry(topic.to_string())
        .or_insert_with(|| MemoryTopic { tx: broadcast::channel(64).0, history: Vec::new() })
}

/// Понятная ошибка вместо голого кода ответа.
fn check_status(status: reqwest::StatusCode) -> anyhow::Result<()> {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        bail!(
            "исчерпан дневной лимит бесплатного сервиса обмена адресами (ntfy.sh) для вашего \
             интернет-адреса; он обнулится в 3:00 по Москве, а пока можно подключаться \
             в локальной сети или по адресу"
        );
    }
    if !status.is_success() {
        bail!("сервис обмена адресами ответил ошибкой {status}");
    }
    Ok(())
}

/// Строка потока ntfy: `{"id":"…","event":"message","message":"…"}`.
#[derive(Deserialize)]
struct NtfyLine {
    id: Option<String>,
    event: String,
    message: Option<String>,
}

async fn ntfy_subscription(
    client: reqwest::Client,
    url: String,
    tx: mpsc::UnboundedSender<MailboxEvent>,
) {
    // После переподключения просим сообщения, пришедшие после последнего
    // полученного, чтобы ничего не потерять.
    let mut last_id: Option<String> = None;
    let mut backoff = Duration::from_secs(1);
    while !tx.is_closed() {
        // Идентификаторы сообщений ntfy — буквы и цифры, экранировать нечего.
        let request = match &last_id {
            Some(id) => client.get(format!("{url}?since={id}")),
            None => client.get(&url),
        };
        let response = tokio::select! {
            () = tx.closed() => return,
            res = tokio::time::timeout(Duration::from_secs(20), request.send()) => res,
        };
        let mut response = match response {
            Ok(Ok(r)) if r.status().is_success() => r,
            result => {
                match result {
                    Ok(Ok(r)) => debug!("почтовый ящик: {}", r.status()),
                    Ok(Err(e)) => debug!("почтовый ящик: {e}"),
                    Err(_) => debug!("почтовый ящик не ответил вовремя"),
                }
                tokio::select! {
                    () = tx.closed() => return,
                    () = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };
        let connected_at = Instant::now();
        let mut healthy = false;

        let mut pending = Vec::new();
        let mut discard = false;
        loop {
            let chunk = tokio::select! {
                // Подписка больше не нужна — закрываем соединение сразу, а не
                // когда в тему придёт следующее сообщение.
                () = tx.closed() => return,
                chunk = tokio::time::timeout(SILENCE_TIMEOUT, response.chunk()) => chunk,
            };
            let chunk = match chunk {
                Ok(Ok(Some(chunk))) => chunk,
                _ => break, // конец потока, ошибка или тишина — переподключаемся
            };
            // Учитываем границы строк и тогда, когда один сетевой chunk содержит много сообщений.
            for part in chunk.split_inclusive(|&byte| byte == b'\n') {
                if part.len() > 64 * 1024 - pending.len() {
                    pending.clear();
                    discard = true;
                } else if !discard {
                    pending.extend_from_slice(part);
                }
                if part.last() != Some(&b'\n') {
                    continue;
                }
                if std::mem::take(&mut discard) {
                    continue;
                }
                let line = serde_json::from_slice::<NtfyLine>(&pending);
                pending.clear();
                let Ok(line) = line else { continue };
                let event = match line.event.as_str() {
                    "open" => {
                        healthy = true;
                        MailboxEvent::Open
                    }
                    "message" => {
                        healthy = true;
                        if line.id.is_some() {
                            last_id.clone_from(&line.id);
                        }
                        MailboxEvent::Message(line.message.unwrap_or_default())
                    }
                    _ => continue, // keepalive и прочее
                };
                if tx.send(event).is_err() {
                    return;
                }
            }
        }
        let (sleep_for, next_backoff) = reconnect_backoff(backoff, healthy, connected_at.elapsed());
        tokio::select! {
            () = tx.closed() => return,
            () = tokio::time::sleep(sleep_for) => {}
        }
        backoff = next_backoff;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn ntfy_200_eof_applies_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
                let _ = stream.flush().await;
            }
        });

        let mailbox =
            Mailbox::Ntfy { client: crate::http_client().unwrap(), base: format!("http://{addr}") };
        let sub = mailbox.subscribe("test-topic");
        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(sub);
        server.abort();

        let count = hits.load(Ordering::SeqCst);
        assert!((1..=2).contains(&count), "ожидалось 1..=2 запросов за 400 мс, получено {count}");
    }

    #[test]
    fn open_early_eof_backoff_progression() {
        let mut backoff = Duration::from_secs(1);
        let mut sleeps = Vec::new();
        for _ in 0..7 {
            let (sleep_for, next) = reconnect_backoff(backoff, true, Duration::from_millis(10));
            sleeps.push(sleep_for);
            backoff = next;
        }
        assert_eq!(
            sleeps,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(30),
                Duration::from_secs(30),
            ]
        );

        // Обрыв на 4.2 с (меньше 5 с) должен удваивать backoff, даже если сон перевалит за 5 с.
        let (sleep_for, next) =
            reconnect_backoff(Duration::from_secs(1), true, Duration::from_millis(4200));
        assert_eq!(sleep_for, Duration::from_secs(1));
        assert_eq!(next, Duration::from_secs(2));

        // Поток без open/message не считается здоровым даже спустя 6 с.
        let (sleep_for, next) =
            reconnect_backoff(Duration::from_secs(4), false, Duration::from_secs(6));
        assert_eq!(sleep_for, Duration::from_secs(4));
        assert_eq!(next, Duration::from_secs(8));

        // Здоровый поток, проживший не менее 5 с, сбрасывает backoff в 1 с.
        let (sleep_for, next) =
            reconnect_backoff(Duration::from_secs(16), true, Duration::from_secs(5));
        assert_eq!(sleep_for, Duration::from_secs(1));
        assert_eq!(next, Duration::from_secs(1));
    }
}

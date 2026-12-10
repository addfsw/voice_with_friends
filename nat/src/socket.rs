//! UDP-сокет для QUIC, который заодно умеет STUN и «пробивные» пакеты.
//!
//! Пробивка NAT работает, только если всё идёт через **один и тот же** UDP-порт:
//! внешний адрес, который сообщил STUN, — это отображение именно этого порта
//! на роутере. Поэтому сокет у quinn и у STUN общий. Обёртка пропускает все
//! пакеты в quinn, кроме ответов STUN на наши же запросы и «пробивных»
//! пакетов: их забирает себе.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use anyhow::Context as _;
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Runtime, TokioRuntime, UdpPoller};
use tokio::sync::{mpsc, oneshot};

use crate::stun::{self, TransactionId};

/// Пакет-«пробойник»: не QUIC и не STUN, quinn его не увидит.
pub(crate) const PUNCH: &[u8] = b"\0poigrulkiny-punch";

pub struct NatSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    /// Ждущие ответа STUN-запросы.
    pending: Mutex<HashMap<TransactionId, oneshot::Sender<SocketAddr>>>,
    /// Кому сообщать, с каких адресов пришли «пробойники».
    punches: Mutex<Option<mpsc::Sender<SocketAddr>>>,
}

/// Отмена запроса (включая внешний timeout) тоже освобождает запись.
struct PendingStun<'a>(&'a NatSocket, TransactionId);

impl Drop for PendingStun<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().remove(&self.1);
    }
}

impl fmt::Debug for NatSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NatSocket").field("inner", &self.inner).finish()
    }
}

impl NatSocket {
    /// Открывает UDP-сокет. Нужно вызывать внутри среды tokio.
    pub fn bind(addr: SocketAddr) -> io::Result<Arc<Self>> {
        let socket = std::net::UdpSocket::bind(addr)?;
        let inner = TokioRuntime.wrap_udp_socket(socket)?;
        Ok(Arc::new(Self { inner, pending: Mutex::new(HashMap::new()), punches: Mutex::new(None) }))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    /// QUIC-endpoint поверх этого сокета (`server_config` — для сервера).
    pub fn endpoint(
        self: &Arc<Self>,
        server_config: Option<quinn::ServerConfig>,
    ) -> io::Result<quinn::Endpoint> {
        quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            server_config,
            self.clone(),
            Arc::new(TokioRuntime),
        )
    }

    /// Отправляет датаграмму мимо QUIC (запрос STUN или «пробивной» пакет).
    /// Если сокет занят, пакет просто теряется — все такие отправки повторяются.
    pub fn send_raw(&self, to: SocketAddr, data: &[u8]) {
        let transmit = Transmit {
            destination: to,
            ecn: None,
            contents: data,
            segment_size: None,
            src_ip: None,
        };
        let _ = self.inner.try_send(&transmit);
    }

    /// Спрашивает у STUN-сервера наш внешний адрес.
    pub async fn stun(&self, server: SocketAddr, wait: Duration) -> anyhow::Result<SocketAddr> {
        let id: TransactionId = crate::random_bytes();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _pending = PendingStun(self, id);
        let request = stun::binding_request(&id);

        // UDP может потерять пакет — повторяем запрос несколько раз.
        let attempts = 3;
        let mut rx = rx;
        let mut result = None;
        for _ in 0..attempts {
            self.send_raw(server, &request);
            match tokio::time::timeout(wait / attempts, &mut rx).await {
                Ok(Ok(addr)) => {
                    result = Some(addr);
                    break;
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }
        result.with_context(|| format!("STUN-сервер {server} не ответил"))
    }

    /// Адреса, с которых к нам стучатся «пробойники». Хост шлёт их с того адреса,
    /// по которому его на самом деле видно, — он может отличаться от того, что
    /// хост узнал у STUN (например, если STUN у него ходит через VPN, а к нам —
    /// напрямую). Подписчик один: новый вызов заменяет прежнего.
    pub fn watch_punches(&self) -> mpsc::Receiver<SocketAddr> {
        let (tx, rx) = mpsc::channel(32);
        *self.punches.lock().unwrap() = Some(tx);
        rx
    }

    /// «Пробойник» забираем и сообщаем, откуда он; true — quinn его не увидит.
    fn take_punch(&self, data: &[u8], from: SocketAddr) -> bool {
        if data != PUNCH {
            return false;
        }
        if let Some(tx) = self.punches.lock().unwrap().as_ref() {
            let _ = tx.try_send(from);
        }
        true
    }

    /// Ответы на наши STUN-запросы забираем; true — пакет «наш», quinn его не увидит.
    fn take_stun(&self, data: &[u8]) -> bool {
        let Some((id, addr)) = stun::parse_binding_response(data) else { return false };
        match self.pending.lock().unwrap().remove(&id) {
            Some(waiter) => {
                let _ = waiter.send(addr);
                true
            }
            // Ответ на уже забытый запрос (пришёл после таймаута) — тоже не для QUIC.
            None => true,
        }
    }
}

impl AsyncUdpSocket for NatSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let count = ready!(self.inner.poll_recv(cx, bufs, meta))?;
        for (buf, meta) in bufs.iter_mut().zip(meta.iter_mut()).take(count) {
            let stride = meta.stride.max(1);
            let mut kept = 0;
            for offset in (0..meta.len).step_by(stride) {
                let end = (offset + stride).min(meta.len);
                let segment = &buf[offset..end];
                if self.take_stun(segment) || self.take_punch(segment, meta.addr) {
                    continue;
                }
                if kept != offset {
                    buf.copy_within(offset..end, kept);
                }
                kept += end - offset;
            }
            meta.len = kept;
        }
        Poll::Ready(Ok(count))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_stun_releases_pending_id() {
        let socket = NatSocket::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap();
        let mut request = Box::pin(socket.stun(addr, Duration::from_secs(30)));
        tokio::select! {
            biased;
            _ = &mut request => panic!("запрос завершился без ответа"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(socket.pending.lock().unwrap().len(), 1);
        drop(request);
        assert!(socket.pending.lock().unwrap().is_empty());
    }
}

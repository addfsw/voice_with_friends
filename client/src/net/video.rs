//! Приём QUIC-потоков независимо от того, готов ли заголовок или тело соседнего кадра.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use vwf_proto::{MAX_VIDEO_FRAME, PeerId, VideoHeader, VideoKind};

type Frame = (PeerId, VideoHeader, Vec<u8>);
type Lane = (PeerId, VideoKind);
const LIMIT: usize = 16;

struct Incoming {
    from: PeerId,
    header: VideoHeader,
    stream: quinn::RecvStream,
    deadline: Instant,
}

impl Incoming {
    async fn read(mut stream: quinn::RecvStream, deadline: Instant) -> Option<Self> {
        let mut prefix = [0; 4 + VideoHeader::LEN];
        timeout_at(deadline, stream.read_exact(&mut prefix)).await.ok()?.ok()?;
        let (id, head) = prefix.split_first_chunk::<4>()?;
        let (header, _) = VideoHeader::decode(head)?;
        Some(Self { from: PeerId::from_le_bytes(*id), header, stream, deadline })
    }

    fn lane(&self) -> Lane {
        (self.from, self.header.kind)
    }
}

/// Тип и отправитель более раннего кадра могут быть неизвестны. Через него
/// можно пропустить опорный кадр или прямое продолжение уже принятой цепочки.
struct Progress {
    stream_id: u64,
    header: VideoHeader,
    done: oneshot::Receiver<()>,
}

impl Progress {
    fn followed_by(&self, next: VideoHeader) -> bool {
        next.layer == self.header.layer && next.frame == self.header.frame.wrapping_add(1)
    }
}

/// Старые заголовки проверяем первыми. Кадр с неизвестным предшественником
/// ждёт его только когда этот предшественник может понадобиться декодеру.
fn next_frame(
    pending: &VecDeque<(u64, Option<Incoming>)>,
    lanes: &HashMap<Lane, Progress>,
) -> Option<usize> {
    let mut missing = false;
    for (i, (id, entry)) in pending.iter().enumerate() {
        let Some(incoming) = entry else {
            missing = true;
            continue;
        };
        let previous = lanes.get(&incoming.lane());
        if !missing
            || incoming.header.keyframe
            || previous.is_some_and(|p| *id <= p.stream_id || p.followed_by(incoming.header))
        {
            return Some(i);
        }
    }
    None
}

/// Дескрипторы одной сессии разделяют очередь, в том числе после открытия нового окна.
#[derive(Clone)]
pub struct VideoReceiver(Arc<Mutex<mpsc::Receiver<Frame>>>);

impl VideoReceiver {
    pub(super) fn start(conn: quinn::Connection) -> Self {
        let (ready, frames) = mpsc::channel(4);
        tokio::spawn(receive(conn, ready));
        Self(Arc::new(Mutex::new(frames)))
    }

    /// Ждёт следующий кадр: (показывающий, заголовок, H.264). При закрытии возвращает None.
    pub async fn recv(&self) -> Option<Frame> {
        self.0.lock().await.recv().await
    }
}

async fn receive(conn: quinn::Connection, ready: mpsc::Sender<Frame>) {
    let mut headers = JoinSet::<(u64, Option<Incoming>)>::new();
    let mut bodies = JoinSet::new();
    let mut pending = VecDeque::<(u64, Option<Incoming>)>::new();
    let mut lanes = HashMap::<Lane, Progress>::new();
    loop {
        if let Some(index) = next_frame(&pending, &lanes) {
            let (id, entry) = pending.remove(index).expect("номер из очереди");
            let Some(mut frame) = entry else { continue };
            let lane = frame.lane();
            if lanes.get(&lane).is_some_and(|last| id < last.stream_id) {
                // Более поздний опорный кадр уже заменил эту часть видеоряда.
                continue;
            }
            let (finish, done) = oneshot::channel();
            let preceding =
                lanes.insert(lane, Progress { stream_id: id, header: frame.header, done });
            let ready = ready.clone();
            bodies.spawn(async move {
                if let Some(preceding) = preceding {
                    let _ = preceding.done.await;
                }
                if let Ok(Ok(data)) =
                    timeout_at(frame.deadline, frame.stream.read_to_end(MAX_VIDEO_FRAME)).await
                {
                    let _ = ready.send((frame.from, frame.header, data)).await;
                }
                let _ = finish.send(());
            });
            continue;
        }

        // Сохраняем историю активных цепочек; при смене множества участников
        // забываем завершённые, на которые больше не может прийти запоздалый заголовок.
        if lanes.len() >= LIMIT * 2 {
            let oldest = pending.front().map_or(u64::MAX, |(id, _)| *id);
            lanes.retain(|_, lane| {
                lane.stream_id >= oldest
                    || matches!(lane.done.try_recv(), Err(oneshot::error::TryRecvError::Empty))
            });
        }
        tokio::select! {
            biased;
            _ = ready.closed() => return,
            result = headers.join_next(), if !headers.is_empty() => {
                let Some(Ok((id, incoming))) = result else { return };
                let pos = pending.iter().position(|(seq, _)| *seq == id).expect("поток принят");
                if incoming.is_some() {
                    pending[pos].1 = incoming;
                } else {
                    pending.remove(pos);
                }
            }
            _ = bodies.join_next(), if !bodies.is_empty() => {}
            stream = conn.accept_uni(), if pending.len() + bodies.len() < LIMIT && lanes.len() < LIMIT * 2 => {
                let Ok(stream) = stream else { return };
                let id = stream.id().index();
                let deadline = Instant::now() + Duration::from_secs(5);
                pending.push_back((id, None));
                headers.spawn(async move { (id, Incoming::read(stream, deadline).await) });
            }
        }
    }
}

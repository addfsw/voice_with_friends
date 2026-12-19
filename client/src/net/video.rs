//! Приём QUIC-потоков независимо от того, готов ли заголовок или тело соседнего кадра.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, mpsc, oneshot, watch};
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
    cutoff: watch::Sender<u64>,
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
            let is_keyframe = frame.header.keyframe;
            let (preceding, cutoff) = {
                let cutoff = if let Some(prev) = lanes.get(&lane) {
                    let cutoff = prev.cutoff.clone();
                    if is_keyframe {
                        cutoff.send_if_modified(|current| {
                            if id > *current {
                                *current = id;
                                true
                            } else {
                                false
                            }
                        });
                    }
                    cutoff
                } else {
                    watch::channel(if is_keyframe { id } else { 0 }).0
                };
                let prev = lanes.insert(
                    lane,
                    Progress { stream_id: id, header: frame.header, done, cutoff: cutoff.clone() },
                );
                let preceding = if is_keyframe { None } else { prev.map(|p| p.done) };
                (preceding, cutoff.subscribe())
            };
            let ready = ready.clone();
            let read = async move {
                timeout_at(frame.deadline, frame.stream.read_to_end(MAX_VIDEO_FRAME))
                    .await
                    .ok()?
                    .ok()
            };
            let delivery = Delivery {
                stream_id: id,
                from: frame.from,
                header: frame.header,
                preceding,
                cutoff,
                finish,
            };
            bodies.spawn(deliver_body(delivery, read, ready));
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

struct Delivery {
    stream_id: u64,
    from: PeerId,
    header: VideoHeader,
    preceding: Option<oneshot::Receiver<()>>,
    cutoff: watch::Receiver<u64>,
    finish: oneshot::Sender<()>,
}

async fn deliver_body<F>(mut delivery: Delivery, read: F, ready: mpsc::Sender<Frame>)
where
    F: std::future::Future<Output = Option<Vec<u8>>>,
{
    let preceding = if delivery.header.keyframe { None } else { delivery.preceding };
    let run = async {
        match preceding {
            Some(prev) => {
                let (data, _) = tokio::join!(read, prev);
                data
            }
            None => read.await,
        }
    };
    let data = tokio::select! {
        biased;
        _ = delivery.cutoff.wait_for(|&c| c > delivery.stream_id) => return,
        data = run => data,
    };
    if let Some(data) = data {
        let permit = tokio::select! {
            biased;
            _ = delivery.cutoff.wait_for(|&c| c > delivery.stream_id) => return,
            permit = ready.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        };
        if *delivery.cutoff.borrow() > delivery.stream_id {
            return;
        }
        permit.send((delivery.from, delivery.header, data));
    }
    let _ = delivery.finish.send(());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keyframe_bypasses_stalled_previous_delta_stream() {
        let (ready_tx, mut ready_rx) = mpsc::channel(4);
        let (cutoff, _) = watch::channel(0u64);
        let (delta_finish, _delta_done) = oneshot::channel();
        let (kf_finish, _kf_done) = oneshot::channel();

        let delta_header = VideoHeader { frame: 1, keyframe: false, ..VideoHeader::default() };
        let kf_header = VideoHeader { frame: 2, keyframe: true, ..VideoHeader::default() };

        // Старый delta-поток завис на чтении тела.
        let delta_task = tokio::spawn(deliver_body(
            Delivery {
                stream_id: 1,
                from: 7,
                header: delta_header,
                preceding: None,
                cutoff: cutoff.subscribe(),
                finish: delta_finish,
            },
            std::future::pending::<Option<Vec<u8>>>(),
            ready_tx.clone(),
        ));
        // Опорный кадр на той же дорожке не должен ждать зависший delta-поток.
        cutoff.send_replace(2);
        let kf_task = tokio::spawn(deliver_body(
            Delivery {
                stream_id: 2,
                from: 7,
                header: kf_header,
                preceding: None,
                cutoff: cutoff.subscribe(),
                finish: kf_finish,
            },
            async { Some(b"kf".to_vec()) },
            ready_tx.clone(),
        ));

        let received = tokio::time::timeout(Duration::from_millis(250), ready_rx.recv())
            .await
            .expect("keyframe заблокирован зависшим delta-потоком")
            .expect("канал кадров закрыт");
        assert_eq!(received, (7, kf_header, b"kf".to_vec()));

        // Чтение следующего delta-кадра начинается сразу, не дожидаясь предыдущего.
        let (prev_finish, prev_done) = oneshot::channel();
        let (started_tx, started_rx) = oneshot::channel();
        let (next_finish, _next_done) = oneshot::channel();
        let next_delta_task = tokio::spawn(deliver_body(
            Delivery {
                stream_id: 3,
                from: 7,
                header: VideoHeader { frame: 3, keyframe: false, ..VideoHeader::default() },
                preceding: Some(prev_done),
                cutoff: cutoff.subscribe(),
                finish: next_finish,
            },
            async move {
                let _ = started_tx.send(());
                None
            },
            ready_tx,
        ));
        tokio::time::timeout(Duration::from_millis(250), started_rx)
            .await
            .expect("чтение тела delta-кадра не запустилось параллельно с ожиданием предыдущего")
            .unwrap();

        let _ = prev_finish.send(());
        next_delta_task.await.unwrap();
        kf_task.await.unwrap();
        delta_task.await.unwrap();
    }

    #[tokio::test]
    async fn keyframe_cancels_superseded_delta_chain_and_suppresses_stale_delta() {
        let (ready_tx, mut ready_rx) = mpsc::channel(4);
        let (cutoff, _) = watch::channel(0u64);
        let (d1_tx, d1_rx) = oneshot::channel::<Vec<u8>>();
        let (kf3_tx, kf3_rx) = oneshot::channel::<Vec<u8>>();
        let (d1_finish, d1_done) = oneshot::channel();
        let (d2_finish, _held_d2_done) = oneshot::channel();
        let (kf3_finish, _kf3_done) = oneshot::channel();

        let d1_header = VideoHeader { frame: 10, keyframe: false, ..VideoHeader::default() };
        let d2_header = VideoHeader { frame: 11, keyframe: false, ..VideoHeader::default() };
        let kf3_header = VideoHeader { frame: 12, keyframe: true, ..VideoHeader::default() };

        let d1_task = tokio::spawn(deliver_body(
            Delivery {
                stream_id: 10,
                from: 7,
                header: d1_header,
                preceding: None,
                cutoff: cutoff.subscribe(),
                finish: d1_finish,
            },
            async move { d1_rx.await.ok() },
            ready_tx.clone(),
        ));
        let d2_task = tokio::spawn(deliver_body(
            Delivery {
                stream_id: 11,
                from: 7,
                header: d2_header,
                preceding: Some(d1_done),
                cutoff: cutoff.subscribe(),
                finish: d2_finish,
            },
            async { Some(b"d2".to_vec()) },
            ready_tx.clone(),
        ));
        // receive() обновляет cutoff сразу при отправке keyframe и не держит prev
        // на время чтения тела keyframe.
        cutoff.send_replace(12);
        let kf3_task = tokio::spawn(deliver_body(
            Delivery {
                stream_id: 12,
                from: 7,
                header: kf3_header,
                preceding: None,
                cutoff: cutoff.subscribe(),
                finish: kf3_finish,
            },
            async move { kf3_rx.await.ok() },
            ready_tx,
        ));

        // Завершаем delta 1 одновременно с ещё читающимся keyframe 3, не ожидая delta 2 заранее.
        // Даже с удерживаемым _held_d2_done оба устаревших кадра должны отмениться за один шаг.
        let _ = d1_tx.send(b"stale-d1".to_vec());
        tokio::time::timeout(Duration::from_millis(250), d1_task)
            .await
            .expect("delta 1 не отменился за один шаг, пока читается keyframe 3")
            .unwrap();
        tokio::time::timeout(Duration::from_millis(250), d2_task)
            .await
            .expect("delta 2 не отменился, пока читается keyframe 3")
            .unwrap();

        let _ = kf3_tx.send(b"kf3".to_vec());
        let received = tokio::time::timeout(Duration::from_millis(250), ready_rx.recv())
            .await
            .expect("keyframe 3 не доставлен")
            .expect("канал кадров закрыт");
        assert_eq!(received, (7, kf3_header, b"kf3".to_vec()));
        kf3_task.await.unwrap();

        assert!(
            ready_rx.try_recv().is_err(),
            "устаревший delta 1 или delta 2 доставлен после keyframe 3"
        );
    }
}

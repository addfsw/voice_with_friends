//! Просмотр чужого экрана: поток, который декодирует кадры и отдаёт их окну.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vwf_proto::{PeerId, VideoHeader};

use super::codec::H264Decoder;

/// Готовый к показу кадр.
#[derive(Debug, Clone)]
pub struct ViewerFrame {
    pub from: PeerId,
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
}

enum Command {
    Frame(PeerId, VideoHeader, Vec<u8>),
    Lost(PeerId),
    Forget(PeerId),
    Retry,
}

impl Command {
    fn peer(&self) -> Option<PeerId> {
        match self {
            Self::Frame(id, ..) | Self::Lost(id) | Self::Forget(id) => Some(*id),
            Self::Retry => None,
        }
    }
}

/// Ограничение очереди относится только к объёмным кадрам. Команды потери и
/// остановки упорядочены с ними, но не ждут, пока освободится декодер.
#[derive(Default)]
struct Inbox {
    state: Mutex<Pending>,
    wake: Condvar,
}

#[derive(Default)]
struct Pending {
    queue: VecDeque<Command>,
    closed: bool,
}

impl Inbox {
    fn next(&self, retry: Option<Instant>) -> Option<Command> {
        let mut pending = self.state.lock().unwrap();
        loop {
            if pending.closed {
                return None;
            }
            if retry.is_some_and(|due| due <= Instant::now()) {
                return Some(Command::Retry);
            }
            if let Some(command) = pending.queue.pop_front() {
                return Some(command);
            }
            pending = match retry {
                Some(due) => {
                    self.wake
                        .wait_timeout(pending, due.saturating_duration_since(Instant::now()))
                        .unwrap()
                        .0
                }
                None => self.wake.wait(pending).unwrap(),
            };
        }
    }
}

/// Сколько кадров может ждать декодирования. Если декодер не успевает,
/// лишние выбрасываются, и просим опорный кадр.
const QUEUE: usize = 8;

/// Не чаще этого просить опорный кадр у одного показывающего.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);

/// Декодер кадров всех показывающих. Останавливается при удалении.
pub struct Viewer {
    inbox: Arc<Inbox>,
    thread: Option<JoinHandle<()>>,
}

/// Состояние показа одного собеседника.
struct Stream {
    decoder: H264Decoder,
    /// Какой кадр должен прийти следующим.
    expected: Option<u32>,
    /// Потеряли кадр — ждём опорный, а остальные пропускаем.
    waiting_keyframe: bool,
    asked: Option<Instant>,
    retry: Option<Instant>,
}

impl Stream {
    /// Если потерян последний кадр, повторяем подавленный таймером запрос
    /// даже когда у неподвижного экрана больше ни одного пакета не придёт.
    fn ask(&mut self, from: PeerId, final_loss: bool, request: &mut impl FnMut(PeerId)) {
        self.waiting_keyframe = true;
        let now = Instant::now();
        if let Some(due) = self.asked.map(|at| at + KEYFRAME_INTERVAL).filter(|at| *at > now) {
            if final_loss {
                self.retry = Some(due);
            }
        } else {
            self.asked = Some(now);
            self.retry = None;
            request(from);
        }
    }
}

impl Viewer {
    /// `on_frame` получает готовые кадры; `request_keyframe(id)` — когда у
    /// показывающего `id` нужно попросить опорный кадр (потерялись кадры).
    pub fn start(
        mut on_frame: impl FnMut(ViewerFrame) + Send + 'static,
        mut request_keyframe: impl FnMut(PeerId) + Send + 'static,
    ) -> anyhow::Result<Self> {
        let inbox = Arc::new(Inbox::default());
        let worker = inbox.clone();
        let thread = thread::Builder::new().name("vwf-screen-view".into()).spawn(move || {
            crate::audio::lower_thread_priority();
            let mut streams: HashMap<PeerId, Stream> = HashMap::new();
            while let Some(command) = worker.next(streams.values().filter_map(|s| s.retry).min()) {
                let (from, frame) = match command {
                    Command::Frame(from, header, data) => (from, Some((header, data))),
                    Command::Lost(from) => (from, None),
                    Command::Forget(id) => {
                        streams.remove(&id);
                        continue;
                    }
                    Command::Retry => {
                        let now = Instant::now();
                        for (id, stream) in &mut streams {
                            if stream.retry.is_some_and(|due| due <= now) {
                                stream.ask(*id, false, &mut request_keyframe);
                            }
                        }
                        continue;
                    }
                };
                let stream = match streams.entry(from) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => match H264Decoder::new() {
                        Ok(decoder) => e.insert(Stream {
                            decoder,
                            expected: None,
                            waiting_keyframe: true,
                            asked: None,
                            retry: None,
                        }),
                        Err(err) => {
                            eprintln!("{err:#}");
                            continue;
                        }
                    },
                };
                let Some((header, data)) = frame else {
                    stream.ask(from, true, &mut request_keyframe);
                    continue;
                };
                // Пропущенный кадр ломает все следующие до опорного: каждый
                // кадр H.264 — это изменения относительно предыдущего.
                let gap = stream.expected.is_some_and(|n| n != header.frame);
                if !header.keyframe && (stream.waiting_keyframe || gap) {
                    stream.ask(from, false, &mut request_keyframe);
                    continue;
                }
                stream.expected = Some(header.frame.wrapping_add(1));
                // Получили опорный кадр для восстановления или продолжаем целый поток.
                stream.retry = None;
                match stream.decoder.decode(&data) {
                    Ok(Some((width, height, jpeg))) => {
                        stream.waiting_keyframe = false;
                        on_frame(ViewerFrame { from, width, height, jpeg });
                    }
                    Ok(None) => stream.waiting_keyframe = false,
                    Err(_) => {
                        // Декодер мог запутаться — начинаем заново с опорного кадра.
                        if let Ok(decoder) = H264Decoder::new() {
                            stream.decoder = decoder;
                        }
                        stream.ask(from, true, &mut request_keyframe);
                    }
                }
            }
        })?;
        Ok(Self { inbox, thread: Some(thread) })
    }

    /// Пришёл кадр от `from`. `false` — декодер не успевает, кадр выброшен
    /// (поток сам попросит опорный кадр, когда освободится).
    pub fn push(&self, from: PeerId, header: VideoHeader, data: Vec<u8>) -> bool {
        let mut pending = self.inbox.state.lock().unwrap();
        let full =
            pending.queue.iter().filter(|cmd| matches!(cmd, Command::Frame(..))).count() >= QUEUE;
        if full {
            let previous = pending.queue.iter().rev().find(|cmd| cmd.peer() == Some(from));
            if !matches!(previous, Some(Command::Lost(_))) {
                pending.queue.push_back(Command::Lost(from));
            }
        } else {
            pending.queue.push_back(Command::Frame(from, header, data));
        }
        self.inbox.wake.notify_one();
        !full
    }

    /// Больше не смотрим `id` — забыть его декодер.
    pub fn forget(&self, id: PeerId) {
        let mut pending = self.inbox.state.lock().unwrap();
        pending.queue.retain(|cmd| cmd.peer() != Some(id));
        pending.queue.push_back(Command::Forget(id));
        self.inbox.wake.notify_one();
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.inbox.state.lock().unwrap().closed = true;
        self.inbox.wake.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn full_queue_keeps_forget_and_recovers_final_loss() {
        let (requests, requested) = mpsc::channel();
        let (unblock, gate) = mpsc::channel();
        let viewer = Viewer::start(
            |_| {},
            move |id| {
                requests.send(id).unwrap();
                if id == 1 {
                    gate.recv_timeout(Duration::from_secs(3)).unwrap();
                }
            },
        )
        .unwrap();
        let wait = Duration::from_secs(2);
        let delta = VideoHeader { keyframe: false, ..Default::default() };
        // У 3 уже был запрос: потеря его последнего кадра должна пережить
        // ограничение частоты запросов, даже если все остальные пакеты замрут.
        assert!(viewer.push(3, delta, vec![]));
        assert_eq!(requested.recv_timeout(wait).unwrap(), 3);
        assert!(viewer.push(1, delta, vec![]));
        assert_eq!(requested.recv_timeout(wait).unwrap(), 1);
        for _ in 0..QUEUE {
            assert!(viewer.push(2, delta, vec![]));
        }
        assert!(!viewer.push(3, delta, vec![]));
        let now = Instant::now();
        viewer.forget(2);
        assert!(now.elapsed() < Duration::from_millis(200));
        unblock.send(()).unwrap();
        assert_eq!(requested.recv_timeout(wait).unwrap(), 3);
    }
}

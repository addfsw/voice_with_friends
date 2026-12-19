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

/// Сколько кадров одного собеседника может ждать декодирования. Если декодер
/// не успевает, лишние дельта-кадры выбрасываются, а опорный вытесняет старые.
const PEER_QUEUE: usize = 3;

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
    /// Если запрос опорного кадра подавлен ограничителем частоты, всегда ставим
    /// таймер повтора: при неподвижном экране больше ни одного пакета может не прийти.
    fn ask(&mut self, from: PeerId, request: &mut impl FnMut(PeerId)) {
        self.waiting_keyframe = true;
        let now = Instant::now();
        if let Some(due) = self.asked.map(|at| at + KEYFRAME_INTERVAL).filter(|at| *at > now) {
            self.retry = Some(due);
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
                                stream.ask(*id, &mut request_keyframe);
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
                    stream.ask(from, &mut request_keyframe);
                    continue;
                };
                // Пропущенный кадр ломает все следующие до опорного: каждый
                // кадр H.264 — это изменения относительно предыдущего.
                let gap = stream.expected.is_some_and(|n| n != header.frame);
                if !header.keyframe && (stream.waiting_keyframe || gap) {
                    stream.ask(from, &mut request_keyframe);
                    continue;
                }
                stream.expected = Some(header.frame.wrapping_add(1));
                match stream.decoder.decode(&data) {
                    Ok(Some((width, height, jpeg))) => {
                        stream.waiting_keyframe = false;
                        stream.retry = None;
                        on_frame(ViewerFrame { from, width, height, jpeg });
                    }
                    Ok(None) => {}
                    Err(_) => {
                        // Декодер мог запутаться — начинаем заново с опорного кадра.
                        if let Ok(decoder) = H264Decoder::new() {
                            stream.decoder = decoder;
                        }
                        stream.ask(from, &mut request_keyframe);
                    }
                }
            }
        })?;
        Ok(Self { inbox, thread: Some(thread) })
    }

    /// Пришёл кадр от `from`. `false` — очередь этого собеседника заполнена,
    /// кадр выброшен (поток сам попросит опорный кадр, когда освободится).
    /// Опорный кадр сбрасывает устаревшие кадры этого же собеседника.
    pub fn push(&self, from: PeerId, header: VideoHeader, data: Vec<u8>) -> bool {
        let mut pending = self.inbox.state.lock().unwrap();
        if header.keyframe {
            pending.queue.retain(|cmd| match cmd {
                Command::Frame(p, ..) | Command::Lost(p) => *p != from,
                Command::Forget(_) | Command::Retry => true,
            });
            pending.queue.push_back(Command::Frame(from, header, data));
            self.inbox.wake.notify_one();
            return true;
        }
        let full = pending
            .queue
            .iter()
            .filter(|cmd| matches!(cmd, Command::Frame(p, ..) if *p == from))
            .count()
            >= PEER_QUEUE;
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
        for _ in 0..PEER_QUEUE {
            assert!(viewer.push(2, delta, vec![]));
            assert!(viewer.push(3, delta, vec![]));
        }
        assert!(!viewer.push(3, delta, vec![]));
        let now = Instant::now();
        viewer.forget(2);
        assert!(now.elapsed() < Duration::from_millis(200));
        unblock.send(()).unwrap();
        assert_eq!(requested.recv_timeout(wait).unwrap(), 3);
    }

    #[test]
    fn static_screen_gap_within_interval_schedules_retry() {
        let (requests, requested) = mpsc::channel();
        let viewer = Viewer::start(|_| {}, move |id| requests.send(id).unwrap()).unwrap();
        let wait = Duration::from_secs(2);
        let frame1 = VideoHeader { frame: 1, keyframe: false, ..Default::default() };
        let frame3 = VideoHeader { frame: 3, keyframe: false, ..Default::default() };
        assert!(viewer.push(7, frame1, vec![]));
        assert_eq!(requested.recv_timeout(wait).unwrap(), 7);
        let asked_at = Instant::now();
        // Пропуск кадра (frame 3 сразу после frame 1) в пределах KEYFRAME_INTERVAL:
        // новых кадров больше не будет, но повтор должен сработать сам.
        assert!(viewer.push(7, frame3, vec![]));
        assert_eq!(requested.recv_timeout(wait).unwrap(), 7);
        assert!(asked_at.elapsed() >= KEYFRAME_INTERVAL / 2);
    }

    #[test]
    fn per_peer_queue_drops_old_frames_when_keyframe_arrives() {
        use super::super::capture::{Image, PixelFormat};
        use super::super::codec::H264Encoder;

        let make_frame = |shift: u32| {
            let (w, h) = (64u32, 48u32);
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for y in 0..h {
                for x in 0..w {
                    let v = (((x + shift) / 16 + y / 16) % 2 * 200 + 30) as u8;
                    rgba.extend_from_slice(&[v, (x % 256) as u8, (y % 256) as u8, 255]);
                }
            }
            Image { width: w, height: h, format: PixelFormat::Rgba, rgba }
        };

        let mut enc1 = H264Encoder::new(64, 48, 30, 500_000).unwrap();
        let (key1, is_k1) = enc1.encode(&make_frame(0), true).unwrap().unwrap();
        assert!(is_k1);
        let mut enc2 = H264Encoder::new(64, 48, 30, 500_000).unwrap();
        let (key2, is_k2) = enc2.encode(&make_frame(8), true).unwrap().unwrap();
        assert!(is_k2);

        let (decoded_tx, decoded_rx) = mpsc::channel();
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let (unblock_tx, unblock_rx) = mpsc::channel();
        let viewer = Viewer::start(
            move |frame| decoded_tx.send(frame.from).unwrap(),
            move |id| {
                if id == 99 {
                    blocked_tx.send(()).unwrap();
                    unblock_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                }
            },
        )
        .unwrap();

        let delta = VideoHeader { keyframe: false, ..Default::default() };
        assert!(viewer.push(99, delta, vec![]));
        blocked_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        for i in 0..3 {
            assert!(viewer.push(
                1,
                VideoHeader { frame: i, keyframe: false, ..Default::default() },
                vec![]
            ));
        }
        assert!(!viewer.push(
            1,
            VideoHeader { frame: 3, keyframe: false, ..Default::default() },
            vec![]
        ));
        assert!(viewer.push(
            1,
            VideoHeader { frame: 4, keyframe: true, ..Default::default() },
            key1
        ));
        assert!(viewer.push(
            2,
            VideoHeader { frame: 0, keyframe: true, ..Default::default() },
            key2
        ));

        unblock_tx.send(()).unwrap();
        let mut got = vec![
            decoded_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            decoded_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ];
        got.sort_unstable();
        assert_eq!(got, vec![1, 2]);
    }
}

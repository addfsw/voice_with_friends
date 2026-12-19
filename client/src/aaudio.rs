//! Звук на Android: напрямую через AAudio, в режиме «разговор».
//!
//! cpal открывает микрофон как для распознавания речи, без обработки. Нам же
//! нужен режим звонка (`VOICE_COMMUNICATION`): тогда телефон сам вычитает из
//! микрофона то, что играет его динамик (эхоподавление), и приглушает шум, —
//! как в обычном звонке или мессенджере. Звук собеседников при этом идёт как
//! голос в разговоре: куда именно (громкий динамик, динамик у уха,
//! гарнитура), решает система (см. `MainActivity.kt`).
//!
//! Микрофон и динамик здесь всегда системные: устройство выбирает Android,
//! поэтому длинного списка «микрофонов» и «динамиков» на телефоне нет.
//!
//! Когда система переключает звук (вставили наушники, подключилась
//! Bluetooth-гарнитура), AAudio закрывает поток с ошибкой «отключён». Тогда
//! поток открывается заново в отдельном потоке — звонок не прерывается.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::aaudio_state::{Reopen, ReopenFailure, ReopenState, next_reopen_retry};
use crate::audio::Wakeup;
use anyhow::Context;
use ndk::audio::{
    AudioCallbackResult, AudioContentType, AudioDirection, AudioError, AudioFormat,
    AudioInputPreset, AudioPerformanceMode, AudioSharingMode, AudioStream, AudioStreamBuilder,
    AudioUsage,
};
use vwf_proto::SAMPLE_RATE;

/// Обработчик порции звука (моно). Для микрофона — читает сэмплы, для
/// динамика — заполняет их. Вызывается в потоке реального времени: без
/// блокировок и выделения памяти.
pub(crate) type Process = Box<dyn FnMut(&mut [f32]) + Send>;

/// Большие порции обрабатываем частями, чтобы не расширять буфер в колбэке.
const MAX_FRAMES: usize = 16_384;

/// Открытый поток AAudio. Пока значение живо — звук идёт.
pub(crate) struct Stream {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

struct Shared {
    input: bool,
    /// Частота и число каналов текущего маршрута (динамик, гарнитура).
    sample_rate: Arc<AtomicU32>,
    channels: AtomicU32,
    process: Mutex<Option<Process>>,
    stream: Mutex<Option<SendStream>>,
    reopen: ReopenState,
    wakeup: Wakeup,
}

/// AAudio разрешает запускать, останавливать и закрывать поток из любого
/// потока (кроме его собственных колбэков).
struct SendStream(AudioStream);
// SAFETY: см. выше; сам указатель на поток не меняется.
unsafe impl Send for SendStream {}

impl Stream {
    /// Открывает системный микрофон (`input`) или вывод. Звук не идёт, пока
    /// не вызван [`Stream::start`].
    pub(crate) fn open(input: bool) -> anyhow::Result<Self> {
        let shared = Arc::new(Shared {
            input,
            sample_rate: Arc::new(AtomicU32::new(SAMPLE_RATE)),
            channels: AtomicU32::new(1),
            process: Mutex::new(None),
            stream: Mutex::new(None),
            reopen: ReopenState::default(),
            wakeup: Wakeup::default(),
        });
        let mut slot = shared.stream.lock().unwrap();
        let stream = open_stream(&shared).with_context(|| {
            if input {
                "не удалось открыть микрофон"
            } else {
                "не удалось открыть динамик"
            }
        })?;
        let worker_shared = shared.clone();
        let worker = thread::Builder::new()
            .name("vwf-aaudio".into())
            .spawn(move || reopen(&worker_shared))
            .context("не удалось запустить восстановление звука")?;
        // При отказе spawn локальный stream закрывается здесь, даже если ещё идёт error-колбэк.
        *slot = Some(SendStream(stream));
        drop(slot);
        Ok(Self { shared, worker: Some(worker) })
    }

    pub(crate) fn sample_rate(&self) -> Arc<AtomicU32> {
        self.shared.sample_rate.clone()
    }

    pub(crate) fn channels(&self) -> u16 {
        self.shared.channels.load(Ordering::Relaxed) as u16
    }

    /// Запускает звук: `process` получает (микрофон) или заполняет (динамик)
    /// моно-сэмплы на частоте [`Stream::sample_rate`].
    pub(crate) fn start(&self, process: Process) -> anyhow::Result<()> {
        let slot = self.shared.stream.lock().unwrap();
        *self.shared.process.lock().unwrap() = Some(process);
        if let Some(stream) = slot.as_ref() {
            match stream.0.request_start() {
                Ok(()) => {}
                Err(AudioError::Disconnected) => {
                    self.shared.reopen.disconnected();
                    self.shared.wakeup.wake();
                }
                Err(e) => return Err(e).context("не удалось запустить звук"),
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        {
            let mut slot = self.shared.stream.lock().unwrap();
            self.shared.reopen.close();
            if let Some(stream) = slot.take() {
                let _ = stream.0.request_stop();
            }
        }
        self.shared.wakeup.wake();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn open_stream(shared: &Arc<Shared>) -> Result<AudioStream, AudioError> {
    let mut builder = AudioStreamBuilder::new()?
        .direction(if shared.input { AudioDirection::Input } else { AudioDirection::Output })
        .sharing_mode(AudioSharingMode::Shared)
        .channel_count(1)
        .format(AudioFormat::PCM_Float);
    builder = if shared.input {
        // Без «быстрого» пути: на нём телефон не включает эхоподавление.
        builder
            .input_preset(AudioInputPreset::VoiceCommunication)
            .performance_mode(AudioPerformanceMode::None)
    } else {
        builder
            .usage(AudioUsage::VoiceCommunication)
            .content_type(AudioContentType::Speech)
            .performance_mode(AudioPerformanceMode::LowLatency)
    };

    let input = shared.input;
    let weak = Arc::downgrade(shared);
    let mut scratch = vec![0.0f32; MAX_FRAMES];
    let data = move |stream: &AudioStream, data: *mut c_void, frames: i32| {
        if frames <= 0 || data.is_null() {
            return AudioCallbackResult::Continue;
        }
        let Some(shared) = weak.upgrade() else {
            return AudioCallbackResult::Stop;
        };
        let channels = stream.channel_count() as usize;
        let Some(len) = (frames as usize).checked_mul(channels) else {
            return AudioCallbackResult::Stop;
        };
        if len > isize::MAX as usize / size_of::<f32>() {
            return AudioCallbackResult::Stop;
        }
        // SAFETY: AAudio передаёт буфер ровно на `frames` кадров в формате потока.
        match stream.format() {
            AudioFormat::PCM_Float if channels == 1 => {
                let data = unsafe { std::slice::from_raw_parts_mut(data as *mut f32, len) };
                run_mono(&shared, input, data);
            }
            AudioFormat::PCM_Float => {
                if !input {
                    unsafe { std::ptr::write_bytes(data.cast::<f32>(), 0, len) };
                }
                let data = unsafe { std::slice::from_raw_parts_mut(data as *mut f32, len) };
                for block in data.chunks_mut(MAX_FRAMES * channels) {
                    let mono = &mut scratch[..block.len() / channels];
                    run(&shared, input, mono, channels, block, |s| s, |s| s);
                }
            }
            AudioFormat::PCM_I16 => {
                if !input {
                    unsafe { std::ptr::write_bytes(data.cast::<i16>(), 0, len) };
                }
                let data = unsafe { std::slice::from_raw_parts_mut(data as *mut i16, len) };
                for block in data.chunks_mut(MAX_FRAMES * channels) {
                    let mono = &mut scratch[..block.len() / channels];
                    run(
                        &shared,
                        input,
                        mono,
                        channels,
                        block,
                        |s| s as f32 / 32768.0,
                        |s| (s.clamp(-1.0, 1.0) * 32767.0) as i16,
                    );
                }
            }
            _ => return AudioCallbackResult::Stop,
        }
        AudioCallbackResult::Continue
    };

    let weak = Arc::downgrade(shared);
    let error = move |_: &AudioStream, _: AudioError| {
        if let Some(shared) = weak.upgrade() {
            shared.reopen.disconnected();
            shared.wakeup.wake();
        }
    };

    let stream =
        builder.data_callback(Box::new(data)).error_callback(Box::new(error)).open_stream()?;
    if !matches!(stream.format(), AudioFormat::PCM_Float | AudioFormat::PCM_I16)
        || !(1..=u16::MAX as i32).contains(&stream.channel_count())
        || stream.sample_rate() <= 0
    {
        return Err(AudioError::InvalidFormat);
    }
    // Первый колбэк нового маршрута уже должен увидеть его настоящую частоту.
    shared.sample_rate.store(stream.sample_rate() as u32, Ordering::Relaxed);
    shared.channels.store(stream.channel_count() as u32, Ordering::Relaxed);
    Ok(stream)
}

/// Прямой путь для моно `PCM_Float`: без промежуточного обнуления и копирования.
fn run_mono(shared: &Shared, input: bool, data: &mut [f32]) {
    let Ok(mut guard) = shared.process.try_lock() else {
        if !input {
            data.fill(0.0);
        }
        return;
    };
    let Some(process) = guard.as_mut() else {
        if !input {
            data.fill(0.0);
        }
        return;
    };
    process(data);
}

/// Перекладывает звук между буфером AAudio (`data`, `channels` каналов) и
/// обработчиком (моно, `mono`).
fn run<T: Copy>(
    shared: &Shared,
    input: bool,
    mono: &mut [f32],
    channels: usize,
    data: &mut [T],
    to_f32: impl Fn(T) -> f32,
    from_f32: impl Fn(f32) -> T,
) {
    // Не ждём: обработчик занят только в момент замены (см. `start`).
    let Ok(mut guard) = shared.process.try_lock() else {
        if !input {
            data.fill(from_f32(0.0));
        }
        return;
    };
    let Some(process) = guard.as_mut() else {
        if !input {
            data.fill(from_f32(0.0));
        }
        return;
    };
    if input {
        for (out, frame) in mono.iter_mut().zip(data.chunks_exact(channels)) {
            *out = frame.iter().map(|&s| to_f32(s)).sum::<f32>() / channels as f32;
        }
        process(mono);
    } else {
        process(mono);
        for (frame, &sample) in data.chunks_exact_mut(channels).zip(mono.iter()) {
            frame.fill(from_f32(sample));
        }
    }
}

/// Открывает поток заново после отключения (сменилось устройство).
fn reopen(shared: &Arc<Shared>) {
    shared.wakeup.register();
    let mut handled = 0;
    let mut failures: u32 = 0;
    loop {
        let mut slot = shared.stream.lock().unwrap();
        let epoch = match shared.reopen.next(handled) {
            Reopen::Closed => return,
            Reopen::Wait => {
                drop(slot);
                thread::park();
                continue;
            }
            Reopen::Open(epoch) => epoch,
        };
        if let Some(old) = slot.take() {
            let _ = old.0.request_stop();
        }
        match open_stream(shared).and_then(|stream| {
            if shared.process.lock().unwrap().is_some() {
                stream.request_start()?;
            }
            Ok(stream)
        }) {
            Ok(stream) => {
                *slot = Some(SendStream(stream));
                handled = epoch;
                failures = 0;
            }
            Err(e) => {
                drop(slot);
                failures = failures.saturating_add(1);
                if failures <= 3 || failures.is_multiple_of(10) {
                    eprintln!("звук: не удалось открыть заново (попытка {failures}): {e:?}");
                }
                let ReopenFailure::Retry(delay) = next_reopen_retry(failures);
                shared.wakeup.wait(delay);
            }
        }
    }
}

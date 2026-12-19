//! Работа со звуковой картой через `cpal` (на Windows это WASAPI). На Android —
//! напрямую через AAudio в режиме звонка, с эхоподавлением телефона (см.
//! `aaudio.rs`).
//!
//! Аудиоколбэки вызываются системой в отдельном потоке реального времени: в них
//! нельзя ждать блокировок, выделять память и делать что-то долгое, иначе
//! будут щелчки и пропуски. Поэтому колбэки только перекладывают сэмплы
//! в lock-free кольцевые буферы, а кодирование и микширование происходят
//! в обычных потоках (см. `pipeline`).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::Thread;
use std::time::Duration;
#[cfg(not(target_os = "android"))]
use std::time::Instant;

#[cfg(not(target_os = "android"))]
use anyhow::{Context, bail};
#[cfg(not(target_os = "android"))]
use cpal::StreamConfig;
#[cfg(not(target_os = "android"))]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
#[cfg(not(target_os = "android"))]
use cpal::{Device, FromSample, SampleFormat, SizedSample};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use vwf_proto::{FRAME_SAMPLES, SAMPLE_RATE};

use crate::resample::Resampler;

/// Формат аудиопотока устройства (число каналов и частота дискретизации).
/// Не зависит от `cpal`, чтобы на Android можно было обходиться без него.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioStreamConfig {
    pub channels: u16,
    pub sample_rate: u32,
}

/// Размер стекового буфера для пакетного обмена с кольцевым буфером в RT-колбэках.
const RT_BATCH: usize = 256;

/// Сигнал «в кольцевом буфере что-то изменилось» от аудиоколбэка рабочему потоку.
///
/// Вместо того чтобы проверять буфер по таймеру (и терять в среднем половину
/// периода опроса), поток спит, пока колбэк его не разбудит. Будить поток
/// из аудиоколбэка безопасно: `unpark` не блокируется и не выделяет память.
#[derive(Default)]
pub struct Wakeup {
    thread: OnceLock<Thread>,
}

impl Wakeup {
    /// Вызывается один раз из потока, который будет ждать сигналов.
    pub fn register(&self) {
        let _ = self.thread.set(std::thread::current());
    }

    pub fn wake(&self) {
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }

    /// Ждёт сигнала, но не дольше `timeout`.
    pub fn wait(&self, timeout: Duration) {
        std::thread::park_timeout(timeout);
    }
}

/// Имена устройств для выбора в интерфейсе.
#[derive(Debug, Clone, Default)]
pub struct DeviceList {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

/// Повышает приоритет текущего потока: для потоков, которые обрабатывают
/// звук. Если они опоздают хотя бы на 20 мс (например, процессор занят
/// сжатием видео для демонстрации экрана), в звуке будет щелчок или провал.
/// Не получилось (в Linux нужны права) — не страшно.
pub(crate) fn raise_thread_priority() {
    let _ = thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Max);
}

/// Понижает приоритет текущего потока: для тяжёлой фоновой работы
/// (демонстрация экрана), чтобы она не отнимала время у звука.
pub(crate) fn lower_thread_priority() {
    let _ = thread_priority::set_current_thread_priority(thread_priority::ThreadPriority::Min);
}

/// На Android выбирать устройства не нужно: звук идёт туда, куда его
/// направляет система (громкий динамик, у уха, гарнитура).
#[cfg(target_os = "android")]
pub fn device_list() -> anyhow::Result<DeviceList> {
    Ok(DeviceList::default())
}

#[cfg(not(target_os = "android"))]
pub fn device_list() -> anyhow::Result<DeviceList> {
    let host = cpal::default_host();
    Ok(DeviceList {
        inputs: host.input_devices()?.map(|d| device_name(&d)).collect(),
        outputs: host.output_devices()?.map(|d| device_name(&d)).collect(),
        default_input: host.default_input_device().map(|d| device_name(&d)),
        default_output: host.default_output_device().map(|d| device_name(&d)),
    })
}

/// Печатает все устройства ввода и вывода.
pub fn list_devices() -> anyhow::Result<()> {
    let list = device_list()?;
    println!("Микрофоны:");
    for name in &list.inputs {
        let mark = if Some(name) == list.default_input.as_ref() {
            " (по умолчанию)"
        } else {
            ""
        };
        println!("  {name}{mark}");
    }
    println!("Динамики/наушники:");
    for name in &list.outputs {
        let mark = if Some(name) == list.default_output.as_ref() {
            " (по умолчанию)"
        } else {
            ""
        };
        println!("  {name}{mark}");
    }
    Ok(())
}

#[cfg(not(target_os = "android"))]
/// Имя устройства, как его показывает Windows: «Микрофон (USB Audio Device)».
/// Полное описание cpal дописывает к нему тип и подключение
/// («[Microphone] via USB») — это лишнее.
fn device_name(device: &Device) -> String {
    device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "<без имени>".into())
}

#[cfg(not(target_os = "android"))]
/// Ищет устройство по точному имени, затем по части имени (без учёта регистра),
/// или берёт устройство по умолчанию.
fn find_device(input: bool, name: Option<&str>) -> anyhow::Result<Device> {
    let host = cpal::default_host();
    let Some(pattern) = name else {
        let device = if input { host.default_input_device() } else { host.default_output_device() };
        return device.context(if input {
            "в системе нет микрофона по умолчанию"
        } else {
            "в системе нет устройства вывода по умолчанию"
        });
    };
    let devices: Vec<(String, Device)> = if input {
        host.input_devices()?.map(|d| (device_name(&d), d)).collect()
    } else {
        host.output_devices()?.map(|d| (device_name(&d), d)).collect()
    };
    let lower = pattern.to_lowercase();
    let index = devices
        .iter()
        .position(|(name, _)| name == pattern)
        .or_else(|| devices.iter().position(|(name, _)| name.to_lowercase().contains(&lower)))
        // Имя, сохранённое прежними версиями: «Имя [Microphone] via USB».
        .or_else(|| devices.iter().position(|(name, _)| pattern.starts_with(&format!("{name} "))))
        .with_context(|| format!("не найдено устройство «{pattern}» (см. команду `devices`)"))?;
    Ok(devices.into_iter().nth(index).expect("индекс из того же списка").1)
}

#[cfg(not(target_os = "android"))]
/// Предпочитаем 48 кГц, если устройство их умеет, — тогда не нужен ресемплинг.
fn pick_config(device: &Device, input: bool) -> anyhow::Result<cpal::SupportedStreamConfig> {
    let default =
        if input { device.default_input_config()? } else { device.default_output_config()? };
    if default.sample_rate() == SAMPLE_RATE {
        return Ok(default);
    }
    let ranges: Vec<cpal::SupportedStreamConfigRange> = if input {
        device.supported_input_configs()?.collect()
    } else {
        device.supported_output_configs()?.collect()
    };
    Ok(ranges
        .into_iter()
        .filter(|r| {
            r.channels() == default.channels() && r.sample_format() == default.sample_format()
        })
        .find_map(|r| r.try_with_sample_rate(SAMPLE_RATE))
        .unwrap_or(default))
}

#[cfg(not(target_os = "android"))]
/// Обработчик ошибок аудиопотока.
///
/// Отдельно считается xrun: система не успела передать нам данные с микрофона,
/// и кусочек звука потерялся (на слух — щелчок). Это не авария, поток продолжает
/// работать, поэтому здесь только увеличиваем счётчик, а сообщает о сбоях
/// основной поток (см. `GlitchCounter`). Печатать из аудиопотока нельзя:
/// вывод в консоль может заблокироваться и сам вызвать новые сбои.
///
/// Первую секунду после запуска xrun'ы не считаем: WASAPI часто выдаёт их,
/// пока аудиодвижок Windows раскручивается.
fn stream_error_handler(xruns: Arc<AtomicU64>) -> impl FnMut(cpal::Error) + Send + 'static {
    let started = Instant::now();
    move |err| {
        if err.kind() != cpal::ErrorKind::Xrun || started.elapsed() >= Duration::from_secs(1) {
            xruns.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(not(target_os = "android"))]
type StreamHandle = cpal::Stream;
#[cfg(target_os = "android")]
type StreamHandle = crate::aaudio::Stream;

/// Запущенный захват с микрофона. Пока значение живо — микрофон пишет.
pub struct Capture {
    _stream: StreamHandle,
    pub device_name: String,
    pub config: AudioStreamConfig,
    /// Сколько раз система теряла кусочки звука с микрофона.
    pub glitches: Arc<AtomicU64>,
}

/// Начинает захват. Возвращает поток и потребителя кольцевого буфера,
/// в котором появляются моно-сэмплы f32 на частоте 48 кГц.
/// После каждой порции звука колбэк будит `wakeup`.
#[cfg(not(target_os = "android"))]
pub fn start_capture(
    name: Option<&str>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<(Capture, HeapCons<f32>)> {
    let device = find_device(true, name)?;
    let supported = pick_config(&device, true)?;
    #[allow(unused_mut)]
    let mut config = supported.config();
    // В WASAPI размер буфера захвата по умолчанию — около 20 мс. Если поток cpal
    // хоть раз опоздает сильнее (драйверы, энергосбережение), Windows выбросит
    // данные, и будет щелчок. Буфер на 100 мс даёт запас. Задержку это
    // не увеличивает: cpal забирает всё, что накопилось, при каждом пробуждении.
    #[cfg(target_os = "windows")]
    {
        config.buffer_size = cpal::BufferSize::Fixed(config.sample_rate / 10);
    }
    let glitches = Arc::new(AtomicU64::new(0));
    // Секунда запаса: если поток кодирования ненадолго подвиснет, звук не потеряется.
    let (producer, consumer) = HeapRb::<f32>::new(SAMPLE_RATE as usize).split();

    let stream = match supported.sample_format() {
        SampleFormat::F32 if config.channels == 1 && config.sample_rate == SAMPLE_RATE => {
            build_input_f32_mono(&device, config, producer, &glitches, wakeup.clone())
        }
        SampleFormat::F32 => {
            build_input::<f32>(&device, config, producer, &glitches, wakeup.clone())
        }
        SampleFormat::I16 => {
            build_input::<i16>(&device, config, producer, &glitches, wakeup.clone())
        }
        SampleFormat::I32 => {
            build_input::<i32>(&device, config, producer, &glitches, wakeup.clone())
        }
        SampleFormat::U16 => {
            build_input::<u16>(&device, config, producer, &glitches, wakeup.clone())
        }
        SampleFormat::U8 => build_input::<u8>(&device, config, producer, &glitches, wakeup.clone()),
        SampleFormat::F64 => {
            build_input::<f64>(&device, config, producer, &glitches, wakeup.clone())
        }
        other => bail!("формат сэмплов микрофона {other} не поддерживается"),
    }?;
    stream.play()?;
    let stream_config =
        AudioStreamConfig { channels: config.channels, sample_rate: config.sample_rate };
    Ok((
        Capture {
            _stream: stream,
            device_name: device_name(&device),
            config: stream_config,
            glitches,
        },
        consumer,
    ))
}

#[cfg(not(target_os = "android"))]
fn build_input_f32_mono(
    device: &Device,
    config: StreamConfig,
    mut producer: HeapProd<f32>,
    glitches: &Arc<AtomicU64>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<cpal::Stream> {
    let stream = device.build_input_stream(
        config,
        move |data: &[f32], _: &cpal::InputCallbackInfo| {
            // Буфер переполнен — значит, его никто не читает; просто теряем звук.
            let _ = producer.push_slice(data);
            if producer.occupied_len() >= FRAME_SAMPLES {
                wakeup.wake();
            }
        },
        stream_error_handler(glitches.clone()),
        None,
    )?;
    Ok(stream)
}

#[cfg(not(target_os = "android"))]
fn build_input<T>(
    device: &Device,
    config: StreamConfig,
    mut producer: HeapProd<f32>,
    glitches: &Arc<AtomicU64>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let mut resampler = Resampler::new(config.sample_rate, SAMPLE_RATE);
    let mut batch = [0.0f32; RT_BATCH];
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let mut n = 0usize;
            for frame in data.chunks_exact(channels) {
                // Сводим все каналы микрофона в моно.
                let mono =
                    frame.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() / channels as f32;
                resampler.push(mono, |s| {
                    batch[n] = s;
                    n += 1;
                    if n == batch.len() {
                        // Буфер переполнен — значит, его никто не читает; просто теряем звук.
                        let _ = producer.push_slice(&batch);
                        n = 0;
                    }
                });
            }
            if n > 0 {
                let _ = producer.push_slice(&batch[..n]);
            }
            if producer.occupied_len() >= FRAME_SAMPLES {
                wakeup.wake();
            }
        },
        stream_error_handler(glitches.clone()),
        None,
    )?;
    Ok(stream)
}

/// Запущенное воспроизведение. Пока значение живо — звук играет.
pub struct Playback {
    _stream: StreamHandle,
    pub device_name: String,
    pub config: AudioStreamConfig,
    /// На Android маршрут и частота устройства могут смениться прямо во время звонка.
    pub sample_rate: Arc<AtomicU32>,
    /// Сколько раз воспроизведению не хватило звука (или система сообщила о сбое).
    pub glitches: Arc<AtomicU64>,
}

/// Начинает воспроизведение. Возвращает поток и производителя кольцевого буфера:
/// в него надо класть моно-сэмплы f32 на частоте **устройства** (`config.sample_rate`).
/// Если данных не хватает, играет тишина.
/// После каждой порции звука колбэк будит `wakeup`, чтобы микшер долил новую.
#[cfg(not(target_os = "android"))]
pub fn start_playback(
    name: Option<&str>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<(Playback, HeapProd<f32>)> {
    let device = find_device(false, name)?;
    let supported = pick_config(&device, false)?;
    let config = supported.config();
    let (producer, consumer) = HeapRb::<f32>::new(config.sample_rate as usize / 2).split();
    let glitches = Arc::new(AtomicU64::new(0));

    let stream = match supported.sample_format() {
        SampleFormat::F32 if config.channels == 1 => {
            build_output_f32_mono(&device, config, consumer, &glitches, wakeup.clone())
        }
        SampleFormat::F32 => {
            build_output::<f32>(&device, config, consumer, &glitches, wakeup.clone())
        }
        SampleFormat::I16 => {
            build_output::<i16>(&device, config, consumer, &glitches, wakeup.clone())
        }
        SampleFormat::I32 => {
            build_output::<i32>(&device, config, consumer, &glitches, wakeup.clone())
        }
        SampleFormat::U16 => {
            build_output::<u16>(&device, config, consumer, &glitches, wakeup.clone())
        }
        SampleFormat::U8 => {
            build_output::<u8>(&device, config, consumer, &glitches, wakeup.clone())
        }
        SampleFormat::F64 => {
            build_output::<f64>(&device, config, consumer, &glitches, wakeup.clone())
        }
        other => bail!("формат сэмплов устройства вывода {other} не поддерживается"),
    }?;
    stream.play()?;
    let stream_config =
        AudioStreamConfig { channels: config.channels, sample_rate: config.sample_rate };
    Ok((
        Playback {
            _stream: stream,
            device_name: device_name(&device),
            sample_rate: Arc::new(AtomicU32::new(config.sample_rate)),
            config: stream_config,
            glitches,
        },
        producer,
    ))
}

#[cfg(not(target_os = "android"))]
fn build_output_f32_mono(
    device: &Device,
    config: StreamConfig,
    mut consumer: HeapCons<f32>,
    glitches: &Arc<AtomicU64>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<cpal::Stream> {
    let underruns = glitches.clone();
    // Пока микшер не положил в буфер первые данные, пустой буфер — норма.
    let mut primed = false;
    let stream = device.build_output_stream(
        config,
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            let popped = consumer.pop_slice(data);
            if popped > 0 {
                primed = true;
            }
            if popped < data.len() {
                data[popped..].fill(0.0);
                // Микшер держит буфер заполненным всегда, даже тишиной, так что
                // нехватка данных означает, что он не успел, — это слышно как щелчок.
                if primed {
                    underruns.fetch_add(1, Ordering::Relaxed);
                }
            }
            wakeup.wake();
        },
        stream_error_handler(glitches.clone()),
        None,
    )?;
    Ok(stream)
}

#[cfg(not(target_os = "android"))]
fn build_output<T>(
    device: &Device,
    config: StreamConfig,
    mut consumer: HeapCons<f32>,
    glitches: &Arc<AtomicU64>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let underruns = glitches.clone();
    // Пока микшер не положил в буфер первые данные, пустой буфер — норма.
    let mut primed = false;
    let mut batch = [0.0f32; RT_BATCH];
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            let mut starved = false;
            for chunk in data.chunks_mut(batch.len() * channels) {
                let frame_count = chunk.len() / channels;
                let popped = consumer.pop_slice(&mut batch[..frame_count]);
                if popped > 0 {
                    primed = true;
                }
                if popped < frame_count {
                    batch[popped..frame_count].fill(0.0);
                    starved = true;
                }
                // Моно-голос одинаково во все каналы.
                for (frame, &sample) in chunk.chunks_exact_mut(channels).zip(&batch[..frame_count])
                {
                    frame.fill(T::from_sample(sample));
                }
            }
            // Микшер держит буфер заполненным всегда, даже тишиной, так что
            // нехватка данных означает, что он не успел, — это слышно как щелчок.
            if starved && primed {
                underruns.fetch_add(1, Ordering::Relaxed);
            }
            wakeup.wake();
        },
        stream_error_handler(glitches.clone()),
        None,
    )?;
    Ok(stream)
}

/// Захват на Android: системный микрофон в режиме звонка (`name` не нужен).
#[cfg(target_os = "android")]
pub fn start_capture(
    _name: Option<&str>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<(Capture, HeapCons<f32>)> {
    let stream = crate::aaudio::Stream::open(true)?;
    let rate = stream.sample_rate();
    let config = AudioStreamConfig {
        channels: stream.channels(),
        sample_rate: rate.load(Ordering::Relaxed),
    };
    let (mut producer, consumer) = HeapRb::<f32>::new(SAMPLE_RATE as usize).split();
    let mut resampler = Resampler::new(config.sample_rate, SAMPLE_RATE);
    let mut batch = [0.0f32; RT_BATCH];
    stream.start(Box::new(move |samples: &mut [f32]| {
        let src_rate = rate.load(Ordering::Relaxed);
        resampler.set_rates(src_rate, SAMPLE_RATE);
        if src_rate == SAMPLE_RATE {
            let _ = producer.push_slice(samples);
        } else {
            let mut n = 0usize;
            for &sample in samples.iter() {
                resampler.push(sample, |s| {
                    batch[n] = s;
                    n += 1;
                    if n == batch.len() {
                        let _ = producer.push_slice(&batch);
                        n = 0;
                    }
                });
            }
            if n > 0 {
                let _ = producer.push_slice(&batch[..n]);
            }
        }
        if producer.occupied_len() >= FRAME_SAMPLES {
            wakeup.wake();
        }
    }))?;
    let capture = Capture {
        _stream: stream,
        device_name: "Микрофон телефона".into(),
        config,
        glitches: Arc::new(AtomicU64::new(0)),
    };
    Ok((capture, consumer))
}

/// При смене гарнитуры AAudio переоткрывает поток, сохраняя тот же буфер воспроизведения.
#[cfg(any(target_os = "android", test))]
fn android_playback_capacity(sample_rate: u32) -> usize {
    sample_rate.max(SAMPLE_RATE) as usize / 2
}

/// Воспроизведение на Android: голос в разговоре, устройство выбирает система.
#[cfg(target_os = "android")]
pub fn start_playback(
    _name: Option<&str>,
    wakeup: Arc<Wakeup>,
) -> anyhow::Result<(Playback, HeapProd<f32>)> {
    let stream = crate::aaudio::Stream::open(false)?;
    let sample_rate = stream.sample_rate();
    let config = AudioStreamConfig {
        channels: stream.channels(),
        sample_rate: sample_rate.load(Ordering::Relaxed),
    };
    let (producer, mut consumer) =
        HeapRb::<f32>::new(android_playback_capacity(config.sample_rate)).split();
    let glitches = Arc::new(AtomicU64::new(0));
    let underruns = glitches.clone();
    let mut primed = false;
    stream.start(Box::new(move |samples: &mut [f32]| {
        let popped = consumer.pop_slice(samples);
        if popped > 0 {
            primed = true;
        }
        if popped < samples.len() {
            samples[popped..].fill(0.0);
            if primed {
                underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
        wakeup.wake();
    }))?;
    let playback = Playback {
        _stream: stream,
        device_name: "Звук телефона".into(),
        config,
        sample_rate,
        glitches,
    };
    Ok((playback, producer))
}

/// Следит за счётчиком сбоев и сообщает о новых, не чаще раза в несколько секунд.
pub struct GlitchCounter {
    label: &'static str,
    counter: Arc<AtomicU64>,
    reported: u64,
}

impl GlitchCounter {
    pub fn new(label: &'static str, counter: Arc<AtomicU64>) -> Self {
        Self { label, counter, reported: 0 }
    }

    /// Текст сообщения, если с прошлого раза появились новые сбои.
    pub fn take_report(&mut self) -> Option<String> {
        let total = self.counter.load(Ordering::Relaxed);
        if total == self.reported {
            return None;
        }
        let new = total - self.reported;
        self.reported = total;
        Some(format!("{}: сбоев звука: {new} (всего {total})", self.label))
    }
}

#[cfg(test)]
mod tests {
    use super::android_playback_capacity;

    #[test]
    fn android_playback_keeps_half_a_second_after_route_change() {
        assert_eq!(android_playback_capacity(8_000), 24_000);
        assert_eq!(android_playback_capacity(48_000), 24_000);
        assert_eq!(android_playback_capacity(96_000), 48_000);
    }
}

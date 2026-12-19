//! Веб-камера Windows через Media Foundation.
//!
//! Камера открывается в режиме, ближайшем к 1280×720 и 30 к/с, а кадры
//! Media Foundation сама переводит в NV12 (в том числе из MJPEG, в котором
//! многие камеры отдают 720p).

use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMF2DBuffer2, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEvent,
    IMFMediaType, IMFSample, IMFSourceReader, IMFSourceReaderCallback,
    IMFSourceReaderCallback_Impl, MF_API_VERSION, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SDK_VERSION,
    MF_SOURCE_READER_ASYNC_CALLBACK, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF2DBuffer_LockFlags_Read,
    MFCreateAttributes, MFCreateDeviceSource, MFCreateMediaType,
    MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFVideoFormat_I420, MFVideoFormat_IYUV,
    MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_RGB24, MFVideoFormat_RGB32,
    MFVideoFormat_UYVY, MFVideoFormat_YUY2,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PWSTR, Ref, implement};

use super::{CameraInfo, CameraSource, I420};

/// Какой режим камеры хотим: самый большой слой — 720p.
const WANT_HEIGHT: u32 = 720;
const WANT_FPS: f64 = 30.0;

/// Media Foundation и COM в текущем потоке. Ошибку «COM уже запущен в
/// другом режиме» не считаем: Media Foundation работает и так.
struct MfSession {
    co_initialized: bool,
}

impl MfSession {
    fn start() -> anyhow::Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr != RPC_E_CHANGED_MODE {
                hr.ok().context("не удалось запустить COM")?;
            }
            let co_initialized = hr.is_ok();
            if let Err(e) = MFStartup((MF_SDK_VERSION << 16) | MF_API_VERSION, MFSTARTUP_NOSOCKET) {
                if co_initialized {
                    CoUninitialize();
                }
                return Err(e).context("Media Foundation не запустилась");
            }
            Ok(Self { co_initialized })
        }
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.co_initialized {
                CoUninitialize();
            }
        }
    }
}

/// Все камеры: `(название, символьная ссылка — её и используем как id)`.
fn enumerate() -> anyhow::Result<Vec<(String, String)>> {
    let _mf = MfSession::start()?;
    unsafe {
        let attributes = video_capture_attributes()?;
        let mut devices: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attributes, &mut devices, &mut count)
            .context("не удалось получить список камер")?;
        let mut list = Vec::new();
        if !devices.is_null() {
            for device in std::slice::from_raw_parts_mut(devices, count as usize) {
                if let Some(activate) = device.take() {
                    let name = allocated_string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
                    let link = allocated_string(
                        &activate,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    );
                    if let (Some(name), Some(link)) = (name, link) {
                        list.push((name, link));
                    }
                }
            }
            CoTaskMemFree(Some(devices.cast()));
        }
        Ok(list)
    }
}

unsafe fn video_capture_attributes() -> anyhow::Result<IMFAttributes> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 2)?;
        let attributes = attributes.context("пустые атрибуты")?;
        attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        Ok(attributes)
    }
}

unsafe fn allocated_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    unsafe {
        let mut value = PWSTR::null();
        let mut len = 0u32;
        activate.GetAllocatedString(key, &mut value, &mut len).ok()?;
        let text = value.to_string().ok();
        CoTaskMemFree(Some(value.0.cast()));
        text
    }
}

pub fn cameras() -> anyhow::Result<Vec<CameraInfo>> {
    Ok(enumerate()?.into_iter().map(|(name, id)| CameraInfo { id, name }).collect())
}

/// Открывает камеру по символьной ссылке; пустой id — первая попавшаяся.
pub fn open(id: &str) -> anyhow::Result<Box<dyn CameraSource>> {
    let id = if id.is_empty() {
        enumerate()?.into_iter().next().map(|(_, id)| id).context("камера не найдена")?
    } else {
        id.to_string()
    };
    let mf = MfSession::start()?;
    unsafe {
        let attributes = video_capture_attributes()?;
        attributes.SetString(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            &HSTRING::from(id.as_str()),
        )?;
        let (sender, samples) = mpsc::sync_channel(1);
        let format = Arc::new(Mutex::new(None));
        let flushed = Arc::new((Mutex::new(false), Condvar::new()));
        let callback: IMFSourceReaderCallback =
            SampleCallback { sender, format: Arc::clone(&format), flushed: Arc::clone(&flushed) }
                .into();
        let mut reader_attributes = None;
        MFCreateAttributes(&mut reader_attributes, 2)?;
        let reader_attributes = reader_attributes.context("пустые атрибуты")?;
        // Перевод в NV12 (и распаковку MJPEG) делает сама Media Foundation.
        reader_attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        reader_attributes.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)?;
        let source = MFCreateDeviceSource(&attributes)
            .context("камера не открылась: она отключена или занята другой программой")?;
        // После успешного создания reader сам вызывает Shutdown у источника.
        let reader = MFCreateSourceReaderFromMediaSource(&source, &reader_attributes)
            .inspect_err(|_| {
                let _ = source.Shutdown();
            })
            .context("не удалось читать кадры камеры")?;

        let current = configure_mode(&reader)?;
        *format.lock().unwrap() = Some(current);
        Ok(Box::new(WindowsCamera {
            reader: Some(reader),
            format,
            flushed,
            samples,
            pending: false,
            _mf: mf,
        }))
    }
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn format_priority(subtype: GUID) -> Option<u8> {
    if subtype == MFVideoFormat_NV12 {
        Some(0)
    } else if [MFVideoFormat_YUY2, MFVideoFormat_I420, MFVideoFormat_IYUV, MFVideoFormat_UYVY]
        .contains(&subtype)
    {
        Some(1)
    } else if subtype == MFVideoFormat_MJPG {
        Some(2)
    } else if [MFVideoFormat_RGB24, MFVideoFormat_RGB32].contains(&subtype) {
        Some(3)
    } else {
        None
    }
}

/// Перебирает режимы камеры по приоритету (fps >= 25, близость высоты к 720,
/// формат NV12 < YUY2/I420/IYUV/UYVY < MJPG < RGB, затем частота) до первого,
/// который примут и вход, и выход NV12.
unsafe fn configure_mode(reader: &IMFSourceReader) -> anyhow::Result<Format> {
    unsafe {
        let mut candidates: Vec<((i64, i64, u8, i64), IMFMediaType)> = Vec::new();
        for index in 0.. {
            let Ok(native) = reader.GetNativeMediaType(STREAM, index) else { break };
            let Ok(size) = native.GetUINT64(&MF_MT_FRAME_SIZE) else { continue };
            let (w, h) = ((size >> 32) as u32, size as u32);
            let Ok(subtype) = native.GetGUID(&MF_MT_SUBTYPE) else { continue };
            let Some(format_rank) = format_priority(subtype) else { continue };
            if w < 2 || h < 2 {
                continue;
            }
            let fps = native.GetUINT64(&MF_MT_FRAME_RATE).map_or(30.0, |rate| {
                let (num, den) = ((rate >> 32) as u32, rate as u32);
                if den == 0 { 0.0 } else { f64::from(num) / f64::from(den) }
            });
            // Меньше — лучше: сначала частота >= 25 к/с, потом близость высоты к 720
            // (больше 720 — хуже), затем формат с меньшим преобразованием и fps ближе к 30.
            let fps_penalty = if fps + 0.5 >= 25.0 { 0 } else { 10_000 };
            let height_penalty = if h <= WANT_HEIGHT {
                i64::from(WANT_HEIGHT - h)
            } else {
                i64::from(h - WANT_HEIGHT) * 2
            };
            let fps_bonus = -((fps.min(WANT_FPS)) as i64);
            candidates.push(((fps_penalty, height_penalty, format_rank, fps_bonus), native));
        }
        anyhow::ensure!(!candidates.is_empty(), "камера не сообщает режимы съёмки");
        candidates.sort_by_key(|(key, _)| *key);

        let mut last_err = None;
        for (_, native) in candidates {
            if let Err(e) = reader.SetCurrentMediaType(STREAM, None, &native) {
                last_err = Some(anyhow::Error::from(e).context("режим камеры не включился"));
                continue;
            }
            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            let Ok(size) = native.GetUINT64(&MF_MT_FRAME_SIZE) else { continue };
            output.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
            if let Ok(rate) = native.GetUINT64(&MF_MT_FRAME_RATE) {
                output.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
            }
            if let Err(e) = reader.SetCurrentMediaType(STREAM, None, &output) {
                last_err =
                    Some(anyhow::Error::from(e).context("камера не отдаёт кадры в нужном формате"));
                continue;
            }
            match Format::current(reader) {
                Ok(format) => return Ok(format),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("камера не отдаёт кадры в нужном формате")))
    }
}

/// Параметры именно выходного NV12: камера может сменить тип во время съёмки.
#[derive(Clone, Copy)]
struct Format {
    width: u32,
    height: u32,
    stride: i32,
}

impl Format {
    fn current(reader: &IMFSourceReader) -> anyhow::Result<Self> {
        unsafe {
            let media = reader.GetCurrentMediaType(STREAM)?;
            anyhow::ensure!(
                media.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12,
                "камера сменила формат кадров на неподдерживаемый"
            );
            let size = media.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            anyhow::ensure!(width >= 2 && height >= 2, "камера сообщила неверный размер кадра");
            let stride = media.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width) as i32;
            anyhow::ensure!(stride >= 0, "камера использует неподдерживаемый отрицательный шаг");
            let stride = stride.max(width.try_into()?);
            Ok(Self { width, height, stride })
        }
    }

    fn read(&self, sample: &IMFSample) -> anyhow::Result<Option<I420>> {
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            if let Ok(surface) = buffer.cast::<IMF2DBuffer2>() {
                let (mut row, mut start) = (std::ptr::null_mut(), std::ptr::null_mut());
                let (mut pitch, mut len) = (0, 0);
                surface.Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut row,
                    &mut pitch,
                    &mut start,
                    &mut len,
                )?;
                let _locked = BufferLock::Surface(&surface);
                if start.is_null() || row.is_null() {
                    return Ok(None);
                }
                let Some(offset) = row.addr().checked_sub(start.addr()) else { return Ok(None) };
                let Some(available) = (len as usize).checked_sub(offset) else { return Ok(None) };
                return Ok(self.copy(row, pitch, available));
            }

            // У старой 2D-поверхности Lock возвращает упакованную копию NV12,
            // у обычного линейного буфера сохраняется шаг выходного медиатипа.
            let pitch = if buffer.cast::<IMF2DBuffer>().is_ok() {
                i32::try_from(self.width)?
            } else {
                self.stride
            };
            let mut data = std::ptr::null_mut();
            let mut len = 0;
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let _locked = BufferLock::Linear(&buffer);
            Ok(self.copy(data, pitch, len as usize))
        }
    }

    /// Буфер остаётся под Lock, пока копируются строки. Байты отступов
    /// поверхности могут быть недоступны, поэтому срезы охватывают только пиксели.
    unsafe fn copy(&self, data: *const u8, pitch: i32, len: usize) -> Option<I420> {
        if data.is_null() {
            return None;
        }
        let pitch = usize::try_from(pitch).ok()?;
        let luma_len = validate_nv12_buffer(self.width as usize, self.height as usize, pitch, len)?;
        let mut frame = I420::new(self.width, self.height);
        let width = frame.width as usize;
        let (y, u, v) = frame.planes_mut();
        for (row, dest) in y.chunks_exact_mut(width).enumerate() {
            let pixels = unsafe { std::slice::from_raw_parts(data.add(row * pitch), width) };
            dest.copy_from_slice(pixels);
        }
        for (row, (u, v)) in
            u.chunks_exact_mut(width / 2).zip(v.chunks_exact_mut(width / 2)).enumerate()
        {
            let pixels =
                unsafe { std::slice::from_raw_parts(data.add(luma_len + row * pitch), width) };
            for ((u, v), pair) in u.iter_mut().zip(v).zip(pixels.as_chunks::<2>().0) {
                *u = pair[0];
                *v = pair[1];
            }
        }
        Some(frame)
    }
}

/// Нужны обе плоскости с учётом шага, даже если текущая строка короче шага.
fn validate_nv12_buffer(
    width: usize,
    height: usize,
    pitch: usize,
    buf_len: usize,
) -> Option<usize> {
    if width < 2 || height < 2 || pitch < width {
        return None;
    }
    let y = pitch.checked_mul(height)?;
    let required = y.checked_add(pitch.checked_mul(height / 2)?)?;
    (required <= buf_len && required <= isize::MAX as usize).then_some(y)
}

/// Блокировка снимается и при возврате ошибки, и при раскрутке стека.
enum BufferLock<'a> {
    Surface(&'a IMF2DBuffer2),
    Linear(&'a IMFMediaBuffer),
}

impl Drop for BufferLock<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = match self {
                Self::Surface(buffer) => buffer.Unlock2D(),
                Self::Linear(buffer) => buffer.Unlock(),
            };
        }
    }
}

enum Sample {
    Frame(Option<I420>),
    FormatChanged,
}

#[implement(IMFSourceReaderCallback)]
struct SampleCallback {
    sender: mpsc::SyncSender<anyhow::Result<Sample>>,
    format: Arc<Mutex<Option<Format>>>,
    flushed: Arc<(Mutex<bool>, Condvar)>,
}

impl IMFSourceReaderCallback_Impl for SampleCallback_Impl {
    fn OnReadSample(
        &self,
        status: HRESULT,
        _: u32,
        flags: u32,
        _: i64,
        sample: Ref<'_, IMFSample>,
    ) -> windows::core::Result<()> {
        let result = (|| {
            status.ok().context("камера перестала отдавать кадры")?;
            if flags & (MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)
                != 0
            {
                anyhow::bail!("камера отключилась");
            }
            // Первый кадр нового формата пропускаем: размеры перечитает владелец reader.
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                return Ok(Sample::FormatChanged);
            }
            let frame = if let Some(sample) = sample.as_ref() {
                let format = self
                    .format
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .context("неизвестен формат кадра камеры")?;
                format.read(sample)?
            } else {
                None
            };
            Ok(Sample::Frame(frame))
        })();
        // На один ReadSample приходит один ответ. Получатель мог уже закрыть камеру.
        let _ = self.sender.try_send(result);
        Ok(())
    }

    fn OnFlush(&self, _: u32) -> windows::core::Result<()> {
        let (lock, cvar) = &*self.flushed;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cvar.notify_all();
        Ok(())
    }
    fn OnEvent(&self, _: u32, _: Ref<'_, IMFMediaEvent>) -> windows::core::Result<()> {
        Ok(())
    }
}

struct WindowsCamera {
    reader: Option<IMFSourceReader>,
    format: Arc<Mutex<Option<Format>>>,
    flushed: Arc<(Mutex<bool>, Condvar)>,
    samples: mpsc::Receiver<anyhow::Result<Sample>>,
    pending: bool,
    _mf: MfSession,
}

impl CameraSource for WindowsCamera {
    fn frame(&mut self, deadline: Instant) -> anyhow::Result<Option<I420>> {
        let reader = self.reader.as_ref().context("камера отключилась")?;
        if !self.pending {
            unsafe { reader.ReadSample(STREAM, 0, None, None, None, None) }
                .context("не удалось запросить кадр камеры")?;
            self.pending = true;
        }
        match self.samples.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(sample) => {
                self.pending = false;
                match sample? {
                    Sample::FormatChanged => {
                        *self.format.lock().unwrap() = Some(Format::current(reader)?);
                        Ok(None)
                    }
                    Sample::Frame(frame) => Ok(frame),
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("камера отключилась"),
        }
    }
}

impl Drop for WindowsCamera {
    fn drop(&mut self) {
        // В асинхронном режиме Flush возвращается до вызова OnFlush; ждём сигнал
        // (не дольше 2 с) и освобождаем reader до MFShutdown/CoUninitialize.
        if let Some(reader) = self.reader.take() {
            let flush_ok = unsafe { reader.Flush(STREAM) }.is_ok();
            if flush_ok {
                let (lock, cvar) = &*self.flushed;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let _ = cvar.wait_timeout_while(guard, Duration::from_secs(2), |done| !*done);
            }
            drop(reader);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_requires_both_planes_and_valid_stride() {
        assert_eq!(validate_nv12_buffer(4, 2, 6, 18), Some(12));
        assert_eq!(validate_nv12_buffer(4, 2, 3, 18), None);
        assert_eq!(validate_nv12_buffer(1, 2, 6, 18), None);
        assert_eq!(validate_nv12_buffer(4, 1, 6, 18), None);
        assert_eq!(validate_nv12_buffer(4, 2, 6, 17), None);
        assert_eq!(validate_nv12_buffer(4, 2, usize::MAX, usize::MAX), None);
    }

    #[test]
    fn nv12_copies_padded_rows() {
        let buf = [1, 2, 3, 4, 0, 0, 5, 6, 7, 8, 0, 0, 10, 20, 30, 40, 0, 0];
        let format = Format { width: 4, height: 2, stride: 6 };
        let frame = unsafe { format.copy(buf.as_ptr(), format.stride, buf.len()) }.unwrap();
        assert_eq!(frame.y_plane(), &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(frame.u_plane(), &[10, 30]);
        assert_eq!(frame.v_plane(), &[20, 40]);
        assert!(unsafe { format.copy(std::ptr::null(), 6, buf.len()) }.is_none());
        assert!(unsafe { format.copy(buf.as_ptr(), -6, buf.len()) }.is_none());
    }
}

//! Масштабирование кадров, H.264 (OpenH264) и JPEG для показа в окне.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::Context;
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::{BgraSliceU8, RgbaSliceU8, YUVBuffer, YUVSource};

use super::capture::{Image, PixelFormat};

/// Размер, в который вписывается кадр `width`×`height`, чтобы не превышать
/// `max_height` по высоте (0 — без ограничения). Обе стороны чётные и не меньше
/// 16 пикселей: этого требует формат YUV 4:2:0 и OpenH264.
pub fn fit(width: u32, height: u32, max_height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (16, 16);
    }
    let (long, short) = (3840, 2160);
    let (max_w, max_h) = if width >= height { (long, short) } else { (short, long) };
    let w = width.min(max_w);
    let h = height.min(max_h).min(if max_height == 0 { u32::MAX } else { max_height });
    // Выбираем ограничивающую сторону до деления, чтобы пропорции округлились лишь раз.
    let (w, h) = if u64::from(w) * u64::from(height) <= u64::from(h) * u64::from(width) {
        (w, (u64::from(height) * u64::from(w) / u64::from(width)) as u32)
    } else {
        ((u64::from(width) * u64::from(h) / u64::from(height)) as u32, h)
    };
    ((w & !1).max(16), (h & !1).max(16))
}

/// Число пикселей, выше которого масштабирование распараллеливается на пул потоков.
const PARALLEL_THRESHOLD: usize = 640 * 360;

/// Переиспользуемый билинейный масштабатор: кэширует таблицу столбцов,
/// переиспользует выходной буфер и держит постоянный пул рабочих потоков
/// для крупных кадров вместо создания потоков на каждый кадр.
pub struct Scaler {
    cached_dims: (usize, usize),
    columns: Vec<(usize, usize, u32)>,
    image: Image,
    pool: Option<WorkerPool>,
}

impl Default for Scaler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scaler {
    pub fn new() -> Self {
        Self {
            cached_dims: (0, 0),
            columns: Vec::new(),
            image: Image { width: 0, height: 0, format: PixelFormat::Rgba, rgba: Vec::new() },
            pool: None,
        }
    }

    /// Масштабирует `src` до `width`×`height`, возвращая ссылку на внутренний буфер.
    pub fn scale(&mut self, src: &Image, width: u32, height: u32) -> &Image {
        let Some(len) = Image::byte_len(width, height) else {
            self.image.width = 0;
            self.image.height = 0;
            self.image.format = src.format;
            self.image.rgba.clear();
            return &self.image;
        };
        self.image.width = width;
        self.image.height = height;
        self.image.format = src.format;
        self.image.rgba.resize(len, 0);
        if len == 0 || !src.is_valid() {
            self.image.rgba.fill(0);
            return &self.image;
        }
        if (src.width, src.height) == (width, height) {
            self.image.rgba.copy_from_slice(&src.rgba);
            return &self.image;
        }
        let (sw, sh) = (src.width as usize, src.height as usize);
        let (dw, dh) = (width as usize, height as usize);
        if self.cached_dims != (sw, dw) {
            let x_step = ((sw as u64) << 16) / dw as u64;
            self.columns.clear();
            self.columns.reserve(dw);
            self.columns.extend((0..dw).map(|x| {
                let fx = x as u64 * x_step;
                let x0 = ((fx >> 16) as usize).min(sw - 1);
                (x0, (x0 + 1).min(sw - 1), ((fx & 0xffff) >> 8) as u32)
            }));
            self.cached_dims = (sw, dw);
        }
        let y_step = ((sh as u64) << 16) / dh as u64;
        let threads = if dw * dh > PARALLEL_THRESHOLD {
            thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 4).min(dh)
        } else {
            1
        };
        if threads > 1 {
            let pool = self.pool.get_or_insert_with(|| WorkerPool::new(threads - 1));
            pool.run(&src.rgba, &mut self.image.rgba, &self.columns, sw, sh, dw, dh, y_step);
        } else {
            scale_rows(&src.rgba, sw, sh, &mut self.image.rgba, dw, &self.columns, 0, dh, y_step);
        }
        &self.image
    }
}

#[allow(clippy::too_many_arguments)]
fn scale_rows(
    src: &[u8],
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    dw: usize,
    columns: &[(usize, usize, u32)],
    y_start: usize,
    y_end: usize,
    y_step: u64,
) {
    for (i, out) in dst.chunks_exact_mut(dw * 4).enumerate().take(y_end - y_start) {
        let y = y_start + i;
        let fy = y as u64 * y_step;
        let y0 = ((fy >> 16) as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = ((fy & 0xffff) >> 8) as u32;
        let row0 = &src[y0 * sw * 4..][..sw * 4];
        let row1 = &src[y1 * sw * 4..][..sw * 4];
        for (px, &(x0, x1, wx)) in out.as_chunks_mut::<4>().0.iter_mut().zip(columns) {
            let (a, b) = (&row0[x0 * 4..x0 * 4 + 3], &row0[x1 * 4..x1 * 4 + 3]);
            let (c, d) = (&row1[x0 * 4..x0 * 4 + 3], &row1[x1 * 4..x1 * 4 + 3]);
            for k in 0..3 {
                let top = u32::from(a[k]) * (256 - wx) + u32::from(b[k]) * wx;
                let bottom = u32::from(c[k]) * (256 - wx) + u32::from(d[k]) * wx;
                px[k] = ((top * (256 - wy) + bottom * wy) >> 16) as u8;
            }
            px[3] = 255;
        }
    }
}

#[derive(Clone, Copy)]
struct ScaleJob {
    src: *const u8,
    src_len: usize,
    dst: *mut u8,
    dst_len: usize,
    base_row: usize,
    cols: *const (usize, usize, u32),
    cols_len: usize,
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    rows_per_thread: usize,
    y_step: u64,
}

// SAFETY: вызывающий поток удерживает `&src`, `&cols` и disjoint-часть `rest`
// (после `split_at_mut`) до завершения всех рабочих потоков (гарантировано
// `WaitGuard`), а каждый поток записывает только свой непересекающийся диапазон строк.
unsafe impl Send for ScaleJob {}

#[derive(Default)]
struct PoolInner {
    shutdown: bool,
    generation: u64,
    remaining: usize,
    panicked: bool,
    job: Option<ScaleJob>,
}

struct PoolState {
    inner: Mutex<PoolInner>,
    work_cv: Condvar,
    done_cv: Condvar,
}

struct FinishGuard<'a> {
    state: &'a PoolState,
    panicked: bool,
}

impl Drop for FinishGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.panicked {
            inner.panicked = true;
        }
        inner.remaining = inner.remaining.saturating_sub(1);
        if inner.remaining == 0 {
            self.state.done_cv.notify_one();
        }
    }
}

struct WaitGuard<'a>(&'a PoolState);

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        let guard = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut inner = self
            .0
            .done_cv
            .wait_while(guard, |s| s.remaining > 0)
            .unwrap_or_else(|e| e.into_inner());
        inner.job = None;
    }
}

struct WorkerPool {
    state: Arc<PoolState>,
    workers: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    fn new(worker_count: usize) -> Self {
        let state = Arc::new(PoolState {
            inner: Mutex::new(PoolInner::default()),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(worker_count);
        for idx in 1..=worker_count {
            let state = Arc::clone(&state);
            let handle = thread::Builder::new()
                .name(format!("vwf-scale-{idx}"))
                .spawn(move || {
                    crate::audio::lower_thread_priority();
                    let mut seen = 0u64;
                    loop {
                        let job = {
                            let guard = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                            let inner = state
                                .work_cv
                                .wait_while(guard, |s| !s.shutdown && s.generation == seen)
                                .unwrap_or_else(|e| e.into_inner());
                            if inner.shutdown {
                                return;
                            }
                            seen = inner.generation;
                            inner.job.expect("задача установлена перед увеличением generation")
                        };
                        let mut finish = FinishGuard { state: &state, panicked: true };
                        let y_start = idx * job.rows_per_thread;
                        let y_end = (y_start + job.rows_per_thread).min(job.dh);
                        if y_start < y_end {
                            let res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    let row_bytes = job.dw * 4;
                                    // SAFETY: `WaitGuard` удерживает все буферы живыми до `remaining == 0`.
                                    // `job.dst` указывает только на хвост `rest` после `split_at_mut`,
                                    // поэтому полоса главного потока и диапазоны `[y_start..y_end)`
                                    // рабочих потоков полностью не пересекаются.
                                    unsafe {
                                        let src = std::slice::from_raw_parts(job.src, job.src_len);
                                        let cols =
                                            std::slice::from_raw_parts(job.cols, job.cols_len);
                                        debug_assert!(y_start >= job.base_row);
                                        let dst_offset = (y_start - job.base_row) * row_bytes;
                                        let dst_len = (y_end - y_start) * row_bytes;
                                        debug_assert!(dst_offset + dst_len <= job.dst_len);
                                        let dst = std::slice::from_raw_parts_mut(
                                            job.dst.add(dst_offset),
                                            dst_len,
                                        );
                                        scale_rows(
                                            src, job.sw, job.sh, dst, job.dw, cols, y_start, y_end,
                                            job.y_step,
                                        );
                                    }
                                }));
                            finish.panicked = res.is_err();
                        } else {
                            finish.panicked = false;
                        }
                        drop(finish);
                    }
                })
                .expect("не удалось запустить поток масштабирования");
            workers.push(handle);
        }
        Self { state, workers }
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        src: &[u8],
        dst: &mut [u8],
        cols: &[(usize, usize, u32)],
        sw: usize,
        sh: usize,
        dw: usize,
        dh: usize,
        y_step: u64,
    ) {
        let total_threads = self.workers.len() + 1;
        let rows_per_thread = dh.div_ceil(total_threads);
        let y_end = rows_per_thread.min(dh);
        let (dst_band, rest) = dst.split_at_mut(y_end * dw * 4);
        let job = ScaleJob {
            src: src.as_ptr(),
            src_len: src.len(),
            dst: rest.as_mut_ptr(),
            dst_len: rest.len(),
            base_row: y_end,
            cols: cols.as_ptr(),
            cols_len: cols.len(),
            sw,
            sh,
            dw,
            dh,
            rows_per_thread,
            y_step,
        };
        {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.job = Some(job);
            inner.remaining = self.workers.len();
            inner.panicked = false;
            inner.generation = inner.generation.wrapping_add(1);
        }
        let wait = WaitGuard(&self.state);
        self.state.work_cv.notify_all();
        scale_rows(src, sw, sh, dst_band, dw, cols, 0, y_end, y_step);
        drop(wait);
        let panicked = self.state.inner.lock().unwrap_or_else(|e| e.into_inner()).panicked;
        assert!(!panicked, "ошибка в рабочем потоке масштабирования");
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut inner = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.shutdown = true;
        }
        self.state.work_cv.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Удобная одноразовая обёртка поверх [`Scaler`] для тестов.
#[cfg(test)]
pub fn scale(src: &Image, width: u32, height: u32) -> Image {
    let mut scaler = Scaler::new();
    scaler.scale(src, width, height).clone()
}

/// Кодер H.264 для одного размера кадра.
pub struct H264Encoder {
    encoder: Encoder,
    /// Создаётся лениво при первом вызове [`Self::encode`] (камера пишет YUV напрямую).
    yuv: Option<YUVBuffer>,
    pub width: u32,
    pub height: u32,
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> anyhow::Result<Self> {
        let fps = fps.max(1);
        // Замеры (examples/screen_bench.rs): режим «экран» в 1,5–2 раза
        // медленнее «камеры» и не держит битрейт — на подвижной картинке выдаёт
        // в 4 раза больше заданного и забивает канал. Поэтому «камера»; а для
        // кадров больше 720p ещё и упрощённый поиск движения (в 1,5 раза быстрее)
        // и отключение background detection.
        let large = width.saturating_mul(height) > 1280 * 720;
        let complexity = if large { Complexity::Low } else { Complexity::Medium };
        let config = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .complexity(complexity)
            .background_detection(!large)
            .vui(VuiConfig::bt601())
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            // Опорный кадр раз в 10 секунд: даже если просьба о нём
            // потеряется, картинка у зрителя восстановится сама.
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 10))
            // Не пропускать кадры, чтобы уложиться в битрейт, — лучше
            // чуть менее чёткая, но плавная картинка.
            .skip_frames(false);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("не удалось запустить кодер H.264")?;
        Ok(Self { encoder, yuv: None, width, height })
    }

    pub fn has_last(&self) -> bool {
        self.yuv.is_some()
    }

    /// Сжимает кадр (размер должен совпадать с кодером). Возвращает
    /// `(данные H.264, опорный ли кадр)` или `None`, если кадр пропущен.
    pub fn encode(
        &mut self,
        image: &Image,
        keyframe: bool,
    ) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        if self.width < 16 || self.height < 16 || image.width < 16 || image.height < 16 {
            return Ok(None);
        }
        debug_assert_eq!((image.width, image.height), (self.width, self.height));
        let yuv = self
            .yuv
            .get_or_insert_with(|| YUVBuffer::new(self.width as usize, self.height as usize));
        let dims = (image.width as usize, image.height as usize);
        match image.format {
            PixelFormat::Rgba => yuv.read_rgba8(RgbaSliceU8::new(&image.rgba, dims)),
            PixelFormat::Bgra => yuv.read_bgra8(BgraSliceU8::new(&image.rgba, dims)),
        }
        encode_frame(&mut self.encoder, yuv, keyframe)
    }

    /// Повторно кодирует последний кадр из внутреннего буфера YUV (например,
    /// опорный кадр для нового зрителя при неподвижном экране).
    pub fn reencode_last(&mut self, keyframe: bool) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        let Some(yuv) = &self.yuv else {
            return Ok(None);
        };
        encode_frame(&mut self.encoder, yuv, keyframe)
    }

    /// То же для кадра, который уже в YUV 4:2:0 (камера).
    pub fn encode_yuv(
        &mut self,
        frame: &impl YUVSource,
        keyframe: bool,
    ) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        let (w, h) = frame.dimensions();
        if self.width < 16 || self.height < 16 || w < 16 || h < 16 {
            return Ok(None);
        }
        debug_assert_eq!((w, h), (self.width as usize, self.height as usize));
        encode_frame(&mut self.encoder, frame, keyframe)
    }
}

fn encode_frame(
    encoder: &mut Encoder,
    frame: &impl YUVSource,
    keyframe: bool,
) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
    if keyframe {
        encoder.force_intra_frame();
    }
    let stream = encoder.encode(frame).context("ошибка кодера H.264")?;
    let key = match stream.frame_type() {
        FrameType::IDR | FrameType::I => true,
        FrameType::P | FrameType::IPMixed => false,
        FrameType::Skip => return Ok(None),
        FrameType::Invalid => anyhow::bail!("кодер H.264 вернул недопустимый кадр"),
    };
    let mut total = 0usize;
    for l in 0..stream.num_layers() {
        if let Some(layer) = stream.layer(l) {
            for n in 0..layer.nal_count() {
                if let Some(nal) = layer.nal_unit(n) {
                    total += nal.len();
                }
            }
        }
    }
    if total == 0 {
        return Ok(None);
    }
    let mut data = Vec::with_capacity(total);
    stream.write_vec(&mut data);
    Ok(Some((data, key)))
}

/// Декодер H.264 одного собеседника: кадр напрямую из YUV в JPEG без промежуточного RGB.
pub struct H264Decoder {
    decoder: Decoder,
}

/// Качество JPEG для показа (кадр уже прошёл через H.264, выше смысла нет).
const JPEG_QUALITY: u8 = 85;

/// Таблица преобразования limited-range BT.601 Y [16..=235] → full-range [0..=255].
const LUMA_LUT: [u8; 256] = {
    let mut lut = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let v = ((i as i32 - 16) * 255 + 109) / 219;
        lut[i] = if v < 0 {
            0
        } else if v > 255 {
            255
        } else {
            v as u8
        };
        i += 1;
    }
    lut
};

/// Таблица преобразования limited-range BT.601 Cb/Cr [16..=240] → full-range [0..=255].
const CHROMA_LUT: [u8; 256] = {
    let mut lut = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let v = ((i as i32 - 16) * 255 + 112) / 224;
        lut[i] = if v < 0 {
            0
        } else if v > 255 {
            255
        } else {
            v as u8
        };
        i += 1;
    }
    lut
};

struct YuvImage<'a, T>(&'a T, u16, u16);

impl<T: YUVSource> jpeg_encoder::ImageBuffer for YuvImage<'_, T> {
    fn get_jpeg_color_type(&self) -> jpeg_encoder::JpegColorType {
        jpeg_encoder::JpegColorType::Ycbcr
    }

    fn width(&self) -> u16 {
        self.1
    }

    fn height(&self) -> u16 {
        self.2
    }

    fn fill_buffers(&self, y: u16, buffers: &mut [Vec<u8>; 4]) {
        let w = usize::from(self.1);
        let row = usize::from(y);
        let (sy, su, sv) = self.0.strides();
        let y_src = &self.0.y()[row * sy..][..w];
        buffers[0].extend(y_src.iter().map(|&v| LUMA_LUT[usize::from(v)]));

        let cw = w / 2;
        let uv_row = row / 2;
        let u_src = uv_row.checked_mul(su).and_then(|start| self.0.u().get(start..));
        let v_src = uv_row.checked_mul(sv).and_then(|start| self.0.v().get(start..));
        let (Some(u_src), Some(v_src)) = (u_src, v_src) else {
            buffers[1].resize(buffers[1].len() + w, 128);
            buffers[2].resize(buffers[2].len() + w, 128);
            return;
        };
        if u_src.len() < cw || v_src.len() < cw {
            buffers[1].resize(buffers[1].len() + w, 128);
            buffers[2].resize(buffers[2].len() + w, 128);
            return;
        }
        for &u in &u_src[..cw] {
            let c = CHROMA_LUT[usize::from(u)];
            buffers[1].push(c);
            buffers[1].push(c);
        }
        for &v in &v_src[..cw] {
            let c = CHROMA_LUT[usize::from(v)];
            buffers[2].push(c);
            buffers[2].push(c);
        }
        if w & 1 != 0 {
            let u_tail = u_src.get(cw).or_else(|| cw.checked_sub(1).and_then(|i| u_src.get(i)));
            let v_tail = v_src.get(cw).or_else(|| cw.checked_sub(1).and_then(|i| v_src.get(i)));
            buffers[1].push(u_tail.map_or(128, |&c| CHROMA_LUT[usize::from(c)]));
            buffers[2].push(v_tail.map_or(128, |&c| CHROMA_LUT[usize::from(c)]));
        }
    }
}

fn validate_yuv_planes(yuv: &impl YUVSource) -> anyhow::Result<(usize, usize)> {
    let (w, h) = yuv.dimensions();
    anyhow::ensure!(
        (1..=4096).contains(&w) && (1..=4096).contains(&h),
        "недопустимый размер видеокадра: {w}×{h}"
    );
    let (sy, su, sv) = yuv.strides();
    let (cw, ch) = (w / 2, h.div_ceil(2));
    let y_need = (h - 1).checked_mul(sy).and_then(|o| o.checked_add(w));
    let u_need = (ch - 1).checked_mul(su).and_then(|o| o.checked_add(cw));
    let v_need = (ch - 1).checked_mul(sv).and_then(|o| o.checked_add(cw));
    anyhow::ensure!(
        y_need.is_some_and(|n| n <= yuv.y().len())
            && (cw == 0
                || (u_need.is_some_and(|n| n <= yuv.u().len())
                    && v_need.is_some_and(|n| n <= yuv.v().len()))),
        "неверный размер плоскостей декодированного кадра"
    );
    Ok((w, h))
}

impl H264Decoder {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            decoder: Decoder::new().context("не удалось запустить декодер H.264")?
        })
    }

    /// Декодирует кадр. `Ok(None)` — декодеру нужно больше данных.
    /// Возвращает `(ширина, высота, JPEG)`.
    pub fn decode(&mut self, data: &[u8]) -> anyhow::Result<Option<(u32, u32, Vec<u8>)>> {
        let Some(yuv) = self.decoder.decode(data).context("кадр не декодировался")?
        else {
            return Ok(None);
        };
        let (w, h) = validate_yuv_planes(&yuv)?;
        let mut jpeg = Vec::with_capacity(w * h / 4);
        jpeg_encoder::Encoder::new(&mut jpeg, JPEG_QUALITY)
            .encode_image(YuvImage(&yuv, w as u16, h as u16))
            .context("ошибка JPEG")?;
        Ok(Some((w as u32, h as u32, jpeg)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Картинка с полосками, которая сдвигается с каждым кадром.
    pub fn test_image(width: u32, height: u32, shift: u32) -> Image {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let v = (((x + shift) / 16 + y / 16) % 2 * 200 + 30) as u8;
                rgba.extend_from_slice(&[v, (x % 256) as u8, (y % 256) as u8, 255]);
            }
        }
        Image { width, height, format: PixelFormat::Rgba, rgba }
    }

    #[test]
    fn fit_keeps_aspect_and_even_sides() {
        assert_eq!(fit(2560, 1440, 1080), (1920, 1080));
        assert_eq!(fit(1920, 1080, 720), (1280, 720));
        assert_eq!(fit(1280, 720, 1080), (1280, 720));
        assert_eq!(fit(1365, 767, 0), (1364, 766));
    }

    #[test]
    fn scale_preserves_flat_color() {
        let src = Image {
            width: 4,
            height: 4,
            format: PixelFormat::Rgba,
            rgba: [10, 20, 30, 255].repeat(16),
        };
        let out = scale(&src, 3, 2);
        assert_eq!(out.rgba, [10, 20, 30, 255].repeat(6));
    }

    #[test]
    fn fit_limits_wide_and_portrait_input() {
        assert_eq!(fit(5120, 1440, 0), (3840, 1080));
        assert_eq!(fit(5120, 2880, 0), (3840, 2160));
        assert_eq!(fit(2560, 2880, 0), (2160, 2430));
    }

    #[test]
    fn scale_handles_empty_or_short_frames() {
        let empty = Image { width: 0, height: 0, format: PixelFormat::Rgba, rgba: Vec::new() };
        assert!(scale(&empty, 0, 0).rgba.is_empty());
        assert_eq!(scale(&empty, 2, 2).rgba, [0; 16]);
        let short = Image { width: 2, height: 2, format: PixelFormat::Rgba, rgba: vec![1; 15] };
        assert_eq!(scale(&short, 2, 2).rgba, [0; 16]);
    }

    #[test]
    fn scaler_reuses_buffer_and_persistent_pool() {
        let (sw, sh, dw, dh) = (960u32, 540u32, 800u32, 450u32);
        let mut rgba = Vec::with_capacity((sw * sh * 4) as usize);
        for y in 0..sh {
            for x in 0..sw {
                rgba.extend_from_slice(&[
                    (x * 255 / sw) as u8,
                    (y * 255 / sh) as u8,
                    ((x ^ y) % 256) as u8,
                    123,
                ]);
            }
        }
        let src = Image { width: sw, height: sh, format: PixelFormat::Bgra, rgba };

        // Эталонный однопоточный расчёт по всем строкам.
        let x_step = ((sw as u64) << 16) / dw as u64;
        let y_step = ((sh as u64) << 16) / dh as u64;
        let cols: Vec<(usize, usize, u32)> = (0..dw as usize)
            .map(|x| {
                let fx = x as u64 * x_step;
                let x0 = ((fx >> 16) as usize).min(sw as usize - 1);
                (x0, (x0 + 1).min(sw as usize - 1), ((fx & 0xffff) >> 8) as u32)
            })
            .collect();
        let mut expected = vec![0u8; (dw * dh * 4) as usize];
        scale_rows(
            &src.rgba,
            sw as usize,
            sh as usize,
            &mut expected,
            dw as usize,
            &cols,
            0,
            dh as usize,
            y_step,
        );

        let mut scaler = Scaler::new();
        let ptr1 = {
            let out = scaler.scale(&src, dw, dh);
            assert_eq!((out.width, out.height, out.format), (dw, dh, PixelFormat::Bgra));
            assert_eq!(out.rgba, expected, "полосы рабочих потоков не совпали с эталоном");
            out.rgba.as_ptr()
        };
        let ptr2 = {
            let out = scaler.scale(&src, dw, dh);
            assert_eq!(out.rgba, expected, "повторный запуск пула дал другой результат");
            out.rgba.as_ptr()
        };
        assert_eq!(ptr1, ptr2, "буфер должен переиспользоваться без переаллокации");
    }

    #[test]
    fn yuv_bounds_reject_odd_height_and_short_chroma_planes() {
        use jpeg_encoder::ImageBuffer;

        struct RawYuv<'a> {
            dims: (usize, usize),
            strides: (usize, usize, usize),
            y: &'a [u8],
            u: &'a [u8],
            v: &'a [u8],
        }
        impl YUVSource for RawYuv<'_> {
            fn dimensions(&self) -> (usize, usize) {
                self.dims
            }
            fn strides(&self) -> (usize, usize, usize) {
                self.strides
            }
            fn y(&self) -> &[u8] {
                self.y
            }
            fn u(&self) -> &[u8] {
                self.u
            }
            fn v(&self) -> &[u8] {
                self.v
            }
        }

        // h=3 требует h.div_ceil(2) = 2 строки цветности; 1 строка отклоняется.
        let short_odd =
            RawYuv { dims: (4, 3), strides: (4, 2, 2), y: &[120; 12], u: &[128; 2], v: &[128; 2] };
        assert!(validate_yuv_planes(&short_odd).is_err());

        // Защитная ветка fill_buffers не должна паниковать даже при обходе validate_yuv_planes.
        let mut buffers = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        YuvImage(&short_odd, 4, 3).fill_buffers(2, &mut buffers);
        assert_eq!(buffers[1], vec![128; 4]);
        assert_eq!(buffers[2], vec![128; 4]);

        let valid_odd =
            RawYuv { dims: (4, 3), strides: (4, 2, 2), y: &[120; 12], u: &[128; 4], v: &[128; 4] };
        assert_eq!(validate_yuv_planes(&valid_odd).unwrap(), (4, 3));

        // h=1, w=2: пустая или усечённая плоскость U/V отклоняется.
        let empty_uv = RawYuv { dims: (2, 1), strides: (2, 1, 1), y: &[16; 2], u: &[], v: &[] };
        assert!(validate_yuv_planes(&empty_uv).is_err());
        let short_v = RawYuv { dims: (2, 1), strides: (2, 1, 1), y: &[16; 2], u: &[128], v: &[] };
        assert!(validate_yuv_planes(&short_v).is_err());
        let valid_1row =
            RawYuv { dims: (2, 1), strides: (2, 1, 1), y: &[16; 2], u: &[128], v: &[128] };
        assert_eq!(validate_yuv_planes(&valid_1row).unwrap(), (2, 1));
        let unit = RawYuv { dims: (1, 1), strides: (1, 0, 0), y: &[16], u: &[], v: &[] };
        assert_eq!(validate_yuv_planes(&unit).unwrap(), (1, 1));
    }

    #[test]
    fn fit_enforces_minimum_16px() {
        assert_eq!(fit(4, 4, 0), (16, 16));
        assert!(fit(1000, 4, 0).1 >= 16);
    }

    #[test]
    fn h264_bgra_and_direct_yuv_jpeg_roundtrip() {
        use super::super::capture::PixelFormat;

        let (w, h) = (320, 240);
        let mut encoder = H264Encoder::new(w, h, 30, 1_000_000).unwrap();
        let mut decoder = H264Decoder::new().unwrap();
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                bgra.extend_from_slice(&[
                    (x % 256) as u8,
                    (y % 256) as u8,
                    (((x / 16 + y / 16) % 2) * 200 + 30) as u8,
                    255,
                ]);
            }
        }
        let img = Image { width: w, height: h, format: PixelFormat::Bgra, rgba: bgra };
        let (first, first_key) = encoder.encode(&img, true).unwrap().expect("первый кадр");
        assert!(first_key);
        let (dw, dh, jpeg) = decoder.decode(&first).unwrap().expect("декодированный JPEG");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);

        let (reencoded, re_key) = encoder.reencode_last(true).unwrap().expect("повторный кадр");
        assert!(re_key);
        let (dw2, dh2, jpeg2) = decoder.decode(&reencoded).unwrap().expect("повторный JPEG");
        assert_eq!((dw2, dh2), (w, h));
        assert_eq!(&jpeg2[..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn h264_roundtrip() {
        let (w, h) = (320, 240);
        let mut encoder = H264Encoder::new(w, h, 30, 1_000_000).unwrap();
        let mut decoder = H264Decoder::new().unwrap();
        let mut decoded = 0;
        for i in 0..10 {
            let Some((data, key)) = encoder.encode(&test_image(w, h, i * 4), i == 0).unwrap()
            else {
                continue;
            };
            assert_eq!(key, i == 0, "кадр {i}");
            if let Some((dw, dh, jpeg)) = decoder.decode(&data).unwrap() {
                assert_eq!((dw, dh), (w, h));
                assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "это JPEG");
                decoded += 1;
            }
        }
        assert!(decoded >= 8, "декодировано {decoded} из 10");
    }
}

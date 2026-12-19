//! Кадр камеры в YUV 4:2:0 (I420) — в нём же работает кодер H.264, так что
//! кадр с камеры не гоняется через RGBA туда и обратно.

use openh264::formats::YUVSource;

/// Кадр I420: три плоскости подряд — яркость `width×height`, затем U и V
/// по `width/2 × height/2`. Обе стороны чётные.
#[derive(Clone, PartialEq, Eq)]
pub struct I420 {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for I420 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "I420({}×{})", self.width, self.height)
    }
}

impl I420 {
    /// Чёрный кадр (BT.601: Y = 16, U = V = 128). Нечётные стороны округляются вниз до чётных.
    pub fn new(width: u32, height: u32) -> Self {
        Self::allocate(width, height, 16, 128).unwrap_or_else(|| {
            let mut data = vec![16u8; 6];
            data[4..].fill(128);
            Self { width: 2, height: 2, data }
        })
    }

    fn allocate(width: u32, height: u32, luma_fill: u8, chroma_fill: u8) -> Option<Self> {
        let (width, height) = (width & !1, height & !1);
        if width < 2 || height < 2 {
            return None;
        }
        let luma = (width as usize).checked_mul(height as usize)?;
        let len = luma.checked_add(luma / 2).filter(|&len| len <= isize::MAX as usize)?;
        let mut data = vec![luma_fill; len];
        if chroma_fill != luma_fill {
            data[luma..].fill(chroma_fill);
        }
        Some(Self { width, height, data })
    }

    fn luma_len(&self) -> usize {
        self.width as usize * self.height as usize
    }

    fn chroma_len(&self) -> usize {
        self.luma_len() / 4
    }

    pub fn y_plane(&self) -> &[u8] {
        &self.data[..self.luma_len()]
    }

    pub fn u_plane(&self) -> &[u8] {
        &self.data[self.luma_len()..][..self.chroma_len()]
    }

    pub fn v_plane(&self) -> &[u8] {
        &self.data[self.luma_len() + self.chroma_len()..]
    }

    /// Плоскости для записи: `(Y, U, V)`.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let (luma, chroma) = (self.luma_len(), self.chroma_len());
        let (y, uv) = self.data.split_at_mut(luma);
        let (u, v) = uv.split_at_mut(chroma);
        (y, u, v)
    }

    /// Из кадра NV12 (так отдают кадры веб-камеры в Windows): плоскость
    /// яркости и чередующиеся U/V. `y_stride` и `uv_stride` — длина строки в
    /// байтах (бывает больше ширины). Нечётный крайний столбец/строка отбрасываются.
    pub fn from_nv12(
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
    ) -> Option<Self> {
        let (w, h) = ((width & !1) as usize, (height & !1) as usize);
        if w < 2 || h < 2 || !plane_fits(y, y_stride, h, w) || !plane_fits(uv, uv_stride, h / 2, w)
        {
            return None;
        }
        let mut frame = Self::allocate(width, height, 0, 0)?;
        let (dy, du, dv) = frame.planes_mut();
        copy_luma(dy, y, w, h, y_stride);
        let (cw, ch) = (w / 2, h / 2);
        for row in 0..ch {
            let src = &uv[row * uv_stride..][..w];
            let (ou, ov) = (&mut du[row * cw..][..cw], &mut dv[row * cw..][..cw]);
            for ((dst_u, dst_v), pair) in ou.iter_mut().zip(ov).zip(src.as_chunks::<2>().0) {
                *dst_u = pair[0];
                *dst_v = pair[1];
            }
        }
        Some(frame)
    }

    /// Из трёх плоскостей с произвольным шагом (так отдаёт кадры камера
    /// Android, `YUV_420_888`): у U и V `uv_pixel_stride` — шаг между
    /// соседними точками (1 — плоскости раздельные, 2 — чередуются).
    #[allow(clippy::too_many_arguments)]
    pub fn from_planes(
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        u: &[u8],
        v: &[u8],
        uv_stride: usize,
        uv_pixel_stride: usize,
    ) -> Option<Self> {
        let (w, h) = ((width & !1) as usize, (height & !1) as usize);
        if w < 2 || h < 2 || uv_pixel_stride == 0 {
            return None;
        }
        let uv_bytes =
            (w / 2 - 1).checked_mul(uv_pixel_stride).and_then(|last| last.checked_add(1))?;
        if !plane_fits(y, y_stride, h, w)
            || !plane_fits(u, uv_stride, h / 2, uv_bytes)
            || !plane_fits(v, uv_stride, h / 2, uv_bytes)
        {
            return None;
        }
        let mut frame = Self::allocate(width, height, 0, 0)?;
        let (cw, ch) = (w / 2, h / 2);
        let (dy, du, dv) = frame.planes_mut();
        copy_luma(dy, y, w, h, y_stride);
        if uv_pixel_stride == 1 {
            if uv_stride == cw {
                du.copy_from_slice(&u[..ch * cw]);
                dv.copy_from_slice(&v[..ch * cw]);
            } else {
                for row in 0..ch {
                    du[row * cw..][..cw].copy_from_slice(&u[row * uv_stride..][..cw]);
                    dv[row * cw..][..cw].copy_from_slice(&v[row * uv_stride..][..cw]);
                }
            }
        } else if uv_pixel_stride == 2 {
            // Последний байт пары может отсутствовать на последней строке Android Image,
            // поэтому `chunks_exact(2)` обрабатывает первые `cw - 1` пар, а крайний пиксель отдельно.
            let pairs = cw - 1;
            for row in 0..ch {
                let (su, sv) = (&u[row * uv_stride..], &v[row * uv_stride..]);
                let (ou, ov) = (&mut du[row * cw..][..cw], &mut dv[row * cw..][..cw]);
                for ((dst_u, dst_v), (cu, cv)) in ou[..pairs].iter_mut().zip(&mut ov[..pairs]).zip(
                    su[..pairs * 2]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .zip(sv[..pairs * 2].as_chunks::<2>().0),
                ) {
                    *dst_u = cu[0];
                    *dst_v = cv[0];
                }
                ou[pairs] = su[pairs * 2];
                ov[pairs] = sv[pairs * 2];
            }
        } else {
            for row in 0..ch {
                let (su, sv) = (&u[row * uv_stride..], &v[row * uv_stride..]);
                let (ou, ov) = (&mut du[row * cw..][..cw], &mut dv[row * cw..][..cw]);
                for x in 0..cw {
                    ou[x] = su[x * uv_pixel_stride];
                    ov[x] = sv[x * uv_pixel_stride];
                }
            }
        }
        Some(frame)
    }

    /// Из RGBA (проверочная камера, тесты). Коэффициенты BT.601, как у кодера.
    pub fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<Self> {
        let bytes = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4));
        if width < 2 || height < 2 || bytes.is_none_or(|n| n > rgba.len()) {
            return None;
        }
        let mut frame = Self::allocate(width, height, 0, 0)?;
        let (w, h) = (frame.width as usize, frame.height as usize);
        let src_w = width as usize;
        let cw = w / 2;
        let (dy, du, dv) = frame.planes_mut();
        let px = |x: usize, y: usize| {
            let p = &rgba[(y * src_w + x) * 4..][..3];
            (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]))
        };
        for y in 0..h {
            for x in 0..w {
                let (r, g, b) = px(x, y);
                dy[y * w + x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
            }
        }
        for y in 0..h / 2 {
            for x in 0..cw {
                let (r, g, b) = px(x * 2, y * 2);
                du[y * cw + x] =
                    (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                dv[y * cw + x] =
                    (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            }
        }
        Some(frame)
    }

    /// Масштабирует кадр до `width`×`height` (билинейно или 2×2 box-average).
    pub fn scale(&self, width: u32, height: u32) -> Self {
        let mut out = Self::new(width, height);
        if (out.width, out.height) == (self.width, self.height) {
            return self.clone();
        }
        let mut cols = Vec::new();
        self.scale_into(&mut out, &mut cols);
        out
    }

    /// Масштабирует кадр в готовый буфер `dst`, переиспользуя таблицу столбцов `cols`.
    pub fn scale_into(&self, dst: &mut I420, cols: &mut Vec<(usize, usize, u32)>) {
        if (self.width, self.height) == (dst.width, dst.height) {
            dst.data.copy_from_slice(&self.data);
            return;
        }
        let (sw, sh) = (self.width as usize, self.height as usize);
        let (dw, dh) = (dst.width as usize, dst.height as usize);
        let (sy, su, sv) = (self.y_plane(), self.u_plane(), self.v_plane());
        let (oy, ou, ov) = dst.planes_mut();
        if sw == dw * 2 && sh == dh * 2 {
            scale_plane_box2x2(sy, sw, oy, dw, dh);
            scale_plane_box2x2(su, sw / 2, ou, dw / 2, dh / 2);
            scale_plane_box2x2(sv, sw / 2, ov, dw / 2, dh / 2);
            return;
        }
        scale_plane(sy, sw, sh, oy, dw, dh, cols);
        scale_plane(su, sw / 2, sh / 2, ou, dw / 2, dh / 2, cols);
        scale_plane(sv, sw / 2, sh / 2, ov, dw / 2, dh / 2, cols);
    }
}

fn plane_fits(plane: &[u8], stride: usize, rows: usize, row_bytes: usize) -> bool {
    stride >= row_bytes
        && (rows - 1)
            .checked_mul(stride)
            .and_then(|offset| offset.checked_add(row_bytes))
            .is_some_and(|len| len <= plane.len())
}

fn copy_luma(dst: &mut [u8], src: &[u8], w: usize, h: usize, y_stride: usize) {
    if y_stride == w {
        dst.copy_from_slice(&src[..h * w]);
    } else {
        for row in 0..h {
            dst[row * w..][..w].copy_from_slice(&src[row * y_stride..][..w]);
        }
    }
}

fn scale_plane_box2x2(src: &[u8], sw: usize, dst: &mut [u8], dw: usize, dh: usize) {
    for y in 0..dh {
        let row0 = &src[y * 2 * sw..][..sw];
        let row1 = &src[(y * 2 + 1) * sw..][..sw];
        let out = &mut dst[y * dw..][..dw];
        for ((px, top), bot) in
            out.iter_mut().zip(row0.as_chunks::<2>().0).zip(row1.as_chunks::<2>().0)
        {
            let sum = u32::from(top[0]) + u32::from(top[1]) + u32::from(bot[0]) + u32::from(bot[1]);
            *px = ((sum + 2) >> 2) as u8;
        }
    }
}

/// Билинейное масштабирование одной плоскости (фиксированная точка 16.16,
/// как у `screen::codec::scale`). Кадры камеры маленькие, поэтому в одном потоке.
fn scale_plane(
    src: &[u8],
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
    columns: &mut Vec<(usize, usize, u32)>,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    let x_step = ((sw as u64) << 16) / dw as u64;
    let y_step = ((sh as u64) << 16) / dh as u64;
    columns.clear();
    columns.reserve(dw);
    columns.extend((0..dw).map(|x| {
        let fx = x as u64 * x_step;
        let x0 = ((fx >> 16) as usize).min(sw - 1);
        (x0, (x0 + 1).min(sw - 1), ((fx & 0xffff) >> 8) as u32)
    }));
    for (y, out) in dst.chunks_exact_mut(dw).enumerate().take(dh) {
        let fy = y as u64 * y_step;
        let y0 = ((fy >> 16) as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = ((fy & 0xffff) >> 8) as u32;
        let (row0, row1) = (&src[y0 * sw..][..sw], &src[y1 * sw..][..sw]);
        for (px, &(x0, x1, wx)) in out.iter_mut().zip(columns.iter()) {
            let top = u32::from(row0[x0]) * (256 - wx) + u32::from(row0[x1]) * wx;
            let bottom = u32::from(row1[x0]) * (256 - wx) + u32::from(row1[x1]) * wx;
            *px = ((top * (256 - wy) + bottom * wy) >> 16) as u8;
        }
    }
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    fn strides(&self) -> (usize, usize, usize) {
        let w = self.width as usize;
        (w, w / 2, w / 2)
    }

    fn y(&self) -> &[u8] {
        self.y_plane()
    }

    fn u(&self) -> &[u8] {
        self.u_plane()
    }

    fn v(&self) -> &[u8] {
        self.v_plane()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_frame_is_black_and_even() {
        let frame = I420::new(5, 3);
        assert_eq!((frame.width, frame.height), (4, 2));
        assert_eq!(frame.y_plane(), &[16; 8]);
        assert_eq!(frame.u_plane(), &[128; 2]);
        assert_eq!(frame.v_plane(), &[128; 2]);
    }

    #[test]
    fn malformed_camera_planes_return_none() {
        assert_eq!(I420::from_nv12(4, 2, &[1; 8], 4, &[], 4), None);
        for size in [0, 1] {
            assert_eq!(I420::from_rgba(size, size, &[]), None);
            assert_eq!(I420::from_planes(size, size, &[], 0, &[], &[], 0, 1), None);
        }
        assert_eq!(I420::from_planes(4, 4, &[1; 16], 4, &[2], &[3], 2, 1), None);
        assert_eq!(I420::from_planes(4, 4, &[1; 16], 4, &[2; 8], &[3; 8], 4, usize::MAX), None);
        assert_eq!(I420::from_planes(4, 4, &[1; 16], 4, &[2; 8], &[3; 8], 4, 0), None);
        assert_eq!(I420::from_rgba(2, 2, &[1; 15]), None);
    }

    #[test]
    fn nv12_with_padding() {
        // 4×2, строки по 6 байт (2 байта отступа).
        let y = [1, 2, 3, 4, 0, 0, 5, 6, 7, 8, 0, 0];
        let uv = [10, 20, 30, 40, 0, 0];
        let frame = I420::from_nv12(4, 2, &y, 6, &uv, 6).unwrap();
        assert_eq!(frame.y_plane(), &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(frame.u_plane(), &[10, 30]);
        assert_eq!(frame.v_plane(), &[20, 40]);
    }

    #[test]
    fn separate_planes() {
        let y = [9; 16];
        let (u, v) = ([1, 2, 3, 4], [5, 6, 7, 8]);
        let frame = I420::from_planes(4, 4, &y, 4, &u, &v, 2, 1).unwrap();
        assert_eq!(frame.u_plane(), &u);
        assert_eq!(frame.v_plane(), &v);
    }

    #[test]
    fn from_planes_stride2_fast_path() {
        let y: Vec<u8> = (0..16).collect();
        // Без последнего неиспользуемого байта в строке (как бывает в Android Image).
        let u = [10u8, 99, 30, 99, 50, 99, 70];
        let v = [20u8, 88, 40, 88, 60, 88, 80];
        let frame = I420::from_planes(4, 4, &y, 4, &u, &v, 4, 2).unwrap();
        assert_eq!(frame.y_plane(), &y[..]);
        assert_eq!(frame.u_plane(), &[10, 30, 50, 70]);
        assert_eq!(frame.v_plane(), &[20, 40, 60, 80]);

        let uv = [10u8, 20, 30, 40, 50, 60, 70, 80];
        let nv12 = I420::from_nv12(4, 4, &y, 4, &uv, 4).unwrap();
        assert_eq!(nv12.u_plane(), &[10, 30, 50, 70]);
        assert_eq!(nv12.v_plane(), &[20, 40, 60, 80]);
    }

    #[test]
    fn rgba_colors() {
        let white = I420::from_rgba(2, 2, &[255; 16]).unwrap();
        assert_eq!(white.y_plane(), &[235; 4]);
        assert_eq!((white.u_plane()[0], white.v_plane()[0]), (128, 128));
        let red = I420::from_rgba(2, 2, &[255, 0, 0, 255].repeat(4)).unwrap();
        assert!(red.v_plane()[0] > 200, "у красного V высокий");
    }

    #[test]
    fn scale_keeps_flat_color() {
        let mut frame = I420::new(8, 8);
        frame.data.fill(77);
        let small = frame.scale(4, 2);
        assert_eq!((small.width, small.height), (4, 2));
        assert!(small.data.iter().all(|&v| v == 77));
        assert_eq!(small.data.len(), 4 * 2 * 3 / 2);
    }

    #[test]
    fn box_average_2x2_matches_flat_color() {
        let mut frame = I420::new(8, 8);
        frame.data.fill(91);
        let mut dst = I420::new(4, 4);
        let mut cols = Vec::new();
        frame.scale_into(&mut dst, &mut cols);
        assert!(dst.data.iter().all(|&v| v == 91));
        assert!(cols.is_empty(), "2×2 box-average не строит таблицу столбцов");
        let y = frame.planes_mut().0;
        y[0] = 10;
        y[1] = 20;
        y[8] = 30;
        y[9] = 40;
        frame.scale_into(&mut dst, &mut cols);
        assert_eq!(dst.y_plane()[0], 25);
    }
}

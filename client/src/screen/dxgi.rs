//! Desktop Duplication живёт в потоке показа: завершение потока освобождает
//! слот DXGI даже после ошибки или ухода последнего зрителя.

use std::time::Instant;

use anyhow::Context;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_SINGLETHREADED,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11DeviceContext, ID3D11Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter,
    IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
};
use windows::core::Interface;

use super::capture::{Image, PixelFormat};

pub(super) enum FrameOutcome {
    Frame(Image),
    None,
    AccessLost,
}

pub(super) struct Duplicator {
    output: IDXGIOutputDuplication,
    context: ID3D11DeviceContext,
    staging: ID3D11Resource,
    width: u32,
    height: u32,
    buffer: Option<Vec<u8>>,
}

/// Каждый успешный AcquireNextFrame требует ReleaseFrame, включая пустые кадры.
struct HeldFrame<'a>(&'a IDXGIOutputDuplication);

impl Drop for HeldFrame<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

/// Пока поверхность отображена в память CPU, её нельзя использовать для следующей копии.
struct Mapped<'a>(&'a ID3D11DeviceContext, &'a ID3D11Resource);

impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        unsafe {
            self.0.Unmap(self.1, 0);
        }
    }
}

impl Duplicator {
    pub(super) fn open(monitor: u32) -> anyhow::Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            for adapter_index in 0.. {
                let adapter = match factory.EnumAdapters1(adapter_index) {
                    Ok(adapter) => adapter,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e.into()),
                };
                for output_index in 0.. {
                    let output = match adapter.EnumOutputs(output_index) {
                        Ok(output) => output,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e.into()),
                    };
                    let desc = output.GetDesc()?;
                    // xcap::Monitor::id() на Windows — младшие 32 бита HMONITOR.
                    if desc.Monitor.0 as usize as u32 == monitor {
                        return Self::create(&adapter.cast()?, &output.cast()?);
                    }
                }
            }
        }
        anyhow::bail!("монитор больше не подключён")
    }

    fn create(adapter: &IDXGIAdapter, output: &IDXGIOutput1) -> anyhow::Result<Self> {
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.context("не удалось создать устройство Direct3D")?;
            let context = context.context("не удалось создать контекст Direct3D")?;
            let output = output.DuplicateOutput(&device)?;
            let desc = output.GetDesc();
            // DXGI отдаёт повёрнутый рабочий стол в ориентации текстуры.
            // Для такого монитора GDI уже возвращает изображение как у пользователя.
            anyhow::ensure!(
                matches!(
                    desc.Rotation,
                    DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED
                ),
                "для повёрнутого монитора используется GDI"
            );
            let (width, height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
            anyhow::ensure!(
                width > 0 && height > 0 && desc.ModeDesc.Format == DXGI_FORMAT_B8G8R8A8_UNORM,
                "неподдерживаемый формат рабочего стола"
            );
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.ModeDesc.Format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            let staging = staging.context("не удалось создать буфер снимка экрана")?.cast()?;
            Ok(Self { output, context, staging, width, height, buffer: None })
        }
    }

    pub(super) fn recycle(&mut self, buf: Vec<u8>) {
        self.buffer = Some(buf);
    }

    pub(super) fn frame(&mut self, deadline: Instant) -> anyhow::Result<FrameOutcome> {
        let timeout = deadline.saturating_duration_since(Instant::now()).as_millis().min(50) as u32;
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut source = None;
            match self.output.AcquireNextFrame(timeout, &mut info, &mut source) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(FrameOutcome::None),
                Err(e)
                    if matches!(
                        e.code(),
                        DXGI_ERROR_ACCESS_LOST
                            | DXGI_ERROR_DEVICE_REMOVED
                            | DXGI_ERROR_DEVICE_RESET
                    ) =>
                {
                    return Ok(FrameOutcome::AccessLost);
                }
                Err(e) => return Err(e).context("не удалось получить кадр рабочего стола"),
            }
            let _held = HeldFrame(&self.output);
            if info.LastPresentTime == 0 {
                return Ok(FrameOutcome::None);
            }
            let source: ID3D11Resource = source.context("DXGI вернул пустой кадр")?.cast()?;
            self.context.CopyResource(&self.staging, &source);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if let Err(e) = self.context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            {
                if matches!(
                    e.code(),
                    DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
                ) {
                    return Ok(FrameOutcome::AccessLost);
                }
                return Err(e.into());
            }
            let _mapped = Mapped(&self.context, &self.staging);
            let row = self.width as usize * 4;
            let pitch = mapped.RowPitch as usize;
            let height = self.height as usize;
            anyhow::ensure!(
                !mapped.pData.is_null()
                    && pitch >= row
                    && pitch.checked_mul(height).is_some_and(|len| len <= isize::MAX as usize),
                "неверный размер буфера DXGI"
            );
            let total = row * height;
            let mut rgba = self.buffer.take().unwrap_or_else(|| Vec::with_capacity(total));
            rgba.clear();
            rgba.reserve(total);
            if pitch == row {
                rgba.extend_from_slice(std::slice::from_raw_parts(
                    mapped.pData as *const u8,
                    total,
                ));
            } else {
                for y in 0..height {
                    // У отображённой текстуры ровно height строк, RowPitch включает выравнивание.
                    let pixels = (mapped.pData as *const u8).add(y * pitch);
                    rgba.extend_from_slice(std::slice::from_raw_parts(pixels, row));
                }
            }
            Ok(FrameOutcome::Frame(Image {
                width: self.width,
                height: self.height,
                format: PixelFormat::Bgra,
                rgba,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplication_slot_released_after_each_open() {
        // В headless CI выходов DXGI может не быть. Проверка создаёт только
        // дубликаторы: она не вызывает AcquireNextFrame и не читает пикселей.
        let monitor = xcap::Monitor::all()
            .unwrap_or_default()
            .iter()
            .filter_map(|m| m.id().ok())
            .find(|id| Duplicator::open(*id).is_ok());
        let Some(monitor) = monitor else {
            eprintln!("проверка слотов DXGI недоступна: нет совместимого выхода");
            return;
        };
        for _ in 0..8 {
            drop(Duplicator::open(monitor).unwrap());
        }
        eprintln!("слот дубликатора DXGI успешно открыт и освобождён 8 раз");
    }
}

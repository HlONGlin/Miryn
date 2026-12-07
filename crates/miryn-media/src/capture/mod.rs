use anyhow::{anyhow, ensure, Result};
use miryn_proto::PlatformKind;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
pub mod linux_capture;
#[cfg(feature = "mock")]
pub mod mock;
#[cfg(target_os = "windows")]
pub mod windows_dxgi;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub stride: usize,
    pub rgba: Vec<u8>,
}

impl RawFrame {
    pub(crate) fn layout(width: u32, height: u32) -> Result<(usize, usize)> {
        ensure!(width > 0 && height > 0, "empty frame");
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| anyhow!("frame stride overflow"))?;
        let len = stride
            .checked_mul(height as usize)
            .filter(|len| *len <= 256 * 1024 * 1024)
            .ok_or_else(|| anyhow!("frame is too large"))?;
        Ok((stride, len))
    }

    pub(crate) fn packed(&self) -> Result<std::borrow::Cow<'_, [u8]>> {
        let (row, len) = Self::layout(self.width, self.height)?;
        ensure!(self.stride >= row, "frame stride is shorter than a row");
        let required = self
            .stride
            .checked_mul(self.height as usize - 1)
            .and_then(|offset| offset.checked_add(row))
            .ok_or_else(|| anyhow!("frame layout overflow"))?;
        ensure!(self.rgba.len() >= required, "truncated RGBA frame");
        if self.stride == row {
            return Ok(self.rgba[..len].into());
        }
        let mut packed = Vec::with_capacity(len);
        for scanline in self.rgba[..required].chunks(self.stride) {
            packed.extend_from_slice(&scanline[..row]);
        }
        Ok(packed.into())
    }
}

pub trait ScreenCapturer: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn dimensions(&self) -> (u32, u32);
    fn capture_frame(&mut self) -> Result<RawFrame>;
}

pub fn detect_platform() -> PlatformKind {
    #[cfg(target_os = "windows")]
    {
        PlatformKind::Windows
    }
    #[cfg(target_os = "linux")]
    {
        linux_capture::detect_session()
    }
    #[cfg(target_os = "android")]
    {
        PlatformKind::LinuxWayland
    }
}

pub fn create_capturer(prefer_mock: bool) -> Result<Box<dyn ScreenCapturer>> {
    if prefer_mock {
        #[cfg(feature = "mock")]
        return Ok(Box::new(mock::MockCapturer::new(1280, 720)));
        #[cfg(not(feature = "mock"))]
        anyhow::bail!("the mock capture feature is disabled");
    }

    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows_dxgi::DxgiCapturer::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        linux_capture::create_capturer(detect_platform())
    }
    #[cfg(target_os = "android")]
    anyhow::bail!("Android capture requires MediaProjection consent")
}

pub(crate) fn timestamp_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

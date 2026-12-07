use crate::capture::{timestamp_us, RawFrame};
use anyhow::{ensure, Result};
use miryn_proto::{VddAction, VddStatus};

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
mod xorg;

#[derive(Clone, Debug)]
pub struct NativeDisplay {
    pub output: String,
    pub x: i32,
    pub y: i32,
}

pub struct VddController {
    status: VddStatus,
    privacy_curtain: bool,
    backend: Option<Box<dyn VirtualDisplayBackend>>,
    native_display: Option<NativeDisplay>,
    restore_pending: bool,
}

/// Device-specific control for an installed virtual display driver.
pub trait VirtualDisplayBackend: Send {
    fn create_or_resize(&mut self, width: u32, height: u32, refresh_hz: u32) -> Result<()>;
    fn extend(&mut self, width: u32, height: u32, refresh_hz: u32) -> Result<()> {
        self.create_or_resize(width, height, refresh_hz)
    }
    fn display(&self) -> Option<NativeDisplay> {
        None
    }
    fn remove(&mut self) -> Result<()>;
}

pub fn validate_resolution(width: u32, height: u32, refresh_hz: u32) -> Result<()> {
    ensure!(
        (640..=5120).contains(&width)
            && (360..=2880).contains(&height)
            && width.is_multiple_of(2)
            && height.is_multiple_of(2),
        "virtual resolution requires even dimensions in 640×360..=5120×2880"
    );
    ensure!(
        (30..=144).contains(&refresh_hz),
        "refresh rate must be 30–144 Hz"
    );
    Ok(())
}

impl VddController {
    pub fn new() -> Self {
        #[cfg(target_os = "windows")]
        if probe_driver() {
            return Self::with_backend(Box::<windows::WindowsVddBackend>::default());
        }
        #[cfg(target_os = "linux")]
        if crate::detect_platform() == miryn_proto::PlatformKind::LinuxX11 {
            if let Ok(display) = std::env::var("DISPLAY") {
                let authority = std::env::var_os("XAUTHORITY").map(std::path::PathBuf::from);
                return Self::for_x11(&display, authority.as_deref());
            }
        }
        Self::with_driver_status(false)
    }

    #[cfg(target_os = "linux")]
    pub fn for_x11(display: &str, authority: Option<&std::path::Path>) -> Self {
        if probe_driver() {
            Self::with_backend(Box::new(xorg::XorgDummyDisplay::new(display, authority)))
        } else {
            Self::with_driver_status(false)
        }
    }

    /// Creates a controller for simulated display state with an explicit probe result.
    pub fn with_driver_status(driver_installed: bool) -> Self {
        Self {
            status: VddStatus {
                active: false,
                driver_installed,
                width: 0,
                height: 0,
                refresh_hz: 0,
            },
            privacy_curtain: false,
            backend: None,
            native_display: None,
            restore_pending: false,
        }
    }

    pub fn with_backend(backend: Box<dyn VirtualDisplayBackend>) -> Self {
        let mut controller = Self::with_driver_status(true);
        controller.backend = Some(backend);
        controller
    }

    pub fn status(&self) -> &VddStatus {
        &self.status
    }

    pub fn native_display(&self) -> Option<&NativeDisplay> {
        self.native_display.as_ref()
    }

    /// Applies display changes and reports the resulting controller state.
    pub fn apply(&mut self, action: VddAction) -> Result<VddStatus> {
        match action {
            VddAction::CreateVirtualDisplay {
                width,
                height,
                refresh_hz,
            } => {
                return self.configure(width, height, refresh_hz, false);
            }
            VddAction::RemoveVirtualDisplay => {
                self.restore()?;
                self.status.active = false;
                self.status.width = 0;
                self.status.height = 0;
                self.status.refresh_hz = 0;
                self.status.driver_installed =
                    self.backend.is_some() || self.status.driver_installed;
            }
            VddAction::QueryStatus => {}
        }
        Ok(self.status.clone())
    }

    pub fn extend(&mut self, width: u32, height: u32, refresh_hz: u32) -> Result<VddStatus> {
        self.configure(width, height, refresh_hz, true)
    }

    fn configure(
        &mut self,
        width: u32,
        height: u32,
        refresh_hz: u32,
        extend: bool,
    ) -> Result<VddStatus> {
        validate_resolution(width, height, refresh_hz)?;
        if let Some(backend) = &mut self.backend {
            self.restore_pending = true;
            let result = if extend {
                backend.extend(width, height, refresh_hz)
            } else {
                backend.create_or_resize(width, height, refresh_hz)
            };
            self.status.driver_installed = result.is_ok();
            self.native_display = result.is_ok().then(|| backend.display()).flatten();
            if let Err(error) = result {
                tracing::debug!(%error, "native virtual display unavailable, falling back to scaling");
                self.restore()?;
            }
        }
        self.status.active = true;
        self.status.width = width;
        self.status.height = height;
        self.status.refresh_hz = refresh_hz;
        Ok(self.status.clone())
    }

    fn restore(&mut self) -> Result<()> {
        if self.restore_pending {
            if let Some(backend) = &mut self.backend {
                backend.remove()?;
            }
            self.restore_pending = false;
        }
        self.native_display = None;
        Ok(())
    }

    pub fn set_privacy_curtain(&mut self, enabled: bool) {
        self.privacy_curtain = enabled;
    }

    pub fn privacy_curtain(&self) -> bool {
        self.privacy_curtain
    }

    pub(crate) fn black_frame(&self, width: u32, height: u32) -> Result<RawFrame> {
        let (stride, len) = RawFrame::layout(width, height)?;
        let mut rgba = vec![0; len];
        for alpha in rgba[3..].iter_mut().step_by(4) {
            *alpha = 255;
        }
        Ok(RawFrame {
            width,
            height,
            timestamp_us: timestamp_us(),
            stride,
            rgba,
        })
    }
}

impl Drop for VddController {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::debug!(%error, "could not restore native virtual display");
        }
    }
}

impl Default for VddController {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "windows")]
fn probe_driver() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn QueryDosDeviceW(name: *const u16, target: *mut u16, size: u32) -> u32;
    }

    let mut target = [0; 1024];
    ["MirynVdd", "ParsecVDD"].iter().any(|name| {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) != 0 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_4k_and_5k_and_rejects_invalid_virtual_modes() {
        for (width, height, hz) in [
            (640, 360, 30),
            (3840, 2160, 60),
            (5120, 2160, 120),
            (5120, 2880, 144),
        ] {
            assert!(validate_resolution(width, height, hz).is_ok());
        }
        for (width, height, hz) in [
            (638, 360, 30),
            (640, 358, 60),
            (5122, 2880, 144),
            (5120, 2882, 60),
            (1921, 1080, 60),
            (1920, 1081, 60),
            (1920, 1080, 29),
            (1920, 1080, 145),
        ] {
            assert!(validate_resolution(width, height, hz).is_err());
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_driver() -> bool {
    use std::fs;
    use std::path::Path;

    fn uses_dummy_driver(path: &Path) -> bool {
        fs::read_to_string(path).is_ok_and(|config| {
            config.lines().any(|line| {
                let mut words = line.split_whitespace();
                words
                    .next()
                    .is_some_and(|key| key.eq_ignore_ascii_case("driver"))
                    && words
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case("\"dummy\""))
            })
        })
    }

    uses_dummy_driver(Path::new("/etc/X11/xorg.conf"))
        || ["/etc/X11/xorg.conf.d", "/usr/share/X11/xorg.conf.d"]
            .iter()
            .any(|dir| {
                fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| entry.ok())
                    .any(|entry| {
                        entry.path().extension().is_some_and(|ext| ext == "conf")
                            && uses_dummy_driver(&entry.path())
                    })
            })
}

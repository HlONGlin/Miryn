use anyhow::{ensure, Context, Result};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::HWND,
        Graphics::Gdi::{
            ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsW, CDS_FULLSCREEN,
            CDS_TEST, CDS_TYPE, DEVMODEW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
            DISPLAY_DEVICE_PRIMARY_DEVICE, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY,
            DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
        },
    },
};

use super::{NativeDisplay, VirtualDisplayBackend};

#[derive(Default)]
pub(super) struct WindowsVddBackend {
    saved: Option<(DISPLAY_DEVICEW, DEVMODEW)>,
}

impl WindowsVddBackend {
    fn configure(&mut self, width: u32, height: u32, hz: u32, extend: bool) -> Result<()> {
        if extend
            && self
                .saved
                .as_ref()
                .is_some_and(|(device, _)| device.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0)
        {
            self.remove()?;
        }
        if self.saved.is_none() {
            let device = (0..)
                .map_while(|index| {
                    let mut device = DISPLAY_DEVICEW {
                        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                        ..Default::default()
                    };
                    unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }
                        .as_bool()
                        .then_some(device)
                })
                .find(|device| {
                    let description = wide_string(&device.DeviceString).to_ascii_lowercase();
                    let id = wide_string(&device.DeviceID).to_ascii_lowercase();
                    let matches_driver = [&description, &id].iter().any(|value| {
                        value.contains("parsec")
                            || value.contains("mirynvdd")
                            || value.contains("miryn virtual")
                    });
                    matches_driver
                        && device.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP != 0
                        && (!extend || device.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE == 0)
                })
                .context("no active Miryn or Parsec virtual display output")?;
            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            ensure!(
                unsafe {
                    EnumDisplaySettingsW(
                        PCWSTR(device.DeviceName.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &mut mode,
                    )
                }
                .as_bool(),
                "could not read the virtual display mode"
            );
            self.saved = Some((device, mode));
        }
        let (device, original) = self
            .saved
            .as_ref()
            .context("missing Windows virtual display")?;
        let mode = DEVMODEW {
            dmPelsWidth: width,
            dmPelsHeight: height,
            dmDisplayFrequency: hz,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
            ..*original
        };
        apply(device, &mode, CDS_TEST)?;
        apply(device, &mode, CDS_FULLSCREEN)
    }
}

fn wide_string(value: &[u16]) -> String {
    let end = value
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}

fn apply(device: &DISPLAY_DEVICEW, mode: &DEVMODEW, flags: CDS_TYPE) -> Result<()> {
    let result = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(device.DeviceName.as_ptr()),
            Some(mode),
            HWND::default(),
            flags,
            None,
        )
    };
    ensure!(
        result == DISP_CHANGE_SUCCESSFUL,
        "Windows rejected the virtual display mode ({})",
        result.0
    );
    Ok(())
}

impl VirtualDisplayBackend for WindowsVddBackend {
    fn create_or_resize(&mut self, width: u32, height: u32, refresh_hz: u32) -> Result<()> {
        self.configure(width, height, refresh_hz, false)
    }

    fn extend(&mut self, width: u32, height: u32, refresh_hz: u32) -> Result<()> {
        self.configure(width, height, refresh_hz, true)
    }

    fn display(&self) -> Option<NativeDisplay> {
        self.saved.as_ref().map(|(device, mode)| {
            let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
            NativeDisplay {
                output: wide_string(&device.DeviceName),
                x: position.x,
                y: position.y,
            }
        })
    }

    fn remove(&mut self) -> Result<()> {
        if let Some((device, mode)) = &self.saved {
            apply(device, mode, CDS_FULLSCREEN)?;
            self.saved = None;
        }
        Ok(())
    }
}

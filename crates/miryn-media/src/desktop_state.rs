//! Cross-platform detection of OS lock-screen / secure-desktop state.

/// Returns `true` when the local interactive desktop is locked, showing a
/// secure desktop (Winlogon / UAC / Ctrl+Alt+Del), running a screen saver, or
/// otherwise inaccessible to normal interactive capture/input.
///
/// On Windows, inability to query the active input desktop fails closed
/// (returns `true`) so sensitive frames, input injection, and popups remain
/// blocked until the interactive `Default` desktop is confirmed accessible.
pub fn is_desktop_locked() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::is_desktop_locked()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Requests an OS-level interactive workstation lock on supported platforms.
///
/// On Windows, calls Win32 `LockWorkStation()`. When the workstation is already
/// locked, returns `Ok(())` without issuing a redundant lock call. On platforms
/// without native OS lock integration (or when Windows policy blocks locking),
/// returns `Err(...)` so callers can engage an in-app local unlock fallback.
pub fn lock_workstation() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::lock_workstation()
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("当前平台不支持系统级自动锁屏，已切换为应用内本地解锁保护")
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;
    use windows::Win32::{
        Foundation::{BOOL, HANDLE},
        System::StationsAndDesktops::{
            CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
            DESKTOP_READOBJECTS, HDESK, UOI_NAME,
        },
        UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETSCREENSAVERRUNNING, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        },
    };

    struct DesktopGuard(HDESK);

    impl Drop for DesktopGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseDesktop(self.0);
            }
        }
    }

    #[link(name = "user32")]
    extern "system" {
        fn LockWorkStation() -> i32;
    }

    pub(super) fn lock_workstation() -> anyhow::Result<()> {
        if is_desktop_locked() {
            return Ok(());
        }
        let ok = unsafe { LockWorkStation() };
        if ok != 0 {
            Ok(())
        } else {
            let err = std::io::Error::last_os_error();
            anyhow::bail!("调用 Windows 系统锁屏失败: {err}")
        }
    }

    pub(super) fn is_desktop_locked() -> bool {
        if is_screensaver_running() {
            return true;
        }
        // Opening the current input desktop fails with ERROR_ACCESS_DENIED on
        // Winlogon / UAC secure desktops (or Session 0), and returns a non-
        // "Default" desktop name (e.g. "Winlogon" / "Screen-saver") for
        // elevated/SYSTEM callers. Any failure fails closed.
        let Ok(desktop) =
            (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
        else {
            return true;
        };
        if desktop.is_invalid() {
            return true;
        }
        let _guard = DesktopGuard(desktop);
        match desktop_name(desktop) {
            Some(name) => !name.eq_ignore_ascii_case("Default"),
            None => true,
        }
    }

    fn is_screensaver_running() -> bool {
        let mut running = BOOL(0);
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETSCREENSAVERRUNNING,
                0,
                Some((&mut running as *mut BOOL).cast::<c_void>()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        ok.is_ok() && running.as_bool()
    }

    fn desktop_name(desktop: HDESK) -> Option<String> {
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let result = unsafe {
            GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                std::mem::size_of_val(&buf) as u32,
                Some(&mut needed),
            )
        };
        if result.is_err() {
            return None;
        }
        let units = (needed as usize / 2).min(buf.len());
        let slice = &buf[..units];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(String::from_utf16_lossy(&slice[..end]))
    }
}

#[cfg(test)]
mod tests {
    use super::is_desktop_locked;

    #[test]
    fn desktop_lock_probe_does_not_panic() {
        let _ = is_desktop_locked();
    }
}

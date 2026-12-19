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

/// Returns `true` when the current process can open whichever interactive
/// desktop is currently receiving user input (`Default`, `Winlogon`, etc.).
/// Used by elevated LocalSystem service hosts that are authorized to capture
/// and inject input on the Windows login screen and UAC prompts.
pub fn is_input_desktop_accessible() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::is_input_desktop_accessible()
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// Returns the current Windows input desktop name (e.g. `"Default"`,
/// `"Winlogon"`, `"Screen-saver"`) when accessible.
pub fn current_input_desktop_name() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::current_input_desktop_name()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Returns `true` if the current Windows process is running under the
/// `NT AUTHORITY\SYSTEM` (`S-1-5-18`) security principal.
pub fn is_running_as_system() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows_impl::is_running_as_system()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Triggers the Windows Secure Attention Sequence (`Ctrl+Alt+Del`) via
/// `sas.dll!SendSAS(FALSE)`. Requires LocalSystem service privileges and
/// `SoftwareSASGeneration` registry policy bit 0 (`0x1`).
pub fn send_sas_local() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::send_sas_local()
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("SendSAS is only supported on Windows")
    }
}

/// Ensures `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration`
/// permits services to generate Ctrl+Alt+Del (`value |= 1`).
pub fn ensure_software_sas_policy() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::ensure_software_sas_policy()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub use windows_impl::{ScopedInputDesktop, ThreadDesktopTracker};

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
    use anyhow::{anyhow, bail, Context, Result};
    use std::ffi::c_void;
    use windows::{
        core::{s, w},
        Win32::{
            Foundation::{CloseHandle, FreeLibrary, BOOL, GENERIC_ALL, HANDLE},
            Security::{
                GetTokenInformation, IsWellKnownSid, TokenUser, WinLocalSystemSid, TOKEN_QUERY,
                TOKEN_USER,
            },
            System::{
                LibraryLoader::{GetProcAddress, LoadLibraryW},
                Registry::{
                    RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW,
                    HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
                    REG_VALUE_TYPE,
                },
                StationsAndDesktops::{
                    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
                    SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
                    DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS, HDESK,
                    UOI_NAME,
                },
                Threading::{GetCurrentProcess, GetCurrentThreadId, OpenProcessToken},
            },
            UI::WindowsAndMessaging::{
                SystemParametersInfoW, SPI_GETSCREENSAVERRUNNING,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
            },
        },
    };

    const DESKTOP_FULL_ACCESS: u32 = 0x01FF; // DESKTOP_ALL_ACCESS (without STANDARD_RIGHTS_REQUIRED)
    const DESKTOP_MIN_INTERACTIVE: u32 =
        DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0 | DESKTOP_SWITCHDESKTOP.0;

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

    pub(super) fn lock_workstation() -> Result<()> {
        if is_desktop_locked() {
            return Ok(());
        }
        let ok = unsafe { LockWorkStation() };
        if ok != 0 {
            Ok(())
        } else {
            let err = std::io::Error::last_os_error();
            bail!("调用 Windows 系统锁屏失败: {err}")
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

    pub(super) fn is_input_desktop_accessible() -> bool {
        let Ok(desktop) =
            (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
        else {
            return false;
        };
        if desktop.is_invalid() {
            return false;
        }
        let _guard = DesktopGuard(desktop);
        desktop_name(desktop).is_some()
    }

    pub(super) fn current_input_desktop_name() -> Option<String> {
        let desktop =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
                .ok()?;
        if desktop.is_invalid() {
            return None;
        }
        let _guard = DesktopGuard(desktop);
        desktop_name(desktop)
    }

    fn open_interactive_input_desktop() -> Result<HDESK> {
        let desktop = unsafe {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(DESKTOP_FULL_ACCESS),
            )
            .or_else(|_| {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0),
                )
            })
            .or_else(|_| {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(DESKTOP_MIN_INTERACTIVE),
                )
            })
        }
        .map_err(|err| anyhow!("OpenInputDesktop failed: {err}"))?;
        if desktop.is_invalid() {
            bail!("OpenInputDesktop returned an invalid desktop handle");
        }
        Ok(desktop)
    }

    /// Tracks and switches a dedicated background thread (such as capture or
    /// input injection) to whichever Windows input desktop is currently active
    /// (`Default`, `Winlogon`, `Screen-saver`, UAC secure desktop).
    ///
    /// Must only be used on threads that do not own Win32 windows or hooks.
    #[derive(Default)]
    pub struct ThreadDesktopTracker {
        owned: Option<HDESK>,
        current_name: Option<String>,
    }

    // SAFETY: ThreadDesktopTracker is only used from the single worker thread
    // that owns it (either by moving into a spawned thread or guarded by Mutex
    // on a dedicated thread). HDESK is a kernel handle valid across the process.
    unsafe impl Send for ThreadDesktopTracker {}

    impl ThreadDesktopTracker {
        pub fn current_name(&self) -> Option<&str> {
            self.current_name.as_deref()
        }

        /// Ensures the calling thread is attached to the current input desktop.
        /// Returns `Ok(true)` if the thread switched desktops, `Ok(false)` if
        /// already attached to the same desktop.
        pub fn sync_to_input_desktop(&mut self, force: bool) -> Result<bool> {
            let new_desk = open_interactive_input_desktop()?;
            let name = desktop_name(new_desk).unwrap_or_default();
            if !force
                && !name.is_empty()
                && self
                    .current_name
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(&name))
            {
                unsafe {
                    let _ = CloseDesktop(new_desk);
                }
                return Ok(false);
            }
            if let Err(err) = unsafe { SetThreadDesktop(new_desk) } {
                unsafe {
                    let _ = CloseDesktop(new_desk);
                }
                return Err(anyhow!("SetThreadDesktop({name:?}) failed: {err}"));
            }
            if let Some(previous) = self.owned.replace(new_desk) {
                unsafe {
                    let _ = CloseDesktop(previous);
                }
            }
            let changed = self
                .current_name
                .as_deref()
                .map_or(true, |prev| !prev.eq_ignore_ascii_case(&name));
            self.current_name = Some(name);
            Ok(changed)
        }
    }

    impl Drop for ThreadDesktopTracker {
        fn drop(&mut self) {
            if let Some(handle) = self.owned.take() {
                unsafe {
                    let _ = CloseDesktop(handle);
                }
            }
        }
    }

    /// Temporarily attaches a thread-pool thread (e.g. `tokio::task::spawn_blocking`)
    /// to the active input desktop and restores its previous desktop on drop.
    pub struct ScopedInputDesktop {
        original: Option<HDESK>,
        attached: Option<HDESK>,
    }

    impl ScopedInputDesktop {
        pub fn enter() -> Result<Self> {
            let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
                .ok()
                .filter(|h| !h.is_invalid());
            let current_name = current.and_then(desktop_name);
            let new_desk = open_interactive_input_desktop()?;
            let target_name = desktop_name(new_desk);
            if current_name.is_some()
                && target_name.is_some()
                && current_name
                    .as_deref()
                    .zip(target_name.as_deref())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                unsafe {
                    let _ = CloseDesktop(new_desk);
                }
                return Ok(Self {
                    original: None,
                    attached: None,
                });
            }
            if let Err(err) = unsafe { SetThreadDesktop(new_desk) } {
                unsafe {
                    let _ = CloseDesktop(new_desk);
                }
                return Err(anyhow!("SetThreadDesktop failed: {err}"));
            }
            Ok(Self {
                original: current,
                attached: Some(new_desk),
            })
        }
    }

    impl Drop for ScopedInputDesktop {
        fn drop(&mut self) {
            if let Some(original) = self.original.take() {
                unsafe {
                    let _ = SetThreadDesktop(original);
                }
            }
            if let Some(attached) = self.attached.take() {
                unsafe {
                    let _ = CloseDesktop(attached);
                }
            }
        }
    }

    pub(super) fn is_running_as_system() -> bool {
        let mut token = HANDLE::default();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
            return false;
        }
        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 || needed > 4096 {
            unsafe {
                let _ = CloseHandle(token);
            }
            return false;
        }
        let mut buffer = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast::<c_void>()),
                needed,
                &mut needed,
            )
        };
        unsafe {
            let _ = CloseHandle(token);
        }
        if ok.is_err() {
            return false;
        }
        let user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
        unsafe { IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool() }
    }

    pub(super) fn send_sas_local() -> Result<()> {
        type SendSasFn = unsafe extern "system" fn(BOOL);
        let module = unsafe { LoadLibraryW(w!("sas.dll")) }
            .context("无法加载 sas.dll 以发送 Ctrl+Alt+Del")?;
        let result = (|| -> Result<()> {
            let proc = unsafe { GetProcAddress(module, s!("SendSAS")) }
                .ok_or_else(|| anyhow!("sas.dll 缺少 SendSAS 入口"))?;
            let send_sas: SendSasFn = unsafe { std::mem::transmute(proc) };
            // AsUser = FALSE for LocalSystem services / privileged service hosts.
            unsafe { send_sas(BOOL(0)) };
            Ok(())
        })();
        unsafe {
            let _ = FreeLibrary(module);
        }
        result
    }

    pub(super) fn ensure_software_sas_policy() -> Result<()> {
        let mut key = windows::Win32::System::Registry::HKEY::default();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System"),
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                None,
                &mut key,
                None,
            )
        };
        if status.is_err() {
            bail!("无法打开 SoftwareSASGeneration 策略注册表项: {status:?}");
        }
        let result = (|| -> Result<()> {
            let mut value = 0u32;
            let mut size = std::mem::size_of::<u32>() as u32;
            let mut value_type = REG_VALUE_TYPE(0);
            let existing = unsafe {
                RegQueryValueExW(
                    key,
                    w!("SoftwareSASGeneration"),
                    None,
                    Some(&mut value_type),
                    Some((&mut value as *mut u32).cast::<u8>()),
                    Some(&mut size),
                )
            };
            let next = if existing.is_ok() && value_type == REG_DWORD {
                value | 1
            } else {
                1
            };
            if existing.is_err() || next != value {
                let write = unsafe {
                    RegSetValueExW(
                        key,
                        w!("SoftwareSASGeneration"),
                        0,
                        REG_DWORD,
                        Some(&next.to_le_bytes()),
                    )
                };
                if write.is_err() {
                    bail!("无法写入 SoftwareSASGeneration 策略: {write:?}");
                }
            }
            Ok(())
        })();
        unsafe {
            let _ = RegCloseKey(key);
        }
        result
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
    use super::*;

    #[test]
    fn desktop_lock_probe_does_not_panic() {
        let _ = is_desktop_locked();
        let _ = is_input_desktop_accessible();
        let _ = current_input_desktop_name();
        let _ = is_running_as_system();
    }
}

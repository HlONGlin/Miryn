#[cfg(not(target_os = "windows"))]
use std::{process::Stdio, time::Duration};

use anyhow::{ensure, Result};
#[cfg(not(target_os = "windows"))]
use anyhow::{bail, Context};
#[cfg(not(target_os = "windows"))]
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use crate::config::CaptureConfig;

pub(crate) const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
#[cfg(not(target_os = "windows"))]
const TOOL_TIMEOUT: Duration = Duration::from_millis(750);

pub async fn read_clipboard() -> Option<String> {
    read_for_capture(&clipboard_config()).await
}

pub async fn write_clipboard(text: &str) -> Result<()> {
    write_for_capture(&clipboard_config(), text).await
}

fn clipboard_config() -> CaptureConfig {
    #[cfg(target_os = "linux")]
    {
        CaptureConfig {
            display: std::env::var("MIRYN_DISPLAY")
                .or_else(|_| std::env::var("DISPLAY"))
                .unwrap_or_else(|_| ":0".into()),
            xauthority: crate::config::xauthority(),
            ..CaptureConfig::default()
        }
    }
    #[cfg(not(target_os = "linux"))]
    CaptureConfig::default()
}

pub(crate) async fn read_for_capture(config: &CaptureConfig) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let _ = config;
        if miryn_media::desktop_state::is_desktop_locked() {
            return None;
        }
        tokio::task::spawn_blocking(windows_clipboard::read)
            .await
            .ok()
            .flatten()
    }
    #[cfg(not(target_os = "windows"))]
    {
        for mut command in commands(config, false) {
            let data = timeout(TOOL_TIMEOUT, async {
                let mut child = command
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .spawn()?;
                let mut stdout = child
                    .stdout
                    .take()
                    .context("clipboard stdout unavailable")?;
                let mut data = Vec::new();
                (&mut stdout)
                    .take(MAX_CLIPBOARD_BYTES as u64 + 1)
                    .read_to_end(&mut data)
                    .await?;
                ensure!(
                    data.len() <= MAX_CLIPBOARD_BYTES,
                    "clipboard text too large"
                );
                ensure!(child.wait().await?.success(), "clipboard unavailable");
                Ok::<_, anyhow::Error>(data)
            })
            .await;
            if let Ok(Ok(data)) = data {
                if let Ok(text) = String::from_utf8(data) {
                    return Some(text);
                }
            }
        }
        None
    }
}

pub(crate) async fn write_for_capture(config: &CaptureConfig, text: &str) -> Result<()> {
    ensure!(
        text.len() <= MAX_CLIPBOARD_BYTES,
        "clipboard text too large"
    );
    #[cfg(target_os = "windows")]
    {
        let _ = config;
        ensure!(
            !miryn_media::desktop_state::is_desktop_locked(),
            "desktop is locked"
        );
        let owned = text.to_owned();
        tokio::task::spawn_blocking(move || windows_clipboard::write(&owned)).await??;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        for mut command in commands(config, true) {
            let result = timeout(TOOL_TIMEOUT, async {
                let mut child = command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()?;
                let mut stdin = child.stdin.take().context("clipboard stdin unavailable")?;
                stdin.write_all(text.as_bytes()).await?;
                drop(stdin);
                ensure!(child.wait().await?.success(), "clipboard write failed");
                Ok::<_, anyhow::Error>(())
            })
            .await;
            if matches!(result, Ok(Ok(()))) {
                return Ok(());
            }
        }
        bail!("clipboard is unavailable")
    }
}

#[cfg(target_os = "windows")]
mod windows_clipboard {
    use std::ptr;

    use anyhow::{bail, ensure, Result};
    use windows_sys::Win32::{
        Foundation::GlobalFree,
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
                OpenClipboard, SetClipboardData,
            },
            Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
        },
    };

    use super::MAX_CLIPBOARD_BYTES;

    const CF_UNICODETEXT: u32 = 13;

    struct ClipboardGuard;

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn open_clipboard_with_retry() -> Option<ClipboardGuard> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                return Some(ClipboardGuard);
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        None
    }

    pub(super) fn read() -> Option<String> {
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
            return None;
        }
        let _guard = open_clipboard_with_retry()?;
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
        if handle.is_null() {
            return None;
        }
        let byte_len = unsafe { GlobalSize(handle) };
        if byte_len == 0 || byte_len > MAX_CLIPBOARD_BYTES * 2 + 2 {
            return None;
        }
        let ptr = unsafe { GlobalLock(handle) } as *const u16;
        if ptr.is_null() {
            return None;
        }
        let units = byte_len / 2;
        let slice = unsafe { std::slice::from_raw_parts(ptr, units) };
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..end]);
        unsafe {
            let _ = GlobalUnlock(handle);
        }
        (text.len() <= MAX_CLIPBOARD_BYTES).then_some(text)
    }

    pub(super) fn write(text: &str) -> Result<()> {
        let _guard = open_clipboard_with_retry()
            .ok_or_else(|| anyhow::anyhow!("clipboard is busy or unavailable"))?;
        ensure!(unsafe { EmptyClipboard() } != 0, "EmptyClipboard failed");
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
        if hmem.is_null() {
            bail!("GlobalAlloc failed for clipboard");
        }
        let dest = unsafe { GlobalLock(hmem) } as *mut u16;
        if dest.is_null() {
            unsafe {
                let _ = GlobalFree(hmem);
            }
            bail!("GlobalLock failed for clipboard");
        }
        unsafe {
            ptr::copy_nonoverlapping(wide.as_ptr(), dest, wide.len());
            let _ = GlobalUnlock(hmem);
        }
        if unsafe { SetClipboardData(CF_UNICODETEXT, hmem) }.is_null() {
            unsafe {
                let _ = GlobalFree(hmem);
            }
            bail!("SetClipboardData failed");
        }
        // Ownership of `hmem` transfers to the OS on SetClipboardData success.
        Ok(())
    }
}

#[cfg(not(target_os = "windows"))]
fn commands(_config: &CaptureConfig, _write: bool) -> Vec<Command> {
    #[cfg(target_os = "android")]
    let mut tools: Vec<Command> = Vec::new();
    #[cfg(target_os = "linux")]
    let mut tools = {
        use crate::capture::x11::command;
        let mut xclip = command("xclip", _config);
        xclip.args([
            "-selection",
            "clipboard",
            if _write { "-in" } else { "-out" },
        ]);
        let mut xsel = command("xsel", _config);
        xsel.args(["--clipboard", if _write { "--input" } else { "--output" }]);
        vec![xclip, xsel]
    };
    for tool in &mut tools {
        tool.kill_on_drop(true).stderr(Stdio::null());
    }
    tools
}

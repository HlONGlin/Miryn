use std::{process::Stdio, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use crate::config::CaptureConfig;

pub(crate) const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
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

pub(crate) async fn write_for_capture(config: &CaptureConfig, text: &str) -> Result<()> {
    ensure!(
        text.len() <= MAX_CLIPBOARD_BYTES,
        "clipboard text too large"
    );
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

    #[cfg(target_os = "windows")]
    let mut tools = {
        let mut powershell = Command::new("powershell.exe");
        let script = if _write {
            "[Console]::InputEncoding = [Text.Encoding]::UTF8; Set-Clipboard -Value ([Console]::In.ReadToEnd()) -ErrorAction Stop"
        } else {
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; [Console]::Write((Get-Clipboard -Raw -ErrorAction Stop))"
        };
        powershell.creation_flags(0x08000000).args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            script,
        ]);
        vec![powershell]
    };
    for tool in &mut tools {
        tool.kill_on_drop(true).stderr(Stdio::null());
    }
    tools
}

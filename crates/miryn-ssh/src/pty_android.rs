use anyhow::{bail, Result};
use tokio::sync::mpsc;

/// Android is an SSH client. It does not export a local shell.
pub struct PtySession;

impl PtySession {
    pub async fn spawn(_cols: u16, _rows: u16, _term: &str) -> Result<Self> {
        bail!("local PTY is unavailable on Android")
    }

    pub fn take_output(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        None
    }

    pub async fn write_input(&self, _bytes: &[u8]) -> Result<()> {
        bail!("local PTY is unavailable on Android")
    }

    pub async fn resize(&self, _cols: u16, _rows: u16) -> Result<()> {
        bail!("local PTY is unavailable on Android")
    }

    pub fn terminate(&self) {}

    pub async fn wait(&mut self) -> Result<i32> {
        bail!("local PTY is unavailable on Android")
    }
}

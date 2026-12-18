use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_millis(300);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_LINK: usize = 50000;
const SHOW_LEN: usize = b"SHOW ".len() + 32 + 1;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Record {
    port: u16,
    token: String,
}

impl Record {
    fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    fn request(&self) -> String {
        format!("SHOW {}\n", self.token)
    }

    fn forward(&self, link: Option<&str>) -> std::io::Result<bool> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let mut stream = TcpStream::connect_timeout(&addr, REQUEST_TIMEOUT)?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        if let Some(link) = link {
            stream.write_all(format!("LINK {}\n", self.token).as_bytes())?;
            stream.write_all(&(link.len() as u16).to_le_bytes())?;
            stream.write_all(link.as_bytes())?;
        } else {
            stream.write_all(self.request().as_bytes())?;
        }
        let mut reply = [0; 3];
        stream.read_exact(&mut reply)?;
        Ok(&reply == b"OK\n")
    }
}

pub struct Instance {
    marker: PathBuf,
    record: Record,
    // Keep the advisory lock on a separate file so atomic replacement of the
    // marker never changes which file serializes startup.
    _gate: File,
    listener: Option<TcpListener>,
    worker: Option<tauri::async_runtime::JoinHandle<()>>,
}

impl Instance {
    pub fn claim(data_dir: &Path, link: Option<&str>) -> Result<Option<Self>> {
        fs::create_dir_all(data_dir)?;
        let marker = data_dir.join("instance.lock");
        let gate = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data_dir.join("instance.guard"))?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        // A user-confirmed restart must wait for the previous instance to finish shutdown.
        let restarting = cfg!(windows) && std::env::args_os().skip(1).any(|arg| arg == "--wait-for-miryn-exit")
            && miryn_media::input::is_process_elevated();

        loop {
            match gate.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    if !restarting && Record::read(&marker)
                        .is_some_and(|record| record.forward(link).unwrap_or(false))
                    {
                        return Ok(None);
                    }
                    if Instant::now() >= deadline {
                        bail!("Miryn 已在运行，但未能唤起主窗口");
                    }
                    thread::sleep(Duration::from_millis(35));
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let record = Record {
            port: listener.local_addr()?.port(),
            token: Uuid::new_v4().simple().to_string(),
        };
        crate::state::write_private(&marker, &serde_json::to_vec(&record)?)
            .context("无法保存 Miryn 单实例令牌")?;
        Ok(Some(Self {
            marker,
            record,
            _gate: gate,
            listener: Some(listener),
            worker: None,
        }))
    }

    pub fn start(&mut self, restore: impl Fn(Option<String>) -> bool + Send + Sync + 'static) {
        let listener = self
            .listener
            .take()
            .expect("instance listener already started");
        let expected = self.record.request();
        self.worker = Some(tauri::async_runtime::spawn(async move {
            let result = serve(listener, expected, restore).await;
            if let Err(error) = result {
                tracing::warn!(%error, "Miryn single-instance listener stopped");
            }
        }));
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(worker) = &self.worker {
            worker.abort();
        }
        if Record::read(&self.marker).is_some_and(|record| record.token == self.record.token) {
            let _ = fs::remove_file(&self.marker);
        }
    }
}

async fn serve(
    listener: TcpListener,
    expected: String,
    restore: impl Fn(Option<String>) -> bool,
) -> Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        let _ = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut request = [0; SHOW_LEN];
            stream.read_exact(&mut request).await?;
            let valid_token = request[5..] == expected.as_bytes()[5..];
            let accepted = if valid_token && &request[..5] == b"LINK " {
                let len = usize::from(stream.read_u16_le().await?);
                if len > MAX_LINK {
                    false
                } else {
                    let mut bytes = vec![0; len];
                    stream.read_exact(&mut bytes).await?;
                    String::from_utf8(bytes)
                        .ok()
                        .filter(|link| is_instant_link(link))
                        .is_some_and(|link| restore(Some(link)))
                }
            } else {
                valid_token && &request[..5] == b"SHOW " && restore(None)
            };
            let reply: &[u8] = if accepted { b"OK\n" } else { b"ERR\n" };
            stream.write_all(reply).await
        })
        .await;
    }
}

pub fn is_instant_link(link: &str) -> bool {
    link.len() <= MAX_LINK
        && link
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("miryn://"))
        && miryn_host::iroh_bridge::unwrap_instant_link(link).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn current_instance_rejects_invalid_tokens_and_restores_on_second_launch() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("miryn-instance-{}", Uuid::new_v4()));
        let mut primary = Instance::claim(&dir, None)?.context("primary instance")?;
        let listener = primary.listener.take().context("primary listener")?;
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let expected = primary.record.request();
        let worker = tokio::spawn(serve(listener, expected, move |link| {
            assert_eq!(link.as_deref(), Some("miryn://connect?target=127.0.0.1"));
            seen.fetch_add(1, Ordering::Relaxed);
            true
        }));
        let wrong = Record {
            port: primary.record.port,
            token: "0".repeat(32),
        };
        assert!(!tokio::task::spawn_blocking(move || wrong.forward(None)).await??);
        assert_eq!(count.load(Ordering::Relaxed), 0);
        let next_dir = dir.clone();
        assert!(tokio::task::spawn_blocking(move || Instance::claim(
            &next_dir,
            Some("miryn://connect?target=127.0.0.1")
        ))
        .await??
        .is_none());
        assert_eq!(count.load(Ordering::Relaxed), 1);
        drop(primary);
        worker.abort();
        assert!(!dir.join("instance.lock").exists());

        fs::write(dir.join("instance.lock"), b"stale marker")?;
        assert!(Instance::claim(&dir, None)?.is_some());
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}

use anyhow::{anyhow, ensure, Context, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::{
    io::{Read, Write},
    sync::mpsc as control_channel,
    thread,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

type Reply<T> = oneshot::Sender<Result<T>>;

enum Control {
    Resize(PtySize, Reply<()>),
    Size(Reply<PtySize>),
    Terminate,
}

type Input = (Vec<u8>, Reply<()>);

pub struct PtySession {
    input: mpsc::Sender<Input>,
    control: control_channel::Sender<Control>,
    output: Option<mpsc::Receiver<Vec<u8>>>,
    exit: oneshot::Receiver<Result<i32>>,
}

impl PtySession {
    pub async fn spawn(cols: u16, rows: u16, term: &str) -> Result<Self> {
        let size = terminal_size(cols, rows)?;
        let term = term.to_owned();
        tokio::task::spawn_blocking(move || Self::start(size, term)).await?
    }

    fn start(size: PtySize, term: String) -> Result<Self> {
        let pair = native_pty_system()
            .openpty(size)
            .context("open native PTY")?;
        let reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let mut command = shell_command();
        command.env("TERM", term);
        let child = pair
            .slave
            .spawn_command(command)
            .context("spawn interactive shell")?;
        drop(pair.slave);

        let (input, pending_input) = mpsc::channel(16);
        let (output_tx, output) = mpsc::channel(32);
        let (control, requests) = control_channel::channel();
        let (exited, exit) = oneshot::channel();

        thread::spawn(move || read_output(reader, output_tx));
        thread::spawn(move || write_input(writer, pending_input));
        thread::spawn(move || {
            let result = supervise(child, pair.master, requests);
            let _ = exited.send(result);
        });

        Ok(Self {
            input,
            control,
            output: Some(output),
            exit,
        })
    }

    pub fn take_output(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.output.take()
    }

    pub async fn write_input(&self, bytes: &[u8]) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.input
            .send((bytes.to_vec(), reply))
            .await
            .map_err(|_| anyhow!("PTY input is closed"))?;
        result.await.context("PTY input worker stopped")?
    }

    pub async fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.control
            .send(Control::Resize(terminal_size(cols, rows)?, reply))
            .map_err(|_| anyhow!("PTY has exited"))?;
        result.await.context("PTY resize was interrupted")?
    }

    pub async fn size(&self) -> Result<PtySize> {
        let (reply, result) = oneshot::channel();
        self.control
            .send(Control::Size(reply))
            .map_err(|_| anyhow!("PTY has exited"))?;
        result.await.context("PTY size query was interrupted")?
    }

    pub fn terminate(&self) {
        let _ = self.control.send(Control::Terminate);
    }

    pub async fn wait(&mut self) -> Result<i32> {
        (&mut self.exit).await.context("PTY supervisor stopped")?
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn terminal_size(cols: u16, rows: u16) -> Result<PtySize> {
    ensure!(
        (1..=i16::MAX as u16).contains(&cols) && (1..=i16::MAX as u16).contains(&rows),
        "invalid terminal dimensions {cols} x {rows}"
    );
    Ok(PtySize {
        cols,
        rows,
        pixel_width: 0,
        pixel_height: 0,
    })
}

#[cfg(target_os = "windows")]
fn shell_command() -> CommandBuilder {
    let mut command = CommandBuilder::new("cmd.exe");
    command.arg("/D");
    command.arg("/Q");
    command
}

#[cfg(target_os = "linux")]
fn shell_command() -> CommandBuilder {
    let shell = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let mut command = CommandBuilder::new(shell);
    command.arg("-i");
    command
}

fn read_output(mut reader: Box<dyn Read + Send>, output: mpsc::Sender<Vec<u8>>) {
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(len) => {
                // Keep draining after disconnect so ClosePseudoConsole can flush.
                let _ = output.blocking_send(buffer[..len].to_vec());
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_error) => {
                #[cfg(target_os = "linux")]
                if _error.raw_os_error() == Some(5) {
                    break; // Linux PTYs report EIO after the slave closes.
                }
                if !matches!(_error.kind(), std::io::ErrorKind::BrokenPipe) {
                    tracing::debug!(error = %_error, "PTY output ended");
                }
                break;
            }
        }
    }
}

fn write_input(mut writer: Box<dyn Write + Send>, mut input: mpsc::Receiver<Input>) {
    while let Some((bytes, reply)) = input.blocking_recv() {
        let result = writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .context("write PTY input");
        let failed = result.is_err();
        let _ = reply.send(result);
        if failed {
            break;
        }
    }
}

fn supervise(
    mut child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    requests: control_channel::Receiver<Control>,
) -> Result<i32> {
    let status = loop {
        if let Some(status) = child.try_wait().context("poll PTY child")? {
            break status;
        }
        match requests.recv_timeout(Duration::from_millis(15)) {
            Ok(Control::Resize(size, reply)) => {
                let _ = reply.send(master.resize(size));
            }
            Ok(Control::Size(reply)) => {
                let _ = reply.send(master.get_size());
            }
            Ok(Control::Terminate) | Err(control_channel::RecvTimeoutError::Disconnected) => {
                if let Err(error) = child.kill() {
                    if let Some(status) = child.try_wait()? {
                        break status;
                    }
                    return Err(error).context("terminate PTY child");
                }
                break child.wait().context("reap PTY child")?;
            }
            Err(control_channel::RecvTimeoutError::Timeout) => {}
        }
    };
    drop(master);
    Ok(status.exit_code() as i32)
}

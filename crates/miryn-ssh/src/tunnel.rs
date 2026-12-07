use crate::PtySession;
use anyhow::{anyhow, bail, Context, Result};
use miryn_proto::{read_frame, write_frame, SshTunnelMessage, WireError};
use tokio::io::{self, AsyncRead, AsyncWrite, AsyncWriteExt};

/// Serves the PTY substream of an established Miryn session.
pub async fn serve_ssh_stream<S>(stream: S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = io::split(stream);
    let SshTunnelMessage::Open { cols, rows, term } = read_frame(&mut reader).await? else {
        bail!("PTY stream must start with Open");
    };
    let mut session = PtySession::spawn(cols, rows, &term).await?;
    let mut output = session
        .take_output()
        .context("missing PTY output receiver")?;

    let relay_input = async {
        loop {
            match read_frame(&mut reader).await {
                Ok(SshTunnelMessage::Data(data)) => session.write_input(&data).await?,
                Ok(SshTunnelMessage::Resize { cols, rows }) => session.resize(cols, rows).await?,
                Ok(SshTunnelMessage::Close { .. }) => return Ok(true),
                Ok(SshTunnelMessage::Open { .. }) => bail!("PTY stream is already open"),
                Err(WireError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            }
        }
    };

    let disconnected = {
        let mut relay_output = std::pin::pin!(async {
            while let Some(bytes) = output.recv().await {
                write_frame(&mut writer, &SshTunnelMessage::Data(bytes)).await?;
            }
            Ok::<_, WireError>(())
        });

        tokio::select! {
            biased;
            result = &mut relay_output => {
                result?;
                false
            },
            result = relay_input => {
                let explicit_close = result?;
                session.terminate();
                if explicit_close {
                    relay_output.await?;
                }
                !explicit_close
            }
        }
    };
    drop(output);

    let exit_code = session.wait().await?;
    if disconnected {
        return Ok(());
    }
    write_frame(
        &mut writer,
        &SshTunnelMessage::Close {
            exit_code: Some(exit_code),
        },
    )
    .await?;
    writer.shutdown().await?;
    Ok(())
}

pub struct SshClientTunnel<S> {
    stream: S,
    closing: bool,
    closed: bool,
    exit_code: Option<i32>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> SshClientTunnel<S> {
    pub async fn open(
        mut stream: S,
        cols: u16,
        rows: u16,
        term: impl Into<String>,
    ) -> Result<Self> {
        write_frame(
            &mut stream,
            &SshTunnelMessage::Open {
                cols,
                rows,
                term: term.into(),
            },
        )
        .await?;
        Ok(Self {
            stream,
            closing: false,
            closed: false,
            exit_code: None,
        })
    }

    async fn send(&mut self, message: SshTunnelMessage) -> Result<()> {
        if self.closing || self.closed {
            bail!("PTY tunnel is closed");
        }
        write_frame(&mut self.stream, &message).await?;
        Ok(())
    }

    pub async fn send_data(&mut self, bytes: &[u8]) -> Result<()> {
        self.send(SshTunnelMessage::Data(bytes.to_vec())).await
    }

    pub async fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        self.send(SshTunnelMessage::Resize { cols, rows }).await
    }

    pub async fn recv_output(&mut self) -> Result<Option<Vec<u8>>> {
        if self.closed {
            return Ok(None);
        }
        match read_frame(&mut self.stream).await? {
            SshTunnelMessage::Data(bytes) => Ok(Some(bytes)),
            SshTunnelMessage::Close { exit_code } => {
                self.closed = true;
                self.exit_code = exit_code;
                Ok(None)
            }
            _ => Err(anyhow!("unexpected message from PTY server")),
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// Returns the framed stream for clients that drive reads and writes concurrently.
    pub fn into_stream(self) -> S {
        self.stream
    }

    /// Requests termination. Continue reading output to receive the final exit status.
    pub async fn close(&mut self) -> Result<()> {
        if !self.closing && !self.closed {
            self.send(SshTunnelMessage::Close { exit_code: None })
                .await?;
            self.closing = true;
        }
        Ok(())
    }
}

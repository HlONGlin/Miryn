use anyhow::{Context, Result};
use miryn_ssh::{serve_ssh_stream, PtySession, SshClientTunnel};
use std::time::Duration;
use tokio::{io::duplex, time::timeout};

#[tokio::test]
async fn duplex_tunnel_echo_resize_and_natural_exit() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let (client, server) = duplex(1024);
        let server = tokio::spawn(serve_ssh_stream(server));
        let mut tunnel = SshClientTunnel::open(client, 80, 24, "xterm-256color").await?;

        #[cfg(target_os = "windows")]
        let echo = b"echo MIRYN_PTY_OK\r\n";
        #[cfg(target_os = "linux")]
        let echo = b"echo MIRYN_PTY_OK\n";
        tunnel.send_data(echo).await?;
        tunnel.resize(120, 40).await?;

        #[cfg(target_os = "windows")]
        tunnel.send_data(b"powershell.exe -NoLogo -NoProfile -Command \"Write-Output (\\\"MIRYN_SIZE_{0}x{1}\\\" -f [Console]::WindowWidth,[Console]::WindowHeight)\"\r\n").await?;
        #[cfg(target_os = "linux")]
        tunnel.send_data(b"stty size\n").await?;

        // Wait for command output before asking the shell to exit. A cooked PTY
        // may echo the input line, so look for the actual standalone result.
        let mut output = Vec::new();
        loop {
            output.extend(tunnel.recv_output().await?.context("shell closed before command completed")?);
            let rendered = String::from_utf8_lossy(&output);
            #[cfg(target_os = "windows")]
            let resized = rendered.contains("MIRYN_SIZE_120x40");
            #[cfg(target_os = "linux")]
            let resized = rendered.lines().any(|line| line.trim() == "40 120");
            if resized && rendered.contains("\nMIRYN_PTY_OK\r") {
                break;
            }
            // ConPTY can precede the first output line with terminal control bytes.
            #[cfg(target_os = "windows")]
            if resized && rendered.contains("MIRYN_PTY_OK") {
                break;
            }
        }

        #[cfg(target_os = "windows")]
        tunnel.send_data(b"exit 7\r\n").await?;
        #[cfg(target_os = "linux")]
        tunnel.send_data(b"exit 7\n").await?;
        while tunnel.recv_output().await?.is_some() {}
        assert_eq!(tunnel.exit_code(), Some(7));
        server.await??;
        Ok::<_, anyhow::Error>(())
    }).await.context("PTY duplex test timed out")??;
    Ok(())
}

#[tokio::test]
async fn pty_resizes_native_window() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let mut session = PtySession::spawn(80, 24, "xterm").await?;
        let before = session.size().await?;
        assert_eq!((before.cols, before.rows), (80, 24));
        assert!(session.resize(0, 40).await.is_err());
        session.resize(120, 40).await?;
        let after = session.size().await?;
        assert_eq!((after.cols, after.rows), (120, 40));
        session.terminate();
        session.wait().await?;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn client_close_and_disconnect_end_server() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let (client, server) = duplex(1024);
        let server = tokio::spawn(serve_ssh_stream(server));
        let mut tunnel = SshClientTunnel::open(client, 80, 24, "xterm").await?;
        tunnel.close().await?;
        while tunnel.recv_output().await?.is_some() {}
        assert!(tunnel.exit_code().is_some());
        server.await??;

        let (client, server) = duplex(1024);
        let server = tokio::spawn(serve_ssh_stream(server));
        let tunnel = SshClientTunnel::open(client, 80, 24, "xterm").await?;
        drop(tunnel);
        server.await??;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(())
}

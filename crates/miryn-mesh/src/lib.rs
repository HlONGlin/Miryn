//! Miryn driverless mesh networking providers.

pub mod easytier;
pub mod manager;
pub mod netbird;
pub mod tailscale;
pub mod wireguard;
pub mod wireguard_udp;
pub mod zerotier;

pub use easytier::EasyTierProvider;
pub use manager::MeshManager;
pub use netbird::NetBirdProvider;
pub use tailscale::TailscaleProvider;
pub use wireguard::WireGuardProvider;
pub use zerotier::ZeroTierProvider;

use std::{net::IpAddr, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{ensure, Context, Result};
use miryn_proto::{AsyncTransport, MeshPeer};
use tokio::{net::TcpStream, process::Command, time::timeout};

const DAEMON_TIMEOUT: Duration = Duration::from_secs(3);

pub fn find_cli(name: &str, subdirectory: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let directories = std::env::split_paths(&path).chain(
        ["ProgramFiles", "ProgramFiles(x86)"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|root| PathBuf::from(root).join(subdirectory)),
    );
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".bat"]
    } else {
        &[""]
    };
    directories
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| {
            suffixes
                .iter()
                .map(move |suffix| directory.join(format!("{name}{suffix}")))
        })
        .find(|path| path.is_file())
}

pub async fn cli_status(path: PathBuf, args: &[&str]) -> Result<String> {
    status_command(Command::new(path).args(args)).await
}

fn ip_address(value: &str) -> Option<IpAddr> {
    value.split('/').next()?.parse().ok()
}

async fn dial_virtual_peer(
    peers: &[MeshPeer],
    peer_id: &str,
    port: u16,
) -> Result<Box<dyn AsyncTransport>> {
    let ip = peers
        .iter()
        .find(|peer| peer.peer_id == peer_id || peer.virtual_ip == peer_id)
        .and_then(|peer| ip_address(&peer.virtual_ip))
        .with_context(|| format!("unknown mesh peer {peer_id}"))?;
    Ok(Box::new(
        timeout(DAEMON_TIMEOUT, TcpStream::connect((ip, port))).await??,
    ))
}

fn local_http() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(DAEMON_TIMEOUT)
}

async fn status_command(command: &mut Command) -> Result<String> {
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let output = timeout(
        DAEMON_TIMEOUT,
        command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .context("daemon status command timed out")??;
    ensure!(
        output.status.success(),
        "daemon status command exited with {}",
        output.status
    );
    Ok(String::from_utf8(output.stdout)?)
}

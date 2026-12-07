use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    process::Stdio,
};

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use miryn_proto::{AsyncTransport, MeshKind, MeshPeer, MeshProvider};
use serde_json::Value;
use tokio::{
    net::TcpStream,
    process::{Child, Command},
    sync::{Mutex, RwLock},
    time::timeout,
};

use crate::{ip_address, status_command, DAEMON_TIMEOUT};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ForwardProtocol {
    Tcp,
    Udp,
}

#[derive(Clone)]
pub struct PortForwardRule {
    pub protocol: ForwardProtocol,
    pub bind_addr: SocketAddr,
    pub destination: SocketAddr,
}

#[derive(Clone)]
pub struct EasyTierConfig {
    pub binary_path: Option<PathBuf>,
    pub network_name: String,
    pub network_secret: String,
    pub peers: Vec<String>,
    pub rpc_portal: SocketAddr,
    pub listeners: Vec<String>,
    pub port_forwards: Vec<PortForwardRule>,
}

impl Default for EasyTierConfig {
    fn default() -> Self {
        Self {
            binary_path: None,
            network_name: "miryn".into(),
            network_secret: String::new(),
            peers: Vec::new(),
            rpc_portal: SocketAddr::from((Ipv4Addr::LOCALHOST, 15888)),
            listeners: Vec::new(),
            port_forwards: Vec::new(),
        }
    }
}

impl EasyTierConfig {
    pub fn build_cli_args(&self) -> Vec<String> {
        let mut args = vec![
            "--no-tun".into(),
            "--network-name".into(),
            self.network_name.clone(),
            "--network-secret".into(),
            self.network_secret.clone(),
            "--rpc-portal".into(),
            self.rpc_portal.to_string(),
        ];
        for (flag, values) in [("--peers", &self.peers), ("--listeners", &self.listeners)] {
            if !values.is_empty() {
                args.push(flag.into());
                args.extend(values.iter().cloned());
            }
        }
        if !self.port_forwards.is_empty() {
            args.push("--port-forward".into());
            args.extend(self.port_forwards.iter().map(|rule| {
                let scheme = match rule.protocol {
                    ForwardProtocol::Tcp => "tcp",
                    ForwardProtocol::Udp => "udp",
                };
                format!("{scheme}://{}/{}", rule.bind_addr, rule.destination)
            }));
        }
        args
    }
}

#[derive(Default)]
pub struct EasyTierProvider {
    pub config: EasyTierConfig,
    child: Mutex<Option<Child>>,
    peers: RwLock<Vec<MeshPeer>>,
}

impl EasyTierProvider {
    pub fn new(config: EasyTierConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub fn build_cli_args(&self) -> Vec<String> {
        self.config.build_cli_args()
    }

    pub async fn spawn_sidecar(&self) -> Result<()> {
        let mut child = self.child.lock().await;
        if let Some(process) = child.as_mut() {
            if process.try_wait()?.is_none() {
                return Ok(());
            }
        }
        let binary = self
            .config
            .binary_path
            .clone()
            .unwrap_or_else(|| "easytier-core".into());
        let mut command = Command::new(binary);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        *child = Some(
            command
                .args(self.build_cli_args())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .context("could not start easytier-core")?,
        );
        Ok(())
    }

    pub async fn stop_sidecar(&self) -> Result<()> {
        let mut child = self.child.lock().await;
        if let Some(process) = child.as_mut() {
            if process.try_wait()?.is_none() {
                process.kill().await?;
            }
            *child = None;
        }
        Ok(())
    }

    async fn query_portal(&self) -> Result<Vec<MeshPeer>> {
        // The bundled CLI speaks the portal's native RPC protocol.
        let binary_name = if cfg!(windows) {
            "easytier-cli.exe"
        } else {
            "easytier-cli"
        };
        let sibling = self
            .config
            .binary_path
            .as_ref()
            .map(|path| path.with_file_name(binary_name));
        let binary = sibling
            .filter(|path| path.is_file())
            .unwrap_or_else(|| binary_name.into());
        let output = status_command(Command::new(binary).args([
            "--rpc-portal",
            &self.config.rpc_portal.to_string(),
            "--output",
            "json",
            "peer",
            "list",
        ]))
        .await?;
        parse_peer_list(&output)
    }
}

#[async_trait]
impl MeshProvider for EasyTierProvider {
    fn kind(&self) -> MeshKind {
        MeshKind::EasyTier
    }

    async fn is_available(&self) -> bool {
        if let Some(process) = self.child.lock().await.as_mut() {
            if matches!(process.try_wait(), Ok(None)) {
                return true;
            }
        }
        self.query_portal().await.is_ok()
    }

    async fn discover_peers(&self) -> Result<Vec<MeshPeer>> {
        match self.query_portal().await {
            Ok(peers) => {
                *self.peers.write().await = peers.clone();
                Ok(peers)
            }
            Err(error) => {
                tracing::debug!(%error, "EasyTier portal unavailable");
                Ok(self.peers.read().await.clone())
            }
        }
    }

    async fn dial_peer(&self, peer_id: &str, port: u16) -> Result<Box<dyn AsyncTransport>> {
        let mut ip = ip_address(peer_id);
        if ip.is_none() {
            ip = self
                .discover_peers()
                .await?
                .into_iter()
                .find(|peer| peer.peer_id == peer_id)
                .and_then(|peer| ip_address(&peer.virtual_ip));
        }
        let ip = ip.context("unknown EasyTier peer")?;
        let target = SocketAddr::new(ip, port);
        let rule = self
            .config
            .port_forwards
            .iter()
            .find(|rule| rule.protocol == ForwardProtocol::Tcp && rule.destination == target)
            .context("EasyTier requires a configured local TCP forward for this peer and port")?;
        let mut bind_addr = rule.bind_addr;
        if bind_addr.ip().is_unspecified() {
            bind_addr.set_ip(match bind_addr.ip() {
                IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
            });
        }
        ensure!(
            bind_addr.port() != 0,
            "EasyTier TCP forward requires a fixed local port"
        );
        Ok(Box::new(
            timeout(DAEMON_TIMEOUT, TcpStream::connect(bind_addr)).await??,
        ))
    }
}

fn parse_peer_list(json: &str) -> Result<Vec<MeshPeer>> {
    let root: Value = serde_json::from_str(json)?;
    let entries = root
        .get("peer_routes")
        .and_then(Value::as_array)
        .or_else(|| root.as_array())
        .context("missing EasyTier peer routes")?;
    Ok(entries
        .iter()
        .filter_map(|entry| {
            let route = entry
                .get("route")
                .filter(|route| !route.is_null())
                .unwrap_or(entry);
            let peer_id = route.get("peer_id")?;
            let peer_id = peer_id
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| peer_id.to_string());
            let vip = route
                .get("virtual_ip")
                .or_else(|| route.get("ipv4"))
                .or_else(|| route.get("ipv4_addr"));
            let ip = vip
                .and_then(|vip| {
                    let addr = vip.get("address").unwrap_or(vip);
                    addr.as_str().and_then(ip_address).or_else(|| {
                        let number: u32 = addr.get("addr")?.as_u64()?.try_into().ok()?;
                        Some(Ipv4Addr::from(number).into())
                    })
                })
                .or_else(|| {
                    route
                        .get("ipv6")
                        .and_then(Value::as_str)
                        .and_then(ip_address)
                })?;
            let cost = route.get("cost").and_then(Value::as_u64);
            let direct = route
                .get("direct")
                .and_then(Value::as_bool)
                .unwrap_or(cost == Some(1));
            let relay_node = route
                .get("next_hop_peer_id")
                .and_then(Value::as_u64)
                .filter(|_| !direct)
                .map(|id| id.to_string());
            Some(MeshPeer {
                peer_id,
                hostname: route
                    .get("hostname")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                virtual_ip: ip.to_string(),
                provider: MeshKind::EasyTier,
                direct,
                rtt_ms: route
                    .get("rtt_ms")
                    .or_else(|| route.get("path_latency"))
                    .and_then(Value::as_u64)
                    .and_then(|ms| ms.try_into().ok()),
                relay_node,
            })
        })
        .collect())
}

/// Feature boundary for a future EasyTier library backend.
#[cfg(feature = "easytier-embedded")]
pub struct EmbeddedEasyTier;

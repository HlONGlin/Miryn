use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
};

use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use miryn_proto::{AsyncTransport, MeshKind, MeshPeer, MeshProvider, MESH_SAFE_QUIC_MTU};
use tokio::{net::TcpStream, time::timeout};

use crate::DAEMON_TIMEOUT;

#[derive(Clone, Default)]
pub struct WireGuardConfig {
    pub private_key: String,
    pub addresses: Vec<String>,
    pub mtu: Option<u16>,
    pub peers: Vec<WireGuardPeer>,
    /// Standard Interface directives passed through for users of the parsed configuration.
    pub interface_options: Vec<(String, String)>,
}

impl WireGuardConfig {
    pub fn suggested_inner_mtu(&self) -> u16 {
        self.mtu.unwrap_or(MESH_SAFE_QUIC_MTU).clamp(1180, 1200)
    }
}

#[derive(Clone, Default)]
pub struct WireGuardPeer {
    pub public_key: String,
    pub preshared_key: Option<String>,
    pub allowed_ips: Vec<String>,
    pub endpoint: Option<String>,
    pub persistent_keepalive: Option<u16>,
}

pub fn parse_wg_conf(content: &str) -> Result<WireGuardConfig> {
    let mut config = WireGuardConfig::default();
    let mut interface_seen = false;
    let mut peer_section = false;
    for (index, line) in content.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        let read_line = || format!("invalid WireGuard configuration on line {}", index + 1);
        match line {
            "[Interface]" => {
                ensure!(!interface_seen, "duplicate WireGuard Interface section");
                interface_seen = true;
                peer_section = false;
                continue;
            }
            "[Peer]" => {
                ensure!(
                    interface_seen,
                    "WireGuard Peer section requires an Interface"
                );
                config.peers.push(WireGuardPeer::default());
                peer_section = true;
                continue;
            }
            _ => {}
        }
        ensure!(interface_seen, "missing WireGuard Interface section");
        let (key, value) = line.split_once('=').with_context(read_line)?;
        let (key, value) = (key.trim(), value.trim());
        ensure!(!value.is_empty(), "{}", read_line());
        if peer_section {
            let peer = config
                .peers
                .last_mut()
                .context("missing WireGuard Peer section")?;
            match key {
                "PublicKey" => peer.public_key = parse_key(value).with_context(read_line)?,
                "PresharedKey" => {
                    peer.preshared_key = Some(parse_key(value).with_context(read_line)?)
                }
                "AllowedIPs" => peer
                    .allowed_ips
                    .extend(parse_cidrs(value).with_context(read_line)?),
                "Endpoint" => {
                    validate_endpoint(value).with_context(read_line)?;
                    peer.endpoint = Some(value.into());
                }
                "PersistentKeepalive" => {
                    peer.persistent_keepalive = Some(if value.eq_ignore_ascii_case("off") {
                        0
                    } else {
                        value.parse().with_context(read_line)?
                    });
                }
                _ => bail!("unsupported WireGuard Peer directive on line {}", index + 1),
            }
        } else {
            match key {
                "PrivateKey" => config.private_key = parse_key(value).with_context(read_line)?,
                "Address" => config
                    .addresses
                    .extend(parse_cidrs(value).with_context(read_line)?),
                "MTU" => config.mtu = Some(value.parse().with_context(read_line)?),
                "ListenPort" | "DNS" | "Table" | "FwMark" | "PreUp" | "PostUp" | "PreDown"
                | "PostDown" | "SaveConfig" => {
                    config.interface_options.push((key.into(), value.into()));
                }
                _ => bail!(
                    "unsupported WireGuard Interface directive on line {}",
                    index + 1
                ),
            }
        }
    }
    ensure!(
        interface_seen && !config.private_key.is_empty(),
        "missing WireGuard Interface PrivateKey"
    );
    ensure!(
        config.peers.iter().all(|peer| !peer.public_key.is_empty()),
        "missing WireGuard Peer PublicKey"
    );
    Ok(config)
}

fn parse_key(value: &str) -> Result<String> {
    let decoded = STANDARD
        .decode(value)
        .context("invalid WireGuard key encoding")?;
    ensure!(decoded.len() == 32, "WireGuard keys must be 32 bytes");
    Ok(value.into())
}

fn parse_cidrs(value: &str) -> Result<Vec<String>> {
    value
        .split(',')
        .map(|item| {
            let item = item.trim();
            let (address, prefix) = item
                .split_once('/')
                .map_or((item, None), |(ip, prefix)| (ip, Some(prefix)));
            let ip: IpAddr = address.parse()?;
            if let Some(prefix) = prefix {
                let bits = prefix.parse::<u8>()?;
                ensure!(
                    bits <= if ip.is_ipv4() { 32 } else { 128 },
                    "CIDR prefix out of range"
                );
            }
            Ok(item.to_owned())
        })
        .collect()
}

fn validate_endpoint(value: &str) -> Result<()> {
    if value.parse::<SocketAddr>().is_ok() {
        return Ok(());
    }
    let (host, port) = value
        .rsplit_once(':')
        .context("missing WireGuard endpoint port")?;
    ensure!(
        !host.is_empty()
            && host
                .bytes()
                .all(|byte| { byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-') }),
        "invalid WireGuard endpoint hostname"
    );
    port.parse::<u16>()
        .context("invalid WireGuard endpoint port")?;
    Ok(())
}

#[derive(Default)]
pub struct WireGuardProvider {
    pub config: WireGuardConfig,
    forwards: HashMap<(String, u16), SocketAddr>,
}

impl WireGuardProvider {
    pub fn new(config: WireGuardConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub fn suggested_inner_mtu(&self) -> u16 {
        self.config.suggested_inner_mtu()
    }

    /// Registers a listener exposed by a user-space WireGuard backend.
    pub fn add_tcp_forward(
        &mut self,
        peer_id: impl Into<String>,
        port: u16,
        listener: SocketAddr,
    ) -> Result<()> {
        ensure!(
            listener.ip().is_loopback() && listener.port() != 0,
            "WireGuard forward must be a local TCP listener"
        );
        self.forwards.insert((peer_id.into(), port), listener);
        Ok(())
    }
}

#[async_trait]
impl MeshProvider for WireGuardProvider {
    fn kind(&self) -> MeshKind {
        MeshKind::WireGuard
    }

    async fn is_available(&self) -> bool {
        !self.forwards.is_empty()
    }

    async fn discover_peers(&self) -> Result<Vec<MeshPeer>> {
        Ok(self
            .config
            .peers
            .iter()
            .filter_map(|peer| {
                // An AllowedIPs subnet describes a route. A host route identifies a virtual endpoint.
                let ip = peer
                    .allowed_ips
                    .iter()
                    .filter_map(|ip| {
                        let (host, prefix) = ip
                            .split_once('/')
                            .map_or((ip.as_str(), None), |(host, bits)| (host, Some(bits)));
                        let ip: IpAddr = host.parse().ok()?;
                        match (ip, prefix.and_then(|bits| bits.parse::<u8>().ok())) {
                            (_, None) | (IpAddr::V4(_), Some(32)) | (IpAddr::V6(_), Some(128)) => {
                                Some(ip)
                            }
                            _ => None,
                        }
                    })
                    .min_by_key(|ip| ip.is_ipv6())?;
                Some(MeshPeer {
                    peer_id: peer.public_key.clone(),
                    hostname: peer.endpoint.clone().unwrap_or_else(|| ip.to_string()),
                    virtual_ip: ip.to_string(),
                    provider: MeshKind::WireGuard,
                    direct: true,
                    rtt_ms: None,
                    relay_node: None,
                })
            })
            .collect())
    }

    async fn dial_peer(&self, peer_id: &str, port: u16) -> Result<Box<dyn AsyncTransport>> {
        let endpoint = self
            .forwards
            .get(&(peer_id.to_owned(), port))
            .context("no WireGuard user-space TCP forward for this peer and port")?;
        Ok(Box::new(
            timeout(DAEMON_TIMEOUT, TcpStream::connect(*endpoint)).await??,
        ))
    }
}

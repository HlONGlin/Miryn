use std::{net::IpAddr, path::PathBuf};

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use miryn_proto::{AsyncTransport, MeshKind, MeshPeer, MeshProvider};
use serde::Deserialize;
use tokio::{net::TcpStream, time::timeout};

use crate::{cli_status, find_cli, ip_address, local_http, DAEMON_TIMEOUT};

const API_URL: &str = "http://127.0.0.1:9993";

pub struct ZeroTierProvider {
    token_paths: Vec<PathBuf>,
}

impl Default for ZeroTierProvider {
    fn default() -> Self {
        #[cfg(windows)]
        {
            let mut token_paths = Vec::new();
            if let Some(root) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
                token_paths.push(root.join("ZeroTier/authtoken.secret"));
                token_paths.push(root.join("ZeroTier/One/authtoken.secret"));
            }
            token_paths.push(PathBuf::from(
                r"C:\ProgramData\ZeroTier\One\authtoken.secret",
            ));
            Self { token_paths }
        }
        #[cfg(not(windows))]
        Self::new("/var/lib/zerotier-one/authtoken.secret")
    }
}

impl ZeroTierProvider {
    pub fn new(token_path: impl Into<PathBuf>) -> Self {
        Self {
            token_paths: vec![token_path.into()],
        }
    }

    async fn networks(&self) -> Result<Vec<Network>> {
        match self.request("network").await {
            Ok(networks) => Ok(networks),
            Err(error) => match Self::cli_path() {
                Some(cli) => Ok(serde_json::from_str(
                    &cli_status(cli, &["-j", "listnetworks"]).await?,
                )?),
                None => Err(error),
            },
        }
    }

    pub fn cli_path() -> Option<PathBuf> {
        find_cli("zerotier-cli", "ZeroTier/One")
    }

    pub async fn joined_addresses(&self) -> Result<Vec<(IpAddr, u8)>> {
        Ok(self
            .networks()
            .await?
            .iter()
            .filter(|network| network.joined())
            .flat_map(|network| network.assigned_addresses.iter().flatten())
            .filter_map(|cidr| {
                let (ip, prefix) = cidr.split_once('/')?;
                let ip: IpAddr = ip.parse().ok()?;
                let prefix: u8 = prefix.parse().ok()?;
                (prefix <= if ip.is_ipv4() { 32 } else { 128 }).then_some((ip, prefix))
            })
            .collect())
    }

    pub async fn online_peer_count(&self) -> Result<usize> {
        #[derive(Deserialize)]
        struct Peer {
            role: String,
            paths: Vec<Path>,
        }
        #[derive(Deserialize)]
        struct Path {
            active: bool,
        }
        let peers: Vec<Peer> = self.request("peer").await?;
        Ok(peers
            .iter()
            .filter(|peer| peer.role == "LEAF" && peer.paths.iter().any(|path| path.active))
            .count())
    }

    async fn request<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let client = local_http().build()?;
        for path_to_token in &self.token_paths {
            let Ok(token) = tokio::fs::read_to_string(path_to_token).await else {
                continue;
            };
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            let Ok(mut header) = reqwest::header::HeaderValue::from_str(token) else {
                continue;
            };
            header.set_sensitive(true);
            let reply = client
                .get(format!("{API_URL}/{path}"))
                .header("X-ZT1-Auth", header)
                .send()
                .await?;
            if !matches!(
                reply.status(),
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) {
                return Ok(reply.error_for_status()?.json().await?);
            }
        }
        anyhow::bail!("ZeroTier local API did not accept an accessible token")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Network {
    #[serde(alias = "nwid")]
    id: String,
    #[serde(default)]
    name: String,
    assigned_addresses: Option<Vec<String>>,
    status: Option<String>,
}

impl Network {
    fn joined(&self) -> bool {
        self.status.as_deref().is_none_or(|status| status == "OK")
    }

    fn reaches(&self, target: IpAddr) -> bool {
        self.joined()
            && self.assigned_addresses.iter().flatten().any(|cidr| {
                let Some((address, prefix)) = cidr.split_once('/') else {
                    return false;
                };
                let Ok(prefix) = prefix.parse::<u32>() else {
                    return false;
                };
                match (address.parse::<IpAddr>(), target) {
                    (Ok(IpAddr::V4(address)), IpAddr::V4(target)) => {
                        address != target
                            && (u32::from(address) ^ u32::from(target)).leading_zeros() >= prefix
                    }
                    (Ok(IpAddr::V6(address)), IpAddr::V6(target)) => {
                        address != target
                            && (u128::from(address) ^ u128::from(target)).leading_zeros() >= prefix
                    }
                    _ => false,
                }
            })
    }
}

pub fn parse_networks_json(json: &str) -> Result<Vec<MeshPeer>> {
    Ok(memberships(serde_json::from_str(json)?))
}

fn memberships(networks: Vec<Network>) -> Vec<MeshPeer> {
    networks
        .into_iter()
        .filter_map(|network| {
            if !network.joined() {
                return None;
            }
            // The local network endpoint reports addresses assigned to this node.
            let ip = network
                .assigned_addresses?
                .iter()
                .filter_map(|addr| ip_address(addr))
                .min_by_key(|ip| ip.is_ipv6())?;
            Some(MeshPeer {
                peer_id: network.id,
                hostname: network.name,
                virtual_ip: ip.to_string(),
                provider: MeshKind::ZeroTier,
                direct: false,
                rtt_ms: None,
                relay_node: None,
            })
        })
        .collect()
}

#[async_trait]
impl MeshProvider for ZeroTierProvider {
    fn kind(&self) -> MeshKind {
        MeshKind::ZeroTier
    }

    async fn is_available(&self) -> bool {
        self.networks().await.is_ok()
    }

    async fn discover_peers(&self) -> Result<Vec<MeshPeer>> {
        Ok(memberships(self.networks().await?))
    }

    async fn dial_peer(&self, peer_id: &str, port: u16) -> Result<Box<dyn AsyncTransport>> {
        // Signaling supplies the remote virtual IP. Network IDs identify memberships.
        let target = peer_id
            .parse::<IpAddr>()
            .context("ZeroTier dialing requires a peer's virtual IP")?;
        let networks = self.networks().await?;
        ensure!(
            networks.iter().any(|network| network.reaches(target)),
            "peer is outside the joined ZeroTier subnets"
        );
        Ok(Box::new(
            timeout(DAEMON_TIMEOUT, TcpStream::connect((target, port))).await??,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_remote_addresses_on_joined_subnets() -> Result<()> {
        let network: Network = serde_json::from_str(
            r#"{
            "id":"lab", "status":"OK", "assignedAddresses":["192.168.192.8/24", "fd12::8/64"]
        }"#,
        )?;
        assert!(network.reaches("192.168.192.20".parse()?));
        assert!(network.reaches("fd12::20".parse()?));
        assert!(!network.reaches("192.168.192.8".parse()?));
        assert!(!network.reaches("192.168.193.20".parse()?));
        Ok(())
    }
}

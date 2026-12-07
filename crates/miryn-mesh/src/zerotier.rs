use std::{net::IpAddr, path::PathBuf};

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use miryn_proto::{AsyncTransport, MeshKind, MeshPeer, MeshProvider};
use serde::Deserialize;
use tokio::{net::TcpStream, time::timeout};

use crate::{ip_address, local_http, DAEMON_TIMEOUT};

const API_URL: &str = "http://127.0.0.1:9993";

pub struct ZeroTierProvider {
    token_path: PathBuf,
}

impl Default for ZeroTierProvider {
    fn default() -> Self {
        Self::new(if cfg!(windows) {
            r"C:\ProgramData\ZeroTier\One\authtoken.secret"
        } else {
            "/var/lib/zerotier-one/authtoken.secret"
        })
    }
}

impl ZeroTierProvider {
    pub fn new(token_path: impl Into<PathBuf>) -> Self {
        Self {
            token_path: token_path.into(),
        }
    }

    async fn networks(&self) -> Result<Vec<Network>> {
        self.request("network").await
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
        let token = tokio::fs::read_to_string(&self.token_path)
            .await
            .context("could not read the ZeroTier local API token")?;
        ensure!(
            !token.trim().is_empty(),
            "ZeroTier local API token is empty"
        );
        let mut header = reqwest::header::HeaderValue::from_str(token.trim())?;
        header.set_sensitive(true);
        Ok(local_http()
            .build()?
            .get(format!("{API_URL}/{path}"))
            .header("X-ZT1-Auth", header)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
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

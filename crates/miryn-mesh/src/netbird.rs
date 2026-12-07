use anyhow::Result;
use async_trait::async_trait;
use miryn_proto::{AsyncTransport, MeshKind, MeshPeer, MeshProvider};
use serde::Deserialize;
use tokio::process::Command;

use crate::{dial_virtual_peer, ip_address, local_http, status_command};

enum StatusSource {
    Daemon(Option<String>),
    Http(String),
}

pub struct NetBirdProvider {
    source: StatusSource,
}

impl Default for NetBirdProvider {
    fn default() -> Self {
        Self {
            source: StatusSource::Daemon(None),
        }
    }
}

impl NetBirdProvider {
    pub fn with_daemon_addr(addr: impl Into<String>) -> Self {
        Self {
            source: StatusSource::Daemon(Some(addr.into())),
        }
    }

    pub fn with_status_endpoint(url: impl Into<String>) -> Self {
        Self {
            source: StatusSource::Http(url.into()),
        }
    }

    pub async fn status_json(&self) -> Result<String> {
        match &self.source {
            StatusSource::Daemon(addr) => {
                let mut cmd = Command::new("netbird");
                if let Some(addr) = addr {
                    cmd.args(["--daemon-addr", addr]);
                }
                status_command(cmd.args(["status", "--json"])).await
            }
            StatusSource::Http(url) => Ok(local_http()
                .build()?
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Status {
    Daemon { peers: PeerList },
    List(Vec<Peer>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PeerList {
    Details { details: Option<Vec<Peer>> },
    List(Vec<Peer>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Peer {
    #[serde(default)]
    fqdn: String,
    #[serde(default, alias = "ip")]
    netbird_ip: String,
    #[serde(default)]
    netbird_ipv6: String,
    #[serde(default)]
    public_key: String,
    #[serde(default)]
    connection_type: String,
    latency: Option<u64>,
    relay_address: Option<String>,
}

pub fn parse_peers_json(json: &str) -> Result<Vec<MeshPeer>> {
    let peers = match serde_json::from_str(json)? {
        Status::Daemon {
            peers: PeerList::Details { details },
        } => details.unwrap_or_default(),
        Status::Daemon {
            peers: PeerList::List(peers),
        }
        | Status::List(peers) => peers,
    };
    Ok(peers
        .into_iter()
        .filter_map(|peer| {
            let ip = ip_address(&peer.netbird_ip).or_else(|| ip_address(&peer.netbird_ipv6))?;
            let direct = peer.connection_type.eq_ignore_ascii_case("p2p");
            Some(MeshPeer {
                peer_id: if peer.public_key.is_empty() {
                    ip.to_string()
                } else {
                    peer.public_key
                },
                hostname: peer.fqdn,
                virtual_ip: ip.to_string(),
                provider: MeshKind::NetBird,
                direct,
                rtt_ms: peer.latency.and_then(|ns| (ns / 1_000_000).try_into().ok()),
                relay_node: peer
                    .relay_address
                    .filter(|addr| !direct && !addr.is_empty()),
            })
        })
        .collect())
}

#[async_trait]
impl MeshProvider for NetBirdProvider {
    fn kind(&self) -> MeshKind {
        MeshKind::NetBird
    }

    async fn is_available(&self) -> bool {
        self.discover_peers().await.is_ok()
    }

    async fn discover_peers(&self) -> Result<Vec<MeshPeer>> {
        parse_peers_json(&self.status_json().await?)
    }

    async fn dial_peer(&self, peer_id: &str, port: u16) -> Result<Box<dyn AsyncTransport>> {
        dial_virtual_peer(&self.discover_peers().await?, peer_id, port).await
    }
}

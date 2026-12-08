use anyhow::Result;
use async_trait::async_trait;
use miryn_proto::{AsyncTransport, MeshKind, MeshPeer, MeshProvider};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::IpAddr;
#[cfg(any(target_os = "linux", windows))]
use std::path::PathBuf;

use crate::{cli_status, dial_virtual_peer, find_cli, ip_address, local_http};

const STATUS_PATH: &str = "/localapi/v0/status";

pub struct TailscaleProvider {
    #[cfg(any(target_os = "linux", windows))]
    socket_path: PathBuf,
    http_proxy_url: Option<String>,
}

impl Default for TailscaleProvider {
    fn default() -> Self {
        #[cfg(any(target_os = "linux", windows))]
        let socket_path = if cfg!(windows) {
            r"\\.\pipe\ProtectedPrefix\Administrators\Tailscale\tailscaled"
        } else {
            "/var/run/tailscale/tailscaled.sock"
        };
        Self {
            #[cfg(any(target_os = "linux", windows))]
            socket_path: socket_path.into(),
            http_proxy_url: None,
        }
    }
}

impl TailscaleProvider {
    #[cfg(any(target_os = "linux", windows))]
    pub fn with_socket(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            ..Self::default()
        }
    }

    pub fn with_http_proxy(url: impl Into<String>) -> Self {
        Self {
            http_proxy_url: Some(url.into()),
            ..Self::default()
        }
    }

    pub async fn status_json(&self) -> Result<String> {
        if let Some(url) = &self.http_proxy_url {
            let url = format!("{}{STATUS_PATH}", url.trim_end_matches('/'));
            return Ok(local_http()
                .build()?
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?);
        }
        match self.socket_status().await {
            Ok(status) => Ok(status),
            Err(error) => match Self::cli_path() {
                Some(path) => cli_status(path, &["status", "--json"]).await,
                None => Err(error),
            },
        }
    }

    pub fn cli_path() -> Option<std::path::PathBuf> {
        find_cli("tailscale", "Tailscale")
    }

    #[cfg(any(target_os = "linux", windows))]
    async fn socket_status(&self) -> Result<String> {
        let client = local_http();
        #[cfg(target_os = "linux")]
        let client = client.unix_socket(self.socket_path.as_path());
        #[cfg(windows)]
        let client = client.windows_named_pipe(self.socket_path.as_path());
        Ok(client
            .build()?
            .get(format!("http://local-tailscaled.sock{STATUS_PATH}"))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?)
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    async fn socket_status(&self) -> Result<String> {
        anyhow::bail!("Tailscale LocalAPI socket is unavailable on this platform")
    }
}

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "Self")]
    local: Option<Peer>,
    #[serde(rename = "Peer", default)]
    peers: Option<BTreeMap<String, Peer>>,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<String>>,
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Peer {
    #[serde(default, rename = "ID")]
    id: String,
    #[serde(default, rename = "DNSName")]
    dns_name: String,
    #[serde(default)]
    host_name: String,
    #[serde(default, rename = "TailscaleIPs")]
    ips: Option<Vec<String>>,
    #[serde(default)]
    cur_addr: String,
    #[serde(default)]
    relay: String,
    online: Option<bool>,
}

pub fn parse_status_json(json: &str) -> Result<Vec<MeshPeer>> {
    Ok(parse_status(json)?.peers)
}

pub struct TailscaleStatus {
    pub running: bool,
    pub addresses: Vec<IpAddr>,
    pub peers: Vec<MeshPeer>,
}

pub fn parse_status(json: &str) -> Result<TailscaleStatus> {
    let Status {
        local,
        peers,
        ips,
        backend_state,
    } = serde_json::from_str(json)?;
    let mut addresses = Vec::new();
    if backend_state.as_deref() == Some("Running") {
        for ip in ips
            .iter()
            .flatten()
            .chain(local.iter().flat_map(|peer| peer.ips.iter().flatten()))
            .filter_map(|value| ip_address(value))
        {
            if !addresses.contains(&ip) {
                addresses.push(ip);
            }
        }
        addresses.sort_by_key(IpAddr::is_ipv6);
    }
    let self_id = local
        .as_ref()
        .map(|peer| peer.id.as_str())
        .filter(|id| !id.is_empty());
    let peers = peers
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, peer)| {
            let peer_id = if peer.id.is_empty() { key } else { peer.id };
            if self_id == Some(peer_id.as_str()) || peer.online == Some(false) {
                return None;
            }
            let ip = peer
                .ips?
                .iter()
                .filter_map(|addr| ip_address(addr))
                .min_by_key(|ip| ip.is_ipv6())?;
            let direct = !peer.cur_addr.is_empty();
            Some(MeshPeer {
                peer_id,
                hostname: if peer.host_name.is_empty() {
                    peer.dns_name
                } else {
                    peer.host_name
                },
                virtual_ip: ip.to_string(),
                provider: MeshKind::Tailscale,
                direct,
                rtt_ms: None,
                relay_node: (!direct && !peer.relay.is_empty()).then_some(peer.relay),
            })
        })
        .collect();
    Ok(TailscaleStatus {
        running: backend_state.is_some(),
        addresses,
        peers,
    })
}

#[async_trait]
impl MeshProvider for TailscaleProvider {
    fn kind(&self) -> MeshKind {
        MeshKind::Tailscale
    }

    async fn is_available(&self) -> bool {
        self.discover_peers().await.is_ok()
    }

    async fn discover_peers(&self) -> Result<Vec<MeshPeer>> {
        parse_status_json(&self.status_json().await?)
    }

    async fn dial_peer(&self, peer_id: &str, port: u16) -> Result<Box<dyn AsyncTransport>> {
        dial_virtual_peer(&self.discover_peers().await?, peer_id, port).await
    }
}

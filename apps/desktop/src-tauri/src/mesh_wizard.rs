#[cfg(not(target_os = "android"))]
use std::time::Duration;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
};

use anyhow::Result;
use miryn_host::lan_discovery::{usable_discovery_ip, DiscoverySubnet};
use miryn_mesh::wireguard::parse_wg_conf;
#[cfg(not(target_os = "android"))]
use miryn_mesh::{
    cli_status, find_cli, netbird::parse_peers_json, tailscale::parse_status, NetBirdProvider,
    TailscaleProvider, ZeroTierProvider,
};
use miryn_proto::{MeshKind, MeshPeer};
use serde::Serialize;
#[cfg(not(target_os = "android"))]
use serde_json::Value;
#[cfg(not(target_os = "android"))]
use tokio::{net::TcpStream, time::timeout};

use crate::state::AppState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshEcosystemDiag {
    kind: &'static str,
    installed: bool,
    running: bool,
    connected: bool,
    enabled: bool,
    self_ip: Option<IpAddr>,
    direct_address: Option<SocketAddr>,
    broadcast: Option<std::net::Ipv4Addr>,
    peer_count: usize,
    miryn_peer_count: usize,
    status_text: String,
    hint: &'static str,
}

const PROVIDERS: [(&str, MeshKind); 4] = [
    ("tailscale", MeshKind::Tailscale),
    ("zerotier", MeshKind::ZeroTier),
    ("netbird", MeshKind::NetBird),
    ("wireguard", MeshKind::WireGuard),
];

#[derive(Clone, Default)]
pub(crate) struct Health {
    installed: bool,
    running: bool,
    connected: bool,
    addresses: Vec<(IpAddr, u8)>,
    peers: usize,
    pub(crate) online_peers: Vec<MeshPeer>,
    userspace: bool,
}

pub(crate) type MeshSnapshot = HashMap<MeshKind, Health>;

impl Health {
    fn ip(&self) -> Option<IpAddr> {
        self.addresses
            .iter()
            .map(|(ip, _)| *ip)
            .min_by_key(IpAddr::is_ipv6)
    }

    pub(crate) fn ready(&self) -> bool {
        self.running && self.ip().is_some()
    }

    pub(crate) fn discovery_subnets(&self) -> impl Iterator<Item = DiscoverySubnet> + '_ {
        self.addresses.iter().filter_map(|&(ip, prefix)| {
            let IpAddr::V4(ip) = ip else { return None };
            Some(DiscoverySubnet { ip, prefix })
        })
    }

    pub(crate) fn addresses(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.addresses.iter().map(|(ip, _)| *ip)
    }
}

fn render(
    kind: &'static str,
    enabled: bool,
    health: Health,
    host_port: Option<u16>,
    miryn_peer_count: usize,
) -> MeshEcosystemDiag {
    let ip = health.ip();
    let connected = if health.userspace {
        health.connected
    } else {
        health.ready()
    };
    let (status_text, hint) = if kind == "wireguard" && health.installed && !health.running {
        (
            format!("配置已校验 · {} 台对端", health.peers),
            "请在两台设备上导入对应配置，然后开启 Miryn 联动。",
        )
    } else if kind == "wireguard" && health.running && !health.connected {
        (
            "隧道已启动，等待对端握手".into(),
            "确认对端已开启联动，且 UDP 端点可达。",
        )
    } else if let Some(ip) = ip {
        (
            format!("已就绪 · {ip} · {} 台设备", health.peers),
            "在另一台设备加入同一网络，然后开启 Miryn 联动。",
        )
    } else if health.running {
        (
            "服务已运行，等待加入网络".into(),
            "登录账号或加入已授权的网络，再重新检测。",
        )
    } else if health.installed {
        (
            "已安装，等待启动服务".into(),
            "启动客户端与后台服务，再重新检测。",
        )
    } else {
        ("尚未安装".into(), "安装客户端后重新检测。")
    };
    let direct_address = if connected {
        host_port.zip(ip).map(|(port, ip)| {
            SocketAddr::new(
                ip,
                if health.userspace {
                    miryn_host::easytier_bridge::DEFAULT_DESKTOP_QUIC_PORT
                } else {
                    port
                },
            )
        })
    } else {
        None
    };
    MeshEcosystemDiag {
        kind,
        installed: health.installed,
        running: health.running,
        connected,
        enabled,
        self_ip: ip,
        direct_address,
        broadcast: (kind == "zerotier")
            .then(|| {
                health
                    .discovery_subnets()
                    .find_map(DiscoverySubnet::broadcast)
            })
            .flatten(),
        peer_count: health.peers,
        miryn_peer_count,
        status_text,
        hint,
    }
}

fn parse_ip(value: &str) -> Option<IpAddr> {
    value
        .split('/')
        .next()?
        .parse::<IpAddr>()
        .ok()
        .filter(|ip| usable_discovery_ip(*ip))
}

fn host_prefix(ip: IpAddr) -> (IpAddr, u8) {
    (ip, if ip.is_ipv4() { 32 } else { 128 })
}

#[cfg(not(target_os = "android"))]
async fn tailscale() -> Health {
    let status = TailscaleProvider::default()
        .status_json()
        .await
        .ok()
        .and_then(|json| parse_status(&json).ok());
    let mut health = Health {
        installed: status.is_some() || TailscaleProvider::cli_path().is_some(),
        ..Default::default()
    };
    if let Some(status) = status {
        health.running = status.running;
        health.addresses = status
            .addresses
            .into_iter()
            .filter(|ip| usable_discovery_ip(*ip))
            .map(host_prefix)
            .collect();
        health.peers = status.peers.len();
        health.online_peers = status.peers;
    }
    health
}

#[cfg(not(target_os = "android"))]
async fn zerotier() -> Health {
    let running = timeout(
        Duration::from_millis(600),
        TcpStream::connect(("127.0.0.1", 9993)),
    )
    .await
    .is_ok_and(|result| result.is_ok());
    let interfaces = miryn_media::wol::zerotier_interface_addresses();
    let mut health = Health {
        installed: running || !interfaces.is_empty() || ZeroTierProvider::cli_path().is_some(),
        running: running || !interfaces.is_empty(),
        addresses: interfaces,
        ..Default::default()
    };
    if running {
        let provider = ZeroTierProvider::default();
        let (addresses, peers) =
            tokio::join!(provider.joined_addresses(), provider.online_peer_count());
        if let Ok(addresses) = addresses {
            health.addresses = addresses;
        }
        health.peers = peers.unwrap_or_default();
    }
    health.addresses.retain(|(ip, _)| usable_discovery_ip(*ip));
    health
}

#[cfg(not(target_os = "android"))]
async fn netbird() -> Health {
    let cli = find_cli("netbird", "NetBird");
    let status = match cli.as_ref() {
        Some(path) => cli_status(path.clone(), &["status", "--json"]).await.ok(),
        None => NetBirdProvider::default().status_json().await.ok(),
    };
    let installed = cli.is_some() || status.is_some();
    let Some(json) = status else {
        return Health {
            installed,
            ..Default::default()
        };
    };
    let status: Value = serde_json::from_str(&json).unwrap_or_default();
    let ip = status["netbirdIp"]
        .as_str()
        .and_then(parse_ip)
        .filter(|_| status["management"]["connected"] == true || status["status"] == "Connected");
    let online_peers = parse_peers_json(&json).unwrap_or_default();
    Health {
        installed,
        running: status.is_object(),
        addresses: ip.map(host_prefix).into_iter().collect(),
        peers: online_peers.len(),
        online_peers,
        ..Default::default()
    }
}

fn wireguard(text: Option<&str>) -> Health {
    let Some(config) = text.and_then(|value| parse_wg_conf(value).ok()) else {
        return Health::default();
    };
    Health {
        installed: true,
        addresses: config
            .addresses
            .iter()
            .filter_map(|ip| parse_ip(ip))
            .map(host_prefix)
            .collect(),
        peers: config.peers.len(),
        userspace: true,
        ..Default::default()
    }
}

pub(crate) async fn snapshot(state: &AppState) -> MeshSnapshot {
    let wireguard_status = async {
        let conf = state.wireguard_text().await;
        let (running, connected) = state.wireguard_status().await;
        Health {
            running,
            connected,
            ..wireguard(conf.as_deref())
        }
    };
    #[cfg(not(target_os = "android"))]
    {
        let (ts, zt, nb, wg) = tokio::join!(tailscale(), zerotier(), netbird(), wireguard_status);
        HashMap::from([
            (MeshKind::Tailscale, ts),
            (MeshKind::ZeroTier, zt),
            (MeshKind::NetBird, nb),
            (MeshKind::WireGuard, wg),
        ])
    }
    #[cfg(target_os = "android")]
    {
        let json = crate::android::android_mesh_snapshot().unwrap_or_default();
        let mut health = android_health(&json);
        let wg = wireguard_status.await;
        if wg.installed {
            health.insert(MeshKind::WireGuard, wg);
        }
        health
    }
}

#[cfg(any(target_os = "android", test))]
fn android_health(json: &str) -> MeshSnapshot {
    #[derive(serde::Deserialize)]
    struct Address {
        ip: IpAddr,
        prefix: u8,
    }
    #[derive(serde::Deserialize)]
    struct Provider {
        installed: bool,
        running: bool,
        addresses: Vec<Address>,
    }
    let mut providers: HashMap<String, Provider> = serde_json::from_str(json).unwrap_or_default();
    PROVIDERS
        .into_iter()
        .map(|(name, kind)| {
            let health = providers
                .remove(name)
                .map_or_else(Health::default, |provider| Health {
                    installed: provider.installed,
                    running: provider.running,
                    addresses: provider
                        .addresses
                        .into_iter()
                        .filter(|address| {
                            usable_discovery_ip(address.ip)
                                && address.prefix <= host_prefix(address.ip).1
                        })
                        .map(|address| (address.ip, address.prefix))
                        .collect(),
                    ..Health::default()
                });
            (kind, health)
        })
        .collect()
}

pub async fn probe(state: &AppState, requested: Option<&str>) -> Result<Vec<MeshEcosystemDiag>> {
    if let Some(kind) = requested {
        anyhow::ensure!(
            PROVIDERS.iter().any(|entry| entry.0 == kind),
            "未知的外部组网生态"
        );
    }
    let config = state.config().await;
    let mut health = state.mesh_snapshot().await;
    let port = state.host_port().await;
    let counts = state.discovered_mesh_counts().await;
    Ok(PROVIDERS
        .into_iter()
        .filter(|(name, _)| requested.is_none_or(|requested| requested == *name))
        .map(|(name, kind)| {
            render(
                name,
                config.eco_switches.enabled(kind),
                health.remove(&kind).unwrap_or_default(),
                port,
                counts.get(&kind).copied().unwrap_or_default(),
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_wireguard_and_serializes_diagnostics_without_keys() -> Result<()> {
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let conf = format!("[Interface]\nPrivateKey = {key}\nAddress = 10.42.0.2/24\n[Peer]\nPublicKey = {key}\nAllowedIPs = 10.42.0.1/32");
        let diag = render("wireguard", true, wireguard(Some(&conf)), None, 0);
        let json = serde_json::to_value(&diag)?;
        assert_eq!(json["installed"], true);
        assert_eq!(json["enabled"], true);
        assert_eq!(json["connected"], false);
        assert_eq!(json["selfIp"], "10.42.0.2");
        assert_eq!(json["peerCount"], 1);
        assert!(!json.to_string().contains(key));
        assert!(!wireguard(Some("[Interface]\nPrivateKey = bad")).installed);
        Ok(())
    }

    #[test]
    fn android_snapshot_keeps_prefix_and_filters_proxy_tun() {
        let health = android_health(
            r#"{"zerotier":{"installed":true,"running":true,"addresses":[
            {"ip":"10.209.214.172","prefix":24},{"ip":"198.18.0.1","prefix":15}
        ]}}"#,
        );
        let diag = render(
            "zerotier",
            true,
            health[&MeshKind::ZeroTier].clone(),
            Some(14435),
            1,
        );
        assert_eq!(
            diag.direct_address.unwrap().to_string(),
            "10.209.214.172:14435"
        );
        assert_eq!(diag.broadcast.unwrap().to_string(), "10.209.214.255");
        assert_eq!(diag.miryn_peer_count, 1);
    }
}

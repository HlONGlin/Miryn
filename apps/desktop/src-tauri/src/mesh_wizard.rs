use std::{net::IpAddr, path::PathBuf, time::Duration};

use anyhow::Result;
use miryn_mesh::{
    netbird::parse_peers_json, tailscale::parse_status_json, wireguard::parse_wg_conf,
    NetBirdProvider, TailscaleProvider, ZeroTierProvider,
};
use miryn_proto::{MeshKind, MeshProvider};
use serde::Serialize;
use serde_json::Value;
use tokio::{net::TcpStream, task::JoinSet, time::timeout};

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
    peer_count: usize,
    status_text: String,
    hint: &'static str,
}

const PROVIDERS: [(&str, MeshKind); 4] = [
    ("tailscale", MeshKind::Tailscale),
    ("zerotier", MeshKind::ZeroTier),
    ("netbird", MeshKind::NetBird),
    ("wireguard", MeshKind::WireGuard),
];

#[derive(Default)]
struct Health {
    installed: bool,
    running: bool,
    connected: bool,
    ip: Option<IpAddr>,
    peers: usize,
}

fn render(kind: &'static str, enabled: bool, health: Health) -> MeshEcosystemDiag {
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
    } else if let Some(ip) = health.ip {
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
    let connected = if kind == "wireguard" {
        health.connected
    } else {
        health.ip.is_some()
    };
    MeshEcosystemDiag {
        kind,
        installed: health.installed,
        running: health.running,
        connected,
        enabled,
        self_ip: health.ip,
        peer_count: health.peers,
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
        .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
}

fn find_cli(name: &str, subdirectory: &str) -> Option<PathBuf> {
    let executable = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.into()
    };
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let search = std::env::split_paths(&paths)
        .map(|directory| directory.join(&executable))
        .chain(
            ["ProgramFiles", "ProgramFiles(x86)"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(|root| PathBuf::from(root).join(subdirectory).join(&executable)),
        );
    search.into_iter().find(|path| path.is_file())
}

async fn cli_json(path: PathBuf, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(path);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let output = timeout(
        Duration::from_secs(3),
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

async fn tailscale() -> Health {
    let cli = find_cli("tailscale", "Tailscale");
    let status = match TailscaleProvider::default().status_json().await {
        Ok(json) => Some(json),
        Err(_) => match cli.clone() {
            Some(path) => cli_json(path, &["status", "--json"]).await,
            None => None,
        },
    };
    let mut health = Health {
        installed: cli.is_some() || status.is_some(),
        ..Default::default()
    };
    if let Some(json) = status {
        if let Ok(status) = serde_json::from_str::<Value>(&json) {
            health.running = status.get("BackendState").is_some();
            if status["BackendState"] == "Running" {
                health.ip = status["TailscaleIPs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|ip| parse_ip(ip.as_str()?))
                    .min_by_key(IpAddr::is_ipv6);
                health.peers = parse_status_json(&json).unwrap_or_default().len();
            }
        }
    }
    health
}

async fn zerotier() -> Health {
    let running = timeout(
        Duration::from_millis(600),
        TcpStream::connect(("127.0.0.1", 9993)),
    )
    .await
    .is_ok_and(|result| result.is_ok());
    let cli = find_cli("zerotier-cli", "ZeroTier/One");
    let mut health = Health {
        installed: running || cli.is_some(),
        running,
        ..Default::default()
    };
    if running {
        let provider = ZeroTierProvider::default();
        let (memberships, peers) =
            tokio::join!(provider.discover_peers(), provider.online_peer_count());
        let memberships = match memberships {
            Ok(memberships) => memberships,
            Err(_) => match cli {
                Some(path) => cli_json(path, &["-j", "listnetworks"])
                    .await
                    .and_then(|json| miryn_mesh::zerotier::parse_networks_json(&json).ok())
                    .unwrap_or_default(),
                None => Vec::new(),
            },
        };
        health.ip = memberships
            .iter()
            .filter_map(|peer| parse_ip(&peer.virtual_ip))
            .min_by_key(IpAddr::is_ipv6);
        if health.ip.is_some() {
            health.peers = peers.unwrap_or_default();
        }
    }
    health
}

async fn netbird() -> Health {
    let cli = find_cli("netbird", "NetBird");
    let status = match cli.as_ref() {
        Some(path) => cli_json(path.clone(), &["status", "--json"]).await,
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
    Health {
        installed,
        running: status.is_object(),
        ip,
        peers: parse_peers_json(&json).unwrap_or_default().len(),
        ..Default::default()
    }
}

fn wireguard(text: Option<&str>) -> Health {
    let Some(config) = text.and_then(|value| parse_wg_conf(value).ok()) else {
        return Health::default();
    };
    Health {
        installed: true,
        ip: config
            .addresses
            .iter()
            .filter_map(|ip| parse_ip(ip))
            .min_by_key(IpAddr::is_ipv6),
        peers: config.peers.len(),
        ..Default::default()
    }
}

pub async fn probe(state: &AppState, requested: Option<&str>) -> Result<Vec<MeshEcosystemDiag>> {
    if let Some(kind) = requested {
        anyhow::ensure!(
            PROVIDERS.iter().any(|entry| entry.0 == kind),
            "未知的外部组网生态"
        );
    }
    let config = state.config().await;
    let mut tasks = JoinSet::new();
    for (name, kind) in PROVIDERS {
        if requested.is_some_and(|requested| requested != name) {
            continue;
        }
        let enabled = config.eco_switches.enabled(kind);
        let wg = if kind == MeshKind::WireGuard {
            let conf = state.wireguard_text().await;
            let (running, connected) = state.wireguard_status().await;
            Health {
                running,
                connected,
                ..wireguard(conf.as_deref())
            }
        } else {
            Health::default()
        };
        tasks.spawn(async move {
            let health = match kind {
                MeshKind::Tailscale => tailscale().await,
                MeshKind::ZeroTier => zerotier().await,
                MeshKind::NetBird => netbird().await,
                MeshKind::WireGuard => wg,
                MeshKind::EasyTier => unreachable!(),
            };
            render(name, enabled, health)
        });
    }
    let mut diagnostics = Vec::new();
    while let Some(result) = tasks.join_next().await {
        diagnostics.push(result?);
    }
    diagnostics.sort_by_key(|entry| {
        PROVIDERS
            .iter()
            .position(|provider| provider.0 == entry.kind)
    });
    Ok(diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_wireguard_and_serializes_diagnostics_without_keys() -> Result<()> {
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let conf = format!("[Interface]\nPrivateKey = {key}\nAddress = 10.42.0.2/24\n[Peer]\nPublicKey = {key}\nAllowedIPs = 10.42.0.1/32");
        let diag = render("wireguard", true, wireguard(Some(&conf)));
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
}

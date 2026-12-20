use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use miryn_host::{
    config::{with_api_token, MeshEndpoints},
    connection::{
        connect_direct_serverless, connect_via_iroh_room_pinned, connect_via_public_room_from_pool,
        connect_with_bridge, connect_with_bridge_and_meshes, parse_target_code, probe_direct_peer,
        probe_iroh_room, probe_public_room_from_pool, registered_fingerprint, BridgeConnectParams,
        BridgeMode, ClientAuthCredential, DirectPeerInfo, ParsedTarget, RemoteConnection, Route,
    },
    easytier_bridge::{find_easytier_binary, PublicRoomSpec, DEFAULT_DESKTOP_QUIC_PORT},
    iroh_bridge::{unwrap_instant_link, IrohRoomTicket},
};
use miryn_proto::{DeviceRecord, MeshKind, MeshPeer};
use serde::{Deserialize, Serialize};

use crate::state::{
    direct_device, server_device, AppState, ConnectionConfig, SavedDeviceRecord, UiDevice,
};

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Auto,
    LanDirect,
    EasytierEphemeral,
    Tailscale,
    Zerotier,
    Netbird,
    Wireguard,
    ServerRelay,
    TcpRelayOnly,
    IpDirect,
    EasytierPublicRoom,
    IrohP2p,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::LanDirect => "lan_direct",
            Self::EasytierEphemeral => "easytier_ephemeral",
            Self::Tailscale => "tailscale",
            Self::Zerotier => "zerotier",
            Self::Netbird => "netbird",
            Self::Wireguard => "wireguard",
            Self::ServerRelay => "server_relay",
            Self::TcpRelayOnly => "tcp_relay_only",
            Self::IpDirect => "ip_direct",
            Self::EasytierPublicRoom => "easytier_public_room",
            Self::IrohP2p => "iroh_p2p",
        }
    }

    fn route(self) -> Option<BridgeMode> {
        Some(match self {
            Self::Auto => BridgeMode::Auto,
            Self::LanDirect => BridgeMode::LanDirect,
            Self::EasytierEphemeral => BridgeMode::EasyTierEphemeral,
            Self::Tailscale => BridgeMode::Mesh(MeshKind::Tailscale),
            Self::Zerotier => BridgeMode::Mesh(MeshKind::ZeroTier),
            Self::Netbird => BridgeMode::Mesh(MeshKind::NetBird),
            Self::Wireguard => BridgeMode::Mesh(MeshKind::WireGuard),
            Self::ServerRelay => BridgeMode::ServerRelay,
            Self::TcpRelayOnly => BridgeMode::TcpRelayOnly,
            Self::IpDirect | Self::EasytierPublicRoom | Self::IrohP2p => return None,
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase"))]
struct OptionRow {
    mode: Mode,
    label: String,
    available: bool,
    reason: Option<String>,
    recommended: bool,
    target_addrs: Vec<String>,
    encrypted_tunnel: bool,
}

#[derive(Deserialize)]
struct PreflightResponse {
    target_online: bool,
    target_device: Option<DeviceRecord>,
    accepts_interactive_approval: bool,
    has_temp_password: bool,
    options: Vec<OptionRow>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightResult {
    target_device_id: String,
    target_name: Option<String>,
    target_device: Option<UiDevice>,
    resolved_server_url: String,
    target_online: bool,
    accepts_interactive_approval: bool,
    has_temp_password: bool,
    options: Vec<OptionRow>,
    direct_target: Option<DirectTarget>,
    fingerprint: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "authMode", rename_all = "snake_case")]
enum Auth {
    Password { password: String },
    Approval,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectOptions {
    bridge_mode: Mode,
    target_server_url: String,
    #[serde(default)]
    target_addrs: Vec<String>,
    api_token: Option<String>,
    direct_target: Option<DirectTarget>,
    #[serde(default)]
    target_input: Option<String>,
    #[serde(flatten)]
    auth: Auth,
}

// Only open a second transport during a password-authorized relay session.
// Do not duplicate interactive approval or override an explicit single route.
pub(crate) struct RelayPlan {
    server: String,
    token: Option<String>,
    password: String,
}

impl ConnectOptions {
    pub(crate) fn relay_plan(&self) -> Option<RelayPlan> {
        if self.direct_target.is_some() || !matches!(self.bridge_mode, Mode::Auto | Mode::ServerRelay) {
            return None;
        }
        let Auth::Password { password } = &self.auth else { return None };
        Some(RelayPlan {
            server: self.target_server_url.clone(),
            token: self.api_token.clone(),
            password: password.trim().to_owned(),
        })
    }
}

impl RelayPlan {
    pub(crate) async fn local(state: &AppState, key: Option<&str>) -> Self {
        let config = state.config().await;
        Self {
            server: config.server_url,
            token: Some(config.api_token),
            password: key.unwrap_or(&config.access_key).trim().to_owned(),
        }
    }

    pub(crate) async fn prepare(
        self, state: &AppState, target: &str, mode: BridgeMode,
    ) -> Result<RemoteConnection> {
        ensure!(!state.is_locked().await, "桌面已锁定");
        let config = state.config().await;
        connect_with_bridge(BridgeConnectParams {
            http: &state.http,
            server_url: &self.server,
            client_id: &state.local_device_id,
            target_code: target,
            api_token: self.token.as_deref().or_else(|| node_token(&config, &self.server)),
            mode,
            target_addrs: Vec::new(),
            auth: ClientAuthCredential::Password(self.password),
        }).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DirectKind {
    Lan,
    Ip,
    Ipv6,
    VirtualIp,
    Mesh(MeshKind),
}

impl DirectKind {
    fn route(self) -> Route {
        match self {
            Self::Lan => Route::Direct,
            Self::Ip => Route::IpDirect,
            Self::Ipv6 => Route::Ipv6Direct,
            Self::VirtualIp => Route::VirtualIp,
            Self::Mesh(kind) => Route::Mesh(kind),
        }
    }

    fn mode(self) -> Mode {
        if self == Self::Lan {
            Mode::LanDirect
        } else {
            Mode::IpDirect
        }
    }

    fn label(self) -> String {
        match self {
            Self::VirtualIp => "虚拟网 IP 直连 · Tailscale / CGNAT".into(),
            Self::Mesh(kind) => format!("{} 虚拟网直连", kind.display_name()),
            _ => self.route().desktop_label().into(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum DirectTarget {
    Socket {
        address: SocketAddr,
        link: DirectKind,
        fingerprint: String,
    },
    WireGuard {
        address: SocketAddr,
        fingerprint: String,
    },
    IrohRoom {
        share_code: String,
        fingerprint: String,
    },
    PublicRoom {
        share_code: String,
        bootstrap_peer: String,
        fingerprint: String,
    },
}

impl DirectTarget {
    fn reconnect_input(&self) -> String {
        match self {
            Self::Socket { address, .. } | Self::WireGuard { address, .. } => address.to_string(),
            Self::IrohRoom { share_code, .. } | Self::PublicRoom { share_code, .. } => {
                share_code.clone()
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct RecentPreflights(std::collections::VecDeque<PreflightSelection>);

struct PreflightSelection {
    id: String,
    input: String,
    server: String,
    direct: Option<DirectTarget>,
    device: Option<UiDevice>,
    fingerprint: Option<String>,
}

impl RecentPreflights {
    fn remember(&mut self, input: &str, result: &PreflightResult) {
        if !result.target_online {
            return;
        }
        self.0.push_front(PreflightSelection {
            id: result.target_device_id.clone(),
            input: input.into(),
            server: result.resolved_server_url.clone(),
            direct: result.direct_target.clone(),
            device: result.target_device.clone(),
            fingerprint: result.fingerprint.clone(),
        });
        self.0.truncate(64);
    }

    fn find(&self, id: &str, options: &ConnectOptions) -> Option<&PreflightSelection> {
        self.0.iter().find(|entry| {
            entry.id == id
                && entry.server == options.target_server_url
                && entry.direct == options.direct_target
                && options
                    .target_input
                    .as_ref()
                    .is_none_or(|input| *input == entry.input)
        })
    }
}

enum TargetInput {
    Room(PublicRoomSpec),
    Iroh(IrohRoomTicket),
    Address(SocketAddr, DirectKind),
    Code(ParsedTarget),
}

fn parse_target(input: &str, bootstrap_peer: Option<&str>) -> Result<TargetInput> {
    let (input, _) = unwrap_instant_link(input)?;
    let input = input.as_str();
    if input
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("MRN-P2P-"))
    {
        return Ok(TargetInput::Iroh(IrohRoomTicket::parse(input)?));
    }
    if input
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("MRN-ROOM-"))
    {
        return Ok(TargetInput::Room(PublicRoomSpec::parse(
            input,
            bootstrap_peer,
        )?));
    }
    let address = input
        .parse::<IpAddr>()
        .map(|ip| SocketAddr::new(ip, DEFAULT_DESKTOP_QUIC_PORT))
        .or_else(|_| input.parse::<SocketAddr>());
    if let Ok(address) = address {
        let ip = address.ip().to_canonical();
        ensure!(
            !ip.is_unspecified() && !ip.is_multicast() && address.port() != 0,
            "无效的直连地址"
        );
        let link = match ip {
            IpAddr::V4(ip) if ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]) => {
                DirectKind::VirtualIp
            }
            IpAddr::V4(ip) if ip.is_private() || ip.is_loopback() || ip.is_link_local() => {
                DirectKind::Lan
            }
            IpAddr::V4(_) => DirectKind::Ip,
            IpAddr::V6(_) => DirectKind::Ipv6,
        };
        return Ok(TargetInput::Address(address, link));
    }
    Ok(TargetInput::Code(parse_target_code(input)?))
}

fn decode_pin(hex: &str) -> Result<[u8; 32]> {
    let mut pin = [0; 32];
    hex::decode_to_slice(hex, &mut pin).context("无效的 SHA-256 证书指纹")?;
    Ok(pin)
}

fn direct_preflight(
    info: DirectPeerInfo,
    target: DirectTarget,
    mode: Mode,
    label: String,
    source: &'static str,
    latency: u128,
) -> PreflightResult {
    let fingerprint = info.cert_sha256.clone();
    let accepts_interactive_approval = info.accepts_approval;
    let has_temp_password = info.has_temp_password;
    let mut device = direct_device(info, &label, source);
    device.latency = format!("{latency}ms");
    if let DirectTarget::Socket { address, .. } = &target {
        device.quic_port = Some(address.port());
        device.lan_ips = vec![address.ip().to_string()];
    }
    PreflightResult {
        target_device_id: device.id.clone(),
        target_name: Some(device.name.clone()),
        target_device: Some(device),
        resolved_server_url: String::new(),
        target_online: true,
        accepts_interactive_approval,
        has_temp_password,
        options: vec![OptionRow {
            mode,
            label,
            available: true,
            reason: None,
            recommended: false,
            target_addrs: Vec::new(),
            encrypted_tunnel: true,
        }],
        direct_target: Some(target),
        fingerprint: Some(fingerprint),
    }
}

async fn socket_preflight(
    address: SocketAddr,
    link: DirectKind,
    expected: Option<(&str, &str)>,
) -> Result<PreflightResult> {
    let pin = expected.map(|(_, cert)| decode_pin(cert)).transpose()?;
    let started = Instant::now();
    let info = probe_direct_peer(address, pin)
        .await
        .with_context(|| format!("无法探测 {address} 上的 Miryn 宿主"))?;
    if let Some((id, _)) = expected {
        ensure!(id == info.device_id, "远端设备码与发现公告不一致");
    }
    let target = DirectTarget::Socket {
        address,
        link,
        fingerprint: info.cert_sha256.clone(),
    };
    let source = if matches!(link, DirectKind::Mesh(_)) {
        "mesh"
    } else {
        "lan"
    };
    Ok(direct_preflight(
        info,
        target,
        link.mode(),
        link.label(),
        source,
        started.elapsed().as_millis(),
    ))
}

pub fn share_code(id: &str, server: &str) -> String {
    if server.is_empty() {
        return miryn_proto::format_device_id(id);
    }
    format!("{id}@{}", server.strip_prefix("http://").unwrap_or(server))
}

fn node_token<'a>(config: &'a ConnectionConfig, server: &str) -> Option<&'a str> {
    let home = reqwest::Url::parse(&config.server_url).ok()?;
    let target = reqwest::Url::parse(server).ok()?;
    (home == target && !config.api_token.is_empty()).then_some(config.api_token.as_str())
}

async fn probe(
    state: &AppState,
    target: &str,
    server: &str,
    meshes: &MeshEndpoints,
    api_token: Option<&str>,
) -> Result<PreflightResponse> {
    let response = with_api_token(
        state.http.post(format!("{server}/api/v1/bridge/preflight")),
        api_token,
    )
    .timeout(Duration::from_secs(5))
    .json(&serde_json::json!({
        "from_device_id": state.local_device_id,
        "to_device_id": target,
        "caller_easytier_ready": find_easytier_binary().is_some(),
        "caller_meshes": meshes,
        "caller_lan_ips": miryn_host::lan_discovery::local_lan_ipv4s(),
    }))
    .send()
    .await
    .context("无法访问目标节点")?;
    if let Err(error) = response.error_for_status_ref() {
        if let Ok(body) = response.json::<serde_json::Value>().await {
            if let Some(message) = body.get("error").and_then(serde_json::Value::as_str) {
                return Err(anyhow::Error::new(error).context(message.to_owned()));
            }
        }
        return Err(error.into());
    }
    let mut result: PreflightResponse = response
        .json()
        .await
        .context("目标节点返回了无效的桥接选项")?;
    ensure!(
        result
            .target_device
            .as_ref()
            .is_none_or(|device| device.device_id == target),
        "节点返回了其他设备的记录"
    );
    filter_mesh_routes(&mut result.options, meshes);
    if let Some(index) = result.options.iter().position(|row| row.mode == Mode::ServerRelay) {
        let relay = &mut result.options[index];
        relay.label = "公网中继 · UDP / TCP 自动选择".into();
        if relay.available {
            relay.reason = Some("UDP 握手缓慢时同时尝试 TCP，采用先收到被控端响应的线路".into());
            result.options.push(OptionRow {
                mode: Mode::TcpRelayOnly,
                label: "仅 TCP 中继".into(),
                available: true,
                reason: Some("适合 UDP 经常中断的网络，需要节点支持 TCP/WebSocket 中继".into()),
                recommended: false,
                target_addrs: Vec::new(),
                encrypted_tunnel: true,
            });
        }
    }
    Ok(result)
}

pub async fn preflight(
    state: &AppState,
    input: &str,
    api_token: Option<&str>,
    bootstrap_peer: Option<&str>,
    saved_device_id: Option<&str>,
) -> Result<PreflightResult> {
    let id = saved_device_id.unwrap_or(input);
    let record = state
        .saved_devices()
        .await
        .into_iter()
        .find(|record| record.id == id);
    let (result, resolved_input) = if let Some(record) = record {
        preflight_saved(state, &record, api_token, bootstrap_peer).await?
    } else {
        ensure!(saved_device_id.is_none(), "找不到已保存设备");
        (
            preflight_input(state, input, api_token, bootstrap_peer, None).await?,
            input.to_owned(),
        )
    };
    state
        .recent_preflights
        .lock()
        .await
        .remember(&resolved_input, &result);
    Ok(result)
}

async fn preflight_input(
    state: &AppState,
    input: &str,
    api_token: Option<&str>,
    bootstrap_peer: Option<&str>,
    saved: Option<&SavedDeviceRecord>,
) -> Result<PreflightResult> {
    let (target, prefix) = unwrap_instant_link(input)?;
    let result = preflight_target(state, &target, api_token, bootstrap_peer, saved).await?;
    if let Some(prefix) = prefix {
        ensure!(
            result
                .fingerprint
                .as_deref()
                .is_some_and(|pin| pin.starts_with(&prefix)),
            "对端证书指纹与即时链接不匹配"
        );
    }
    Ok(result)
}

fn verify_saved_peer(record: &SavedDeviceRecord, result: &PreflightResult) -> Result<()> {
    ensure!(result.target_device_id == record.id, "此路径指向其他设备");
    if let Some(pin) = &record.fingerprint {
        ensure!(
            result
                .fingerprint
                .as_ref()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(pin)),
            "对端证书指纹与已保存设备不匹配，请重新核对设备身份"
        );
    }
    Ok(())
}

async fn preflight_saved(
    state: &AppState,
    record: &SavedDeviceRecord,
    api_token: Option<&str>,
    bootstrap_peer: Option<&str>,
) -> Result<(PreflightResult, String)> {
    if let Some(peer) = state.lan_peer(&record.id).await {
        let pin = record
            .fingerprint
            .as_deref()
            .unwrap_or(&peer.info.cert_sha256);
        if let Ok(result) =
            socket_preflight(peer.address(), DirectKind::Lan, Some((&record.id, pin))).await
        {
            if verify_saved_peer(record, &result).is_ok() {
                return Ok((result, peer.address().to_string()));
            }
        }
    }
    for (kind, peer) in state.mesh_peers(&record.id).await {
        let pin = record
            .fingerprint
            .as_deref()
            .unwrap_or(&peer.info.cert_sha256);
        if let Ok(result) = socket_preflight(
            peer.address(),
            DirectKind::Mesh(kind),
            Some((&record.id, pin)),
        )
        .await
        {
            if verify_saved_peer(record, &result).is_ok() {
                return Ok((result, peer.address().to_string()));
            }
        }
    }
    let primary = preflight_input(
        state,
        &record.target_input,
        api_token,
        bootstrap_peer,
        Some(record),
    )
    .await
    .and_then(|result| {
        if result.target_online {
            verify_saved_peer(record, &result)?;
        }
        Ok(result)
    });
    if primary.as_ref().is_ok_and(|result| result.target_online) {
        return Ok((primary?, record.target_input.clone()));
    }
    // A token manually supplied for the primary route must not go to a different node.
    if api_token.is_none() {
        for target in &record.fallback_targets {
            if let Ok(result) = preflight_input(state, target, None, None, Some(record)).await {
                if result.target_online && verify_saved_peer(record, &result).is_ok() {
                    return Ok((result, target.clone()));
                }
            }
        }
    }
    Ok((primary?, record.target_input.clone()))
}

async fn room_candidates(
    state: &AppState,
    spec: &PublicRoomSpec,
    preferred: &str,
) -> Result<Vec<PublicRoomSpec>> {
    let mut seen = HashSet::new();
    let fallback = state.public_room_client_pool().await?;
    std::iter::once(preferred)
        .chain(std::iter::once(spec.bootstrap_peer()))
        .chain(fallback.iter().map(String::as_str))
        .filter(|peer| !peer.is_empty() && seen.insert(*peer))
        .map(|peer| spec.with_bootstrap_peer(peer))
        .collect()
}

async fn preflight_target(
    state: &AppState,
    input: &str,
    api_token: Option<&str>,
    bootstrap_peer: Option<&str>,
    saved: Option<&SavedDeviceRecord>,
) -> Result<PreflightResult> {
    if let Ok(device) = state.device(input).await {
        if device.source == "mesh" {
            let peers = state.mesh_peers(&device.id).await;
            if let Some((kind, peer)) = peers.first() {
                return socket_preflight(
                    peer.address(),
                    DirectKind::Mesh(*kind),
                    Some((&device.id, &peer.info.cert_sha256)),
                )
                .await;
            }
            if device.id.len() == 9 && device.id.bytes().all(|byte| byte.is_ascii_digit()) {
                bail!("组网设备已离线，请刷新设备列表");
            }
            let ip = device
                .lan_ips
                .first()
                .context("组网设备未提供虚拟 IP")?
                .parse::<IpAddr>()?;
            let address =
                SocketAddr::new(ip, device.quic_port.unwrap_or(DEFAULT_DESKTOP_QUIC_PORT));
            let kind = [
                MeshKind::Tailscale,
                MeshKind::ZeroTier,
                MeshKind::NetBird,
                MeshKind::WireGuard,
                MeshKind::EasyTier,
            ]
            .into_iter()
            .find(|provider| provider.display_name() == device.os);
            if kind == Some(MeshKind::WireGuard) {
                let started = Instant::now();
                let tunnel = state.forward_wireguard(address).await?;
                let info = probe_direct_peer(tunnel.address(), None).await?;
                let target = DirectTarget::WireGuard {
                    address,
                    fingerprint: info.cert_sha256.clone(),
                };
                return Ok(direct_preflight(
                    info,
                    target,
                    Mode::Wireguard,
                    "WireGuard 用户态直连".into(),
                    "mesh",
                    started.elapsed().as_millis(),
                ));
            }
            return socket_preflight(
                address,
                kind.map_or(DirectKind::VirtualIp, DirectKind::Mesh),
                None,
            )
            .await;
        }
    }
    let parsed = match parse_target(input, None)? {
        TargetInput::Address(address, link) => {
            let link = state
                .mesh_kind_for_ip(address.ip())
                .await
                .map_or(link, DirectKind::Mesh);
            return socket_preflight(address, link, None).await;
        }
        TargetInput::Iroh(ticket) => {
            let started = Instant::now();
            let info = probe_iroh_room(&ticket).await?;
            let target = DirectTarget::IrohRoom {
                share_code: ticket.share_code()?,
                fingerprint: info.cert_sha256.clone(),
            };
            return Ok(direct_preflight(
                info,
                target,
                Mode::IrohP2p,
                Route::IrohP2P.desktop_label().into(),
                "mesh",
                started.elapsed().as_millis(),
            ));
        }
        TargetInput::Room(spec) => {
            let started = Instant::now();
            let candidates =
                room_candidates(state, &spec, bootstrap_peer.unwrap_or_default()).await?;
            let pin = saved
                .and_then(|record| record.fingerprint.as_deref())
                .map(decode_pin)
                .transpose()?;
            let (info, peer) = probe_public_room_from_pool(&candidates, pin).await?;
            let target = DirectTarget::PublicRoom {
                share_code: spec.share_code(),
                bootstrap_peer: peer,
                fingerprint: info.cert_sha256.clone(),
            };
            return Ok(direct_preflight(
                info,
                target,
                Mode::EasytierPublicRoom,
                "EasyTier 免服房间".into(),
                "mesh",
                started.elapsed().as_millis(),
            ));
        }
        TargetInput::Code(parsed) => parsed,
    };
    if parsed.server_url.is_none() {
        if let Some(peer) = state.lan_peer(&parsed.device_id).await {
            return socket_preflight(
                peer.address(),
                DirectKind::Lan,
                Some((&parsed.device_id, &peer.info.cert_sha256)),
            )
            .await;
        }
        if let Some((kind, peer)) = state.mesh_peers(&parsed.device_id).await.into_iter().next() {
            return socket_preflight(
                peer.address(),
                DirectKind::Mesh(kind),
                Some((&parsed.device_id, &peer.info.cert_sha256)),
            )
            .await;
        }
    }
    let config = state.config().await;
    let server = parsed
        .server_url
        .unwrap_or_else(|| config.server_url.clone());
    ensure!(
        !server.is_empty(),
        "请先配置节点地址，或输入带节点地址的分享码"
    );
    let meshes = state.caller_meshes().await;
    let token = api_token.or_else(|| node_token(&config, &server));
    let result = probe(state, &parsed.device_id, &server, &meshes, token).await?;
    let fingerprint = if result.target_online
        && saved
            .and_then(|record| record.fingerprint.as_ref())
            .is_some()
    {
        Some(hex::encode(
            registered_fingerprint(&state.http, &server, &parsed.device_id, token).await?,
        ))
    } else {
        None
    };
    let device = result.target_device.map(server_device);
    Ok(PreflightResult {
        target_device_id: parsed.device_id,
        target_name: device.as_ref().map(|device| device.name.clone()),
        target_device: device,
        resolved_server_url: server,
        target_online: result.target_online,
        accepts_interactive_approval: result.accepts_interactive_approval,
        has_temp_password: result.has_temp_password,
        options: result.options,
        direct_target: None,
        fingerprint,
    })
}

pub(crate) async fn connect(
    state: &AppState,
    device_id: &str,
    options: ConnectOptions,
) -> Result<(RemoteConnection, SavedDeviceRecord)> {
    let fallback = state.device(device_id).await.ok();
    let record = {
        let recent = state.recent_preflights.lock().await;
        let selection = recent.find(device_id, &options);
        let input = options
            .target_input
            .clone()
            .or_else(|| selection.map(|entry| entry.input.clone()))
            .unwrap_or_else(|| {
                options.direct_target.as_ref().map_or_else(
                    || share_code(device_id, &options.target_server_url),
                    DirectTarget::reconnect_input,
                )
            });
        let mut record = SavedDeviceRecord::new(
            device_id,
            selection
                .and_then(|entry| entry.device.as_ref())
                .or(fallback.as_ref()),
            input,
            options.bridge_mode.as_str(),
        );
        if record.mac_address.is_none() {
            record.mac_address = fallback
                .as_ref()
                .and_then(|device| device.mac_address.as_deref())
                .and_then(crate::state::normalize_wake_mac);
        }
        record.fingerprint = selection.and_then(|entry| entry.fingerprint.clone());
        record
    };
    let connection = connect_selected(state, device_id, options).await?;
    Ok((connection, record))
}

async fn connect_selected(
    state: &AppState,
    device_id: &str,
    options: ConnectOptions,
) -> Result<RemoteConnection> {
    let auth = match options.auth {
        Auth::Password { password } => {
            let password = password.trim().to_owned();
            ensure!(!password.is_empty(), "请输入远端设备的密码");
            ClientAuthCredential::Password(password)
        }
        Auth::Approval => ClientAuthCredential::RequestApproval {
            caller_name: state.caller_name(),
        },
    };
    if let Some(target) = options.direct_target {
        return match target {
            DirectTarget::Socket {
                address,
                link,
                fingerprint,
            } => {
                ensure!(
                    options.bridge_mode == link.mode(),
                    "所选直连方式与目标不匹配"
                );
                connect_direct_serverless(
                    address,
                    link.route(),
                    &state.local_device_id,
                    &auth,
                    Some(decode_pin(&fingerprint)?),
                )
                .await
            }
            DirectTarget::WireGuard {
                address,
                fingerprint,
            } => {
                ensure!(
                    options.bridge_mode == Mode::Wireguard,
                    "直连方式与目标不匹配"
                );
                let tunnel = state.forward_wireguard(address).await?;
                let mut conn = connect_direct_serverless(
                    tunnel.address(),
                    Route::Mesh(MeshKind::WireGuard),
                    &state.local_device_id,
                    &auth,
                    Some(decode_pin(&fingerprint)?),
                )
                .await?;
                conn.retain_transport(tunnel);
                Ok(conn)
            }
            DirectTarget::IrohRoom {
                share_code,
                fingerprint,
            } => {
                ensure!(
                    options.bridge_mode == Mode::IrohP2p,
                    "所选桥接方式与房间不匹配"
                );
                connect_via_iroh_room_pinned(
                    &IrohRoomTicket::parse(&share_code)?,
                    &state.local_device_id,
                    &auth,
                    Some(decode_pin(&fingerprint)?),
                )
                .await
            }
            DirectTarget::PublicRoom {
                share_code,
                bootstrap_peer,
                fingerprint,
            } => {
                ensure!(
                    options.bridge_mode == Mode::EasytierPublicRoom,
                    "所选桥接方式与房间不匹配"
                );
                let spec = PublicRoomSpec::parse(&share_code, None)?;
                let candidates = room_candidates(state, &spec, &bootstrap_peer).await?;
                connect_via_public_room_from_pool(
                    &candidates,
                    &state.local_device_id,
                    &auth,
                    Some(decode_pin(&fingerprint)?),
                )
                .await
            }
        };
    }
    let target_code = format!("{device_id}@{}", options.target_server_url);
    let parsed = parse_target_code(&target_code)?;
    let server = parsed.server_url.context("缺少目标节点地址")?;
    let config = state.config().await;
    let token = options
        .api_token
        .as_deref()
        .or_else(|| node_token(&config, &server));
    let params = BridgeConnectParams {
        http: &state.http,
        server_url: &server,
        client_id: &state.local_device_id,
        target_code: &target_code,
        api_token: token,
        mode: options.bridge_mode.route().context("缺少免服直连目标")?,
        auth,
        target_addrs: options.target_addrs,
    };
    if params.mode != BridgeMode::Auto {
        return connect_with_bridge(params).await;
    }
    let meshes = state.caller_meshes().await;
    connect_with_bridge_and_meshes(params, &meshes).await
}

fn filter_mesh_routes(options: &mut [OptionRow], meshes: &MeshEndpoints) {
    for option in options.iter_mut().filter(|option| option.available) {
        let provider = match option.mode {
            Mode::Tailscale => "tailscale",
            Mode::Zerotier => "zerotier",
            Mode::Netbird => "netbird",
            Mode::Wireguard => "wireguard",
            _ => continue,
        };
        let local = meshes.get(provider);
        option.target_addrs.retain(|target| {
            let source = target.parse::<IpAddr>().ok().and_then(source_ip);
            local.into_iter().flatten().any(|addr| {
                addr.split('/')
                    .next()
                    .and_then(|ip| ip.parse::<IpAddr>().ok())
                    == source
                    && source.is_some()
            })
        });
        if option.target_addrs.is_empty() {
            option.available = false;
            option.reason = Some("目标地址未经过本机的此组网".into());
        }
    }
    if !options
        .iter()
        .any(|option| option.mode != Mode::Auto && option.available)
    {
        if let Some(auto) = options.iter_mut().find(|option| option.mode == Mode::Auto) {
            auto.available = false;
            auto.recommended = false;
            auto.reason = Some("暂无可用连接路径".into());
        }
    }
}

pub fn mesh_endpoints(peers: &[MeshPeer]) -> MeshEndpoints {
    let configured = std::env::var("MIRYN_MESH_ENDPOINTS")
        .ok()
        .and_then(|value| serde_json::from_str::<MeshEndpoints>(&value).ok())
        .unwrap_or_default();
    let mut endpoints = MeshEndpoints::new();
    let lan: HashSet<IpAddr> = miryn_host::lan_discovery::local_lan_ipv4s()
        .into_iter()
        .filter_map(|ip| ip.parse().ok())
        .collect();
    let kinds = [
        (MeshKind::EasyTier, "easytier"),
        (MeshKind::Tailscale, "tailscale"),
        (MeshKind::ZeroTier, "zerotier"),
        (MeshKind::NetBird, "netbird"),
        (MeshKind::WireGuard, "wireguard"),
    ];
    for (kind, name) in kinds {
        let explicit = configured
            .get(name)
            .into_iter()
            .flatten()
            .filter(|value| valid_endpoint(value))
            .cloned();
        let discovered = peers
            .iter()
            .filter(|peer| peer.provider == kind)
            .filter_map(|peer| peer.virtual_ip.split('/').next()?.parse::<IpAddr>().ok())
            .filter_map(source_ip)
            .filter(|ip| !lan.contains(ip))
            .map(|ip| ip.to_string());
        let mut addresses: Vec<_> = explicit.chain(discovered).collect();
        addresses.sort();
        addresses.dedup();
        addresses.truncate(16);
        if !addresses.is_empty() {
            endpoints.insert(name.into(), addresses);
        }
    }
    endpoints
}

fn valid_endpoint(value: &str) -> bool {
    fn parse(value: &str) -> Result<IpAddr> {
        let (ip, prefix) = value
            .split_once('/')
            .map_or((value, None), |(ip, bits)| (ip, Some(bits)));
        let ip: IpAddr = ip.parse()?;
        if let Some(prefix) = prefix {
            let limit = if ip.is_ipv4() { 32 } else { 128 };
            if prefix.parse::<u8>()? > limit {
                bail!("invalid prefix");
            }
        }
        Ok(ip)
    }
    parse(value).is_ok_and(usable_mesh_ip)
}

fn usable_mesh_ip(ip: IpAddr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip.to_canonical(), IpAddr::V4(v4) if matches!(v4.octets(), [198, 18..=19, ..]))
}

fn source_ip(peer: IpAddr) -> Option<IpAddr> {
    let bind = if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(SocketAddr::new(peer, 14435)).ok()?;
    let local = socket.local_addr().ok()?.ip();
    usable_mesh_ip(local).then_some(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iroh_ticket_and_percent_encoded_instant_link() -> Result<()> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let address = serde_json::json!({"endpoint": {
            "id": "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "addrs": [{"Ip":"127.0.0.1:12345"}],
        }});
        let code = format!(
            "MRN-P2P-{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&address)?)
        );
        let mut link = reqwest::Url::parse("miryn://connect")?;
        link.query_pairs_mut()
            .append_pair("target", &code)
            .append_pair("fp", "012345ABCDEF");
        let TargetInput::Iroh(ticket) = parse_target(link.as_str(), None)? else {
            bail!("expected an iroh room");
        };
        assert_eq!(ticket.endpoint.ip_addrs().next().unwrap().port(), 12345);
        assert_eq!(
            unwrap_instant_link(link.as_str())?.1.as_deref(),
            Some("012345abcdef")
        );
        let TargetInput::Room(room) = parse_target(
            "miryn://connect?target=MRN-ROOM-ABC123-ABCD1234%40tcp%3A%2F%2Fnode.test%3A11010",
            None,
        )?
        else {
            bail!("expected an EasyTier room")
        };
        assert_eq!(room.bootstrap_peer(), "tcp://node.test:11010");
        assert!(parse_target("miryn://connect?target=192.168.1.2&fp=xxx", None).is_err());
        Ok(())
    }

    #[test]
    fn rejects_clash_tun_addresses_in_mesh_endpoints() {
        for address in ["198.18.0.1", "198.19.0.1/16", "::ffff:198.19.1.1"] {
            assert!(!valid_endpoint(address));
        }
        for address in ["100.64.0.5", "10.20.0.1/24", "fd00::12"] {
            assert!(valid_endpoint(address));
        }
    }

    #[test]
    fn identifies_lan_mesh_ipv6_rooms_and_qualified_codes() -> Result<()> {
        for (input, expected, expected_port) in [
            ("192.168.1.16:14434", DirectKind::Lan, 14434),
            ("100.64.0.5", DirectKind::VirtualIp, 14435),
            ("[240e::1]:14435", DirectKind::Ipv6, 14435),
            ("fd00::12", DirectKind::Ipv6, 14435),
        ] {
            let TargetInput::Address(address, kind) = parse_target(input, None)? else {
                bail!("expected an IP address");
            };
            assert_eq!(kind, expected);
            assert_eq!(address.port(), expected_port);
        }
        let TargetInput::Room(room) =
            parse_target("mrn-room-abc123-xyz789ab:14434@tcp://192.0.2.5:11010", None)?
        else {
            bail!("expected a room");
        };
        assert_eq!(room.room_id(), "ABC123");
        assert_eq!(room.port(), 14434);
        let TargetInput::Code(code) = parse_target("518204901@192.0.2.5:8787", None)? else {
            bail!("expected a device code");
        };
        assert_eq!(code.device_id, "518204901");
        assert_eq!(code.server_url.as_deref(), Some("http://192.0.2.5:8787"));
        assert!(
            matches!(parse_target("518 204 901", None)?, TargetInput::Code(code) if code.server_url.is_none())
        );
        assert!(parse_target("192.168.1.16:0", None).is_err());
        Ok(())
    }

    #[test]
    fn shares_http_and_https_codes_without_leaking_home_token() -> Result<()> {
        let config = ConnectionConfig {
            server_url: "https://home.example:8787".into(),
            api_token: "home-token".into(),
            ..Default::default()
        };
        for node in ["http://192.0.2.5:8787", "https://node.example/edge"] {
            let code = share_code("518204901", node);
            let parsed = parse_target_code(&code)?;
            assert_eq!(parsed.device_id, "518204901");
            assert_eq!(parsed.server_url.as_deref(), Some(node));
            assert_eq!(node_token(&config, node), None);
        }
        assert_eq!(
            node_token(&config, "https://HOME.example:8787/"),
            Some("home-token")
        );
        assert_eq!(node_token(&config, "http://home.example:8787"), None);
        Ok(())
    }

    #[test]
    fn reads_bridge_credentials_from_desktop_ipc() -> Result<()> {
        let options: ConnectOptions = serde_json::from_value(serde_json::json!({
            "bridgeMode": "easytier_ephemeral",
            "targetServerUrl": "http://192.0.2.5:8787",
            "targetAddrs": [],
            "apiToken": "target-token",
            "authMode": "approval"
        }))?;
        assert!(matches!(
            options.bridge_mode.route(),
            Some(BridgeMode::EasyTierEphemeral)
        ));
        assert!(matches!(options.auth, Auth::Approval));
        assert_eq!(options.api_token.as_deref(), Some("target-token"));

        let options: ConnectOptions = serde_json::from_value(serde_json::json!({
            "bridgeMode": "server_relay",
            "targetServerUrl": "http://192.0.2.5:8787",
            "authMode": "password",
            "password": "A7K9P2"
        }))?;
        assert!(matches!(options.auth, Auth::Password { password } if password == "A7K9P2"));
        assert!(options.target_addrs.is_empty());
        Ok(())
    }
}

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    Extension, Json,
};
use chrono::{DateTime, TimeDelta, Utc};
use miryn_proto::{normalize_device_id, DeviceRecord, DeviceStatus};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, Notify},
    time,
};
use uuid::Uuid;

use crate::http_api::{ApiError, AppState, DeviceSubject, PendingQuery};

const MESHES: [(&str, &str, &str); 5] = [
    (
        "easytier",
        "EasyTier 虚拟网直连",
        "双方未加入同一 EasyTier 网格",
    ),
    (
        "tailscale",
        "Tailscale 虚拟网直连",
        "双方未加入同一 Tailnet",
    ),
    (
        "zerotier",
        "ZeroTier 虚拟网直连",
        "双方未加入同一 ZeroTier 网络",
    ),
    (
        "netbird",
        "NetBird 虚拟网直连",
        "双方未加入同一 NetBird 网络",
    ),
    (
        "wireguard",
        "WireGuard 虚拟网直连",
        "双方未配置可匹配的 WireGuard 端点",
    ),
];

type MeshEndpoints = HashMap<String, Vec<String>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceCapabilities {
    pub device_id: String,
    pub easytier_ready: bool,
    pub mesh_endpoints: MeshEndpoints,
    pub accepts_interactive_approval: bool,
    pub has_temp_password: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PublishCapabilities {
    device_id: String,
    easytier_ready: bool,
    #[serde(default)]
    mesh_endpoints: MeshEndpoints,
    accepts_interactive_approval: bool,
    has_temp_password: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PreflightRequest {
    from_device_id: String,
    to_device_id: String,
    caller_easytier_ready: bool,
    #[serde(default)]
    caller_meshes: MeshEndpoints,
    #[serde(default)]
    caller_lan_ips: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BridgePreflightResponse {
    pub target_online: bool,
    pub target_device: Option<DeviceRecord>,
    pub accepts_interactive_approval: bool,
    pub has_temp_password: bool,
    pub easytier_peer_url: Option<String>,
    pub options: Vec<BridgeOption>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BridgeOption {
    pub mode: String,
    pub label: String,
    pub available: bool,
    pub reason: Option<String>,
    pub recommended: bool,
    pub target_addrs: Vec<String>,
    pub encrypted_tunnel: bool,
}

impl BridgeOption {
    fn new(
        mode: &str,
        label: &str,
        reason: Option<&str>,
        target_addrs: Vec<String>,
        encrypted_tunnel: bool,
    ) -> Self {
        Self {
            mode: mode.into(),
            label: label.into(),
            available: reason.is_none(),
            reason: reason.map(str::to_owned),
            recommended: false,
            target_addrs,
            encrypted_tunnel,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EphemeralMeshInvite {
    pub invite_id: String,
    pub from_device_id: String,
    pub network_name: String,
    pub network_secret: String,
    pub bootstrap_peer: String,
    pub host_virtual_ip: String,
    pub client_virtual_ip: String,
    pub target_quic_port: u16,
    pub expires_at: DateTime<Utc>,
}

#[derive(Deserialize)]
pub(crate) struct InviteRequest {
    from_device_id: String,
    to_device_id: String,
}

#[derive(Clone, Default)]
pub struct BridgeState {
    profiles: Arc<Mutex<HashMap<String, DeviceCapabilities>>>,
    invites: Arc<Mutex<Invites>>,
}

#[derive(Default)]
struct Invites {
    pending: HashMap<String, Vec<EphemeralMeshInvite>>,
    leases: HashMap<u8, DateTime<Utc>>,
    waiters: HashMap<String, Arc<Notify>>,
}

pub(crate) async fn set_capabilities(
    State(state): State<AppState>,
    Path(id): Path<String>,
    subject: Option<Extension<DeviceSubject>>,
    Json(request): Json<PublishCapabilities>,
) -> Result<Json<DeviceCapabilities>, ApiError> {
    let id = normalize_device_id(&id);
    DeviceSubject::check(subject, &id)?;
    if id.len() != 9
        || id != normalize_device_id(&request.device_id)
        || !valid_meshes(&request.mesh_endpoints)
    {
        return Err(ApiError::InvalidCapabilities);
    }
    if state.db.get_device(&id).await?.is_none() {
        return Err(ApiError::DeviceNotFound);
    }
    let profile = DeviceCapabilities {
        device_id: id.clone(),
        easytier_ready: request.easytier_ready,
        mesh_endpoints: request.mesh_endpoints,
        accepts_interactive_approval: request.accepts_interactive_approval,
        has_temp_password: request.has_temp_password,
        updated_at: Utc::now(),
    };
    state
        .bridge
        .profiles
        .lock()
        .await
        .insert(id, profile.clone());
    Ok(Json(profile))
}

pub(crate) async fn get_capabilities(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<DeviceCapabilities>, ApiError> {
    get_profile(&state, &normalize_device_id(&id))
        .await
        .map(Json)
        .ok_or(ApiError::DeviceNotFound)
}

async fn get_profile(state: &AppState, id: &str) -> Option<DeviceCapabilities> {
    state.bridge.profiles.lock().await.get(id).cloned()
}

fn endpoint(text: &str) -> Option<(IpAddr, Option<u8>)> {
    let (addr, prefix) = match text.split_once('/') {
        Some((addr, prefix)) => (addr, Some(prefix.parse::<u8>().ok()?)),
        None => (text, None),
    };
    let ip: IpAddr = addr.parse().ok()?;
    let bits = if ip.is_ipv4() { 32 } else { 128 };
    (!ip.is_unspecified() && !ip.is_multicast() && prefix.is_none_or(|value| value <= bits))
        .then_some((ip, prefix))
}

fn valid_meshes(meshes: &MeshEndpoints) -> bool {
    meshes.iter().all(|(name, addresses)| {
        MESHES.iter().any(|(mesh, _, _)| name == mesh)
            && addresses.len() <= 16
            && addresses.iter().all(|address| endpoint(address).is_some())
    })
}

fn matches_mesh(
    (source, source_bits): (IpAddr, Option<u8>),
    (target, target_bits): (IpAddr, Option<u8>),
) -> bool {
    if source == target {
        return false;
    }
    let (difference, bits) = match (source, target) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(u32::from(a) ^ u32::from(b)), 32),
        (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a) ^ u128::from(b), 128),
        _ => return false,
    };
    [source_bits, target_bits]
        .into_iter()
        .flatten()
        .all(|prefix| prefix == 0 || difference >> (bits - prefix) == 0)
}

fn lan_ipv4(text: &str) -> Option<Ipv4Addr> {
    let (IpAddr::V4(ip), _) = endpoint(text)? else {
        return None;
    };
    (!ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !matches!(ip.octets(), [198, 18..=19, ..]))
    .then_some(ip)
}

fn same_private_range(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    matches!((a.octets(), b.octets()),
        ([10, ..], [10, ..])
        | ([172, 16..=31, ..], [172, 16..=31, ..])
        | ([192, 168, ..], [192, 168, ..]))
}

fn different_lans(sources: &[String], targets: &[String], shared_egress: bool) -> bool {
    let sources: Vec<_> = sources.iter().filter_map(|ip| lan_ipv4(ip)).collect();
    let targets: Vec<_> = targets.iter().filter_map(|ip| lan_ipv4(ip)).collect();
    !sources.is_empty()
        && !targets.is_empty()
        && !sources.iter().any(|source| {
            targets.iter().any(|target| {
                source.octets()[..3] == target.octets()[..3]
                    || (shared_egress && same_private_range(*source, *target))
            })
        })
}

pub(crate) async fn preflight(
    State(state): State<AppState>,
    subject: Option<Extension<DeviceSubject>>,
    remote: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(request): Json<PreflightRequest>,
) -> Result<Json<BridgePreflightResponse>, ApiError> {
    let from = normalize_device_id(&request.from_device_id);
    DeviceSubject::check(subject, &from)?;
    if from.len() != 9 {
        return Err(ApiError::InvalidSource);
    }
    if !valid_meshes(&request.caller_meshes) {
        return Err(ApiError::InvalidCapabilities);
    }
    let to = normalize_device_id(&request.to_device_id);
    let target = state.db.get_device(&to).await?;
    let profile = get_profile(&state, &to).await;
    let online = target
        .as_ref()
        .is_some_and(|device| device.status == DeviceStatus::Online);
    let quic_ready = target.as_ref().is_some_and(|device| device.quic_port != 0);
    let offline = (!online).then_some("目标设备离线或不存在");
    let no_quic = (!quic_ready).then_some("对端没有公布 QUIC 端口");
    let lan_addrs = target
        .as_ref()
        .into_iter()
        .flat_map(|device| &device.lan_ips)
        .filter_map(|addr| endpoint(addr).map(|(ip, _)| ip.to_string()))
        .collect::<Vec<_>>();
    let shared_egress =
        remote
            .zip(target.as_ref())
            .is_some_and(|(Extension(ConnectInfo(caller)), target)| {
                let IpAddr::V4(caller) = caller.ip().to_canonical() else {
                    return false;
                };
                !caller.is_private()
                    && lan_ipv4(&caller.to_string()).is_some()
                    && target
                        .public_addr
                        .as_deref()
                        .and_then(|addr| addr.parse::<SocketAddr>().ok())
                        .is_some_and(|addr| addr.ip().to_canonical() == IpAddr::V4(caller))
            });
    let different_lan = different_lans(&request.caller_lan_ips, &lan_addrs, shared_egress);
    let peer = state.config.easytier_peer.clone();
    let mut options = vec![
        BridgeOption::new(
            "lan_direct",
            "局域网直连",
            offline
                .or(no_quic)
                .or(lan_addrs.is_empty().then_some("对端没有公布局域网地址"))
                .or(different_lan.then_some("双方不在同一局域网网段")),
            lan_addrs,
            false,
        ),
        BridgeOption::new(
            "easytier_ephemeral",
            "EasyTier 免驱临时桥接",
            offline
                .or(no_quic)
                .or(peer.is_none().then_some("服务端未配置 MIRYN_EASYTIER_PEER"))
                .or((!request.caller_easytier_ready)
                    .then_some("本机未检测到支持桥接的 easytier-core"))
                .or((!profile.as_ref().is_some_and(|item| item.easytier_ready))
                    .then_some("对端未检测到支持桥接的 easytier-core")),
            vec![],
            true,
        ),
    ];
    for (mode, label, reason) in MESHES.into_iter().skip(1) {
        let sources = request
            .caller_meshes
            .get(mode)
            .into_iter()
            .flatten()
            .filter_map(|addr| endpoint(addr));
        let targets = profile
            .as_ref()
            .and_then(|item| item.mesh_endpoints.get(mode));
        let mut addrs = targets
            .into_iter()
            .flatten()
            .filter_map(|addr| endpoint(addr))
            .filter(|target| sources.clone().any(|source| matches_mesh(source, *target)))
            .map(|(ip, _)| ip.to_string())
            .collect::<Vec<_>>();
        addrs.sort();
        addrs.dedup();
        options.push(BridgeOption::new(
            mode,
            label,
            offline.or(no_quic).or(addrs.is_empty().then_some(reason)),
            addrs,
            true,
        ));
    }
    options.push(BridgeOption::new(
        "server_relay",
        "公网 QUIC 中继",
        offline.or(state
            .config
            .public_quic_addr
            .is_empty()
            .then_some("服务端未配置 QUIC 中继")),
        vec![],
        false,
    ));
    let reason = (!options.iter().any(|item| item.available)).then_some("暂无可用连接路径");
    let mut auto = BridgeOption::new("auto", "智能自动优选", reason, vec![], false);
    auto.recommended = auto.available;
    options.insert(0, auto);
    Ok(Json(BridgePreflightResponse {
        target_online: online,
        target_device: target,
        accepts_interactive_approval: profile
            .as_ref()
            .is_some_and(|item| item.accepts_interactive_approval),
        has_temp_password: profile.is_some_and(|item| item.has_temp_password),
        easytier_peer_url: peer,
        options,
    }))
}

pub(crate) async fn invite(
    State(state): State<AppState>,
    subject: Option<Extension<DeviceSubject>>,
    Json(request): Json<InviteRequest>,
) -> Result<Json<EphemeralMeshInvite>, ApiError> {
    let from = normalize_device_id(&request.from_device_id);
    DeviceSubject::check(subject, &from)?;
    if from.len() != 9 {
        return Err(ApiError::InvalidSource);
    }
    let to = normalize_device_id(&request.to_device_id);
    if from == to {
        return Err(ApiError::InvalidSource);
    }
    let peer = state
        .config
        .easytier_peer
        .as_ref()
        .ok_or(ApiError::BridgeUnavailable(
            "服务端未配置 MIRYN_EASYTIER_PEER",
        ))?;
    let target = state
        .db
        .get_device(&to)
        .await?
        .ok_or(ApiError::DeviceNotFound)?;
    if target.status != DeviceStatus::Online || target.quic_port == 0 {
        return Err(ApiError::BridgeUnavailable("目标设备没有可用的 QUIC 端口"));
    }
    if !get_profile(&state, &to)
        .await
        .is_some_and(|profile| profile.easytier_ready)
    {
        return Err(ApiError::BridgeUnavailable(
            "对端未检测到支持桥接的 easytier-core",
        ));
    }
    let now = Utc::now();
    let expires_at = now + TimeDelta::seconds(120);
    let invite_id = Uuid::new_v4();
    let random = Uuid::new_v4().simple().to_string();
    let mut queue = state.bridge.invites.lock().await;
    queue.leases.retain(|_, expires| *expires > now);
    queue.pending.retain(|_, items| {
        items.retain(|item| item.expires_at > now);
        !items.is_empty()
    });
    if queue.pending.get(&to).is_some_and(|items| items.len() >= 8) {
        return Err(ApiError::BridgeUnavailable(
            "目标设备的 EasyTier 邀请队列已满",
        ));
    }
    let start = u16::from(invite_id.as_bytes()[0]);
    let octet = (0..254)
        .map(|offset| ((start + offset) % 254 + 1) as u8)
        .find(|value| !queue.leases.contains_key(value))
        .ok_or(ApiError::BridgeUnavailable("EasyTier 临时地址池已满"))?;
    let invite = EphemeralMeshInvite {
        invite_id: invite_id.to_string(),
        from_device_id: from,
        network_name: format!("miryn-b-{}", &invite_id.simple().to_string()[..8]),
        network_secret: random[..24].into(),
        bootstrap_peer: peer.clone(),
        host_virtual_ip: format!("10.199.{octet}.1"),
        client_virtual_ip: format!("10.199.{octet}.2"),
        target_quic_port: target.quic_port,
        expires_at,
    };
    queue.leases.insert(octet, expires_at);
    queue
        .pending
        .entry(to.clone())
        .or_default()
        .push(invite.clone());
    if let Some(notify) = queue.waiters.get(&to) {
        notify.notify_waiters();
    }
    Ok(Json(invite))
}

pub(crate) async fn pending(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<PendingQuery>,
    subject: Option<Extension<DeviceSubject>>,
) -> Result<Json<Vec<EphemeralMeshInvite>>, ApiError> {
    let id = normalize_device_id(&id);
    if subject.is_none() {
        return Err(ApiError::DeviceTokenRequired);
    }
    DeviceSubject::check(subject, &id)?;
    let wait = Duration::from_millis(query.wait_ms.unwrap_or(0).min(30_000));
    let deadline = time::Instant::now() + wait;
    let notify = {
        let mut queue = state.bridge.invites.lock().await;
        queue
            .waiters
            .retain(|_, notifier| Arc::strong_count(notifier) > 1);
        queue.waiters.entry(id.clone()).or_default().clone()
    };
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let mut items = state
            .bridge
            .invites
            .lock()
            .await
            .pending
            .remove(&id)
            .unwrap_or_default();
        let now = Utc::now();
        items.retain(|item| item.expires_at > now);
        if !items.is_empty() || time::Instant::now() >= deadline {
            return Ok(Json(items));
        }
        let _ = time::timeout_at(deadline, notified).await;
    }
}

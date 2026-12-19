use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::mesh_wizard::{self, MeshSnapshot};
#[cfg(not(target_os = "android"))]
use crate::single_instance::Instance;
use crate::{
    approval::Approvals, bridge::RecentPreflights, client_lock::ClientLock, tunnel::TunnelManager,
};
use anyhow::{ensure, Context, Result};
use miryn_host::{
    auth::{AuthPolicy, DirectPeerInfo, HostAuthState},
    config::{with_api_token, CaptureConfig, HostConfig, MeshEndpoints},
    connection::{connect_remote_with_token, RemoteConnection},
    easytier_bridge::{
        bridge_binary, discover_and_probe_easytier_nodes, find_easytier_binary,
        resolve_easytier_pool, validate_pool_peer, validate_pool_url, DiscoveryReport,
        PublicEasyTierRoomGuard, PublicRoomSpec, DEFAULT_DESKTOP_QUIC_PORT,
    },
    iroh_bridge::IrohRoomHost,
    lan_discovery::{
        discover_lan_peers, discover_subnet_peers, local_lan_ipv4s, probe_discovery_ips,
        usable_discovery_ip, LanDiscoveredPeer,
    },
    session::{Host, RemoteInputDiagnosticsSnapshot, RemoteSessionLockStatus},
};
#[cfg(not(target_os = "android"))]
use miryn_host::session::RemoteSessionLockMode;
use miryn_media::{
    capture::mock::MockCapturer,
    encoder::MockEncoder,
    wol::{format_mac_address, parse_broadcast_address, parse_mac_address},
    MediaEngine,
};
use miryn_mesh::{
    wireguard::parse_wg_conf,
    wireguard_udp::{WireGuardUdp, WireGuardUdpForward},
    MeshManager, WireGuardProvider,
};
use miryn_proto::{
    format_device_id, DeviceRecord, DeviceStatus, LinkQuality, MeshKind, MeshPeer, PlatformKind,
    ServerNodeInfo, SshTunnelMessage,
};
use miryn_ssh::PtySession;
use miryn_transport::quic::ServerIdentity;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{mpsc, watch, Mutex, RwLock};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiDevice {
    pub id: String,
    pub name: String,
    pub os: String,
    pub os_type: &'static str,
    pub status: &'static str,
    pub code: String,
    pub route: String,
    pub route_kind: &'static str,
    pub latency: String,
    pub fps: String,
    pub spec: String,
    pub has_desktop: bool,
    pub has_ssh: bool,
    pub source: &'static str,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_ips: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_port: Option<u16>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedDeviceRecord {
    pub id: String,
    pub name: String,
    pub os: String,
    pub os_type: String,
    pub target_input: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_targets: Vec<String>,
    pub last_route_label: String,
    pub last_bridge_mode: String,
    pub fingerprint: Option<String>,
    pub has_desktop: bool,
    pub has_ssh: bool,
    pub last_connected_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wol_broadcast: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wol_override: bool,
}

impl SavedDeviceRecord {
    pub(crate) fn new(
        id: &str,
        device: Option<&UiDevice>,
        target_input: String,
        mode: &str,
    ) -> Self {
        Self {
            id: id.into(),
            name: device.map_or_else(|| id.into(), |device| device.name.clone()),
            os: device.map_or_else(String::new, |device| device.os.clone()),
            os_type: device.map_or_else(String::new, |device| device.os_type.into()),
            target_input,
            fallback_targets: Vec::new(),
            last_route_label: String::new(),
            last_bridge_mode: mode.into(),
            fingerprint: None,
            has_desktop: device.is_some_and(|device| device.has_desktop),
            has_ssh: device.is_some_and(|device| device.has_ssh),
            last_connected_at: 0,
            mac_address: device
                .and_then(|device| device.mac_address.as_deref())
                .and_then(normalize_wake_mac),
            wol_broadcast: None,
            wol_override: false,
        }
    }

    fn remember_wol(&mut self, previous: &Self) {
        if previous.wol_override || self.mac_address.is_none() {
            self.mac_address.clone_from(&previous.mac_address);
        }
        self.wol_broadcast.clone_from(&previous.wol_broadcast);
        self.wol_override = previous.wol_override;
    }

    fn learn_lan_mac(&mut self, peer: &LanDiscoveredPeer) -> bool {
        if self.wol_override
            || self.mac_address.is_some()
            || self
                .fingerprint
                .as_ref()
                .is_some_and(|pin| !pin.eq_ignore_ascii_case(&peer.info.cert_sha256))
        {
            return false;
        }
        self.mac_address.clone_from(&peer.mac_address);
        self.mac_address.is_some()
    }

    fn remember_previous_targets(&mut self, previous: &Self) {
        let mut seen = HashSet::from([self.target_input.as_str()]);
        self.fallback_targets = std::iter::once(&previous.target_input)
            .chain(&previous.fallback_targets)
            .filter(|target| seen.insert(target.as_str()))
            .take(6)
            .cloned()
            .collect();
    }

    fn learn_mesh_targets(&mut self, peers: &[LanDiscoveredPeer]) -> bool {
        let Some(pin) = &self.fingerprint else {
            return false;
        };
        let mut seen = HashSet::from([self.target_input.clone()]);
        let targets: Vec<_> = peers
            .iter()
            .filter(|peer| {
                peer.info.device_id == self.id && pin.eq_ignore_ascii_case(&peer.info.cert_sha256)
            })
            .map(|peer| peer.address().to_string())
            .chain(self.fallback_targets.iter().cloned())
            .filter(|target| seen.insert(target.clone()))
            .take(6)
            .collect();
        if targets == self.fallback_targets {
            return false;
        }
        self.fallback_targets = targets;
        true
    }
}

pub(crate) fn normalize_wake_mac(mac: &str) -> Option<String> {
    parse_mac_address(mac)
        .ok()
        .filter(|mac| *mac != [0; 6] && mac[0] & 1 == 0)
        .map(format_mac_address)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Prefs {
    pub hwcodec: bool,
    pub yuv444: bool,
    pub vdd: bool,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedEcoSwitches {
    tailscale: bool,
    zerotier: bool,
    netbird: bool,
    wireguard: bool,
}

impl SavedEcoSwitches {
    pub(crate) fn enabled(self, kind: MeshKind) -> bool {
        match kind {
            MeshKind::Tailscale => self.tailscale,
            MeshKind::ZeroTier => self.zerotier,
            MeshKind::NetBird => self.netbird,
            MeshKind::WireGuard => self.wireguard,
            MeshKind::EasyTier => true,
        }
    }

    fn apply_to(self, mesh: &mut MeshManager) {
        for (kind, enabled) in [
            (MeshKind::Tailscale, self.tailscale),
            (MeshKind::ZeroTier, self.zerotier),
            (MeshKind::NetBird, self.netbird),
            (MeshKind::WireGuard, self.wireguard),
        ] {
            mesh.set_provider_enabled(kind, enabled);
        }
    }

    fn set(&mut self, kind: MeshKind, enabled: bool) -> Result<()> {
        *match kind {
            MeshKind::Tailscale => &mut self.tailscale,
            MeshKind::ZeroTier => &mut self.zerotier,
            MeshKind::NetBird => &mut self.netbird,
            MeshKind::WireGuard => &mut self.wireguard,
            _ => anyhow::bail!("未知组网提供方"),
        } = enabled;
        Ok(())
    }
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            hwcodec: true,
            yuv444: true,
            vdd: true,
        }
    }
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshStatus {
    pub easytier_available: bool,
    pub easytier_binary_found: bool,
    pub mtu: u16,
    pub nat_type: &'static str,
    pub wireguard_configured: bool,
    pub peer_count: usize,
    pub external_peer_count: usize,
    pub rtt_ms: Option<u32>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInfo {
    pub info: ServerNodeInfo,
    pub rtt_ms: u128,
}

#[derive(Clone)]
pub enum PtyHandle {
    Local(Arc<Mutex<PtySession>>),
    Remote {
        queue: mpsc::Sender<SshTunnelMessage>,
        connection: RemoteConnection,
        opened: Instant,
    },
}

pub struct DesktopSession {
    pub mock: bool,
    pub width: u32,
    pub height: u32,
    pub frame: Vec<u8>,
    pub last_frame: Option<Instant>,
    pub(crate) channels: crate::remote::FrameChannels,
}

pub enum ActiveDesktop {
    Local(DesktopSession),
    Remote(crate::remote::RemoteDesktop),
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileTransferDirInfo {
    pub dir: String,
    pub is_default: bool,
    pub default_dir: String,
    #[cfg(target_os = "android")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<FileTransferDirPreset>,
}

#[cfg(target_os = "android")]
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileTransferDirPreset {
    label: &'static str,
    dir: String,
    is_default: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ConnectionConfig {
    pub server_url: String,
    pub access_key: String,
    pub api_token: String,
    pub host_enabled: bool,
    pub lock_on_connect: bool,
    pub wireguard_conf: Option<String>,
    #[serde(default)]
    pub public_room_peer: Option<String>,
    #[serde(default)]
    pub last_room_engine: Option<String>,
    #[serde(default)]
    pub auto_restore_room: bool,
    #[serde(default)]
    pub file_transfer_dir: Option<String>,
    pub easytier_node_pool: Vec<String>,
    pub easytier_pool_url: Option<String>,
    #[serde(default)]
    pub prefs: Prefs,
    #[serde(default)]
    pub eco_switches: SavedEcoSwitches,
    pub eco_manual: SavedEcoSwitches,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            server_url: String::new(),
            access_key: String::new(),
            api_token: String::new(),
            host_enabled: true,
            lock_on_connect: false,
            wireguard_conf: None,
            public_room_peer: None,
            last_room_engine: None,
            auto_restore_room: false,
            file_transfer_dir: None,
            easytier_node_pool: Vec::new(),
            easytier_pool_url: None,
            prefs: Prefs::default(),
            eco_switches: SavedEcoSwitches::default(),
            eco_manual: SavedEcoSwitches::default(),
        }
    }
}

#[cfg(test)]
#[test]
fn default_host_mode_preserves_saved_opt_out() -> Result<()> {
    let new_config: ConnectionConfig = serde_json::from_str("{}")?;
    let saved_config: ConnectionConfig =
        serde_json::from_str(r#"{"host_enabled":false,"lock_on_connect":true}"#)?;
    assert!(new_config.host_enabled);
    assert!(!new_config.lock_on_connect);
    assert!(!saved_config.host_enabled);
    assert!(saved_config.lock_on_connect);
    Ok(())
}

#[cfg(test)]
#[test]
fn restored_preferences_and_mesh_switches_preserve_saved_choices() -> Result<()> {
    let old: ConnectionConfig = serde_json::from_str(r#"{"host_enabled":false}"#)?;
    assert!(old.prefs.hwcodec);
    assert!(!old.eco_switches.tailscale);
    let saved: ConnectionConfig = serde_json::from_str(
        r#"{"prefs":{"hwcodec":false},"eco_switches":{"tailscale":true,"wireguard":false}}"#,
    )?;
    let restored: ConnectionConfig = serde_json::from_slice(&serde_json::to_vec(&saved)?)?;
    let mut mesh = MeshManager::default();
    restored.eco_switches.apply_to(&mut mesh);
    let enabled: HashSet<_> = mesh
        .enabled_providers()
        .iter()
        .map(|provider| provider.kind())
        .collect();
    assert_eq!(
        enabled,
        HashSet::from([MeshKind::EasyTier, MeshKind::Tailscale])
    );
    assert!(!restored.prefs.hwcodec);
    assert!(restored.prefs.yuv444);
    Ok(())
}

#[cfg(test)]
#[test]
fn older_configs_do_not_auto_restore_rooms() -> Result<()> {
    let old: ConnectionConfig = serde_json::from_str(r#"{"last_room_engine":"iroh"}"#)?;
    assert!(!old.auto_restore_room);
    assert_eq!(RoomMode::saved(&old), RoomMode::Iroh);
    Ok(())
}

struct EmbeddedHost {
    port: u16,
    host: Host,
    task: tauri::async_runtime::JoinHandle<()>,
    lock_watcher: tauri::async_runtime::JoinHandle<()>,
}

const LAN_PEER_TTL: Duration = Duration::from_secs(25);
#[cfg(target_os = "android")]
const ZEROTIER_UNICAST_INTERVAL: Duration = Duration::from_secs(45);

struct CachedLanPeer {
    peer: LanDiscoveredPeer,
    seen_at: Instant,
}

type MeshDiscovery = (MeshKind, LanDiscoveredPeer);
type MeshCache = HashMap<(String, MeshKind, SocketAddr), CachedLanPeer>;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicRoomState {
    share_code: String,
    room_id: String,
    port: u16,
    bootstrap_peer: String,
    engine: &'static str,
    engine_label: &'static str,
    instant_link: String,
    peer_label: String,
    rtt_ms: Option<u32>,
    fallback_used: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomMode {
    Auto,
    Easytier,
    Iroh,
    IrohEphemeral,
}

impl RoomMode {
    fn saved(config: &ConnectionConfig) -> Self {
        match config.last_room_engine.as_deref() {
            Some("iroh") => Self::Iroh,
            Some("easytier") => Self::Easytier,
            _ => Self::Auto,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Easytier => "easytier",
            Self::Iroh => "iroh",
            Self::IrohEphemeral => "iroh_ephemeral",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct EasyTierRoomCredentials {
    room_id: String,
    secret: String,
    #[serde(default)]
    share_peer: Option<String>,
}

impl EasyTierRoomCredentials {
    fn generate() -> Self {
        let (room_id, secret) = PublicRoomSpec::generate_credentials();
        Self {
            room_id,
            secret,
            share_peer: None,
        }
    }

    fn spec(&self, port: u16, peer: Option<&str>) -> Result<PublicRoomSpec> {
        PublicRoomSpec::from_credentials(&self.room_id, &self.secret, port, peer)
    }
}

enum RoomEngine {
    Easytier(Box<PublicEasyTierRoomGuard>),
    Iroh(IrohRoomHost),
}

struct ActiveServerlessRoom {
    state: PublicRoomState,
    engine: RoomEngine,
    mode: RoomMode,
    disconnected_since: Option<Instant>,
}

struct RoomStart<'a> {
    mode: RoomMode,
    saved_mode: RoomMode,
    rotate: bool,
    preferred: Option<&'a str>,
    explicit: Option<&'a str>,
    override_pool: Option<&'a [String]>,
    exclude: Option<&'a str>,
}

#[derive(Default)]
struct RestoreRetry {
    failures: u32,
    next: Option<Instant>,
}

impl RestoreRetry {
    fn ready(&self) -> bool {
        self.next.is_none_or(|next| Instant::now() >= next)
    }

    fn update(&mut self, result: Result<()>, channel: &str) {
        if let Err(error) = result {
            let seconds = 20 * (1 << self.failures.min(4));
            self.failures = self.failures.saturating_add(1);
            self.next = Some(Instant::now() + Duration::from_secs(seconds));
            tracing::debug!(%error, channel, seconds, "external channel recovery will retry");
        } else {
            *self = Self::default();
        }
    }
}

impl RoomEngine {
    fn is_running(&mut self) -> bool {
        match self {
            Self::Easytier(guard) => guard.is_running(),
            Self::Iroh(guard) => guard.is_running(),
        }
    }

    fn is_online(&self) -> bool {
        match self {
            Self::Easytier(guard) => guard.is_connected(),
            Self::Iroh(guard) => guard.is_online(),
        }
    }

    async fn shutdown(&mut self) {
        match self {
            Self::Easytier(guard) => guard.shutdown().await,
            Self::Iroh(guard) => guard.shutdown().await,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolPeerProbe {
    peer: String,
    available: bool,
    rtt_ms: Option<u32>,
}

impl Drop for EmbeddedHost {
    fn drop(&mut self) {
        self.task.abort();
        self.lock_watcher.abort();
    }
}

pub struct AppState {
    pub local_device_id: String,
    pub platform: PlatformKind,
    pub mesh_manager: Arc<Mutex<MeshManager>>,
    pub media_engine: Arc<Mutex<MediaEngine>>,
    pub devices: Arc<Mutex<Vec<UiDevice>>>,
    pub(crate) recent_preflights: Mutex<RecentPreflights>,
    saved_devices: Mutex<Vec<SavedDeviceRecord>>,
    pub pty_sessions: Arc<Mutex<HashMap<String, PtyHandle>>>,
    pub desktop: Mutex<Option<ActiveDesktop>>,
    pub desktop_window_session: Mutex<Option<serde_json::Value>>,
    pub(crate) system_locked: std::sync::atomic::AtomicBool,
    pub(crate) client_lock: ClientLock,
    pub(crate) lock_transition: Mutex<()>,
    pub(crate) tunnels: Mutex<TunnelManager>,
    pub local_capture: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    pub mesh_status: Mutex<MeshStatus>,
    pub node_info: Mutex<Option<NodeInfo>>,
    pub approvals: Approvals,
    config: Mutex<ConnectionConfig>,
    host: Mutex<Option<EmbeddedHost>>,
    wireguard: Mutex<Option<WireGuardUdp>>,
    lan_peers: Arc<Mutex<HashMap<String, CachedLanPeer>>>,
    mesh_peers: Mutex<MeshCache>,
    mesh_health: Mutex<MeshSnapshot>,
    #[cfg(target_os = "android")]
    last_zerotier_fallback:
        Mutex<Option<(Vec<miryn_host::lan_discovery::DiscoverySubnet>, Instant)>>,
    public_room: Mutex<Option<ActiveServerlessRoom>>,
    data_dir: PathBuf,
    pub(crate) http: reqwest::Client,
    app: AppHandle,
    local_device: UiDevice,
    refresh: Mutex<()>,
    shutting_down: watch::Sender<bool>,
    #[cfg(not(target_os = "android"))]
    instance: std::sync::Mutex<Option<Instance>>,
}

impl AppState {
    pub fn new(
        data_dir: &Path,
        app: AppHandle,
        #[cfg(not(target_os = "android"))] instance: Instance,
    ) -> Result<Self> {
        let local_device_id = load_device_id(data_dir)?;
        let platform = miryn_media::detect_platform();
        let mut config = load_connection_config(data_dir)?;
        let saved_devices = load_saved_devices(data_dir).unwrap_or_else(|error| {
            tracing::warn!(%error, "could not restore saved devices");
            Vec::new()
        });
        if let Ok(url) = std::env::var("MIRYN_SERVER_URL") {
            config.server_url = url.trim().trim_end_matches('/').into();
        }
        if let Ok(key) = std::env::var("MIRYN_ACCESS_KEY") {
            config.access_key = key;
        }
        if let Ok(token) = std::env::var("MIRYN_API_TOKEN") {
            config.api_token = token;
        }
        let mut mesh = MeshManager::default();
        config.eco_switches.apply_to(&mut mesh);
        #[cfg(target_os = "android")]
        mesh.set_provider_enabled(MeshKind::EasyTier, false);
        if let Some(name) = config
            .wireguard_conf
            .as_deref()
            .filter(|name| *name == "wireguard.conf")
        {
            match std::fs::read_to_string(data_dir.join(name))
                .map_err(anyhow::Error::from)
                .and_then(|text| parse_wg_conf(&text))
            {
                Ok(wg) => {
                    mesh.set_provider(Arc::new(WireGuardProvider::new(wg)));
                }
                Err(error) => {
                    tracing::warn!(%error, "could not restore WireGuard profile");
                    config.wireguard_conf = None;
                }
            }
        }
        let local_device = UiDevice {
            id: local_device_id.clone(),
            name: detect_local_device_name(),
            os: if cfg!(target_os = "android") {
                "Android"
            } else {
                platform.display_os()
            }
            .into(),
            os_type: os_type(platform),
            status: "online",
            code: format_device_id(&local_device_id),
            route: "本机".into(),
            route_kind: "p2p",
            latency: String::new(),
            fps: "—".into(),
            spec: if cfg!(target_os = "android") {
                "MediaProjection"
            } else {
                platform_spec(platform)
            }
            .into(),
            has_desktop: !cfg!(target_os = "android") && platform.supports_gui(),
            has_ssh: !cfg!(target_os = "android"),
            source: "local",
            mac_address: None,
            lan_ips: Vec::new(),
            quic_port: None,
        };
        Ok(Self {
            local_device_id,
            platform,
            mesh_manager: Arc::new(Mutex::new(mesh)),
            media_engine: Arc::new(Mutex::new(MediaEngine::new(
                Box::new(MockCapturer::new(320, 180)),
                Box::new(MockEncoder::new()),
            ))),
            devices: Arc::new(Mutex::new(vec![local_device.clone()])),
            recent_preflights: Mutex::default(),
            saved_devices: Mutex::new(saved_devices),
            pty_sessions: Arc::new(Mutex::new(HashMap::new())),
            desktop: Mutex::new(None),
            desktop_window_session: Mutex::new(None),
            system_locked: Default::default(),
            client_lock: ClientLock::load(data_dir)?,
            lock_transition: Mutex::new(()),
            tunnels: Mutex::new(TunnelManager::default()),
            local_capture: Mutex::new(None),
            mesh_status: Mutex::new(MeshStatus::default()),
            node_info: Mutex::new(None),
            refresh: Mutex::new(()),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?,
            approvals: Approvals::default(),
            app,
            config: Mutex::new(config),
            host: Mutex::new(None),
            wireguard: Mutex::new(None),
            lan_peers: Arc::default(),
            mesh_peers: Mutex::default(),
            mesh_health: Mutex::default(),
            #[cfg(target_os = "android")]
            last_zerotier_fallback: Mutex::default(),
            public_room: Mutex::new(None),
            data_dir: data_dir.into(),
            local_device,
            shutting_down: watch::Sender::new(false),
            #[cfg(not(target_os = "android"))]
            instance: std::sync::Mutex::new(Some(instance)),
        })
    }

    pub fn begin_shutdown(&self) -> bool {
        self.shutting_down.send_if_modified(|shutting_down| {
            if *shutting_down {
                return false;
            }
            *shutting_down = true;
            true
        })
    }

    pub async fn until_shutdown<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        let mut shutdown = self.shutting_down.subscribe();
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|closing| *closing) => anyhow::bail!("Miryn 正在退出"),
            result = operation => result,
        }
    }

    pub async fn shutdown(&self) {
        self.begin_shutdown();
        self.tunnels.lock().await.shutdown().await;
        let desktop = async {
            if let Some(task) = self.local_capture.lock().await.take() {
                task.abort();
            }
            let active = self.desktop.lock().await.take();
            if let Some(ActiveDesktop::Remote(remote)) = active {
                let connection = remote.connection.clone();
                drop(remote);
                connection.wait_for_bridge_shutdown().await;
            }
        };
        let ptys = async {
            let sessions = std::mem::take(&mut *self.pty_sessions.lock().await);
            let mut tasks = tokio::task::JoinSet::new();
            for session in sessions.into_values() {
                tasks.spawn(async move {
                    match session {
                        PtyHandle::Local(pty) => pty.lock().await.terminate(),
                        PtyHandle::Remote { connection, .. } => {
                            connection.close();
                            connection.wait_for_bridge_shutdown().await;
                        }
                    }
                });
            }
            while tasks.join_next().await.is_some() {}
        };
        let host = async {
            #[cfg(windows)]
            if crate::service_status::is_control_ready().await {
                let _ = crate::service_status::set_gui_attached(false).await;
            }
            if let Some(mut host) = self.host.lock().await.take() {
                host.task.abort();
                let _ = (&mut host.task).await;
            }
        };
        let mesh = async {
            let manager = self.mesh_manager.lock().await.clone();
            if let Err(error) = manager.stop_sidecar().await {
                tracing::warn!(%error, "could not stop EasyTier sidecar");
            }
        };
        tokio::join!(self.close_public_room(), desktop, ptys, host, mesh);
        self.wireguard.lock().await.take();
        #[cfg(not(target_os = "android"))]
        self.release_instance();
    }

    pub(crate) async fn is_locked(&self) -> bool {
        self.system_locked.load(std::sync::atomic::Ordering::Acquire)
            || miryn_media::desktop_state::is_desktop_locked()
            || self.client_lock.is_locked().await
    }

    pub(crate) async fn tunnel_connection(&self) -> Result<RemoteConnection> {
        if let Some(ActiveDesktop::Remote(remote)) = self.desktop.lock().await.as_ref() {
            if remote.is_active() && remote.connection.connection.close_reason().is_none() {
                return Ok(remote.connection.clone());
            }
        }
        self.pty_sessions
            .lock()
            .await
            .values()
            .filter_map(|session| match session {
                PtyHandle::Remote {
                    connection, opened, ..
                } if connection.connection.close_reason().is_none() => Some((opened, connection)),
                _ => None,
            })
            .max_by_key(|(opened, _)| *opened)
            .map(|(_, connection)| connection.clone())
            .context("请先建立远端桌面或 SSH 会话")
    }

    #[cfg(not(target_os = "android"))]
    pub fn release_instance(&self) {
        self.instance
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
    }

    pub async fn config(&self) -> ConnectionConfig {
        self.config.lock().await.clone()
    }

    pub async fn host_port(&self) -> Option<u16> {
        if let Some(port) = self
            .host
            .lock()
            .await
            .as_ref()
            .filter(|host| !host.task.inner().is_finished())
            .map(|host| host.port)
        {
            return Some(port);
        }
        #[cfg(windows)]
        if let Some(status) = crate::service_status::get_status().await {
            if status.host_running {
                return status.quic_port;
            }
        }
        None
    }

    pub async fn host_auth(&self) -> Option<Arc<RwLock<HostAuthState>>> {
        self.host
            .lock()
            .await
            .as_ref()
            .filter(|host| !host.task.inner().is_finished())
            .map(|host| host.host.auth_state())
    }

    pub async fn host_temp_password(&self) -> String {
        if let Some(auth) = self.host_auth().await {
            return auth.read().await.temp_password.clone();
        }
        #[cfg(windows)]
        if let Some(status) = crate::service_status::get_status().await {
            if status.host_running {
                return status.temp_password;
            }
        }
        String::new()
    }

    pub async fn host_certificate_sha256(&self) -> Option<String> {
        if let Some(cert) = self
            .host
            .lock()
            .await
            .as_ref()
            .filter(|host| !host.task.inner().is_finished())
            .map(|host| host.host.certificate_sha256().to_owned())
        {
            return Some(cert);
        }
        #[cfg(windows)]
        if let Some(status) = crate::service_status::get_status().await {
            if status.host_running {
                return status.cert_sha256;
            }
        }
        None
    }

    pub async fn refresh_temp_password(&self) -> Result<String> {
        let running = self.host.lock().await;
        if let Some(host) = running
            .as_ref()
            .filter(|host| !host.task.inner().is_finished())
        {
            return Ok(host.host.auth_state().write().await.refresh_temp_password());
        }
        drop(running);
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            return crate::service_status::refresh_temp_password().await;
        }
        anyhow::bail!("被控服务尚未启动")
    }

    #[cfg(windows)]
    fn build_service_host_config(
        &self,
        config: &ConnectionConfig,
    ) -> miryn_host::service_ipc::ServiceHostConfig {
        miryn_host::service_ipc::ServiceHostConfig {
            device_id: self.local_device_id.clone(),
            device_name: self.local_device.name.clone(),
            server_url: config.server_url.clone(),
            api_token: config.api_token.clone(),
            access_key: config.access_key.clone(),
            host_enabled: config.host_enabled,
            lock_on_connect: config.lock_on_connect,
            recv_dir: Some(
                self.resolve_file_transfer_dir(config)
                    .to_string_lossy()
                    .into_owned(),
            ),
        }
    }

    #[cfg(windows)]
    fn load_or_create_host_identity_json(&self) -> Result<String> {
        let identity = load_or_create_private(
            &self.data_dir.join("host-identity.json"),
            ServerIdentity::generate,
        )?;
        Ok(serde_json::to_string(&identity)?)
    }

    #[cfg(windows)]
    async fn sync_service_host(&self, config: &ConnectionConfig) -> Result<Option<u16>> {
        let svc_cfg = self.build_service_host_config(config);
        let identity_json = self.load_or_create_host_identity_json().ok();
        let status = crate::service_status::sync_config(svc_cfg, identity_json).await?;
        let _ = crate::service_status::set_gui_attached(true).await;
        Ok(status.host_running.then_some(status.quic_port).flatten())
    }

    #[cfg(windows)]
    pub async fn watch_service_approvals(&self) {
        let mut tick = tokio::time::interval(Duration::from_millis(800));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut announced: HashSet<String> = HashSet::new();
        let mut attached = false;
        let _: Result<()> = self
            .until_shutdown(async {
                loop {
                    tick.tick().await;
                    if !crate::service_status::is_control_ready().await {
                        attached = false;
                        if !announced.is_empty() {
                            for id in announced.drain() {
                                let _ = self.app.emit_to("main", "incoming-connection-resolved", &id);
                            }
                        }
                        continue;
                    }
                    let locked = self.is_locked().await;
                    let want_attached = !locked;
                    if attached != want_attached {
                        if crate::service_status::set_gui_attached(want_attached).await.is_ok() {
                            attached = want_attached;
                        }
                    }
                    if locked {
                        for id in announced.drain() {
                            let _ = self.app.emit_to("main", "incoming-connection-resolved", &id);
                        }
                        continue;
                    }
                    let Ok(pending) = crate::service_status::get_pending_approvals().await else {
                        continue;
                    };
                    let current_ids: HashSet<String> =
                        pending.iter().map(|r| r.request_id.clone()).collect();
                    for gone in announced.difference(&current_ids) {
                        let _ = self
                            .app
                            .emit_to("main", "incoming-connection-resolved", gone);
                    }
                    for req in pending {
                        if !announced.contains(&req.request_id) {
                            if let Some(window) = self.app.get_webview_window("main") {
                                if !window.is_visible().unwrap_or(false) {
                                    let _ = window.show();
                                }
                                if window.is_minimized().unwrap_or(false) {
                                    let _ = window.unminimize();
                                }
                                if !window.is_focused().unwrap_or(false) {
                                    let _ = window.request_user_attention(Some(
                                        tauri::UserAttentionType::Critical,
                                    ));
                                }
                            }
                            let _ = self.app.emit_to(
                                "main",
                                "incoming-connection-request",
                                crate::approval::ApprovalRequest {
                                    request_id: req.request_id.clone(),
                                    caller_device_id: req.caller_device_id,
                                    caller_name: req.caller_name,
                                    route_label: req.route_label,
                                },
                            );
                        }
                    }
                    announced = current_ids;
                }
            })
            .await;
    }

    pub fn caller_name(&self) -> String {
        self.local_device
            .name
            .chars()
            .filter(|ch| !ch.is_control())
            .take(50)
            .collect()
    }

    pub async fn start_saved_host(&self) -> Result<()> {
        let config = self.config.lock().await;
        let mut running = self.host.lock().await;
        if *self.shutting_down.borrow() {
            return Ok(());
        }
        #[cfg(windows)]
        let mut effective_port: Option<u16> = None;
        #[cfg(windows)]
        let delegated_to_service = if crate::service_status::is_control_ready().await {
            if let Some(mut old) = running.take() {
                old.task.abort();
                let _ = (&mut old.task).await;
            }
            match self.sync_service_host(&config).await {
                Ok(port) => {
                    effective_port = port;
                    true
                }
                Err(error) => {
                    tracing::warn!(%error, "could not sync MirynService; falling back to embedded host");
                    false
                }
            }
        } else {
            false
        };
        #[cfg(not(windows))]
        let delegated_to_service = false;

        if !delegated_to_service
            && config.host_enabled
            && running
                .as_ref()
                .is_none_or(|host| host.task.inner().is_finished())
        {
            self.close_public_room().await;
            drop(running.take());
            let host = self.prepare_host(&config)?;
            *running = Some(start_host(&self.app, host));
        }
        if config.eco_switches.wireguard {
            let mut tunnel = self.wireguard.lock().await;
            #[cfg(windows)]
            let port = effective_port.or_else(|| running.as_ref().map(|host| host.port));
            #[cfg(not(windows))]
            let port = running.as_ref().map(|host| host.port);
            if let Some(tunnel) = tunnel.as_ref().filter(|guard| guard.is_running()) {
                tunnel.set_host_port(port);
            } else if config.host_enabled && port.is_some() {
                let text = tokio::fs::read_to_string(self.data_dir.join("wireguard.conf")).await?;
                drop(tunnel.take());
                *tunnel = Some(Self::start_wireguard(&text, port).await?);
            }
        }
        Ok(())
    }

    pub async fn public_room(&self) -> Option<PublicRoomState> {
        self.public_room
            .lock()
            .await
            .as_mut()
            .filter(|_| !*self.shutting_down.borrow())
            .and_then(|room| room.engine.is_running().then(|| room.state.clone()))
    }

    async fn room_pool(
        &self,
        config: &ConnectionConfig,
        explicit: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut peers = config.easytier_node_pool.clone();
        if let Some(value) = explicit {
            peers.insert(0, validate_pool_peer(value)?.to_string());
        }
        let node = self
            .node_info
            .lock()
            .await
            .as_ref()
            .and_then(|node| node.info.easytier_peer_url.clone());
        let extra: Vec<_> = node
            .into_iter()
            .chain(std::env::var("MIRYN_PUBLIC_EASYTIER_PEER").ok())
            .collect();
        Ok(resolve_easytier_pool(&peers, config.easytier_pool_url.as_deref(), &extra).await)
    }

    pub(crate) async fn public_room_client_pool(&self) -> Result<Vec<String>> {
        let config = self.config().await;
        let mut peers = self.room_pool(&config, None).await?;
        if let Some(peer) = config
            .public_room_peer
            .as_deref()
            .and_then(|peer| validate_pool_peer(peer).ok())
        {
            if !peers.iter().any(|candidate| candidate == peer.as_str()) {
                peers.push(peer.into());
            }
        }
        Ok(peers)
    }

    pub async fn discover_easytier_nodes(&self) -> Result<DiscoveryReport> {
        let binary = bridge_binary()
            .await
            .context("缺少支持 UDP 转发的 easytier-core")?;
        let config = self.config().await;
        let node_peer = self
            .node_info
            .lock()
            .await
            .as_ref()
            .and_then(|node| node.info.easytier_peer_url.clone());
        let extra: Vec<String> = node_peer
            .into_iter()
            .chain(std::env::var("MIRYN_PUBLIC_EASYTIER_PEER").ok())
            .collect();
        discover_and_probe_easytier_nodes(&binary, config.easytier_pool_url.as_deref(), &extra)
            .await
    }

    pub async fn save_easytier_pool(&self, peers: &[String], url: Option<&str>) -> Result<()> {
        let peers: Vec<_> = peers
            .iter()
            .map(|peer| validate_pool_peer(peer).map(|url| url.to_string()))
            .collect::<Result<_>>()?;
        let url = url
            .filter(|url| !url.trim().is_empty())
            .map(validate_pool_url)
            .transpose()?;
        let mut config = self.config.lock().await;
        let mut seen = HashSet::new();
        let next = ConnectionConfig {
            easytier_node_pool: peers
                .into_iter()
                .filter(|peer| seen.insert(peer.clone()))
                .collect(),
            easytier_pool_url: url.map(|url| url.to_string()),
            ..config.clone()
        };
        self.save_config(&next)?;
        *config = next;
        Ok(())
    }

    pub async fn test_easytier_pool(
        &self,
        peers: &[String],
        url: Option<&str>,
    ) -> Result<Vec<PoolPeerProbe>> {
        for peer in peers {
            validate_pool_peer(peer)?;
        }
        if let Some(url) = url {
            validate_pool_url(url)?;
        }
        let config = ConnectionConfig {
            easytier_node_pool: peers.to_owned(),
            easytier_pool_url: url.map(str::to_owned),
            ..self.config().await
        };
        let candidates = self.room_pool(&config, None).await?;
        let mut probes = Vec::new();
        for batch in candidates.chunks(16) {
            let mut tasks = tokio::task::JoinSet::new();
            for (index, peer) in batch.iter().cloned().enumerate() {
                tasks.spawn(async move {
                    let started = Instant::now();
                    let available = match validate_pool_peer(&peer) {
                        Ok(url) if url.scheme() == "txt" => true,
                        Ok(url) => tokio::time::timeout(
                            Duration::from_secs(3),
                            tokio::net::TcpStream::connect((
                                url.host_str().unwrap_or_default(),
                                url.port_or_known_default().unwrap_or_default(),
                            )),
                        )
                        .await
                        .is_ok_and(|result| result.is_ok()),
                        Err(_) => false,
                    };
                    (
                        index,
                        PoolPeerProbe {
                            peer,
                            available,
                            rtt_ms: available.then(|| started.elapsed().as_millis() as u32),
                        },
                    )
                });
            }
            let mut completed = Vec::new();
            while let Some(result) = tasks.join_next().await {
                completed.push(result?);
            }
            completed.sort_by_key(|(index, _)| *index);
            probes.extend(completed.into_iter().map(|(_, probe)| probe));
        }
        Ok(probes)
    }

    pub async fn start_public_room(
        &self,
        explicit: Option<&str>,
        mode: RoomMode,
        rotate: bool,
        override_pool: Option<&[String]>,
    ) -> Result<PublicRoomState> {
        if let Err(error) = self.start_saved_host().await {
            tracing::debug!(%error, "could not start saved host or WireGuard tunnel");
        }
        let mut config = self.config.lock().await;
        let mut current = self.public_room.lock().await;
        if rotate {
            let room = current.as_ref().context("请先开启免服房间")?;
            let engine = if room.mode == RoomMode::IrohEphemeral {
                RoomMode::IrohEphemeral
            } else {
                match room.engine {
                    RoomEngine::Easytier(_) => RoomMode::Easytier,
                    RoomEngine::Iroh(_) => RoomMode::Iroh,
                }
            };
            let preferred = room.state.bootstrap_peer.clone();
            let saved_mode = room.mode;
            return self
                .replace_public_room(
                    &mut config,
                    &mut current,
                    RoomStart {
                        mode: engine,
                        saved_mode,
                        rotate: true,
                        preferred: Some(preferred.as_str()).filter(|peer| !peer.is_empty()),
                        explicit,
                        override_pool,
                        exclude: None,
                    },
                )
                .await;
        }
        if let Some(room) = current.as_mut() {
            if room.mode == mode
                && explicit.is_none()
                && override_pool.is_none()
                && room.engine.is_running()
            {
                return Ok(room.state.clone());
            }
        }
        let preferred = config.public_room_peer.clone();
        self.replace_public_room(
            &mut config,
            &mut current,
            RoomStart {
                mode,
                saved_mode: mode,
                rotate: false,
                preferred: preferred.as_deref(),
                explicit,
                override_pool,
                exclude: None,
            },
        )
        .await
    }

    async fn replace_public_room(
        &self,
        config: &mut ConnectionConfig,
        current: &mut Option<ActiveServerlessRoom>,
        start: RoomStart<'_>,
    ) -> Result<PublicRoomState> {
        ensure!(!*self.shutting_down.borrow(), "Miryn 正在退出");
        let (port, cert) = {
            let local = {
                let host = self.host.lock().await;
                host.as_ref()
                    .filter(|host| !host.task.inner().is_finished())
                    .map(|host| (host.port, host.host.certificate_sha256().to_owned()))
            };
            match local {
                Some(pair) => pair,
                None => {
                    let port = self.host_port().await.context("请先开启本机被控")?;
                    let cert = self
                        .host_certificate_sha256()
                        .await
                        .context("请先开启本机被控")?;
                    (port, cert)
                }
            }
        };

        let mut fallback_used = false;
        let easytier = if matches!(start.mode, RoomMode::Iroh | RoomMode::IrohEphemeral) {
            None
        } else {
            let attempt = self.start_easytier_room(config, port, &start);
            let result = if start.mode == RoomMode::Auto {
                tokio::time::timeout(Duration::from_secs(9), attempt)
                    .await
                    .context("EasyTier 节点池探测超时")
                    .and_then(|result| result)
            } else {
                attempt.await
            };
            match result {
                Ok(room) => Some(room),
                Err(error) if start.mode == RoomMode::Auto => {
                    tracing::debug!(%error, "using iroh after EasyTier room attempt");
                    fallback_used = true;
                    None
                }
                Err(error) => return Err(error),
            }
        };

        let (
            engine,
            engine_name,
            engine_label,
            share_code,
            room_id,
            bootstrap_peer,
            peer_label,
            rtt_ms,
            identity_to_save,
        ) = if let Some((guard, spec, rtt, mut credentials)) = easytier {
            // A room's first working node stays in the invitation even when its live node changes.
            let peer = credentials
                .share_peer
                .get_or_insert_with(|| spec.bootstrap_peer().into());
            let code = spec.with_bootstrap_peer(peer)?.share_code();
            (
                RoomEngine::Easytier(Box::new(guard)),
                "easytier",
                "EasyTier 节点池",
                code,
                spec.room_id().into(),
                spec.bootstrap_peer().to_owned(),
                spec.bootstrap_peer().into(),
                Some(rtt),
                Some((
                    self.data_dir.join("easytier-room.json"),
                    serde_json::to_vec(&credentials)?,
                )),
            )
        } else if start.mode == RoomMode::IrohEphemeral {
            let guard = IrohRoomHost::start(port).await?;
            let code = guard.ticket().share_code()?;
            (
                RoomEngine::Iroh(guard),
                "iroh",
                "iroh P2P 随机打洞（临时）",
                code,
                String::new(),
                String::new(),
                "一次性随机打洞 · 不保存、关闭即销毁".into(),
                None,
                None,
            )
        } else {
            let path = self.data_dir.join("iroh-secret.key");
            let secret = if start.rotate {
                new_iroh_secret_key()
            } else {
                read_private(&path, |raw| {
                    let mut secret = [0; 32];
                    hex::decode_to_slice(std::str::from_utf8(raw)?.trim(), &mut secret)?;
                    Ok(secret)
                })?
                .unwrap_or_else(new_iroh_secret_key)
            };
            let guard = IrohRoomHost::start_with_secret_key(port, secret).await?;
            let code = guard.ticket().permanent_share_code();
            (
                RoomEngine::Iroh(guard),
                "iroh",
                "iroh P2P 固定直连",
                code,
                String::new(),
                String::new(),
                "永久固定身份 · 全球去中心化发现".into(),
                None,
                Some((path, hex::encode(secret).into_bytes())),
            )
        };
        let link_target = if bootstrap_peer.is_empty() {
            share_code.clone()
        } else {
            PublicRoomSpec::parse(&share_code, Some(&bootstrap_peer))?.share_code()
        };
        let mut link = reqwest::Url::parse("miryn://connect")?;
        link.query_pairs_mut()
            .append_pair("target", &link_target)
            .append_pair("fp", &cert[..12]);
        let state = PublicRoomState {
            share_code,
            room_id,
            port,
            bootstrap_peer,
            engine: engine_name,
            engine_label,
            instant_link: link.into(),
            peer_label,
            rtt_ms,
            fallback_used,
        };

        if let Some((identity_path, identity)) = identity_to_save {
            let mut next = config.clone();
            next.auto_restore_room = true;
            next.last_room_engine = Some(start.saved_mode.as_str().into());
            if !state.bootstrap_peer.is_empty() {
                next.public_room_peer = Some(state.bootstrap_peer.clone());
            }
            let previous = read_private(&identity_path, |bytes| Ok(bytes.to_vec()))?;
            let identity_changed = previous.as_deref() != Some(identity.as_slice());
            if identity_changed {
                write_private(&identity_path, &identity)?;
            }
            if next.auto_restore_room != config.auto_restore_room
                || next.last_room_engine != config.last_room_engine
                || next.public_room_peer != config.public_room_peer
            {
                if let Err(error) = self.save_config(&next) {
                    if identity_changed {
                        let rollback = match previous {
                            Some(previous) => write_private(&identity_path, &previous),
                            None => std::fs::remove_file(&identity_path).map_err(Into::into),
                        };
                        if let Err(rollback) = rollback {
                            tracing::warn!(%rollback, "could not restore previous room identity");
                        }
                    }
                    return Err(error);
                }
                *config = next;
            }
        }
        if let Some(mut old) = current.replace(ActiveServerlessRoom {
            state: state.clone(),
            engine,
            mode: start.saved_mode,
            disconnected_since: None,
        }) {
            old.engine.shutdown().await;
        }
        let _ = self.app.emit("public-room-changed", Some(&state));
        Ok(state)
    }

    async fn start_easytier_room(
        &self,
        config: &ConnectionConfig,
        port: u16,
        start: &RoomStart<'_>,
    ) -> Result<(
        PublicEasyTierRoomGuard,
        PublicRoomSpec,
        u32,
        EasyTierRoomCredentials,
    )> {
        let binary = bridge_binary()
            .await
            .context("缺少支持 UDP 转发的 easytier-core")?;
        let credentials = if start.rotate {
            EasyTierRoomCredentials::generate()
        } else {
            read_private(&self.data_dir.join("easytier-room.json"), |bytes| {
                Ok(serde_json::from_slice::<EasyTierRoomCredentials>(bytes)?)
            })?
            .unwrap_or_else(EasyTierRoomCredentials::generate)
        };
        let preferred = start
            .explicit
            .or(start.preferred)
            .filter(|peer| Some(*peer) != start.exclude)
            .map(validate_pool_peer)
            .transpose();
        if start.explicit.is_some() {
            // A manually entered node takes precedence and reports its own handshake error.
            let peer = preferred?.context("请配置 EasyTier 引导节点")?;
            let spec = credentials.spec(port, Some(peer.as_str()))?;
            let started = Instant::now();
            let guard = PublicEasyTierRoomGuard::host_ready(&binary, &spec).await?;
            return Ok((
                guard,
                spec,
                started.elapsed().as_millis() as u32,
                credentials,
            ));
        }
        let preferred = preferred
            .ok()
            .flatten()
            .filter(|_| start.override_pool.is_none());
        if let Some(peer) = &preferred {
            let spec = credentials.spec(port, Some(peer.as_str()))?;
            let started = Instant::now();
            match PublicEasyTierRoomGuard::host_ready(&binary, &spec).await {
                Ok(guard) => {
                    return Ok((
                        guard,
                        spec,
                        started.elapsed().as_millis() as u32,
                        credentials,
                    ))
                }
                Err(error) => tracing::debug!(%error, "saved EasyTier peer unavailable"),
            }
        }
        let mut pool = match start.override_pool.filter(|pool| !pool.is_empty()) {
            Some(pool) => pool.to_vec(),
            None => self.room_pool(config, None).await?,
        };
        if let Some(peer) = &credentials.share_peer {
            pool.push(peer.clone());
        }
        if let Some(peer) = preferred {
            pool.retain(|candidate| candidate != peer.as_str());
        }
        let result = PublicEasyTierRoomGuard::host_from_pool_with_credentials(
            &binary,
            port,
            &pool,
            start.exclude,
            (&credentials.room_id, &credentials.secret),
        )
        .await;
        // A one-node pool must still recover once its node comes back.
        let (guard, spec, rtt) = match (result, start.exclude) {
            (Ok(room), _) => room,
            (Err(_), Some(peer)) => {
                let spec = credentials.spec(port, Some(peer))?;
                let started = Instant::now();
                let guard = PublicEasyTierRoomGuard::host_ready(&binary, &spec).await?;
                (guard, spec, started.elapsed().as_millis() as u32)
            }
            (Err(error), None) => return Err(error),
        };
        Ok((guard, spec, rtt, credentials))
    }

    pub async fn default_public_room_peer(&self, config: &ConnectionConfig) -> String {
        if let Some(peer) = config
            .public_room_peer
            .as_deref()
            .and_then(|peer| validate_pool_peer(peer).ok())
        {
            return peer.into();
        }
        if let Some(first) = config.easytier_node_pool.first() {
            return first.clone();
        }
        let node = self.node_info.lock().await;
        node.as_ref()
            .and_then(|node| node.info.easytier_peer_url.as_deref())
            .unwrap_or_default()
            .to_owned()
    }

    pub async fn stop_public_room(&self) -> Result<()> {
        let mut config = self.config.lock().await;
        let ephemeral = self
            .public_room
            .lock()
            .await
            .as_ref()
            .is_some_and(|room| room.mode == RoomMode::IrohEphemeral);
        if config.auto_restore_room && !ephemeral {
            let mut next = config.clone();
            next.auto_restore_room = false;
            self.save_config(&next)?;
            *config = next;
        }
        self.close_public_room().await;
        Ok(())
    }

    async fn close_public_room(&self) {
        let mut current = self.public_room.lock().await;
        if let Some(mut room) = current.take() {
            let _ = self
                .app
                .emit("public-room-changed", Option::<PublicRoomState>::None);
            room.engine.shutdown().await;
        }
    }

    async fn restore_public_room(&self) -> Result<()> {
        let mut config = self.config.lock().await;
        if !config.host_enabled || !config.auto_restore_room || self.host_port().await.is_none() {
            return Ok(());
        }
        let mut current = self.public_room.lock().await;
        let mut exclude = None;
        if let Some(room) = current.as_mut() {
            if room.mode == RoomMode::IrohEphemeral {
                return Ok(());
            }
            if room.engine.is_running() {
                if room.engine.is_online() {
                    room.disconnected_since = None;
                    return Ok(());
                }
                if room
                    .disconnected_since
                    .get_or_insert_with(Instant::now)
                    .elapsed()
                    < Duration::from_secs(20)
                {
                    return Ok(());
                }
            }
            exclude = Some(room.state.bootstrap_peer.clone()).filter(|peer| !peer.is_empty());
        }
        // Keep the prior node on failed retries so the next pass still prefers alternatives.
        let preferred = config.public_room_peer.clone();
        let mode = RoomMode::saved(&config);
        if let Some(room) = current.as_mut() {
            let _ = self
                .app
                .emit("public-room-changed", Option::<PublicRoomState>::None);
            room.engine.shutdown().await;
        }
        self.replace_public_room(
            &mut config,
            &mut current,
            RoomStart {
                mode,
                saved_mode: mode,
                rotate: false,
                preferred: preferred.as_deref(),
                explicit: None,
                override_pool: None,
                exclude: exclude.as_deref(),
            },
        )
        .await?;
        if let Some(room) = current.as_mut().filter(|room| !room.engine.is_online()) {
            room.disconnected_since = Some(Instant::now());
            anyhow::bail!("外网房间尚未连上中继");
        }
        Ok(())
    }

    pub async fn watch_external_channels(&self) {
        let mut tick = tokio::time::interval(Duration::from_secs(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut host_retry = RestoreRetry::default();
        let mut room_retry = RestoreRetry::default();
        let _: Result<()> = self
            .until_shutdown(async {
                loop {
                    tick.tick().await;
                    if host_retry.ready() {
                        host_retry.update(self.start_saved_host().await, "host or WireGuard");
                    }
                    if room_retry.ready() {
                        room_retry.update(self.restore_public_room().await, "public room");
                    }
                }
            })
            .await;
    }

    pub async fn lan_peer(&self, id: &str) -> Option<LanDiscoveredPeer> {
        self.lan_peers
            .lock()
            .await
            .get(id)
            .filter(|entry| entry.seen_at.elapsed() < LAN_PEER_TTL)
            .map(|entry| entry.peer.clone())
    }

    pub async fn lan_peer_count(&self) -> usize {
        self.lan_peers
            .lock()
            .await
            .values()
            .filter(|entry| entry.seen_at.elapsed() < LAN_PEER_TTL)
            .count()
    }

    pub(crate) async fn mesh_peers(&self, id: &str) -> Vec<MeshDiscovery> {
        let enabled = self.config().await.eco_switches;
        let mut peers: Vec<_> = self
            .mesh_peers
            .lock()
            .await
            .iter()
            .filter(|((device, kind, _), entry)| {
                device == id && enabled.enabled(*kind) && entry.seen_at.elapsed() < LAN_PEER_TTL
            })
            .map(|((_, kind, _), entry)| (*kind, entry.peer.clone()))
            .collect();
        peers.sort_by_key(|(_, peer)| (peer.rtt_ms, peer.address()));
        peers
    }

    pub(crate) async fn discovered_mesh_counts(&self) -> HashMap<MeshKind, usize> {
        let peers = self.mesh_peers.lock().await;
        let mut counts = HashMap::new();
        let mut seen = HashSet::new();
        for ((id, kind, _), entry) in peers.iter() {
            if entry.seen_at.elapsed() < LAN_PEER_TTL && seen.insert((id, *kind)) {
                *counts.entry(*kind).or_default() += 1;
            }
        }
        counts
    }

    pub(crate) async fn mesh_snapshot(&self) -> MeshSnapshot {
        let snapshot = self.mesh_health.lock().await.clone();
        if snapshot.is_empty() {
            return mesh_wizard::snapshot(self).await;
        }
        snapshot
    }

    pub(crate) async fn mesh_kind_for_ip(&self, ip: IpAddr) -> Option<MeshKind> {
        let enabled = self.config().await.eco_switches;
        system_mesh_kind(&self.mesh_snapshot().await, enabled, ip)
    }

    async fn auto_enable_mesh(&self, health: &MeshSnapshot) -> SavedEcoSwitches {
        let mut config = self.config.lock().await;
        let mut next = config.clone();
        let mut changed = false;
        for kind in [MeshKind::Tailscale, MeshKind::ZeroTier] {
            if !next.eco_manual.enabled(kind)
                && !next.eco_switches.enabled(kind)
                && health.get(&kind).is_some_and(|entry| entry.ready())
            {
                next.eco_switches
                    .set(kind, true)
                    .expect("a supported provider");
                changed = true;
            }
        }
        if changed {
            if let Err(error) = self.save_config(&next) {
                tracing::warn!(%error, "could not persist automatically enabled mesh providers");
            }
            *config = next;
        }
        config.eco_switches
    }

    pub async fn set_lock_on_connect(&self, enabled: bool) -> Result<()> {
        let mut current = self.config.lock().await;
        if current.lock_on_connect == enabled {
            return Ok(());
        }
        let mut next = current.clone();
        next.lock_on_connect = enabled;
        self.save_config(&next)?;
        *current = next.clone();
        if let Some(running) = self.host.lock().await.as_ref() {
            running.host.set_lock_on_connect(enabled);
        }
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            let _ = self.sync_service_host(&next).await;
        }
        Ok(())
    }

    pub(crate) async fn input_diagnostics(&self, reset: bool) -> RemoteInputDiagnosticsSnapshot {
        let host = self.host.lock().await;
        if let Some(running) = host.as_ref().filter(|host| !host.task.inner().is_finished()) {
            if reset {
                running.host.reset_input_diagnostics();
            }
            return running.host.input_diagnostics();
        }
        drop(host);
        #[cfg(windows)]
        if let Ok(diag) = crate::service_status::get_input_diagnostics(reset).await {
            return diag;
        }
        RemoteInputDiagnosticsSnapshot {
            process_elevated: miryn_media::input::is_process_elevated(),
            ..Default::default()
        }
    }

    pub async fn remote_session_lock_status(&self) -> RemoteSessionLockStatus {
        if let Some(running) = self.host.lock().await.as_ref() {
            return running.host.remote_lock_controller().status();
        }
        #[cfg(windows)]
        if let Some(status) = crate::service_status::get_status().await {
            return status.remote_lock_status;
        }
        RemoteSessionLockStatus::idle()
    }

    pub async fn unlock_remote_session(&self) -> Result<()> {
        if let Some(controller) = self
            .host
            .lock()
            .await
            .as_ref()
            .map(|running| running.host.remote_lock_controller())
        {
            return controller.unlock_local();
        }
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            return crate::service_status::unlock_remote_session().await;
        }
        anyhow::bail!("本机远控服务未运行")
    }

    pub async fn reject_remote_session(&self) -> Result<()> {
        if let Some(controller) = self
            .host
            .lock()
            .await
            .as_ref()
            .map(|running| running.host.remote_lock_controller())
        {
            return controller.reject_session();
        }
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            return crate::service_status::reject_remote_session().await;
        }
        anyhow::bail!("本机远控服务未运行")
    }

    pub async fn set_host_enabled(&self, enabled: bool) -> Result<()> {
        let mut current = self.config.lock().await;
        let mut next = current.clone();
        next.host_enabled = enabled;
        if current.host_enabled == enabled && (!enabled || self.host_port().await.is_some()) {
            return Ok(());
        }
        self.apply_connection(&mut current, next).await
    }

    pub async fn set_connection_config(
        &self,
        url: String,
        key: String,
        token: String,
    ) -> Result<()> {
        let mut base = url.trim().trim_end_matches('/').to_owned();
        if !base.is_empty() {
            let url = reqwest::Url::parse(&base).context("请输入有效的 HTTP 或 HTTPS 节点地址")?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "请输入有效的 HTTP 或 HTTPS 节点地址"
            );
            base = url.as_str().trim_end_matches('/').to_owned();
        }
        let mut current = self.config.lock().await;
        if !base.is_empty() && (base != current.server_url || token != current.api_token) {
            self.fetch_node(&base, &token)
                .await
                .context("无法读取节点状态")?;
        }
        let next = ConnectionConfig {
            server_url: base,
            access_key: key.trim().into(),
            api_token: token,
            ..current.clone()
        };
        self.apply_connection(&mut current, next).await
    }

    pub fn default_file_transfer_dir(&self) -> PathBuf {
        self.app
            .path()
            .download_dir()
            .map(|dir| dir.join("Miryn"))
            .unwrap_or_else(|_| self.data_dir.join("received"))
    }

    pub fn resolve_file_transfer_dir(&self, config: &ConnectionConfig) -> PathBuf {
        config
            .file_transfer_dir
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_file_transfer_dir())
    }

    pub async fn file_transfer_dir(&self) -> PathBuf {
        let config = self.config.lock().await;
        self.resolve_file_transfer_dir(&config)
    }

    pub async fn file_transfer_dir_info(&self) -> FileTransferDirInfo {
        let config = self.config.lock().await;
        self.transfer_dir_info(&config)
    }

    fn transfer_dir_info(&self, config: &ConnectionConfig) -> FileTransferDirInfo {
        let default_dir = self.default_file_transfer_dir();
        let resolved = self.resolve_file_transfer_dir(config);
        let is_default = config
            .file_transfer_dir
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty);
        FileTransferDirInfo {
            dir: resolved.to_string_lossy().into_owned(),
            is_default,
            default_dir: default_dir.to_string_lossy().into_owned(),
            #[cfg(target_os = "android")]
            presets: Vec::new(),
        }
    }

    #[cfg(target_os = "android")]
    pub async fn file_transfer_dir_choices(&self) -> FileTransferDirInfo {
        let mut info = self.file_transfer_dir_info().await;
        let documents = self
            .app
            .path()
            .document_dir()
            .ok()
            .map(|dir| dir.join("Miryn"));
        let candidates = [
            ("默认下载目录", Some(PathBuf::from(&info.default_dir)), true),
            ("文档目录", documents, false),
            (
                "公共下载目录",
                Some(PathBuf::from("/storage/emulated/0/Download/Miryn")),
                false,
            ),
        ];
        for (label, dir, is_default) in candidates {
            if let Some(dir) = dir {
                if self.prepare_android_transfer_dir(&dir).await.is_ok() {
                    info.presets.push(FileTransferDirPreset {
                        label,
                        dir: dir.to_string_lossy().into_owned(),
                        is_default,
                    });
                }
            }
        }
        info
    }

    #[cfg(target_os = "android")]
    async fn prepare_android_transfer_dir(&self, dir: &std::path::Path) -> Result<()> {
        ensure!(
            !dir.components()
                .any(|part| matches!(part, std::path::Component::ParentDir)),
            "目录路径不能包含 .."
        );
        let received = self.data_dir.join("received");
        ensure!(
            !self.data_dir.starts_with(dir)
                && (!dir.starts_with(&self.data_dir) || dir.starts_with(&received)),
            "请选择下载、文档或其他独立的文件夹"
        );
        tokio::fs::create_dir_all(dir)
            .await
            .context("无法创建所选目录")?;
        let actual = tokio::fs::canonicalize(dir).await?;
        let private = tokio::fs::canonicalize(&self.data_dir).await?;
        ensure!(
            !private.starts_with(&actual)
                && (!actual.starts_with(&private) || actual.starts_with(private.join("received"))),
            "请选择下载、文档或其他独立的文件夹"
        );
        let probe = actual.join(format!(".miryn-write-{}", Uuid::new_v4()));
        drop(
            tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .await
                .context("Miryn 无法写入所选目录，请选择可写文件夹")?,
        );
        tokio::fs::remove_file(probe).await?;
        Ok(())
    }

    pub async fn set_file_transfer_dir(&self, dir: Option<String>) -> Result<FileTransferDirInfo> {
        let cleaned = dir
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_owned);
        let target_path = cleaned
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_file_transfer_dir());
        #[cfg(target_os = "android")]
        let target_path = if target_path.is_absolute() {
            target_path
        } else {
            use std::path::Component;
            let mut parts = target_path.components();
            ensure!(
                matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none(),
                "请输入单个子文件夹名称，或以 / 开头的绝对路径"
            );
            self.default_file_transfer_dir().join(target_path)
        };
        ensure!(target_path.is_absolute(), "请选择绝对路径目录");
        #[cfg(target_os = "android")]
        self.prepare_android_transfer_dir(&target_path).await?;
        #[cfg(not(target_os = "android"))]
        tokio::fs::create_dir_all(&target_path)
            .await
            .context("无法创建或访问所选文件快传目录")?;
        let mut current = self.config.lock().await;
        ensure!(!*self.shutting_down.borrow(), "Miryn 正在退出");
        let next = ConnectionConfig {
            file_transfer_dir: cleaned.map(|_| target_path.to_string_lossy().into_owned()),
            ..current.clone()
        };
        self.save_config(&next)?;
        *current = next.clone();
        let host = self.host.lock().await;
        if let Some(running) = host.as_ref() {
            running.host.set_recv_dir(target_path).await;
        }
        drop(host);
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            let _ = self.sync_service_host(&next).await;
        }
        Ok(self.transfer_dir_info(&current))
    }

    pub async fn set_fixed_password(&self, password: &str) -> Result<()> {
        let mut current = self.config.lock().await;
        ensure!(!*self.shutting_down.borrow(), "Miryn 正在退出");
        let password = password.trim();
        let next = ConnectionConfig {
            access_key: password.into(),
            ..current.clone()
        };
        let running = self.host_auth().await;
        let mut auth = match running.as_ref() {
            Some(auth) => Some(auth.write().await),
            None => None,
        };
        self.save_config(&next)?;
        if let Some(auth) = auth.as_mut() {
            auth.fixed_password = (!password.is_empty()).then(|| password.to_owned());
        }
        drop(auth);
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            let _ = self.sync_service_host(&next).await;
        }
        *current = next;
        Ok(())
    }

    async fn apply_connection(
        &self,
        current: &mut ConnectionConfig,
        next: ConnectionConfig,
    ) -> Result<()> {
        let mut running = self.host.lock().await;
        ensure!(!*self.shutting_down.borrow(), "Miryn 正在退出");
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            if let Some(mut old) = running.take() {
                old.task.abort();
                let _ = (&mut old.task).await;
            }
            if !next.host_enabled {
                self.close_public_room().await;
            }
            let port = self.sync_service_host(&next).await?;
            self.save_config(&next)?;
            *current = next;
            if let Some(tunnel) = self.wireguard.lock().await.as_ref() {
                tunnel.set_host_port(port);
            }
            return Ok(());
        }
        let fixed = (!next.access_key.trim().is_empty()).then(|| next.access_key.clone());
        if let Some(host) = running
            .as_ref()
            .filter(|host| !host.task.inner().is_finished())
        {
            if next.host_enabled
                && current.server_url == next.server_url
                && current.api_token == next.api_token
            {
                self.save_config(&next)?;
                let auth = host.host.auth_state();
                let mut auth = auth.write().await;
                auth.fixed_password = fixed;
                if auth.fixed_password.as_deref() == Some(&auth.temp_password) {
                    auth.refresh_temp_password();
                }
                *current = next;
                return Ok(());
            }
        }
        let mut temp_password = None;
        self.close_public_room().await;
        if let Some(mut old) = running.take() {
            temp_password = Some(old.host.auth_state().read().await.temp_password.clone());
            old.task.abort();
            let _ = (&mut old.task).await;
            drop(old);
        }
        let prepared = (|| {
            let host = next
                .host_enabled
                .then(|| self.prepare_host(&next))
                .transpose()?;
            self.save_config(&next)?;
            Ok::<_, anyhow::Error>(host)
        })();
        let (host, result) = match prepared {
            Ok(host) => {
                *current = next;
                (host, Ok(()))
            }
            Err(error) => {
                let fallback = current
                    .host_enabled
                    .then(|| self.prepare_host(current))
                    .transpose();
                if let Err(error) = &fallback {
                    tracing::warn!(%error, "could not restore embedded host");
                }
                (fallback.ok().flatten(), Err(error))
            }
        };
        if let Some((host, port)) = host {
            let auth = host.auth_state();
            let mut auth = auth.write().await;
            if let Some(password) = temp_password {
                auth.temp_password = password;
            }
            if auth.fixed_password.as_deref() == Some(&auth.temp_password) {
                auth.refresh_temp_password();
            }
            drop(auth);
            *running = Some(start_host(&self.app, (host, port)));
        }
        if let Some(tunnel) = self.wireguard.lock().await.as_ref() {
            tunnel.set_host_port(running.as_ref().map(|host| host.port));
        }
        result
    }

    fn prepare_host(&self, config: &ConnectionConfig) -> Result<(Host, u16)> {
        let mut capture = CaptureConfig::default();
        capture.lock_on_connect = config.lock_on_connect;
        #[cfg(target_os = "linux")]
        {
            capture.display = std::env::var("MIRYN_DISPLAY")
                .or_else(|_| std::env::var("DISPLAY"))
                .unwrap_or_else(|_| ":0".into());
            capture.xauthority = std::env::var_os("MIRYN_XAUTHORITY")
                .or_else(|| std::env::var_os("XAUTHORITY"))
                .map(PathBuf::from);
        }
        let lan_ips = local_addresses();
        let config = HostConfig {
            server_url: config.server_url.clone(),
            api_token: (!config.api_token.is_empty()).then(|| config.api_token.clone()),
            bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_DESKTOP_QUIC_PORT)),
            device_id: self.local_device_id.clone(),
            name: self.local_device.name.clone(),
            lan_ips,
            access_key: config.access_key.clone(),
            capture,
            recv_dir: self.resolve_file_transfer_dir(config),
        };
        let policy = AuthPolicy {
            fixed_password: None,
            approval_handler: Some(self.approvals.handler(self.app.clone())),
        };
        let identity = load_or_create_private(
            &self.data_dir.join("host-identity.json"),
            ServerIdentity::generate,
        )?;
        let host = match Host::bind_with_identity(config.clone(), policy.clone(), Some(&identity)) {
            Ok(host) => host,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse) =>
            {
                Host::bind_with_identity(
                    HostConfig {
                        bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                        ..config
                    },
                    policy,
                    Some(&identity),
                )?
            }
            Err(error) => return Err(error),
        };
        let port = host.local_addr()?.port();
        Ok((host, port))
    }

    fn save_config(&self, config: &ConnectionConfig) -> Result<()> {
        write_private(
            &self.data_dir.join("config.json"),
            &serde_json::to_vec_pretty(config)?,
        )
    }

    pub async fn saved_devices(&self) -> Vec<SavedDeviceRecord> {
        self.saved_devices.lock().await.clone()
    }

    pub(crate) async fn remember_device(
        &self,
        mut record: SavedDeviceRecord,
        connection: &RemoteConnection,
        desktop: bool,
    ) {
        if miryn_host::iroh_bridge::IrohRoomTicket::is_ephemeral_share_code(&record.target_input) {
            return;
        }
        if record.id == self.local_device_id {
            return;
        }
        record.last_route_label = if record.last_bridge_mode == "easytier_public_room" {
            "EasyTier 免服房间"
        } else {
            connection.route.desktop_label()
        }
        .into();
        record.fingerprint = record
            .fingerprint
            .or_else(|| connection.host_certificate_sha256());
        let lan_peer = self.lan_peer(&record.id).await;
        let mesh_peers = self.mesh_peers(&record.id).await;
        record.last_connected_at = chrono::Utc::now().timestamp();
        record.has_desktop |= desktop;
        record.has_ssh |= !desktop;
        let mut current = self.saved_devices.lock().await;
        let mut next = current.clone();
        if let Some(index) = next.iter().position(|old| old.id == record.id) {
            let old = next.remove(index);
            record.remember_previous_targets(&old);
            record.remember_wol(&old);
            record.fingerprint = record.fingerprint.or(old.fingerprint);
            record.has_desktop |= old.has_desktop;
            record.has_ssh |= old.has_ssh;
            if record.os.is_empty() {
                record.name = old.name;
                record.os = old.os;
                record.os_type = old.os_type;
            }
        }
        if let Some(peer) = lan_peer.as_ref() {
            record.learn_lan_mac(peer);
        }
        record.learn_mesh_targets(
            &mesh_peers
                .into_iter()
                .map(|(_, peer)| peer)
                .collect::<Vec<_>>(),
        );
        next.insert(0, record);
        if let Err(error) = self.save_devices(&next) {
            tracing::warn!(%error, "could not persist saved devices");
        }
        *current = next;
    }

    pub(crate) async fn set_saved_device_mac(
        &self,
        id: &str,
        mac: Option<&str>,
        broadcast: Option<&str>,
    ) -> Result<Vec<SavedDeviceRecord>> {
        ensure!(id != self.local_device_id, "无法唤醒本机");
        let mac = mac
            .map(str::trim)
            .filter(|mac| !mac.is_empty())
            .map(parse_mac_address)
            .transpose()?
            .map(format_mac_address);
        let broadcast = broadcast
            .map(str::trim)
            .filter(|addr| !addr.is_empty())
            .map(parse_broadcast_address)
            .transpose()?
            .map(|addr| addr.to_string());
        ensure!(
            mac.is_some() || broadcast.is_none(),
            "设置广播地址前请先填写 MAC 地址"
        );
        let device = self.device(id).await.ok();
        let mut current = self.saved_devices.lock().await;
        let mut next = current.clone();
        let record = if let Some(index) = next.iter().position(|entry| entry.id == id) {
            &mut next[index]
        } else {
            let device = device.context("设备不存在")?;
            let target = if device.source == "mesh" {
                device
                    .lan_ips
                    .first()
                    .and_then(|value| value.parse().ok())
                    .map_or_else(
                        || device.code.clone(),
                        |ip| {
                            SocketAddr::new(
                                ip,
                                device.quic_port.unwrap_or(DEFAULT_DESKTOP_QUIC_PORT),
                            )
                            .to_string()
                        },
                    )
            } else {
                id.into()
            };
            let mut record = SavedDeviceRecord::new(id, Some(&device), target, "auto");
            record.last_route_label = device.route;
            if device.source == "lan" {
                if let (Some(ip), Some(port)) = (device.lan_ips.first(), device.quic_port) {
                    if let Ok(ip) = ip.parse() {
                        record
                            .fallback_targets
                            .push(SocketAddr::new(ip, port).to_string());
                    }
                }
            }
            next.push(record);
            next.last_mut().expect("record was inserted")
        };
        record.mac_address = mac;
        record.wol_broadcast = broadcast;
        record.wol_override = true;
        self.save_devices(&next)?;
        *current = next;
        Ok(current.clone())
    }

    pub(crate) async fn wake_target(
        &self,
        id: &str,
    ) -> Result<(String, String, Option<SocketAddr>)> {
        ensure!(id != self.local_device_id, "无法唤醒本机");
        let device = self.device(id).await.ok();
        let current = self.saved_devices.lock().await;
        let saved = current.iter().find(|entry| entry.id == id);
        let name = device
            .as_ref()
            .map(|entry| &entry.name)
            .or_else(|| saved.map(|entry| &entry.name))
            .context("设备不存在")?;
        let discovered = device.as_ref().and_then(|entry| entry.mac_address.as_ref());
        let mac = match saved {
            Some(entry) if entry.wol_override => entry.mac_address.as_ref(),
            Some(entry) => entry.mac_address.as_ref().or(discovered),
            None => discovered,
        }
        .context("请先为设备设置唤醒 MAC")?;
        let target = saved
            .and_then(|entry| entry.wol_broadcast.as_deref())
            .map(parse_broadcast_address)
            .transpose()?
            .map(SocketAddr::V4);
        Ok((name.clone(), mac.clone(), target))
    }

    async fn learn_saved_routes(&self, lan: &[LanDiscoveredPeer], mesh: &[LanDiscoveredPeer]) {
        let mut current = self.saved_devices.lock().await;
        let mut next = current.clone();
        let mut changed = false;
        for record in &mut next {
            if let Some(peer) = lan.iter().find(|peer| peer.info.device_id == record.id) {
                changed |= record.learn_lan_mac(peer);
            }
            changed |= record.learn_mesh_targets(mesh);
        }
        if changed {
            match self.save_devices(&next) {
                Ok(()) => *current = next,
                Err(error) => {
                    tracing::warn!(%error, "could not persist learned device routes")
                }
            }
        }
    }

    pub async fn remove_saved_device(&self, id: &str) -> Result<Vec<SavedDeviceRecord>> {
        let mut current = self.saved_devices.lock().await;
        let mut next = current.clone();
        next.retain(|device| device.id != id);
        if next.len() != current.len() {
            self.save_devices(&next)?;
            *current = next;
        }
        Ok(current.clone())
    }

    fn save_devices(&self, records: &[SavedDeviceRecord]) -> Result<()> {
        write_private(
            &self.data_dir.join("saved_devices.json"),
            &serde_json::to_vec_pretty(records)?,
        )
    }

    pub async fn set_preferences(&self, prefs: Prefs) -> Result<()> {
        let mut config = self.config.lock().await;
        let next = ConnectionConfig {
            prefs,
            ..config.clone()
        };
        self.save_config(&next)?;
        *config = next;
        Ok(())
    }

    pub async fn set_mesh_provider_enabled(&self, kind: MeshKind, enabled: bool) -> Result<()> {
        let mut config = self.config.lock().await;
        let mut next = config.clone();
        next.eco_switches.set(kind, enabled)?;
        next.eco_manual.set(kind, true)?;
        if kind == MeshKind::WireGuard {
            let port = self.host_port().await;
            let mut tunnel = self.wireguard.lock().await;
            let replacement = if enabled && tunnel.is_none() {
                let text = tokio::fs::read_to_string(self.data_dir.join("wireguard.conf"))
                    .await
                    .context("请先导入 WireGuard 配置")?;
                Some(Self::start_wireguard(&text, port).await?)
            } else {
                None
            };
            self.save_config(&next)?;
            if let Some(replacement) = replacement {
                *tunnel = Some(replacement);
            } else if !enabled {
                if let Some(mut old) = tunnel.take() {
                    old.shutdown().await;
                }
            }
        } else {
            self.save_config(&next)?;
        }
        self.mesh_manager
            .lock()
            .await
            .set_provider_enabled(kind, enabled);
        *config = next;
        Ok(())
    }

    async fn start_wireguard(text: &str, port: Option<u16>) -> Result<WireGuardUdp> {
        WireGuardUdp::start(&parse_wg_conf(text)?, DEFAULT_DESKTOP_QUIC_PORT, port).await
    }

    pub(crate) async fn wireguard_text(&self) -> Option<String> {
        if self.config().await.wireguard_conf.as_deref() != Some("wireguard.conf") {
            return None;
        }
        tokio::fs::read_to_string(self.data_dir.join("wireguard.conf"))
            .await
            .ok()
    }

    pub(crate) async fn wireguard_status(&self) -> (bool, bool) {
        self.wireguard
            .lock()
            .await
            .as_ref()
            .map_or((false, false), |tunnel| {
                (tunnel.is_running(), tunnel.connected())
            })
    }

    pub(crate) async fn forward_wireguard(
        &self,
        address: SocketAddr,
    ) -> Result<WireGuardUdpForward> {
        let std::net::IpAddr::V4(ip) = address.ip() else {
            anyhow::bail!("WireGuard 用户态直连需要 IPv4 地址");
        };
        self.wireguard
            .lock()
            .await
            .as_ref()
            .context("请先开启 WireGuard 联动")?
            .forward(ip, address.port())
            .await
    }

    pub async fn import_wireguard(&self, text: &str) -> Result<usize> {
        ensure!(text.len() <= 262144, "WireGuard 配置文件过大");
        let wg = parse_wg_conf(text)?;
        let count = wg.peers.len();
        let provider = Arc::new(WireGuardProvider::new(wg));
        let mut current = self.config.lock().await;
        let port = self.host_port().await;
        let path = self.data_dir.join("wireguard.conf");
        let previous = std::fs::read_to_string(&path).ok();
        let mut tunnel = self.wireguard.lock().await;
        if let Some(mut old) = tunnel.take() {
            old.shutdown().await;
        }
        let next = ConnectionConfig {
            wireguard_conf: Some("wireguard.conf".into()),
            eco_switches: SavedEcoSwitches {
                wireguard: true,
                ..current.eco_switches
            },
            ..current.clone()
        };
        let replacement = async {
            let replacement = Self::start_wireguard(text, port).await?;
            write_private(&path, text.as_bytes())?;
            if let Err(error) = self.save_config(&next) {
                if let Some(previous) = &previous {
                    let _ = write_private(&path, previous.as_bytes());
                } else {
                    let _ = std::fs::remove_file(&path);
                }
                return Err(error);
            }
            Ok::<_, anyhow::Error>(replacement)
        }
        .await;
        match replacement {
            Ok(replacement) => *tunnel = Some(replacement),
            Err(error) => {
                if let Some(previous) = previous.filter(|_| current.eco_switches.wireguard) {
                    *tunnel = Self::start_wireguard(&previous, port).await.ok();
                }
                return Err(error);
            }
        }
        *current = next;
        let mut mesh = self.mesh_manager.lock().await;
        mesh.set_provider(provider);
        mesh.set_provider_enabled(MeshKind::WireGuard, true);
        Ok(count)
    }

    pub async fn connect_to(
        &self,
        id: &str,
        override_key: Option<&str>,
    ) -> Result<RemoteConnection> {
        let config = self.config().await;
        ensure!(!config.server_url.is_empty(), "请先设置节点控制地址");
        let key = override_key.unwrap_or(&config.access_key).trim();
        ensure!(!key.is_empty(), "请输入远端设备的访问密钥");
        connect_remote_with_token(
            &self.http,
            &config.server_url,
            &self.local_device_id,
            id,
            key,
            Some(&config.api_token),
        )
        .await
    }

    pub async fn device(&self, id: &str) -> Result<UiDevice> {
        let devices = self.devices.lock().await;
        devices
            .iter()
            .find(|device| device.id == id)
            .cloned()
            .context("未找到设备")
    }

    pub async fn refresh_devices(&self) -> Vec<UiDevice> {
        let _refresh = self.refresh.lock().await;
        let config = self.config().await;
        let discover = async {
            let mut manager = self.mesh_manager.lock().await.clone();
            for kind in [MeshKind::Tailscale, MeshKind::ZeroTier, MeshKind::NetBird] {
                manager.set_provider_enabled(kind, false);
            }
            let providers = manager.enabled_providers();
            let easytier = async {
                if let Some(provider) = providers
                    .iter()
                    .find(|provider| provider.kind() == MeshKind::EasyTier)
                {
                    provider.is_available().await
                } else {
                    false
                }
            };
            let (available, peers) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(easytier, manager.discover_all_peers())
            })
            .await
            .unwrap_or_else(|_| (false, Ok(Vec::new())));
            let peers = peers.unwrap_or_else(|error| {
                tracing::debug!(%error, "mesh discovery failed");
                Vec::new()
            });
            let status = MeshStatus {
                easytier_available: available,
                easytier_binary_found: find_easytier_binary().is_some(),
                mtu: miryn_transport::MtuController::mesh().payload_mtu(),
                nat_type: "Userspace",
                wireguard_configured: config.wireguard_conf.is_some(),
                peer_count: peers.len(),
                external_peer_count: peers
                    .iter()
                    .filter(|peer| peer.provider != MeshKind::EasyTier)
                    .count(),
                rtt_ms: peers
                    .iter()
                    .filter(|peer| peer.provider == MeshKind::EasyTier)
                    .filter_map(|peer| peer.rtt_ms)
                    .min(),
            };
            *self.mesh_status.lock().await = status;
            peers
        };
        let (peers, (records, node), discovered_lan, (health, discovered_mesh)) = tokio::join!(
            discover,
            self.server_data(&config),
            async {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    discover_lan_peers(&self.local_device_id, Duration::from_millis(500)),
                )
                .await
                .unwrap_or_default()
            },
            self.refresh_system_mesh()
        );
        let enabled = self.config().await.eco_switches;
        let mesh = self
            .update_mesh_cache(&health, enabled, discovered_mesh)
            .await;
        *self.mesh_health.lock().await = health.clone();
        let lan = {
            let mut cache = self.lan_peers.lock().await;
            cache.retain(|_, entry| {
                entry.seen_at.elapsed() < LAN_PEER_TTL
                    && !is_system_mesh_ip(&health, entry.peer.peer_ip)
            });
            for peer in discovered_lan {
                if is_system_mesh_ip(&health, peer.peer_ip) {
                    continue;
                }
                cache.insert(
                    peer.info.device_id.clone(),
                    CachedLanPeer {
                        peer,
                        seen_at: Instant::now(),
                    },
                );
            }
            cache
                .values()
                .map(|entry| entry.peer.clone())
                .collect::<Vec<_>>()
        };
        let mesh_announcements = mesh
            .iter()
            .map(|(_, peer)| peer.clone())
            .collect::<Vec<_>>();
        self.learn_saved_routes(&lan, &mesh_announcements).await;
        let endpoints = mesh_endpoints(&peers, &health, enabled);
        if let Some(host) = self.host.lock().await.as_ref() {
            host.host.set_mesh_endpoints(endpoints.clone()).await;
        }
        #[cfg(windows)]
        if crate::service_status::is_control_ready().await {
            let _ = crate::service_status::set_mesh_endpoints(endpoints).await;
        }
        *self.node_info.lock().await = node;

        let known_ips: HashSet<_> = records
            .iter()
            .flat_map(|record| record.mesh_ips.iter().chain(&record.lan_ips))
            .map(|ip| ip.split('/').next().unwrap_or(ip).to_owned())
            .chain(lan.iter().map(|peer| peer.peer_ip.to_string()))
            .chain(mesh.iter().map(|(_, peer)| peer.peer_ip.to_string()))
            .collect();
        let mut local = self.local_device.clone();
        local.quic_port = self.host_port().await;
        let mut devices = vec![local];
        let mut ids: HashSet<_> = devices.iter().map(|device| device.id.clone()).collect();
        let peer_devices = peers
            .into_iter()
            .filter(|peer| {
                !known_ips.contains(peer.virtual_ip.split('/').next().unwrap_or_default())
            })
            .map(mesh_device);
        for peer in lan {
            let device = discovered_device(peer, None);
            if ids.insert(device.id.clone()) {
                devices.push(device);
            }
        }
        for (kind, peer) in mesh {
            let device = discovered_device(peer, Some(kind));
            if ids.insert(device.id.clone()) {
                devices.push(device);
            }
        }
        for device in records.into_iter().map(server_device) {
            if ids.insert(device.id.clone()) {
                devices.push(device);
            }
        }
        devices.extend(peer_devices.filter(|device| ids.insert(device.id.clone())));
        *self.devices.lock().await = devices.clone();
        devices
    }

    pub async fn caller_meshes(&self) -> MeshEndpoints {
        let mut manager = self.mesh_manager.lock().await.clone();
        for kind in [MeshKind::Tailscale, MeshKind::ZeroTier, MeshKind::NetBird] {
            manager.set_provider_enabled(kind, false);
        }
        let peers = manager.discover_all_peers().await.unwrap_or_default();
        mesh_endpoints(
            &peers,
            &self.mesh_snapshot().await,
            self.config().await.eco_switches,
        )
    }

    async fn refresh_system_mesh(&self) -> (MeshSnapshot, Vec<MeshDiscovery>) {
        let health = mesh_wizard::snapshot(self).await;
        let enabled = self.auto_enable_mesh(&health).await;
        let saved = self.saved_devices().await;
        let mut targets = HashMap::<IpAddr, MeshKind>::new();
        let mut local = HashSet::new();
        for (&kind, state) in &health {
            local.extend(state.addresses());
            if enabled.enabled(kind) && state.ready() {
                targets.extend(
                    state
                        .online_peers
                        .iter()
                        .filter_map(|peer| peer.virtual_ip.parse().ok().map(|ip| (ip, kind))),
                );
            }
        }
        for target in saved.iter().flat_map(|record| {
            std::iter::once(&record.target_input).chain(&record.fallback_targets)
        }) {
            if let Some(ip) = saved_socket_ip(target) {
                if let Some(kind) = system_mesh_kind(&health, enabled, ip) {
                    targets.entry(ip).or_insert(kind);
                }
            }
        }
        // Recheck previously observed addresses between broadcast scans, including
        // devices the user has not saved yet.
        for (_, kind, address) in self.mesh_peers.lock().await.keys() {
            if enabled.enabled(*kind)
                && system_mesh_kind(&health, enabled, address.ip()) == Some(*kind)
            {
                targets.entry(address.ip()).or_insert(*kind);
            }
        }
        targets.retain(|ip, _| !local.contains(ip));
        let subnets: Vec<_> = health
            .get(&MeshKind::ZeroTier)
            .into_iter()
            .filter(|state| enabled.enabled(MeshKind::ZeroTier) && state.ready())
            .flat_map(|state| state.discovery_subnets())
            .collect();
        let wait = Duration::from_millis(500);
        let (broadcast, unicast) = tokio::join!(
            discover_subnet_peers(&self.local_device_id, wait, &subnets),
            probe_discovery_ips(&self.local_device_id, wait, targets.keys().copied()),
        );
        #[cfg(target_os = "android")]
        let broadcast = if broadcast.is_empty() {
            self.probe_zerotier_subnets(&subnets, wait).await
        } else {
            broadcast
        };
        let peers = broadcast
            .into_iter()
            .map(|peer| (MeshKind::ZeroTier, peer))
            .chain(
                unicast
                    .into_iter()
                    .filter_map(|peer| Some((*targets.get(&peer.peer_ip)?, peer))),
            )
            .collect();
        (health, peers)
    }

    #[cfg(target_os = "android")]
    async fn probe_zerotier_subnets(
        &self,
        subnets: &[miryn_host::lan_discovery::DiscoverySubnet],
        wait: Duration,
    ) -> Vec<LanDiscoveredPeer> {
        if subnets.is_empty() {
            *self.last_zerotier_fallback.lock().await = None;
            return Vec::new();
        }
        let mut last = self.last_zerotier_fallback.lock().await;
        if last.as_ref().is_some_and(|(previous, scanned)| {
            previous == subnets && scanned.elapsed() < ZEROTIER_UNICAST_INTERVAL
        }) {
            return Vec::new();
        }
        *last = Some((subnets.to_vec(), Instant::now()));
        drop(last);
        // Android VPN TUN routes can deliver a directed broadcast to the local
        // stack only. Keep this fallback inside joined /24-or-smaller networks.
        probe_discovery_ips(
            &self.local_device_id,
            wait,
            subnets
                .iter()
                .copied()
                .flat_map(|subnet| subnet.small_subnet_hosts())
                .take(506),
        )
        .await
    }

    async fn update_mesh_cache(
        &self,
        health: &MeshSnapshot,
        enabled: SavedEcoSwitches,
        peers: Vec<MeshDiscovery>,
    ) -> Vec<MeshDiscovery> {
        let mut cache = self.mesh_peers.lock().await;
        cache.retain(|(_, kind, _), entry| {
            entry.seen_at.elapsed() < LAN_PEER_TTL
                && enabled.enabled(*kind)
                && health.get(kind).is_some_and(|state| state.ready())
        });
        let mut current = HashMap::<_, LanDiscoveredPeer>::new();
        for (kind, peer) in peers {
            if !enabled.enabled(kind) {
                continue;
            }
            let key = (peer.info.device_id.clone(), kind, peer.address());
            if current
                .get(&key)
                .is_none_or(|other| peer.rtt_ms < other.rtt_ms)
            {
                current.insert(key, peer);
            }
        }
        cache.extend(current.into_iter().map(|(key, peer)| {
            (
                key,
                CachedLanPeer {
                    peer,
                    seen_at: Instant::now(),
                },
            )
        }));
        let mut peers: Vec<_> = cache
            .iter()
            .map(|((_, kind, _), entry)| (*kind, entry.peer.clone()))
            .collect();
        peers.sort_by_key(|(_, peer)| (peer.rtt_ms, peer.address()));
        peers
    }

    async fn fetch_node(&self, base: &str, token: &str) -> reqwest::Result<NodeInfo> {
        let started = Instant::now();
        let info = with_api_token(self.http.get(format!("{base}/api/v1/node")), Some(token))
            .send()
            .await?
            .error_for_status()?
            .json::<ServerNodeInfo>()
            .await?;
        Ok(NodeInfo {
            info,
            rtt_ms: started.elapsed().as_millis(),
        })
    }

    async fn server_data(
        &self,
        config: &ConnectionConfig,
    ) -> (Vec<DeviceRecord>, Option<NodeInfo>) {
        let base = &config.server_url;
        if base.is_empty() {
            return (Vec::new(), None);
        }
        let node = self.fetch_node(base, &config.api_token);
        let records = async {
            with_api_token(
                self.http.get(format!("{base}/api/v1/devices")),
                Some(&config.api_token),
            )
            .send()
            .await?
            .error_for_status()?
            .json::<Vec<DeviceRecord>>()
            .await
        };
        let (records, node) = tokio::join!(records, node);
        let records = match records {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(%error, "unable to refresh server device inventory");
                Vec::new()
            }
        };
        (records, node.ok())
    }
}

fn start_host(app: &AppHandle, (host, port): (Host, u16)) -> EmbeddedHost {
    let worker = host.clone();
    let task = tauri::async_runtime::spawn(async move {
        if let Err(error) = worker.run().await {
            tracing::warn!(%error, "embedded host stopped");
        }
    });
    let app_handle = app.clone();
    let mut lock_rx = host.remote_lock_controller().subscribe();
    let lock_watcher = tauri::async_runtime::spawn(async move {
        while lock_rx.changed().await.is_ok() {
            let status = lock_rx.borrow_and_update().clone();
            let _ = app_handle.emit("remote-session-lock-changed", &status);
            #[cfg(not(target_os = "android"))]
            if status.locked
                && status.mode == RemoteSessionLockMode::LocalFallback
                && !miryn_media::desktop_state::is_desktop_locked()
            {
                let window_handle = app_handle.clone();
                let _ = app_handle.run_on_main_thread(move || {
                    crate::tray::restore(&window_handle);
                });
            }
        }
    });
    EmbeddedHost {
        port,
        host,
        task,
        lock_watcher,
    }
}

fn load_connection_config(dir: &Path) -> Result<ConnectionConfig> {
    match std::fs::read(dir.join("config.json")) {
        Ok(data) => serde_json::from_slice(&data).context("无法读取连接配置"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ConnectionConfig {
            server_url: std::fs::read_to_string(dir.join("server-url"))
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/')
                .into(),
            ..ConnectionConfig::default()
        }),
        Err(error) => Err(error.into()),
    }
}

fn load_saved_devices(dir: &Path) -> Result<Vec<SavedDeviceRecord>> {
    match std::fs::read(dir.join("saved_devices.json")) {
        Ok(data) => serde_json::from_slice(&data).context("无法读取已保存设备"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[test]
fn saved_device_and_last_room_engine_survive_a_config_reload() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("miryn-saved-devices-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir)?;
    let result = (|| {
        assert!(load_saved_devices(&dir)?.is_empty());
        let config = ConnectionConfig {
            last_room_engine: Some("iroh".into()),
            auto_restore_room: true,
            ..ConnectionConfig::default()
        };
        write_private(&dir.join("config.json"), &serde_json::to_vec(&config)?)?;
        assert_eq!(
            load_connection_config(&dir)?.last_room_engine.as_deref(),
            Some("iroh")
        );
        assert!(load_connection_config(&dir)?.auto_restore_room);
        write_private(
            &dir.join("config.json"),
            &serde_json::to_vec(&ConnectionConfig {
                auto_restore_room: false,
                ..config
            })?,
        )?;
        assert!(!load_connection_config(&dir)?.auto_restore_room);

        let target = "miryn://connect?target=%5Bfd00%3A%3A1%5D%3A14435";
        let record = SavedDeviceRecord::new("518204901", None, target.into(), "ip_direct");
        let path = dir.join("saved_devices.json");
        write_private(&path, &serde_json::to_vec(&[record])?)?;
        let records = load_saved_devices(&dir)?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].target_input, target);
        assert_eq!(records[0].last_bridge_mode, "ip_direct");
        assert!(records[0].fallback_targets.is_empty());
        assert!(records[0].mac_address.is_none());
        assert!(records[0].wol_broadcast.is_none());
        assert!(!records[0].wol_override);
        let mut record = records.into_iter().next().unwrap();
        record.mac_address = Some("02:11:22:33:44:55".into());
        record.wol_broadcast = Some("192.168.1.255:9".into());
        record.wol_override = true;
        write_private(&path, &serde_json::to_vec(&[&record])?)?;
        let records = load_saved_devices(&dir)?;
        assert_eq!(records[0].mac_address, record.mac_address);
        assert_eq!(records[0].wol_broadcast, record.wol_broadcast);
        assert!(records[0].wol_override);
        record.mac_address = None;
        record.wol_broadcast = None;
        write_private(&path, &serde_json::to_vec(&[record])?)?;
        let records = load_saved_devices(&dir)?;
        assert!(records[0].mac_address.is_none());
        assert!(records[0].wol_override);
        write_private(&path, b"[]")?;
        assert!(load_saved_devices(&dir)?.is_empty());
        Ok(())
    })();
    std::fs::remove_dir_all(dir)?;
    result
}

#[cfg(test)]
#[test]
fn saved_mac_learning_respects_peer_fingerprint_and_manual_clear() {
    let id = "518204901";
    let device = DirectPeerInfo {
        device_id: id.into(),
        name: "LAN fixture".into(),
        platform: PlatformKind::Windows,
        os_detail: "Windows".into(),
        has_desktop: true,
        has_ssh: false,
        accepts_approval: true,
        has_temp_password: true,
        cert_sha256: "a1".repeat(32),
        mac_address: None,
    };
    let peer = LanDiscoveredPeer {
        info: device,
        peer_ip: "192.168.1.20".parse().unwrap(),
        quic_port: 14435,
        rtt_ms: 1,
        mac_address: Some("02:11:22:33:44:55".into()),
    };
    let mut record = SavedDeviceRecord::new(id, None, id.into(), "auto");
    record.fingerprint = Some("b2".repeat(32));
    assert!(!record.learn_lan_mac(&peer));
    record.fingerprint = Some(peer.info.cert_sha256.clone());
    assert!(record.learn_lan_mac(&peer));
    assert_eq!(record.mac_address, peer.mac_address);

    let mut cleared = record.clone();
    cleared.mac_address = None;
    cleared.wol_override = true;
    record.remember_wol(&cleared);
    assert!(record.mac_address.is_none());
    assert!(!record.learn_lan_mac(&peer));
}

#[cfg(test)]
#[test]
fn saved_device_paths_keep_six_distinct_recent_targets() {
    let mut previous =
        SavedDeviceRecord::new("518204901", None, "192.168.1.2".into(), "lan_direct");
    previous.fallback_targets = [
        "518204901",
        "192.168.1.2",
        "100.64.0.10",
        "10.0.0.1",
        "10.0.0.2",
        "10.0.0.3",
        "10.0.0.4",
        "10.0.0.5",
    ]
    .map(str::to_owned)
    .into();
    let mut next = SavedDeviceRecord::new("518204901", None, "518204901".into(), "auto");
    next.remember_previous_targets(&previous);
    assert_eq!(
        next.fallback_targets,
        [
            "192.168.1.2",
            "100.64.0.10",
            "10.0.0.1",
            "10.0.0.2",
            "10.0.0.3",
            "10.0.0.4"
        ]
    );
}

#[cfg(test)]
#[tokio::test]
async fn persisted_host_identity_keeps_its_quic_fingerprint() -> Result<()> {
    use miryn_transport::{quic::build_server_endpoint_with_identity, MtuController};

    let dir = std::env::temp_dir().join(format!("miryn-host-identity-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir)?;
    let result = (|| {
        let path = dir.join("host-identity.json");
        let identity = load_or_create_private(&path, ServerIdentity::generate)?;
        let saved: ServerIdentity =
            load_or_create_private(&path, || anyhow::bail!("identity was lost"))?;
        let cert = |identity| -> Result<_> {
            Ok(build_server_endpoint_with_identity(
                std::net::UdpSocket::bind("127.0.0.1:0")?,
                &MtuController::direct(),
                identity,
            )?
            .1)
        };
        assert_eq!(cert(&identity)?, cert(&saved)?);
        Ok(())
    })();
    std::fs::remove_dir_all(dir)?;
    result
}

pub(crate) fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;

    let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result.context("无法保存连接配置")
}

fn local_addresses() -> Vec<String> {
    local_lan_ipv4s()
}

fn new_iroh_secret_key() -> [u8; 32] {
    let mut key = [0; 32];
    key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    key
}

fn read_private<T>(path: &Path, decode: impl FnOnce(&[u8]) -> Result<T>) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => decode(&bytes)
            .with_context(|| format!("无法读取 {}", path.display()))
            .map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn load_or_create_private<T>(path: &Path, generate: impl FnOnce() -> Result<T>) -> Result<T>
where
    T: Serialize + serde::de::DeserializeOwned,
{
    if let Some(value) = read_private(path, |data| Ok(serde_json::from_slice(data)?))? {
        return Ok(value);
    }
    let value = generate()?;
    write_private(path, &serde_json::to_vec(&value)?)?;
    Ok(value)
}

fn load_device_id(dir: &Path) -> Result<String> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let path = dir.join("device-id");
    #[cfg(windows)]
    let fallback_id = crate::service_status::get_status_blocking()
        .map(|status| status.device_id)
        .filter(|id| id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or_else(|| (100_000_000 + Uuid::new_v4().as_u128() % 900_000_000).to_string());
    #[cfg(not(windows))]
    let fallback_id = (100_000_000 + Uuid::new_v4().as_u128() % 900_000_000).to_string();
    let id = fallback_id;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            file.write_all(id.as_bytes())?;
            Ok(id)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let stored = std::fs::read_to_string(&path)?;
            let stored = stored.trim();
            anyhow::ensure!(
                stored.len() == 9 && stored.bytes().all(|byte| byte.is_ascii_digit()),
                "invalid local device code"
            );
            Ok(stored.to_owned())
        }
        Err(error) => Err(error.into()),
    }
}

fn os_type(platform: PlatformKind) -> &'static str {
    if platform == PlatformKind::Windows {
        "windows"
    } else {
        "linux"
    }
}

fn platform_spec(platform: PlatformKind) -> &'static str {
    match platform {
        PlatformKind::Windows => "DXGI",
        PlatformKind::LinuxWayland => "PipeWire",
        PlatformKind::LinuxX11 => "XShm",
        PlatformKind::LinuxHeadless => "无桌面终端",
    }
}

fn saved_socket_ip(target: &str) -> Option<IpAddr> {
    target
        .parse::<IpAddr>()
        .ok()
        .or_else(|| {
            target
                .parse::<SocketAddr>()
                .ok()
                .map(|address| address.ip())
        })
        .filter(|ip| usable_discovery_ip(*ip))
}

fn system_mesh_kind(
    health: &MeshSnapshot,
    enabled: SavedEcoSwitches,
    ip: IpAddr,
) -> Option<MeshKind> {
    if !usable_discovery_ip(ip) {
        return None;
    }
    for kind in [
        MeshKind::Tailscale,
        MeshKind::ZeroTier,
        MeshKind::NetBird,
        MeshKind::WireGuard,
    ] {
        if !enabled.enabled(kind) {
            continue;
        }
        let Some(state) = health.get(&kind).filter(|state| state.ready()) else {
            continue;
        };
        if state
            .online_peers
            .iter()
            .any(|p| p.virtual_ip.parse::<IpAddr>() == Ok(ip))
        {
            return Some(kind);
        }
        match (kind, ip) {
            (MeshKind::ZeroTier, IpAddr::V4(ip))
                if state.discovery_subnets().any(|subnet| subnet.contains(ip)) =>
            {
                return Some(kind)
            }
            (MeshKind::Tailscale, IpAddr::V6(ip))
                if ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0] =>
            {
                return Some(kind)
            }
            _ => {}
        }
    }
    let active_cgnat = |kind| health.get(&kind).is_some_and(|state| state.ready());
    let IpAddr::V4(ip) = ip else { return None };
    if matches!(ip.octets(), [100, 64..=127, ..]) {
        for (candidate, alternative) in [
            (MeshKind::Tailscale, MeshKind::NetBird),
            (MeshKind::NetBird, MeshKind::Tailscale),
        ] {
            if enabled.enabled(candidate) && active_cgnat(candidate) && !active_cgnat(alternative) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_system_mesh_ip(health: &MeshSnapshot, ip: IpAddr) -> bool {
    let all = SavedEcoSwitches {
        tailscale: true,
        zerotier: true,
        netbird: true,
        wireguard: true,
    };
    system_mesh_kind(health, all, ip).is_some()
}

fn mesh_endpoints(
    peers: &[MeshPeer],
    health: &MeshSnapshot,
    enabled: SavedEcoSwitches,
) -> MeshEndpoints {
    let mut endpoints = crate::bridge::mesh_endpoints(peers);
    for (kind, name) in [
        (MeshKind::Tailscale, "tailscale"),
        (MeshKind::ZeroTier, "zerotier"),
        (MeshKind::NetBird, "netbird"),
    ] {
        if let Some(state) = health
            .get(&kind)
            .filter(|state| enabled.enabled(kind) && state.ready())
        {
            let entries = endpoints.entry(name.into()).or_default();
            entries.extend(state.addresses().map(|ip| ip.to_string()));
            entries.sort();
            entries.dedup();
            entries.truncate(16);
        }
    }
    endpoints
}

fn discovered_device(peer: LanDiscoveredPeer, kind: Option<MeshKind>) -> UiDevice {
    let (route, source) = kind.map_or_else(
        || ("局域网自动发现".to_owned(), "lan"),
        |kind| (format!("{} 虚拟网", kind.display_name()), "mesh"),
    );
    let mut device = direct_device(peer.info, &route, source);
    device.latency = format!("{}ms", peer.rtt_ms);
    device.lan_ips = vec![peer.peer_ip.to_string()];
    device.quic_port = Some(peer.quic_port);
    device.mac_address = peer.mac_address;
    device
}

fn mesh_device(peer: MeshPeer) -> UiDevice {
    let source = peer.provider.display_name();
    let clean_ip = peer
        .virtual_ip
        .split('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    UiDevice {
        id: format!("{source}:{}", peer.peer_id),
        name: peer.hostname,
        os: source.into(),
        os_type: "linux",
        status: "online",
        code: peer.virtual_ip,
        route: format!("{source} {}", if peer.direct { "直连" } else { "中继" }),
        route_kind: if peer.direct { "p2p" } else { "relay" },
        latency: peer
            .rtt_ms
            .map(|value| format!("{value}ms"))
            .unwrap_or_default(),
        fps: "—".into(),
        spec: "组网发现".into(),
        has_desktop: true,
        has_ssh: true,
        source: "mesh",
        mac_address: None,
        lan_ips: vec![clean_ip],
        quic_port: Some(DEFAULT_DESKTOP_QUIC_PORT),
    }
}

pub(crate) fn direct_device(info: DirectPeerInfo, route: &str, source: &'static str) -> UiDevice {
    UiDevice {
        code: format_device_id(&info.device_id),
        id: info.device_id,
        name: info.name,
        os: info.os_detail,
        os_type: os_type(info.platform),
        status: "online",
        route: route.into(),
        route_kind: "p2p",
        latency: String::new(),
        fps: "—".into(),
        spec: platform_spec(info.platform).into(),
        has_desktop: info.has_desktop,
        has_ssh: info.has_ssh,
        source,
        mac_address: info.mac_address.as_deref().and_then(normalize_wake_mac),
        lan_ips: Vec::new(),
        quic_port: None,
    }
}

pub(crate) fn server_device(record: DeviceRecord) -> UiDevice {
    let online = record.status == DeviceStatus::Online;
    let link = record.link_quality;
    let route = match (online, &link) {
        (false, _) => "离线",
        (_, Some(LinkQuality::LanDirect { .. })) => "LAN 直连",
        (_, Some(LinkQuality::MeshRelay { .. } | LinkQuality::ServerRelay { .. })) => "中继加速",
        (_, Some(_)) => "P2P 直连",
        (_, None) => "在线",
    };
    UiDevice {
        id: record.device_id.clone(),
        name: record.name,
        os: if record.os_detail.is_empty() {
            record.platform.display_os().into()
        } else {
            record.os_detail
        },
        os_type: os_type(record.platform),
        status: if online { "online" } else { "offline" },
        code: format_device_id(&record.device_id),
        route: route.into(),
        route_kind: if !online {
            "offline"
        } else if link.as_ref().is_some_and(LinkQuality::is_relay) {
            "relay"
        } else {
            "p2p"
        },
        latency: link
            .map(|quality| format!("{}ms", quality.rtt_ms()))
            .unwrap_or_default(),
        fps: "—".into(),
        spec: platform_spec(record.platform).into(),
        has_desktop: record.platform.supports_gui(),
        has_ssh: record.ssh_enabled,
        source: "server",
        mac_address: record.mac_address.as_deref().and_then(normalize_wake_mac),
        lan_ips: record.lan_ips,
        quic_port: Some(record.quic_port),
    }
}

#[cfg(target_os = "android")]
fn read_android_prop(key: &str) -> Option<String> {
    extern "C" {
        fn __system_property_get(
            name: *const std::ffi::c_char,
            value: *mut std::ffi::c_char,
        ) -> std::ffi::c_int;
    }
    let cname = std::ffi::CString::new(key).ok()?;
    let mut buf = [0u8; 128];
    let len = unsafe {
        __system_property_get(cname.as_ptr(), buf.as_mut_ptr().cast::<std::ffi::c_char>())
    };
    if len <= 0 {
        return None;
    }
    let value = std::str::from_utf8(&buf[..len as usize]).ok()?.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case("unknown")).then(|| value.to_owned())
}

fn detect_local_device_name() -> String {
    #[cfg(target_os = "android")]
    {
        for key in [
            "ro.product.marketname",
            "ro.product.odm.marketname",
            "ro.vendor.oplus.market.name",
            "ro.config.marketing_name",
            "persist.sys.device_name",
        ] {
            if let Some(name) = read_android_prop(key) {
                return name;
            }
        }
        let brand = read_android_prop("ro.product.brand");
        let model = read_android_prop("ro.product.model");
        match (brand, model) {
            (Some(b), Some(m)) => {
                if m.to_ascii_lowercase().starts_with(&b.to_ascii_lowercase()) {
                    return m;
                }
                return format!("{b} {m}");
            }
            (None, Some(m)) => return m,
            (Some(b), None) => return b,
            (None, None) => {}
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "本机".into())
}

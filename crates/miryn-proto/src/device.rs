use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// Supported desktop/server operating systems (strictly Windows 10/11 and Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformKind {
    Windows,
    LinuxX11,
    LinuxWayland,
    LinuxHeadless,
}

impl PlatformKind {
    pub fn supports_gui(&self) -> bool {
        !matches!(self, PlatformKind::LinuxHeadless)
    }

    pub fn display_os(&self) -> &'static str {
        match self {
            PlatformKind::Windows => "Windows",
            PlatformKind::LinuxX11 => "Linux X11",
            PlatformKind::LinuxWayland => "Linux Wayland",
            PlatformKind::LinuxHeadless => "Linux Headless",
        }
    }
}

/// Supported open mesh networking ecosystems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeshKind {
    EasyTier,
    Tailscale,
    ZeroTier,
    NetBird,
    WireGuard,
}

impl MeshKind {
    pub fn display_name(&self) -> &'static str {
        match self {
            MeshKind::EasyTier => "EasyTier",
            MeshKind::Tailscale => "Tailscale",
            MeshKind::ZeroTier => "ZeroTier",
            MeshKind::NetBird => "NetBird",
            MeshKind::WireGuard => "WireGuard",
        }
    }
}

/// Exact LinkQuality contract frozen from Miryn Architecture Spec Section 4.1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LinkQuality {
    LanDirect { rtt_ms: u32 },
    MeshP2P { provider: MeshKind, rtt_ms: u32 },
    MeshRelay { provider: MeshKind, rtt_ms: u32 },
    ServerP2P { rtt_ms: u32 },
    ServerRelay { node: String, rtt_ms: u32 },
}

impl LinkQuality {
    pub fn rtt_ms(&self) -> u32 {
        match self {
            LinkQuality::LanDirect { rtt_ms }
            | LinkQuality::MeshP2P { rtt_ms, .. }
            | LinkQuality::MeshRelay { rtt_ms, .. }
            | LinkQuality::ServerP2P { rtt_ms }
            | LinkQuality::ServerRelay { rtt_ms, .. } => *rtt_ms,
        }
    }

    pub fn is_relay(&self) -> bool {
        matches!(
            self,
            LinkQuality::MeshRelay { .. } | LinkQuality::ServerRelay { .. }
        )
    }

    pub fn is_mesh_encrypted(&self) -> bool {
        matches!(
            self,
            LinkQuality::MeshP2P { .. } | LinkQuality::MeshRelay { .. }
        )
    }

    /// Lower score is preferred during Happy Eyeballs route selection.
    pub fn preference_score(&self) -> u32 {
        let base_penalty: u32 = match self {
            LinkQuality::LanDirect { .. } => 0,
            LinkQuality::MeshP2P { .. } => 10,
            LinkQuality::ServerP2P { .. } => 20,
            LinkQuality::MeshRelay { .. } => 80,
            LinkQuality::ServerRelay { .. } => 100,
        };
        base_penalty.saturating_add(self.rtt_ms())
    }
}

/// Discovered peer exposed by a MeshProvider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshPeer {
    pub peer_id: String,
    pub hostname: String,
    pub virtual_ip: String,
    pub provider: MeshKind,
    pub direct: bool,
    pub rtt_ms: Option<u32>,
    pub relay_node: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStatus {
    Online,
    Offline,
}

/// Candidate network endpoint advertised by a device for Happy Eyeballs probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointCandidate {
    pub addr: String,
    pub port: u16,
    pub kind: CandidateKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Lan,
    Mesh(MeshKind),
    PublicReflexive,
    ServerRelay,
}

/// Persistent and live device record stored by miryn-server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub device_id: String,
    pub name: String,
    pub platform: PlatformKind,
    pub os_detail: String,
    pub status: DeviceStatus,
    pub lan_ips: Vec<String>,
    pub mesh_ips: Vec<String>,
    pub public_addr: Option<String>,
    pub mac_address: Option<String>,
    pub quic_port: u16,
    pub ssh_enabled: bool,
    pub vdd_supported: bool,
    pub link_quality: Option<LinkQuality>,
    pub last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterDeviceRequest {
    pub device_id: Option<String>,
    pub name: String,
    pub platform: PlatformKind,
    pub os_detail: String,
    pub lan_ips: Vec<String>,
    pub mesh_ips: Vec<String>,
    pub mac_address: Option<String>,
    pub quic_port: u16,
    pub ssh_enabled: bool,
    pub vdd_supported: bool,
    pub access_key_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterDeviceResponse {
    pub device: DeviceRecord,
    pub session_token: String,
    pub relay_quic_addr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub device_id: String,
    pub lan_ips: Vec<String>,
    pub mesh_ips: Vec<String>,
    pub public_addr: Option<String>,
    pub quic_port: u16,
    pub link_quality: Option<LinkQuality>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub ok: bool,
    pub server_time: DateTime<Utc>,
    pub observed_addr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PunchSignalRequest {
    pub from_device_id: String,
    pub to_device_id: String,
    pub candidates: Vec<EndpointCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PunchSignalResponse {
    pub session_id: String,
    pub target_online: bool,
    pub target_candidates: Vec<EndpointCandidate>,
    pub relay_ticket: Option<RelayTicket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayTicket {
    pub session_id: String,
    pub relay_addr: String,
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerNodeInfo {
    pub node_name: String,
    pub control_url: String,
    pub quic_relay_addr: String,
    pub easytier_peer_url: Option<String>,
    pub online_devices: usize,
    pub active_relays: usize,
    pub uptime_secs: u64,
}

/// Normalize a 9-digit Miryn device code (e.g. "842 910 335" -> "842910335").
pub fn normalize_device_id(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// Format a 9-digit Miryn device code for readability ("842910335" -> "842 910 335").
pub fn format_device_id(id: &str) -> String {
    let clean = normalize_device_id(id);
    if clean.len() == 9 {
        format!("{} {} {}", &clean[0..3], &clean[3..6], &clean[6..9])
    } else {
        clean
    }
}

/// Parse a host:port string safely into a SocketAddr if valid.
pub fn parse_socket_addr(addr: &str, port: u16) -> Option<SocketAddr> {
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return Some(sa);
    }
    format!("{addr}:{port}").parse::<SocketAddr>().ok()
}

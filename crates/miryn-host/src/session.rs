use std::{
    collections::HashMap,
    net::{Ipv6Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use miryn_media::{
    input::InjectOutcome,
    vdd::{validate_resolution, VddController},
};
use miryn_proto::{
    read_frame, write_frame, HeartbeatRequest, InputEvent, PlatformKind, RegisterDeviceRequest,
    RegisterDeviceResponse, RelayRole, RelayTicket, VddAction,
};
use miryn_transport::{
    quic::{
        build_server_endpoint_from_socket, build_server_endpoint_with_identity, ServerIdentity,
    },
    MtuController,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncReadExt,
    net::TcpStream,
    sync::{mpsc, oneshot, watch, Mutex, OnceCell, RwLock, Semaphore},
    task::JoinSet,
    time::{self, timeout, MissedTickBehavior},
};
use uuid::Uuid;

use crate::{
    auth::{
        authenticate_host, AuthOutcome, AuthPolicy, DirectPeerInfo, HostAuthState, AUTH_TIMEOUT,
    },
    capture::{Capture, CaptureVideo, DisplayRegion},
    clipboard::{read_for_capture, write_for_capture, MAX_CLIPBOARD_BYTES},
    config::{
        mesh_endpoints_from_env, with_api_token, CaptureConfig, HostCapabilities, HostConfig,
        MeshEndpoints,
    },
    connection::connect_relay,
    easytier_bridge::{bridge_binary, EphemeralEasyTierGuard, EphemeralMeshInvite},
    file::{receive_file, serve_download, serve_list},
    input::DesktopInput,
    lan_discovery::listen_lan_discovery,
    protocol::{
        ClientDesktopMsg, DesktopFrame, DesktopOptions, DesktopStatus, DisplayInfo,
        FramePixels, HostDesktopMsg, CURSOR_V1, RELAY_FEEDBACK_V1,
        QuicIo, TunnelOpenRequest, TunnelOpenResponse, STREAM_TAG_AUDIO, STREAM_TAG_DESKTOP,
        STREAM_TAG_FILE, STREAM_TAG_FILE_DOWNLOAD, STREAM_TAG_FILE_LIST, STREAM_TAG_MIC,
        STREAM_TAG_SSH, STREAM_TAG_TUNNEL,
    },
};

const CORE_STREAM_LIMIT: u32 = 16;
const TUNNEL_STREAM_LIMIT: u32 = 128;
const CONNECTION_STREAM_LIMIT: u32 = CORE_STREAM_LIMIT + TUNNEL_STREAM_LIMIT + 16;
const STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const SYSTEM_LOCK_ENGAGE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteSessionLockMode {
    Unlocked,
    SystemLock,
    LocalFallback,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionLockStatus {
    pub active_session: bool,
    pub locked: bool,
    pub mode: RemoteSessionLockMode,
    pub reason: Option<String>,
}

impl RemoteSessionLockStatus {
    pub fn idle() -> Self {
        Self {
            active_session: false,
            locked: false,
            mode: RemoteSessionLockMode::Unlocked,
            reason: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalLockCommand {
    Unlock,
    Reject,
}

pub struct RemoteSessionLockController {
    status: watch::Sender<RemoteSessionLockStatus>,
    action: StdMutex<Option<mpsc::Sender<LocalLockCommand>>>,
}

impl Default for RemoteSessionLockController {
    fn default() -> Self {
        let (status, _) = watch::channel(RemoteSessionLockStatus::idle());
        Self {
            status,
            action: StdMutex::new(None),
        }
    }
}

impl RemoteSessionLockController {
    pub fn status(&self) -> RemoteSessionLockStatus {
        self.status.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<RemoteSessionLockStatus> {
        self.status.subscribe()
    }

    pub fn unlock_local(&self) -> Result<()> {
        let tx = self
            .action
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(tx) = tx else {
            bail!("当前没有等待本地解锁的远程桌面会话");
        };
        tx.try_send(LocalLockCommand::Unlock)
            .map_err(|_| anyhow::anyhow!("远程桌面会话已结束"))
    }

    pub fn reject_session(&self) -> Result<()> {
        let tx = self
            .action
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(tx) = tx else {
            bail!("当前没有活动的远程桌面会话");
        };
        tx.try_send(LocalLockCommand::Reject)
            .map_err(|_| anyhow::anyhow!("远程桌面会话已结束"))
    }

    fn publish(&self, next: RemoteSessionLockStatus) {
        self.status.send_if_modified(|current| {
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
    }

    fn attach(self: &Arc<Self>, tx: mpsc::Sender<LocalLockCommand>, initial: RemoteSessionLockStatus) -> SessionLockGuard {
        *self.action.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        self.publish(initial);
        SessionLockGuard {
            controller: Arc::clone(self),
        }
    }
}

struct SessionLockGuard {
    controller: Arc<RemoteSessionLockController>,
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        *self
            .controller
            .action
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.controller.publish(RemoteSessionLockStatus::idle());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteLockGate {
    Unlocked,
    EngagingSystemLock { started_at: Instant },
    LockedBySystem,
    LocalFallback { reason: String },
}

impl RemoteLockGate {
    fn on_session_start<F>(
        enabled: bool,
        os_locked: bool,
        now: Instant,
        lock_os: F,
    ) -> Self
    where
        F: FnOnce() -> Result<()>,
    {
        if !enabled {
            return Self::Unlocked;
        }
        if os_locked {
            return Self::LockedBySystem;
        }
        match lock_os() {
            Ok(()) => Self::EngagingSystemLock { started_at: now },
            Err(error) => Self::LocalFallback {
                reason: error.to_string(),
            },
        }
    }

    fn is_blocked(&self) -> bool {
        !matches!(self, Self::Unlocked)
    }

    fn needs_poll(&self) -> bool {
        !matches!(self, Self::Unlocked)
    }

    fn observe_os_lock(&mut self, os_locked: bool, now: Instant) -> bool {
        let before = self.clone();
        match self {
            Self::Unlocked => {}
            Self::EngagingSystemLock { started_at } => {
                if os_locked {
                    *self = Self::LockedBySystem;
                } else if now.duration_since(*started_at) >= SYSTEM_LOCK_ENGAGE_TIMEOUT {
                    *self = Self::LocalFallback {
                        reason: "系统锁屏未在 3 秒内生效（可能受系统策略限制），已切换为应用内本地解锁保护".into(),
                    };
                }
            }
            Self::LockedBySystem => {
                if !os_locked {
                    *self = Self::Unlocked;
                }
            }
            Self::LocalFallback { .. } => {
                if os_locked {
                    *self = Self::LockedBySystem;
                }
            }
        }
        *self != before
    }

    fn unlock_local(&mut self) -> bool {
        if self.is_blocked() {
            *self = Self::Unlocked;
            true
        } else {
            false
        }
    }

    fn status(&self) -> RemoteSessionLockStatus {
        match self {
            Self::Unlocked => RemoteSessionLockStatus {
                active_session: true,
                locked: false,
                mode: RemoteSessionLockMode::Unlocked,
                reason: None,
            },
            Self::EngagingSystemLock { .. } | Self::LockedBySystem => RemoteSessionLockStatus {
                active_session: true,
                locked: true,
                mode: RemoteSessionLockMode::SystemLock,
                reason: Some("远程连接已建立，被控端已锁屏，等待本地解锁后开放远程操作".into()),
            },
            Self::LocalFallback { reason } => RemoteSessionLockStatus {
                active_session: true,
                locked: true,
                mode: RemoteSessionLockMode::LocalFallback,
                reason: Some(reason.clone()),
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteInputDiagnosticsSnapshot {
    pub received_moves: u64,
    pub received_buttons: u64,
    pub received_keys: u64,
    pub received_wheels: u64,
    pub blocked_view_only: u64,
    pub blocked_privacy: u64,
    pub blocked_os_lock: u64,
    pub blocked_session_lock: u64,
    pub injected_ok: u64,
    pub send_input_fallback_moves: u64,
    pub skipped_locked: u64,
    pub injected_err: u64,
    pub last_error: Option<String>,
    pub process_elevated: bool,
}

#[derive(Default)]
pub struct RemoteInputDiagnostics {
    received_moves: AtomicU64,
    received_buttons: AtomicU64,
    received_keys: AtomicU64,
    received_wheels: AtomicU64,
    blocked_view_only: AtomicU64,
    blocked_privacy: AtomicU64,
    blocked_os_lock: AtomicU64,
    blocked_session_lock: AtomicU64,
    injected_ok: AtomicU64,
    send_input_fallback_moves: AtomicU64,
    skipped_locked: AtomicU64,
    injected_err: AtomicU64,
    last_error: StdMutex<Option<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputBlockReason {
    ViewOnly,
    Privacy,
    OsLock,
    SessionLock,
}

impl RemoteInputDiagnostics {
    fn record_received(&self, event: &InputEvent) {
        match event {
            InputEvent::MouseMove { .. } => {
                self.received_moves.fetch_add(1, Ordering::Relaxed);
            }
            InputEvent::MouseButton { .. } => {
                self.received_buttons.fetch_add(1, Ordering::Relaxed);
            }
            InputEvent::Key { .. } => {
                self.received_keys.fetch_add(1, Ordering::Relaxed);
            }
            InputEvent::MouseWheel { .. } => {
                self.received_wheels.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn record_blocked(&self, reason: InputBlockReason) {
        match reason {
            InputBlockReason::ViewOnly => {
                self.blocked_view_only.fetch_add(1, Ordering::Relaxed);
            }
            InputBlockReason::Privacy => {
                self.blocked_privacy.fetch_add(1, Ordering::Relaxed);
            }
            InputBlockReason::OsLock => {
                self.blocked_os_lock.fetch_add(1, Ordering::Relaxed);
            }
            InputBlockReason::SessionLock => {
                self.blocked_session_lock.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn record_injected_ok(&self) {
        self.injected_ok.fetch_add(1, Ordering::Relaxed);
    }

    fn record_cursor_fallback(&self) {
        self.injected_ok.fetch_add(1, Ordering::Relaxed);
        self.send_input_fallback_moves
            .fetch_add(1, Ordering::Relaxed);
    }

    fn record_skipped_locked(&self) {
        self.skipped_locked.fetch_add(1, Ordering::Relaxed);
    }

    fn record_error(&self, error: &anyhow::Error) {
        self.injected_err.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.to_string());
    }

    pub fn snapshot(&self) -> RemoteInputDiagnosticsSnapshot {
        RemoteInputDiagnosticsSnapshot {
            received_moves: self.received_moves.load(Ordering::Relaxed),
            received_buttons: self.received_buttons.load(Ordering::Relaxed),
            received_keys: self.received_keys.load(Ordering::Relaxed),
            received_wheels: self.received_wheels.load(Ordering::Relaxed),
            blocked_view_only: self.blocked_view_only.load(Ordering::Relaxed),
            blocked_privacy: self.blocked_privacy.load(Ordering::Relaxed),
            blocked_os_lock: self.blocked_os_lock.load(Ordering::Relaxed),
            blocked_session_lock: self.blocked_session_lock.load(Ordering::Relaxed),
            injected_ok: self.injected_ok.load(Ordering::Relaxed),
            send_input_fallback_moves: self.send_input_fallback_moves.load(Ordering::Relaxed),
            skipped_locked: self.skipped_locked.load(Ordering::Relaxed),
            injected_err: self.injected_err.load(Ordering::Relaxed),
            last_error: self
                .last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            process_elevated: miryn_media::input::is_process_elevated(),
        }
    }

    pub fn reset(&self) {
        self.received_moves.store(0, Ordering::Relaxed);
        self.received_buttons.store(0, Ordering::Relaxed);
        self.received_keys.store(0, Ordering::Relaxed);
        self.received_wheels.store(0, Ordering::Relaxed);
        self.blocked_view_only.store(0, Ordering::Relaxed);
        self.blocked_privacy.store(0, Ordering::Relaxed);
        self.blocked_os_lock.store(0, Ordering::Relaxed);
        self.blocked_session_lock.store(0, Ordering::Relaxed);
        self.injected_ok.store(0, Ordering::Relaxed);
        self.send_input_fallback_moves.store(0, Ordering::Relaxed);
        self.skipped_locked.store(0, Ordering::Relaxed);
        self.injected_err.store(0, Ordering::Relaxed);
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[derive(Clone)]
pub struct Host {
    config: Arc<HostConfig>,
    direct: Endpoint,
    http: reqwest::Client,
    cert_sha256: String,
    desktop: Arc<Semaphore>,
    connections: Arc<Semaphore>,
    auth: Arc<RwLock<HostAuthState>>,
    platform: Arc<OnceCell<PlatformKind>>,
    mesh_endpoints: Arc<RwLock<MeshEndpoints>>,
    mesh_sessions: Arc<Mutex<HashMap<Uuid, oneshot::Sender<()>>>>,
    recv_dir: Arc<RwLock<PathBuf>>,
    capabilities: Arc<RwLock<HostCapabilities>>,
    lock_on_connect: Arc<AtomicBool>,
    remote_lock: Arc<RemoteSessionLockController>,
    input_diag: Arc<RemoteInputDiagnostics>,
    #[cfg(target_os = "windows")]
    sas_handler: Arc<StdMutex<Option<miryn_media::input::SasHandler>>>,
}

fn bind_direct_socket(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    if addr.is_ipv4() && addr.ip().is_unspecified() {
        let dual_stack = || -> std::io::Result<UdpSocket> {
            use socket2::{Domain, Protocol, Socket, Type};
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            socket.set_only_v6(false)?;
            socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, addr.port())).into())?;
            Ok(socket.into())
        };
        match dual_stack() {
            Ok(socket) => return Ok(socket),
            Err(error) => tracing::debug!(%error, "falling back to IPv4 listener"),
        }
    }
    UdpSocket::bind(addr)
}

impl Host {
    pub fn bind(config: HostConfig) -> Result<Self> {
        Self::bind_with_auth(config, AuthPolicy::default())
    }

    pub fn bind_with_auth(config: HostConfig, policy: AuthPolicy) -> Result<Self> {
        Self::bind_with_identity(config, policy, None)
    }

    pub fn bind_with_identity(
        config: HostConfig,
        mut policy: AuthPolicy,
        identity: Option<&ServerIdentity>,
    ) -> Result<Self> {
        if policy.fixed_password.is_none() && !config.access_key.trim().is_empty() {
            policy.fixed_password = Some(config.access_key.clone());
        }
        let socket = bind_direct_socket(config.bind)?;
        let mtu = MtuController::direct();
        let (direct, cert) = match identity {
            Some(identity) => build_server_endpoint_with_identity(socket, &mtu, identity)?,
            None => build_server_endpoint_from_socket(socket, &mtu)?,
        };
        let recv_dir = Arc::new(RwLock::new(config.recv_dir.clone()));
        let lock_on_connect = Arc::new(AtomicBool::new(config.capture.lock_on_connect));
        Ok(Self {
            config: Arc::new(config),
            direct,
            cert_sha256: hex::encode(Sha256::digest(cert.as_ref())),
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(4))
                .timeout(Duration::from_secs(4))
                .build()?,
            desktop: Arc::new(Semaphore::new(1)),
            connections: Arc::new(Semaphore::new(32)),
            auth: Arc::new(RwLock::new(HostAuthState::new(policy))),
            platform: Arc::default(),
            mesh_endpoints: Arc::new(RwLock::new(mesh_endpoints_from_env())),
            mesh_sessions: Arc::default(),
            recv_dir,
            capabilities: Arc::new(RwLock::new(HostCapabilities::from_env())),
            lock_on_connect,
            remote_lock: Arc::new(RemoteSessionLockController::default()),
            input_diag: Arc::new(RemoteInputDiagnostics::default()),
            #[cfg(target_os = "windows")]
            sas_handler: Arc::new(StdMutex::new(None)),
        })
    }

    #[cfg(target_os = "windows")]
    pub fn set_sas_handler(&self, handler: Option<miryn_media::input::SasHandler>) {
        *self.sas_handler.lock().unwrap_or_else(|e| e.into_inner()) = handler;
    }

    pub fn auth_state(&self) -> Arc<RwLock<HostAuthState>> {
        self.auth.clone()
    }

    pub fn remote_lock_controller(&self) -> Arc<RemoteSessionLockController> {
        self.remote_lock.clone()
    }

    pub fn input_diagnostics(&self) -> RemoteInputDiagnosticsSnapshot {
        self.input_diag.snapshot()
    }

    pub fn reset_input_diagnostics(&self) {
        self.input_diag.reset();
    }

    pub fn set_lock_on_connect(&self, enabled: bool) {
        self.lock_on_connect.store(enabled, Ordering::Release);
    }

    pub fn lock_on_connect(&self) -> bool {
        self.lock_on_connect.load(Ordering::Acquire)
    }

    pub async fn set_capabilities(&self, capabilities: HostCapabilities) {
        *self.capabilities.write().await = capabilities;
    }

    pub async fn capabilities(&self) -> HostCapabilities {
        *self.capabilities.read().await
    }

    pub async fn set_recv_dir(&self, dir: PathBuf) {
        *self.recv_dir.write().await = dir;
    }

    pub fn certificate_sha256(&self) -> &str {
        &self.cert_sha256
    }

    pub async fn set_mesh_endpoints(&self, endpoints: MeshEndpoints) {
        *self.mesh_endpoints.write().await = endpoints;
    }

    pub fn local_addr(&self) -> Result<std::net::SocketAddr> {
        Ok(self.direct.local_addr()?)
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        with_api_token(request, self.config.api_token.as_deref())
    }

    pub async fn run(&self) -> Result<()> {
        let local = self.local_addr()?;
        let mode = if self.config.server_url.is_empty() {
            "serverless"
        } else {
            "registered"
        };
        tracing::info!(
            device_id = %self.config.device_id, addr = %local,
            cert_sha256 = %&self.cert_sha256[..12], mode,
            "Miryn host listening"
        );
        let mut tasks = JoinSet::new();
        let host = self.clone();
        tasks.spawn(async move { host.listen_direct().await });
        let host = self.clone();
        tasks.spawn(async move {
            if let Err(error) =
                listen_lan_discovery(host.direct_peer_info().await, local.port()).await
            {
                tracing::debug!(%error, "LAN discovery listener unavailable");
            }
            // Discovery is optional. Keep the direct listener alive when discovery cannot bind.
            std::future::pending::<Result<()>>().await
        });
        if !self.config.server_url.is_empty() {
            let binary = if local.ip().is_unspecified() || local.ip().is_loopback() {
                bridge_binary().await
            } else {
                None
            };
            let easytier_ready = binary.is_some();
            let (token_tx, token_rx) = watch::channel(None);
            let host = self.clone();
            tasks.spawn(async move { host.maintain_registration(easytier_ready, token_tx).await });
            let host = self.clone();
            tasks.spawn(async move { host.poll_relay().await });
            let host = self.clone();
            tasks.spawn(async move { host.poll_tcp_relay().await });
            if let Some(binary) = binary {
                let host = self.clone();
                tasks.spawn(async move { host.poll_mesh_invites(binary, token_rx).await });
            }
        }
        tasks
            .join_next()
            .await
            .context("host has no running services")??
    }

    async fn platform(&self) -> PlatformKind {
        *self.platform.get_or_init(|| self.detect_platform()).await
    }

    async fn detect_platform(&self) -> PlatformKind {
        #[cfg(target_os = "linux")]
        if timeout(
            Duration::from_secs(2),
            crate::capture::x11::geometry(&self.config.capture),
        )
        .await
        .is_ok_and(|result| result.is_ok())
        {
            return PlatformKind::LinuxX11;
        }
        miryn_media::detect_platform()
    }

    fn os_detail(platform: PlatformKind) -> String {
        if cfg!(target_os = "android") {
            "Android".into()
        } else {
            platform.display_os().into()
        }
    }

    async fn direct_peer_info(&self) -> DirectPeerInfo {
        let platform = self.platform().await;
        let auth = self.auth.read().await;
        DirectPeerInfo {
            device_id: self.config.device_id.clone(),
            name: self
                .config
                .name
                .chars()
                .filter(|ch| !ch.is_control())
                .take(50)
                .collect(),
            platform,
            os_detail: Self::os_detail(platform),
            has_desktop: self.config.capture.mock || platform.supports_gui(),
            has_ssh: !cfg!(target_os = "android"),
            accepts_approval: auth.approval_handler.is_some(),
            has_temp_password: auth.has_temp_password(),
            cert_sha256: self.cert_sha256.clone(),
            mac_address: crate::lan_discovery::primary_lan_mac(),
        }
    }

    async fn maintain_registration(
        &self,
        easytier_ready: bool,
        tokens: watch::Sender<Option<String>>,
    ) -> Result<()> {
        let addr = self.local_addr()?;
        let platform = self.platform().await;
        let registration = RegisterDeviceRequest {
            device_id: Some(self.config.device_id.clone()),
            name: self.config.name.clone(),
            platform,
            os_detail: Self::os_detail(platform),
            lan_ips: self.config.lan_ips.clone(),
            mesh_ips: vec![],
            mac_address: crate::lan_discovery::primary_lan_mac(),
            quic_port: addr.port(),
            ssh_enabled: !cfg!(target_os = "android"),
            vdd_supported: platform.supports_gui(),
            access_key_hash: None,
        };
        let heartbeat = HeartbeatRequest {
            device_id: self.config.device_id.clone(),
            lan_ips: self.config.lan_ips.clone(),
            mesh_ips: vec![],
            public_addr: None,
            quic_port: addr.port(),
            link_quality: None,
        };
        let mut retry = Duration::from_secs(1);
        loop {
            let result = async {
                let registered: RegisterDeviceResponse = self
                    .authorized(self.http.post(format!(
                        "{}/api/v1/devices/register",
                        self.config.server_url
                    )))
                    .json(&registration)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok::<_, reqwest::Error>(registered.session_token)
            }
            .await;
            let token = match result {
                Ok(token) => token,
                Err(error) => {
                    tracing::warn!(%error, "device registration failed");
                    time::sleep(retry).await;
                    retry = (retry * 2).min(Duration::from_secs(15));
                    continue;
                }
            };
            self.publish_certificate().await;
            self.publish_capabilities(easytier_ready, &token).await;
            tokens.send_replace(Some(token.clone()));
            retry = Duration::from_secs(1);
            tracing::info!(device_id = %self.config.device_id, %addr, "Miryn host registered");
            let until = time::Instant::now() + Duration::from_secs(23 * 3600);
            let mut heartbeats = 0;
            loop {
                time::sleep(Duration::from_secs(15)).await;
                if time::Instant::now() >= until {
                    break;
                }
                let result = async {
                    self.authorized(self.http.post(format!(
                        "{}/api/v1/devices/heartbeat",
                        self.config.server_url
                    )))
                    .json(&heartbeat)
                    .send()
                    .await?
                    .error_for_status()?;
                    Ok::<_, reqwest::Error>(())
                }
                .await;
                if let Err(error) = result {
                    tracing::warn!(%error, "heartbeat failed; registering again");
                    break;
                }
                heartbeats += 1;
                if heartbeats == 4 {
                    self.publish_certificate().await;
                    heartbeats = 0;
                }
                self.publish_capabilities(easytier_ready, &token).await;
            }
        }
    }

    async fn publish_certificate(&self) {
        let result = self
            .authorized(self.http.post(format!(
                "{}/api/v1/devices/{}/cert",
                self.config.server_url, self.config.device_id
            )))
            .json(&serde_json::json!({ "cert_sha256": self.cert_sha256 }))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status);
        if let Err(error) = result {
            tracing::debug!(%error, "could not publish device certificate fingerprint");
        }
    }

    async fn publish_capabilities(&self, easytier_ready: bool, token: &str) {
        let (approval, password) = {
            let auth = self.auth.read().await;
            (auth.approval_handler.is_some(), auth.has_temp_password())
        };
        let endpoints = self.mesh_endpoints.read().await.clone();
        let response = self
            .http
            .post(format!(
                "{}/api/v1/devices/{}/capabilities",
                self.config.server_url, self.config.device_id
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "device_id": self.config.device_id,
                "easytier_ready": easytier_ready,
                "mesh_endpoints": endpoints,
                "accepts_interactive_approval": approval,
                "has_temp_password": password,
            }))
            .send()
            .await;
        match response {
            Ok(response)
                if response.status().is_success()
                    || response.status() == reqwest::StatusCode::NOT_FOUND => {}
            Ok(response) => {
                tracing::debug!(status = %response.status(), "device capabilities were rejected")
            }
            Err(error) => tracing::debug!(%error, "could not publish device capabilities"),
        }
    }

    async fn poll_mesh_invites(
        &self,
        binary: PathBuf,
        mut tokens: watch::Receiver<Option<String>>,
    ) -> Result<()> {
        let url = format!(
            "{}/api/v1/bridge/easytier/pending/{}?wait_ms=25000",
            self.config.server_url, self.config.device_id
        );
        let mut workers = JoinSet::new();
        loop {
            let token = tokens
                .wait_for(Option::is_some)
                .await?
                .clone()
                .context("device token missing")?;
            let pending = async {
                self.http
                    .get(&url)
                    .bearer_auth(token)
                    .timeout(Duration::from_secs(30))
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Vec<EphemeralMeshInvite>>()
                    .await
            };
            tokio::pin!(pending);
            let started = time::Instant::now();
            let invites = loop {
                tokio::select! {
                    Some(_) = workers.join_next() => {}
                    result = &mut pending => break result,
                }
            };
            match invites {
                Ok(invites) if !invites.is_empty() => {
                    for invite in invites {
                        if workers.len() >= 8 {
                            break;
                        }
                        let binary = binary.clone();
                        let host = self.clone();
                        workers.spawn(async move {
                            if let Err(error) = host.join_mesh(&binary, invite).await {
                                tracing::debug!(%error, "EasyTier host bridge ended");
                            }
                        });
                    }
                }
                _ => time::sleep_until(started + Duration::from_secs(1)).await,
            }
        }
    }

    async fn join_mesh(&self, binary: &Path, invite: EphemeralMeshInvite) -> Result<()> {
        let id = Uuid::parse_str(&invite.invite_id)?;
        let remaining = invite.remaining()?;
        anyhow::ensure!(
            self.local_addr()?.port() == invite.target_quic_port,
            "stale EasyTier target port"
        );
        let (send, recv) = oneshot::channel();
        let mut guard = EphemeralEasyTierGuard::join_host(binary, &invite)?;
        self.mesh_sessions.lock().await.insert(id, send);
        let result = tokio::select! {
            result = guard.wait() => result,
            _ = time::sleep(remaining) => Ok(()),
            _ = recv => Ok(()),
        };
        self.mesh_sessions.lock().await.remove(&id);
        guard.shutdown().await;
        result
    }

    async fn listen_direct(&self) -> Result<()> {
        let mut workers = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = workers.join_next() => {},
                incoming = self.direct.accept() => {
                    let Some(incoming) = incoming else { return Ok(()); };
                    let Ok(permit) = self.connections.clone().try_acquire_owned() else { incoming.refuse(); continue; };
                    let host = self.clone();
                    workers.spawn(async move {
                        let _permit = permit;
                        let result = async {
                            let connection = timeout(AUTH_TIMEOUT, incoming).await??;
                            host.serve(connection, None).await
                        }.await;
                        if let Err(error) = result { tracing::debug!(%error, "direct session ended"); }
                    });
                }
            }
        }
    }

    async fn poll_relay(&self) -> Result<()> {
        let url = format!(
            "{}/api/v1/signaling/pending/{}?wait_ms=25000",
            self.config.server_url, self.config.device_id
        );
        let mut workers = JoinSet::new();
        loop {
            let poll_started = time::Instant::now();
            let pending = async {
                self.authorized(self.http.get(&url))
                    .timeout(Duration::from_secs(30))
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Vec<RelayTicket>>()
                    .await
            };
            tokio::pin!(pending);
            let tickets = loop {
                tokio::select! {
                    Some(_) = workers.join_next() => {}
                    tickets = &mut pending => break tickets,
                }
            };
            match tickets {
                Ok(tickets) if tickets.is_empty() => {
                    // Earlier control planes can return an empty queue without waiting.
                    time::sleep_until(poll_started + Duration::from_secs(1)).await;
                }
                Ok(tickets) => {
                    for ticket in tickets {
                        let Ok(permit) = self.connections.clone().try_acquire_owned() else {
                            break;
                        };
                        let host = self.clone();
                        workers.spawn(async move {
                            let _permit = permit;
                            let result = async {
                                let peer =
                                    connect_relay(&ticket, &host.config.device_id, RelayRole::Host)
                                        .await?;
                                host.serve(peer.connection.clone(), Some(&ticket.session_id))
                                    .await
                            }
                            .await;
                            if let Err(error) = result {
                                tracing::debug!(%error, "relay session ended");
                            }
                        });
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "relay queue unavailable");
                    time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    async fn poll_tcp_relay(&self) -> Result<()> {
        let url = format!(
            "{}/api/v1/signaling/pending-tcp/{}?wait_ms=25000",
            self.config.server_url, self.config.device_id
        );
        let mut workers = JoinSet::new();
        loop {
            let poll_started = time::Instant::now();
            let pending = async {
                let response = self
                    .authorized(self.http.get(&url))
                    .timeout(Duration::from_secs(30))
                    .send()
                    .await?;
                if response.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok::<_, reqwest::Error>(None);
                }
                let tickets = response.error_for_status()?.json::<Vec<RelayTicket>>().await?;
                Ok(Some(tickets))
            };
            tokio::pin!(pending);
            let outcome = loop {
                tokio::select! {
                    Some(_) = workers.join_next() => {}
                    outcome = &mut pending => break outcome,
                }
            };
            match outcome {
                Ok(None) => {
                    // Older control planes without TCP/WS relay return 404; back off quietly.
                    time::sleep(Duration::from_secs(60)).await;
                }
                Ok(Some(tickets)) if tickets.is_empty() => {
                    time::sleep_until(poll_started + Duration::from_secs(1)).await;
                }
                Ok(Some(tickets)) => {
                    let Ok(bound) = self.local_addr() else {
                        time::sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    for ticket in tickets {
                        let Ok(permit) = self.connections.clone().try_acquire_owned() else {
                            break;
                        };
                        let server_url = self.config.server_url.clone();
                        workers.spawn(async move {
                            let _permit = permit;
                            if let Err(error) =
                                crate::ws_relay::run_ws_host(&server_url, &ticket, bound).await
                            {
                                tracing::debug!(%error, "TCP/WS relay bridge ended");
                            }
                        });
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "TCP/WS relay queue unavailable");
                    time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    }

    async fn serve(&self, connection: Connection, relay_id: Option<&str>) -> Result<()> {
        let direct = if relay_id.is_none() {
            Some(self.direct_peer_info().await)
        } else {
            None
        };
        let invite = match authenticate_host(
            &connection,
            &self.config.device_id,
            &self.auth,
            relay_id,
            direct.as_ref(),
        )
        .await
        {
            Ok(AuthOutcome::Authenticated(invite)) => invite,
            Ok(AuthOutcome::Probed) => return Ok(()),
            Err(error) => {
                connection.close(1u32.into(), b"authentication failed");
                return Err(error);
            }
        };
        let _mesh_session = match invite {
            Some(id)
                if relay_id.is_none()
                    && connection
                        .remote_address()
                        .ip()
                        .to_canonical()
                        .is_loopback() =>
            {
                self.mesh_sessions.lock().await.remove(&id)
            }
            _ => None,
        };
        connection.set_max_concurrent_bi_streams(CONNECTION_STREAM_LIMIT.into());
        let core = Arc::new(Semaphore::new(CORE_STREAM_LIMIT as usize));
        let tunnels = Arc::new(Semaphore::new(TUNNEL_STREAM_LIMIT as usize));
        let mut channels = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                Some(_) = channels.join_next() => {},
                incoming = connection.accept_bi() => {
                    let Ok((mut send, mut recv)) = incoming else { break; };
                    if channels.len() >= CONNECTION_STREAM_LIMIT as usize {
                        reject_stream(&mut send, &mut recv);
                        continue;
                    }
                    let host = self.clone();
                    let core = core.clone();
                    let tunnels = tunnels.clone();
                    let conn = connection.clone();
                    let is_relay = relay_id.is_some();
                    channels.spawn(async move {
                        let tag = timeout(STREAM_HEADER_TIMEOUT, recv.read_u8()).await;
                        let Ok(Ok(tag)) = tag else {
                            reject_stream(&mut send, &mut recv);
                            return;
                        };
                        let limit = if tag == STREAM_TAG_TUNNEL { tunnels } else { core };
                        let Ok(_permit) = limit.try_acquire_owned() else {
                            reject_stream(&mut send, &mut recv);
                            return;
                        };
                        if let Err(error) = host.channel(tag, send, recv, conn, is_relay).await {
                            tracing::debug!(%error, "host stream ended");
                        }
                    });
                }
            }
        }
        // Let PTY and desktop streams unwind on EOF before aborting stalled workers.
        let _ = timeout(Duration::from_secs(5), async {
            while channels.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }

    async fn channel(
        &self,
        tag: u8,
        mut send: SendStream,
        mut recv: RecvStream,
        connection: Connection,
        is_relay: bool,
    ) -> Result<()> {
        let caps = *self.capabilities.read().await;
        match tag {
            STREAM_TAG_DESKTOP => {
                send.set_priority(10)?;
                if !caps.desktop {
                    write_frame(
                        &mut send,
                        &HostDesktopMsg::Error("被控端策略已禁用远程桌面".into()),
                    )
                    .await?;
                    send.finish()?;
                    let _ = recv.stop(0u32.into());
                    return Ok(());
                }
                let Ok(Ok(_permit)) =
                    timeout(Duration::from_millis(1500), self.desktop.acquire()).await
                else {
                    write_frame(
                        &mut send,
                        &HostDesktopMsg::Error("远端桌面已有活动会话".into()),
                    )
                    .await?;
                    send.finish()?;
                    let _ = recv.stop(0u32.into());
                    return Ok(());
                };
                #[cfg(target_os = "windows")]
                let sas_handler = self
                    .sas_handler
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                serve_desktop(
                    send,
                    recv,
                    self.config.capture.clone(),
                    caps,
                    connection,
                    is_relay,
                    self.lock_on_connect.load(Ordering::Acquire),
                    self.remote_lock.clone(),
                    self.input_diag.clone(),
                    #[cfg(target_os = "windows")]
                    sas_handler,
                )
                .await
            }
            STREAM_TAG_SSH => {
                if !caps.ssh {
                    reject_stream(&mut send, &mut recv);
                    bail!("SSH stream disabled by host capability policy");
                }
                miryn_ssh::serve_ssh_stream(QuicIo(send, recv)).await
            }
            STREAM_TAG_FILE => {
                if !caps.file_upload {
                    reject_stream(&mut send, &mut recv);
                    bail!("file upload disabled by host capability policy");
                }
                let dir = self.recv_dir.read().await.clone();
                receive_file(send, recv, &dir).await
            }
            STREAM_TAG_FILE_LIST => {
                if !caps.file_download {
                    reject_stream(&mut send, &mut recv);
                    bail!("file browsing disabled by host capability policy");
                }
                let dir = self.recv_dir.read().await.clone();
                serve_list(send, recv, &dir).await
            }
            STREAM_TAG_FILE_DOWNLOAD => {
                if !caps.file_download {
                    reject_stream(&mut send, &mut recv);
                    bail!("file download disabled by host capability policy");
                }
                let dir = self.recv_dir.read().await.clone();
                serve_download(send, recv, &dir).await
            }
            STREAM_TAG_AUDIO => {
                if !caps.audio {
                    reject_stream(&mut send, &mut recv);
                    bail!("remote audio disabled by host capability policy");
                }
                crate::audio::serve(send, self.config.capture.mock).await
            }
            STREAM_TAG_MIC => {
                if !caps.mic {
                    reject_stream(&mut send, &mut recv);
                    bail!("remote mic disabled by host capability policy");
                }
                match crate::audio::receive_mic(recv, self.config.capture.mock).await {
                    Ok(()) => Ok(send.finish()?),
                    Err(error) => {
                        let _ = send.reset(1u32.into());
                        Err(error)
                    }
                }
            }
            STREAM_TAG_TUNNEL => {
                if !caps.tunnel {
                    write_frame(
                        &mut send,
                        &TunnelOpenResponse {
                            accepted: false,
                            reason: Some("被控端策略已禁用端口隧道转发".into()),
                        },
                    )
                    .await?;
                    send.finish()?;
                    let _ = recv.stop(0u32.into());
                    return Ok(());
                }
                serve_tunnel(send, recv).await
            }
            _ => {
                reject_stream(&mut send, &mut recv);
                bail!("unrecognized host stream")
            }
        }
    }
}

fn reject_stream(send: &mut SendStream, recv: &mut RecvStream) {
    let _ = send.reset(1u32.into());
    let _ = recv.stop(1u32.into());
}

async fn open_tunnel_target(recv: &mut RecvStream) -> Result<TcpStream> {
    let request: TunnelOpenRequest = timeout(STREAM_HEADER_TIMEOUT, async {
        // The standard length-prefixed bincode format with a small per-request allocation.
        let len = recv.read_u32().await? as usize;
        ensure!(len <= 4096, "隧道请求过大");
        let mut payload = vec![0; len];
        recv.read_exact(&mut payload).await?;
        Ok::<_, anyhow::Error>(bincode::deserialize(&payload)?)
    })
    .await
    .context("读取隧道请求超时")??;
    ensure!(request.tcp, "暂仅支持 TCP 隧道");
    let host = request.target_host.trim();
    ensure!(
        !host.is_empty() && request.target_port != 0,
        "无效的隧道目标地址或端口"
    );
    Ok(timeout(
        Duration::from_secs(10),
        TcpStream::connect((host, request.target_port)),
    )
    .await
    .context("连接隧道目标超时")??)
}

async fn serve_tunnel(mut send: SendStream, mut recv: RecvStream) -> Result<()> {
    let mut tcp = match open_tunnel_target(&mut recv).await {
        Ok(tcp) => tcp,
        Err(error) => {
            write_frame(
                &mut send,
                &TunnelOpenResponse {
                    accepted: false,
                    reason: Some(error.to_string()),
                },
            )
            .await?;
            send.finish()?;
            let _ = recv.stop(0u32.into());
            return Ok(());
        }
    };
    write_frame(
        &mut send,
        &TunnelOpenResponse {
            accepted: true,
            reason: None,
        },
    )
    .await?;
    tokio::io::copy_bidirectional(&mut QuicIo(send, recv), &mut tcp).await?;
    Ok(())
}

struct CaptureTarget {
    region: DisplayRegion,
    resolution: Option<(u32, u32)>,
    vdd_active: bool,
    vdd_simulated: bool,
}

struct DesktopDisplays {
    physical: Vec<DisplayRegion>,
    primary: DisplayRegion,
    extended_index: u32,
    extended: Option<DisplayInfo>,
    selected_index: u32,
    resolution: Option<(u32, u32)>,
    vdd: Option<VddController>,
    legacy_vdd: bool,
}

impl DesktopDisplays {
    fn new(physical: Vec<DisplayRegion>, vdd: VddController) -> Self {
        let primary = physical
            .iter()
            .find(|display| display.info.primary)
            .unwrap_or(&physical[0])
            .clone();
        let extended_index = physical
            .iter()
            .map(|display| display.info.index)
            .max()
            .unwrap_or(0)
            + 1;
        Self {
            physical,
            selected_index: primary.info.index,
            primary,
            extended_index,
            extended: None,
            resolution: None,
            vdd: Some(vdd),
            legacy_vdd: false,
        }
    }

    fn list(&self) -> Vec<DisplayInfo> {
        self.physical
            .iter()
            .map(|display| display.info.clone())
            .chain(self.extended.iter().cloned())
            .collect()
    }

    fn select(&mut self, index: u32) -> bool {
        if self
            .extended
            .as_ref()
            .is_some_and(|display| display.index == index)
            || self
                .physical
                .iter()
                .any(|display| display.info.index == index)
        {
            self.selected_index = index;
            return true;
        }
        false
    }

    #[cfg(target_os = "windows")]
    fn recover_disconnected_display(
        &mut self,
        output: &str,
        mut physical: Vec<DisplayRegion>,
    ) -> bool {
        if physical.is_empty()
            || self.target().region.output.as_deref() != Some(output)
            || !self
                .physical
                .iter()
                .any(|display| display.output.as_deref() == Some(output))
        {
            return false;
        }
        let surviving = physical.iter().find(|d| d.output.as_deref() == Some(output));
        if let Some(current) = surviving {
            let previous = self.target();
            let old = &previous.region;
            if (old.x, old.y, old.info.width, old.info.height)
                == (current.x, current.y, current.info.width, current.info.height)
            {
                return false;
            }
        }
        let keep_selection = surviving.is_some();
        // Keep surviving display indices and do not reuse the removed ID in the new list.
        let mut next_index = self
            .physical
            .iter()
            .map(|display| display.info.index)
            .chain(std::iter::once(self.extended_index))
            .max()
            .unwrap_or(0)
            + 1;
        for display in &mut physical {
            if let Some(old) = self
                .physical
                .iter()
                .find(|old| old.output == display.output)
            {
                display.info.index = old.info.index;
            } else {
                display.info.index = next_index;
                next_index += 1;
            }
        }
        self.primary = physical
            .iter()
            .find(|display| display.info.primary)
            .unwrap_or(&physical[0])
            .clone();
        if !keep_selection {
            self.selected_index = self.primary.info.index;
        }
        self.physical = physical;
        true
    }

    fn target(&self) -> Arc<CaptureTarget> {
        let physical = self
            .physical
            .iter()
            .find(|display| display.info.index == self.selected_index)
            .unwrap_or(&self.primary);
        let extended = self
            .extended
            .as_ref()
            .filter(|display| display.index == self.selected_index);
        let native = self.vdd.as_ref().and_then(VddController::native_display);
        let resolution = if self.extended.is_none() || extended.is_some() {
            self.resolution
        } else {
            None
        };
        let resolution = resolution.or_else(|| {
            if self.legacy_vdd && native.is_some() {
                self.vdd
                    .as_ref()
                    .map(|vdd| (vdd.status().width, vdd.status().height))
            } else {
                None
            }
        });
        #[cfg(target_os = "android")]
        let region = physical.clone();
        #[cfg(not(target_os = "android"))]
        let region = match (resolution, native) {
            (Some((width, height)), Some(native)) => {
                let mut info = extended.unwrap_or(&physical.info).clone();
                info.width = width;
                info.height = height;
                DisplayRegion::virtual_output(info, native)
            }
            _ => physical.clone(),
        };
        Arc::new(CaptureTarget {
            region,
            resolution,
            vdd_active: self.resolution.is_some() || self.legacy_vdd,
            vdd_simulated: native.is_none() && (self.legacy_vdd || self.resolution.is_some()),
        })
    }

    async fn apply_mode(&mut self, mode: Option<(u32, u32, u32)>, extend: bool) -> Result<()> {
        let mut vdd = self
            .vdd
            .take()
            .context("missing virtual display controller")?;
        self.vdd = Some(
            tokio::task::spawn_blocking(move || {
                match mode {
                    Some((width, height, refresh_hz)) if extend => {
                        vdd.extend(width, height, refresh_hz)?
                    }
                    Some((width, height, refresh_hz)) => {
                        vdd.apply(VddAction::CreateVirtualDisplay {
                            width,
                            height,
                            refresh_hz,
                        })?
                    }
                    None => vdd.apply(VddAction::RemoveVirtualDisplay)?,
                };
                Ok::<_, anyhow::Error>(vdd)
            })
            .await??,
        );
        Ok(())
    }

    async fn set_legacy(&mut self, enabled: bool, config: &CaptureConfig) -> Result<()> {
        let (width, height) = (config.width, config.height);
        let mode = (enabled && validate_resolution(width, height, 60).is_ok())
            .then_some((width, height, 60));
        self.apply_mode(mode, false).await?;
        self.legacy_vdd = enabled;
        Ok(())
    }

    async fn configure(&mut self, mode: Option<(u32, u32, u32)>, extend: bool) -> Result<()> {
        self.apply_mode(mode, extend).await?;
        if self.extended.take().is_some() || mode.is_none() {
            self.selected_index = self.primary.info.index;
        }
        self.legacy_vdd = false;
        self.resolution = mode.map(|(width, height, _)| (width, height));
        if let Some((width, height)) = self.resolution.filter(|_| extend) {
            self.selected_index = self.extended_index;
            self.extended = Some(DisplayInfo {
                index: self.extended_index,
                name: format!("Miryn 无线副屏 ({width}×{height})"),
                width,
                height,
                primary: false,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CodecPreference {
    viewport: Option<(u32, u32)>,
    prefer_h264: bool,
    fps: u32,
    relay: bool,
}

impl CodecPreference {
    fn for_link(prefer_h264: bool, fps: u32, relay: bool) -> Self {
        Self {
            prefer_h264,
            fps: fps.clamp(1, 120),
            viewport: None,
            relay,
        }
    }

    fn frame_interval(self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.fps))
    }
}

/// QUIC's local write completion only covers the first hop of a relay.
/// Allow about 100 ms of H.264 frames at high rates, or one independent image.
#[derive(Default)]
struct RelayWindow {
    pending: std::collections::VecDeque<(u64, time::Instant, bool)>,
}

impl RelayWindow {
    fn full(&self, fps: u32) -> bool {
        let limit = fps.div_ceil(10).clamp(3, 12) as usize;
        self.pending.len() >= limit || self.pending.iter().any(|entry| entry.2)
    }

    fn deadline(&self) -> Option<time::Instant> {
        self.pending.front().map(|entry| entry.1 + Duration::from_secs(10))
    }

    fn sent(&mut self, id: u64, independent: bool, now: time::Instant) {
        self.pending.push_back((id, now, independent));
    }

    fn acknowledge(&mut self, id: u64) -> Option<Duration> {
        let mut delay = None;
        while self.pending.front().is_some_and(|entry| entry.0 <= id) {
            let (_, sent_at, _) = self.pending.pop_front()?;
            delay = Some(sent_at.elapsed());
        }
        delay
    }
}

/// Live AIMD bitrate scale controller driven by QUIC send latency and RTT.
struct AdaptiveBitrate {
    scale_pct: u16,
    last_step_down: Option<Instant>,
    healthy_since: Option<Instant>,
    last_step_up: Option<Instant>,
}

impl AdaptiveBitrate {
    fn new(is_relay: bool) -> Self {
        Self {
            scale_pct: if is_relay { 75 } else { 100 },
            last_step_down: None,
            healthy_since: None,
            last_step_up: None,
        }
    }

    fn scale_pct(&self) -> u16 {
        self.scale_pct
    }

    fn observe(&mut self, send_ms: f32, rtt_ms: f32, now: Instant) -> u16 {
        let congested = send_ms > 28.0 || rtt_ms > 110.0;
        let healthy = send_ms < 12.0 && rtt_ms < 60.0;
        if congested {
            self.healthy_since = None;
            if self
                .last_step_down
                .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(400))
            {
                self.scale_pct = ((u32::from(self.scale_pct) * 75) / 100).clamp(30, 100) as u16;
                self.last_step_down = Some(now);
            }
        } else if healthy {
            let since = *self.healthy_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_secs(2)
                && self
                    .last_step_up
                    .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(1500))
            {
                self.scale_pct = (self.scale_pct + 10).min(100);
                self.last_step_up = Some(now);
            }
        } else {
            self.healthy_since = None;
        }
        self.scale_pct
    }
}

async fn serve_desktop(
    mut send: SendStream,
    mut recv: RecvStream,
    config: CaptureConfig,
    caps: HostCapabilities,
    connection: Connection,
    is_relay: bool,
    lock_on_connect: bool,
    remote_lock: Arc<RemoteSessionLockController>,
    input_diag: Arc<RemoteInputDiagnostics>,
    #[cfg(target_os = "windows")] sas_handler: Option<miryn_media::input::SasHandler>,
) -> Result<()> {
    let ClientDesktopMsg::Start { sharp_444, vdd } =
        timeout(Duration::from_secs(5), read_frame(&mut recv)).await??
    else {
        bail!("desktop stream must start with Start");
    };
    let (options, mut capturing) = watch::channel(DesktopOptions {
        sharp_444,
        vdd,
        privacy_curtain: false,
    });
    let writing = options.subscribe();
    let initial_codec = CodecPreference::for_link(false, config.fps, is_relay);
    let (feedback, mut acknowledged) = watch::channel(None::<u64>);
    let mut status = DesktopStatus::default();
    let (codec, mut encoding) = watch::channel(initial_codec);
    let writing_codec = codec.subscribe();
    let (keyframe_requests, mut keyframes) = watch::channel(0u64);
    // Keep dependent H.264 samples in order and bound network backpressure to one waiting frame.
    let (frames, mut newest) =
        mpsc::channel::<(Arc<CaptureTarget>, CodecPreference, DesktopFrame)>(1);
    let (replies, mut response) = mpsc::channel(16);
    #[cfg(target_os = "android")]
    if !config.mock && !crate::android::is_capture_active() {
        finish_desktop_stream(&mut send, Some("请在被控手机上授权 Miryn 录屏后重试".into())).await?;
        return Ok(());
    }
    let mut capture = Capture::new(config.clone());
    let controller = if config.mock {
        VddController::with_driver_status(false)
    } else {
        #[cfg(target_os = "linux")]
        {
            VddController::for_x11(&config.display, config.xauthority.as_deref())
        }
        #[cfg(not(target_os = "linux"))]
        {
            VddController::new()
        }
    };
    let mut displays = DesktopDisplays::new(capture.displays().await, controller);
    if vdd {
        displays.set_legacy(true, &config).await?;
    }
    #[cfg(target_os = "linux")]
    let primary = displays.primary.clone();
    let initial_target = displays.target();
    let (selected, mut selecting) = watch::channel(initial_target.clone());
    let writing_target = selected.subscribe();
    let (clipboard, mut writes) = mpsc::channel::<String>(8);
    let mut input = DesktopInput::new(
        config.clone(),
        initial_target.region.clone(),
        #[cfg(target_os = "windows")]
        sas_handler,
    );
    let mut pressed = HashMap::new();
    let mut view_only = false;
    let mut move_failed = false;
    capture.select_display(initial_target.region.clone(), initial_target.resolution);
    #[cfg(target_os = "windows")]
    let mut display_failures = capture.display_failures();
    #[cfg(target_os = "windows")]
    let mut cursor_rx = capture.cursor_state();
    #[cfg(not(target_os = "windows"))]
    let mut cursor_rx: Option<watch::Receiver<Option<crate::protocol::CursorShape>>> = None;
    let mut cursor_enabled = false;
    #[cfg(target_os = "windows")]
    let mut host_lock_rx = capture.lock_state();
    #[cfg(target_os = "windows")]
    let lock_monitor = capture.lock_monitor();
    #[cfg(target_os = "windows")]
    let clipboard_lock_rx = capture.lock_state();
    #[cfg(target_os = "windows")]
    let mut host_locked = host_lock_rx.as_ref().is_some_and(|rx| *rx.borrow());
    #[cfg(not(target_os = "windows"))]
    let host_locked = false;
    let initial_os_locked = if config.mock {
        false
    } else {
        host_locked || miryn_media::desktop_state::is_desktop_locked()
    };
    let mut remote_gate = RemoteLockGate::on_session_start(
        lock_on_connect && !config.mock,
        initial_os_locked,
        Instant::now(),
        miryn_media::desktop_state::lock_workstation,
    );
    if remote_gate.is_blocked() {
        tracing::info!(
            mode = ?remote_gate.status().mode,
            "remote desktop connected; waiting for local unlock before enabling remote control"
        );
    }
    let (local_cmd_tx, mut local_cmd_rx) = mpsc::channel::<LocalLockCommand>(8);
    let _lock_guard = remote_lock.attach(local_cmd_tx, remote_gate.status());
    let (gate_locked_tx, mut gate_locked_rx) = watch::channel(host_locked || remote_gate.is_blocked());
    let clipboard_gate_rx = gate_locked_tx.subscribe();
    let writer_gate = gate_locked_tx.subscribe();
    #[cfg(target_os = "windows")]
    let writer_lock = capture.lock_state();
    write_desktop_message(&mut send, &HostDesktopMsg::Displays(displays.list())).await?;
    let mut abr = AdaptiveBitrate::new(is_relay);
    let bitrate_scale = Arc::new(AtomicU16::new(abr.scale_pct()));
    let writer_bitrate_scale = bitrate_scale.clone();
    let writer_conn = connection.clone();
    let (finish, mut finishing) = oneshot::channel::<Option<String>>();
    let writer = async {
        let mut last_h264_frame = None;
        let mut flight = RelayWindow::default();
        let mut feedback_ms = 0.0_f32;
        loop {
            let deadline = flight.deadline();
            tokio::select! {
                biased;
                error = &mut finishing => return finish_desktop_stream(&mut send, error.unwrap_or(None)).await,
                result = acknowledged.changed() => {
                    result?;
                    let id = (*acknowledged.borrow_and_update()).unwrap_or_default();
                    if let Some(delay) = flight.acknowledge(id) {
                        feedback_ms = delay.as_secs_f32() * 1000.0;
                    }
                }
                _ = time::sleep_until(deadline.unwrap_or_else(time::Instant::now)), if deadline.is_some() => {
                    bail!("中继长时间未收到控制端收帧确认");
                }
                Some(reply) = response.recv() => write_desktop_message(&mut send, &reply).await?,
                Some((target, preference, frame)) = newest.recv(), if !flight.full(writing_codec.borrow().fps) => {
                    #[cfg(target_os = "windows")]
                    let os_locked = writer_lock.as_ref().is_some_and(|rx| *rx.borrow());
                    #[cfg(not(target_os = "windows"))]
                    let os_locked = false;
                    if !Arc::ptr_eq(&target, &writing_target.borrow())
                        || frame.options != *writing.borrow()
                        || preference != *writing_codec.borrow()
                        || ((os_locked || *writer_gate.borrow()) && !matches!(frame.pixels, FramePixels::Black))
                    {
                        last_h264_frame = None;
                        continue;
                    }
                    match frame.pixels {
                        FramePixels::H264 { keyframe: false, .. }
                            if last_h264_frame != Some(frame.frame_id - 1) => {
                                keyframe_requests.send_modify(|value| *value = value.wrapping_add(1));
                                last_h264_frame = None;
                                continue;
                            }
                        FramePixels::H264 { .. } => last_h264_frame = Some(frame.frame_id),
                        _ => last_h264_frame = None,
                    }
                    let send_started = Instant::now();
                    let id = frame.frame_id;
                    let large = !matches!(frame.pixels, FramePixels::H264 { .. });
                    write_desktop_message(&mut send, &HostDesktopMsg::Frame(frame)).await?;
                    if acknowledged.borrow().is_some() {
                        flight.sent(id, large, time::Instant::now());
                    }
                    let send_ms = send_started.elapsed().as_secs_f32() * 1000.0;
                    let rtt_ms = writer_conn.rtt().as_secs_f32() * 1000.0;
                    let next_scale = abr.observe(send_ms, rtt_ms.max(feedback_ms), Instant::now());
                    writer_bitrate_scale.store(next_scale, Ordering::Relaxed);
                }
            }
        }
    };
    tokio::pin!(writer);
    let (result, writer_finished) = tokio::select! {
        biased;
        result = &mut writer => (result, true),
        result = async {
            let mut lock_poll = time::interval(Duration::from_millis(200));
            lock_poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                let message = {
                    // Keep the frame read alive across topology, OS lock, and local-unlock notifications.
                    let incoming = read_frame(&mut recv);
                    tokio::pin!(incoming);
                    loop {
                        #[cfg(target_os = "windows")]
                        let display_failure_fut = async {
                            match display_failures.as_mut() {
                                Some(failures) => failures.changed().await,
                                None => std::future::pending().await,
                            }
                        };
                        #[cfg(not(target_os = "windows"))]
                        let display_failure_fut = std::future::pending::<Result<(), watch::error::RecvError>>();

                        #[cfg(target_os = "windows")]
                        let host_lock_fut = async {
                            match host_lock_rx.as_mut() {
                                Some(rx) => rx.changed().await,
                                None => std::future::pending().await,
                            }
                        };
                        #[cfg(not(target_os = "windows"))]
                        let host_lock_fut = std::future::pending::<Result<(), watch::error::RecvError>>();

                        let cursor_fut = async {
                            match cursor_rx.as_mut() {
                                Some(rx) if cursor_enabled => rx.changed().await,
                                _ => std::future::pending().await,
                            }
                        };

                        tokio::select! {
                            message = &mut incoming => break message?,
                            result = cursor_fut => {
                                if result.is_err() {
                                    cursor_rx = None;
                                    continue;
                                }
                                let shape = cursor_rx
                                    .as_mut()
                                    .and_then(|rx| rx.borrow_and_update().clone());
                                if !host_locked
                                    && !remote_gate.is_blocked()
                                    && !options.borrow().privacy_curtain
                                {
                                    if let Some(shape) = shape {
                                        let _ = replies.try_send(HostDesktopMsg::Cursor(shape));
                                    }
                                }
                            }
                            Some(cmd) = local_cmd_rx.recv() => {
                                match cmd {
                                    LocalLockCommand::Unlock => {
                                        let was_blocked = remote_gate.is_blocked();
                                        if remote_gate.unlock_local() {
                                            tracing::info!("remote session unlocked locally by host user");
                                            remote_lock.publish(remote_gate.status());
                                            let _ = gate_locked_tx.send_replace(host_locked);
                                            if was_blocked {
                                                keyframe_requests.send_modify(|value| *value = value.wrapping_add(1));
                                            }
                                        }
                                    }
                                    LocalLockCommand::Reject => {
                                        tracing::info!("remote session rejected during local unlock gate");
                                        bail!("被控端拒绝解锁，已断开远程控制");
                                    }
                                }
                            }
                            _ = lock_poll.tick(), if host_locked || remote_gate.needs_poll() => {
                                let os_locked = miryn_media::desktop_state::is_desktop_locked();
                                #[cfg(target_os = "windows")]
                                {
                                    let desktop_blocked = if config.allow_secure_desktop {
                                        !miryn_media::desktop_state::is_input_desktop_accessible()
                                    } else {
                                        os_locked
                                    };
                                    // A paused or stalled capture worker cannot be the only
                                    // source of unlock notifications. Route changes through
                                    // the same watch as capture, clipboard and the writer.
                                    if host_locked != desktop_blocked {
                                        lock_monitor.send_replace(desktop_blocked);
                                        continue;
                                    }
                                }
                                let was_blocked = remote_gate.is_blocked();
                                if remote_gate.observe_os_lock(os_locked, Instant::now()) {
                                    let now_blocked = remote_gate.is_blocked();
                                    if !was_blocked && now_blocked {
                                        release_input(&mut input, &mut pressed).await;
                                    }
                                    tracing::info!(mode = ?remote_gate.status().mode, os_locked, "remote session lock gate transitioned");
                                    remote_lock.publish(remote_gate.status());
                                    let _ = gate_locked_tx.send_replace(host_locked || now_blocked);
                                    if was_blocked && !now_blocked {
                                        pressed.clear();
                                        keyframe_requests.send_modify(|value| *value = value.wrapping_add(1));
                                    }
                                }
                            }
                            result = display_failure_fut => {
                                #[cfg(target_os = "windows")]
                                {
                                    if result.is_err() {
                                        display_failures = None;
                                        continue;
                                    }
                                    let failed_output = display_failures
                                        .as_mut()
                                        .and_then(|failures| failures.borrow_and_update().clone());
                                    if !host_locked && !remote_gate.is_blocked() {
                                        if let Some(output) = failed_output {
                                            if let Ok(physical) = crate::capture::windows_displays().await {
                                                if displays.recover_disconnected_display(&output, physical) {
                                                    release_input(&mut input, &mut pressed).await;
                                                    let target = displays.target();
                                                    input.select_display(target.region.clone());
                                                    selected.send_replace(target);
                                                    replies.send(HostDesktopMsg::Displays(displays.list())).await?;
                                                }
                                            }
                                        }
                                    }
                                }
                                #[cfg(not(target_os = "windows"))]
                                let _ = result;
                            }
                            result = host_lock_fut => {
                                #[cfg(target_os = "windows")]
                                {
                                    if result.is_err() {
                                        host_lock_rx = None;
                                        continue;
                                    }
                                    let now_locked = host_lock_rx
                                        .as_mut()
                                        .is_some_and(|rx| *rx.borrow_and_update());
                                    if now_locked && !host_locked {
                                        tracing::info!("host desktop locked; releasing remote input");
                                        release_input(&mut input, &mut pressed).await;
                                    }
                                    let was_blocked = host_locked || remote_gate.is_blocked();
                                    host_locked = now_locked;
                                    if remote_gate.observe_os_lock(now_locked, Instant::now()) {
                                        remote_lock.publish(remote_gate.status());
                                    }
                                    let now_blocked = host_locked || remote_gate.is_blocked();
                                    gate_locked_tx.send_replace(now_blocked);
                                    if was_blocked && !now_blocked {
                                        pressed.clear();
                                        keyframe_requests.send_modify(|value| *value = value.wrapping_add(1));
                                    }
                                }
                                #[cfg(not(target_os = "windows"))]
                                let _ = result;
                            }
                        }
                    }
                };
                match message {
                    ClientDesktopMsg::Stop => return Ok(()),
                    ClientDesktopMsg::Start { .. } => bail!("desktop already started"),
                    ClientDesktopMsg::SetOptions(next) => {
                        if next.privacy_curtain { release_input(&mut input, &mut pressed).await; }
                        if !host_locked && !remote_gate.is_blocked() && displays.resolution.is_none() && next.vdd != options.borrow().vdd {
                            displays.set_legacy(next.vdd, &config).await?;
                            let target = displays.target();
                            input.select_display(target.region.clone());
                            selected.send_replace(target);
                        }
                        options.send_replace(next);
                    }
                    ClientDesktopMsg::Input(event) => {
                        let moving = matches!(event, InputEvent::MouseMove { .. });
                        let block_reason = if view_only {
                            Some(InputBlockReason::ViewOnly)
                        } else if options.borrow().privacy_curtain {
                            Some(InputBlockReason::Privacy)
                        } else if host_locked {
                            Some(InputBlockReason::OsLock)
                        } else if remote_gate.is_blocked() {
                            Some(InputBlockReason::SessionLock)
                        } else {
                            None
                        };
                        status.received += 1;
                        if block_reason.is_none() && move_failed && matches!(event, InputEvent::MouseButton { pressed: true, .. }) {
                            // Do not press on an old window after a failed move. Releases always pass.
                            input_diag.record_received(&event);
                            input_diag.record_error(&anyhow::anyhow!("pointer positioning failed"));
                            status.failed += 1;
                            continue;
                        }
                        let outcome = apply_desktop_input(&mut input, &mut pressed, event, block_reason, &input_diag).await;
                        if moving {
                            move_failed = !matches!(outcome, InputResult::Injected);
                        }
                        match outcome {
                            InputResult::Injected => status.injected += 1,
                            InputResult::Blocked => status.blocked += 1,
                            InputResult::Failed => status.failed += 1,
                        }
                    }
                    ClientDesktopMsg::SetViewOnly(flag) => {
                        view_only = flag;
                        if flag { release_input(&mut input, &mut pressed).await; }
                    }
                    ClientDesktopMsg::Ping { seq, sent_ms } => {
                        if seq == crate::protocol::VIEWPORT_V1 {
                            let width = (sent_ms >> 32) as u32;
                            let height = sent_ms as u32;
                            if (320..=8192).contains(&width) && (320..=8192).contains(&height) {
                                codec.send_if_modified(|old| {
                                    if old.viewport == Some((width, height)) { return false; }
                                    old.viewport = Some((width, height));
                                    true
                                });
                            }
                        } else if seq == RELAY_FEEDBACK_V1 && sent_ms == 0 {
                            feedback.send_if_modified(|id| {
                                if id.is_some() { return false; }
                                *id = Some(0);
                                true
                            });
                            // TCP/WS terminates at the local QUIC listener.
                            codec.send_if_modified(|old| {
                                if old.relay { return false; }
                                old.relay = true;
                                true
                            });
                        } else if seq == CURSOR_V1 && sent_ms == 0 {
                            cursor_enabled = true;
                            if !host_locked
                                && !remote_gate.is_blocked()
                                && !options.borrow().privacy_curtain
                            {
                                if let Some(shape) = cursor_rx
                                    .as_mut()
                                    .and_then(|rx| rx.borrow_and_update().clone())
                                {
                                    let _ = replies.try_send(HostDesktopMsg::Cursor(shape));
                                }
                            }
                        } else {
                            replies.send(HostDesktopMsg::Pong { seq, echo_ms: sent_ms }).await?;
                        }
                        if feedback.borrow().is_some() {
                            status.os_locked = host_locked;
                            status.session_locked = remote_gate.is_blocked();
                            status.view_only = view_only;
                            status.privacy = options.borrow().privacy_curtain;
                            replies.send(HostDesktopMsg::Status(status)).await?;
                        }
                    }
                    ClientDesktopMsg::FrameAck(id) => {
                        feedback.send_if_modified(|last| {
                            if last.is_some_and(|previous| id > previous) {
                                *last = Some(id);
                                true
                            } else {
                                false
                            }
                        });
                    }
                    ClientDesktopMsg::SelectDisplay(index) => {
                        if displays.select(index) {
                            let target = displays.target();
                            input.select_display(target.region.clone());
                            selected.send_replace(target);
                        } else {
                            tracing::debug!(index, "unknown desktop display");
                        }
                    }
                    ClientDesktopMsg::Clipboard(text) => {
                        if caps.clipboard && text.len() <= MAX_CLIPBOARD_BYTES && !config.mock && !remote_gate.is_blocked() {
                            clipboard.send(text).await?;
                        }
                    }
                    ClientDesktopMsg::SetCodecPreference { prefer_h264, target_fps } => {
                        codec.send_if_modified(|old| {
                            let mut next = CodecPreference::for_link(prefer_h264, target_fps, old.relay);
                            next.viewport = old.viewport;
                            if *old == next { return false; }
                            *old = next;
                            true
                        });
                    }
                    ClientDesktopMsg::RequestKeyframe => {
                        keyframe_requests.send_modify(|value| *value = value.wrapping_add(1));
                    }
                    message @ (ClientDesktopMsg::SetVirtualResolution { .. }
                        | ClientDesktopMsg::ExtendVirtualDisplay { .. }
                        | ClientDesktopMsg::ClearVirtualResolution
                        | ClientDesktopMsg::RemoveVirtualDisplay) if !view_only && !host_locked && !remote_gate.is_blocked() =>
                    {
                        let remove = matches!(message, ClientDesktopMsg::RemoveVirtualDisplay);
                        let (mode, extend) = match message {
                            ClientDesktopMsg::SetVirtualResolution { width, height, refresh_hz } =>
                                (Some((width, height, refresh_hz)), false),
                            ClientDesktopMsg::ExtendVirtualDisplay { width, height, refresh_hz } =>
                                (Some((width, height, refresh_hz)), true),
                            _ => (None, false),
                        };
                        if let Some((width, height, refresh_hz)) = mode {
                            if let Err(error) = validate_resolution(width, height, refresh_hz) {
                                tracing::debug!(%error, "rejected virtual display mode");
                                continue;
                            }
                        }
                        let update_list = extend || remove || displays.extended.is_some();
                        release_input(&mut input, &mut pressed).await;
                        displays.configure(mode, extend).await?;
                        let target = displays.target();
                        input.select_display(target.region.clone());
                        if update_list {
                            replies.send(HostDesktopMsg::Displays(displays.list())).await?;
                        }
                        if let Some(display) = &displays.extended {
                            replies.send(HostDesktopMsg::VirtualDisplayReady(display.clone())).await?;
                        }
                        selected.send_replace(target);
                    }
                    ClientDesktopMsg::SetVirtualResolution { .. }
                    | ClientDesktopMsg::ExtendVirtualDisplay { .. }
                    | ClientDesktopMsg::ClearVirtualResolution
                    | ClientDesktopMsg::RemoveVirtualDisplay => {}
                }
            }
        } => (result, false),
        result = async {
            let mut next_capture = time::Instant::now();
            let mut frame_id = 0;
            let mut target = initial_target;
            #[cfg(target_os = "windows")]
            let mut last_encoded: Option<(Arc<CaptureTarget>, DesktopOptions, CodecPreference, u64, bool)> = None;
            #[cfg(target_os = "linux")]
            let mut last_privacy = false;
            loop {
                tokio::select! {
                    _ = time::sleep_until(next_capture) => {},
                    result = capturing.changed() => result?,
                    result = selecting.changed() => result?,
                    result = encoding.changed() => result?,
                    result = keyframes.changed() => result?,
                    result = gate_locked_rx.changed() => result?,
                }
                // Wait for room before sampling, so a slow receiver gets a fresh surface.
                let permit = frames.reserve().await?;
                let next = selecting.borrow_and_update().clone();
                if !Arc::ptr_eq(&target, &next) {
                    capture.select_display(next.region.clone(), next.resolution);
                    target = next;
                }
                let current = *capturing.borrow_and_update();
                let preference = *encoding.borrow_and_update();
                let gate_locked = *gate_locked_rx.borrow_and_update();
                let effective_privacy = current.privacy_curtain || gate_locked;
                // Pace fast frames from their start time. While waiting on remote-lock
                // placeholder frames, keep a low-overhead 500ms keepalive cadence and
                // wake immediately via `gate_locked_rx.changed()` on unlock.
                next_capture = time::Instant::now()
                    + if effective_privacy {
                        Duration::from_millis(500)
                    } else {
                        preference.frame_interval()
                    };
                let _keyframe_request = *keyframes.borrow_and_update();
                #[cfg(target_os = "windows")]
                let force_keyframe = last_encoded.as_ref().is_none_or(|(source, options, codec, request, was_gate_locked)| {
                    !Arc::ptr_eq(source, &target)
                        || (*options, *codec, *request, *was_gate_locked)
                            != (current, preference, _keyframe_request, gate_locked)
                });
                #[cfg(target_os = "linux")]
                if last_privacy != current.privacy_curtain {
                    capture.privacy(current.privacy_curtain, &primary).await;
                    last_privacy = current.privacy_curtain;
                }
                let next_frame = capture.next(current.sharp_444, effective_privacy, CaptureVideo {
                    target_fps: preference.fps,
                    #[cfg(target_os = "windows")]
                    viewport: preference.viewport,
                    #[cfg(target_os = "windows")]
                    relay: preference.relay,
                    #[cfg(target_os = "windows")]
                    prefer_h264: preference.prefer_h264,
                    #[cfg(target_os = "windows")]
                    force_keyframe,
                    #[cfg(target_os = "windows")]
                    bitrate_scale_pct: bitrate_scale.load(Ordering::Relaxed),
                });
                let Some(frame) = timeout(Duration::from_secs(7), next_frame)
                    .await.context("被控端采集或编码超时，请重新连接")?? else {
                    continue;
                };
                #[cfg(target_os = "windows")]
                {
                    last_encoded = Some((target.clone(), current, preference, _keyframe_request, gate_locked));
                }
                frame_id += 1;
                if preference.relay {
                    if let FramePixels::Jpeg(bytes) = &frame.pixels {
                        // Even on legacy peers, pace independent JPEG frames by bytes.
                        let delay = Duration::from_secs_f64((bytes.len() as f64 / 500_000.0).clamp(0.08, 0.5));
                        next_capture = next_capture.max(time::Instant::now() + delay);
                    }
                }
                permit.send((target.clone(), preference, DesktopFrame {
                    frame_id, width: frame.width, height: frame.height, pixels: frame.pixels,
                    capture_ms: frame.capture_ms, encode_ms: frame.encode_ms, options: current,
                    vdd_active: target.vdd_active, vdd_simulated: target.vdd_simulated,
                }));
            }
        } => (result, false),
        result = async {
            let mut clipboard_tick = time::interval(Duration::from_secs(1));
            clipboard_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut last_seen = None;
            loop {
                tokio::select! {
                    Some(text) = writes.recv() => {
                        if *clipboard_gate_rx.borrow() {
                            continue;
                        }
                        #[cfg(target_os = "windows")]
                        if clipboard_lock_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                            continue;
                        }
                        match write_for_capture(&config, &text).await {
                            Ok(()) => last_seen = Some(Sha256::digest(text.as_bytes())),
                            Err(error) => tracing::debug!(%error, "desktop clipboard write failed"),
                        }
                    }
                    _ = clipboard_tick.tick() => {
                        if *clipboard_gate_rx.borrow() {
                            continue;
                        }
                        #[cfg(target_os = "windows")]
                        if clipboard_lock_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                            continue;
                        }
                        if let Some(text) = read_for_capture(&config).await {
                            let hash = Sha256::digest(text.as_bytes());
                            if last_seen != Some(hash) {
                                last_seen = Some(hash);
                                replies.send(HostDesktopMsg::Clipboard(text)).await?;
                            }
                        }
                    }
                }
            }
        }, if !config.mock && caps.clipboard => (result, false),
    };
    release_input(&mut input, &mut pressed).await;
    input.close().await;
    drop(capture);
    let cleanup = tokio::task::spawn_blocking(move || drop(displays));
    if !writer_finished {
        // Resume the same write future so the terminal message starts on a frame boundary.
        let report = result.as_ref().err()
            .filter(|error| error.downcast_ref::<miryn_proto::WireError>().is_none())
            .map(ToString::to_string);
        let _ = finish.send(report);
        let _ = writer.await;
    }
    cleanup.await?;
    result
}

async fn write_desktop_message(send: &mut SendStream, message: &HostDesktopMsg) -> Result<()> {
    write_desktop_message_with_timeout(send, message, Duration::from_secs(5)).await
}

async fn write_desktop_message_with_timeout(
    send: &mut SendStream,
    message: &HostDesktopMsg,
    limit: Duration,
) -> Result<()> {
    match timeout(limit, write_frame(send, message)).await {
        Ok(Ok(())) => Ok(()),
        outcome => {
            let _ = send.reset(1u32.into());
            outcome.context("remote desktop frame write timed out")??;
            Ok(())
        }
    }
}

async fn finish_desktop_stream(send: &mut SendStream, error: Option<String>) -> Result<()> {
    if let Some(error) = error {
        write_desktop_message_with_timeout(send, &HostDesktopMsg::Error(error), Duration::from_secs(1)).await?;
    }
    send.finish()?;
    Ok(())
}

enum InputResult {
    Injected,
    Blocked,
    Failed,
}

async fn apply_desktop_input(
    input: &mut DesktopInput,
    pressed: &mut HashMap<String, InputEvent>,
    event: InputEvent,
    block_reason: Option<InputBlockReason>,
    diag: &RemoteInputDiagnostics,
) -> InputResult {
    diag.record_received(&event);
    if let Some(reason) = block_reason {
        diag.record_blocked(reason);
        return InputResult::Blocked;
    }
    match input.inject(&event).await {
        Ok(InjectOutcome::Injected) => {
            diag.record_injected_ok();
            track_input(pressed, event);
            InputResult::Injected
        }
        Ok(InjectOutcome::InjectedCursorFallback) => {
            diag.record_cursor_fallback();
            track_input(pressed, event);
            InputResult::Injected
        }
        Ok(InjectOutcome::SkippedLocked) => {
            diag.record_skipped_locked();
            InputResult::Blocked
        }
        Err(error) => {
            diag.record_error(&error);
            tracing::warn!(%error, "desktop input injection failed");
            InputResult::Failed
        }
    }
}

fn track_input(pressed: &mut HashMap<String, InputEvent>, mut event: InputEvent) {
    let (id, down) = match &mut event {
        InputEvent::MouseButton { button, pressed } => (format!("mouse:{button:?}"), pressed),
        InputEvent::Key {
            code,
            pressed,
            ctrl,
            alt,
            shift,
            meta,
        } => {
            (*ctrl, *alt, *shift, *meta) = (false, false, false, false);
            (format!("key:{code}"), pressed)
        }
        _ => return,
    };
    if *down {
        *down = false;
        pressed.insert(id, event);
    } else {
        pressed.remove(&id);
    }
}

async fn release_input(input: &mut DesktopInput, pressed: &mut HashMap<String, InputEvent>) {
    #[cfg(target_os = "android")]
    {
        pressed.clear();
        input.cancel_gesture();
    }
    #[cfg(not(target_os = "android"))]
    for (_, release) in pressed.drain() {
        let _ = input.inject(&release).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miryn_proto::MouseButton;

    #[cfg(target_os = "windows")]
    #[test]
    fn unplugged_display_reselects_primary_without_reassigning_surviving_ids() {
        fn display(id: u32, name: &str, primary: bool) -> DisplayRegion {
            DisplayRegion {
                info: DisplayInfo {
                    index: id,
                    name: name.into(),
                    width: 100,
                    height: 100,
                    primary,
                },
                output: Some(name.into()),
                x: 0,
                y: 0,
            }
        }

        let main = display(0, "main", true);
        let left = display(1, "left", false);
        let right = display(2, "right", false);
        let mut displays = DesktopDisplays::new(
            vec![main.clone(), left.clone(), right.clone()],
            VddController::with_driver_status(false),
        );
        assert!(displays.select(1));
        let mut moved = left.clone();
        moved.x = -160;
        moved.info.width = 160;
        assert!(displays.recover_disconnected_display(
            "left", vec![main.clone(), moved.clone(), right.clone()]
        ));
        assert_eq!(displays.target().region.x, -160);
        assert_eq!(displays.target().region.info.width, 160);
        assert!(!displays.recover_disconnected_display("left", vec![moved]));
        assert!(!displays.recover_disconnected_display("right", vec![main.clone(), left]));
        let renumbered = display(1, "right", false);
        assert!(displays.recover_disconnected_display("left", vec![main, renumbered]));
        assert_eq!(displays.target().region.output.as_deref(), Some("main"));
        assert_eq!(
            displays
                .list()
                .iter()
                .map(|display| display.index)
                .collect::<Vec<_>>(),
            [0, 2]
        );
    }

    #[tokio::test]
    async fn view_only_drops_input_before_it_is_tracked() {
        let config = CaptureConfig {
            mock: true,
            ..CaptureConfig::default()
        };
        let display = Capture::new(config.clone()).displays().await.remove(0);
        let mut input = DesktopInput::new(
            config,
            display,
            #[cfg(target_os = "windows")]
            None,
        );
        let mut pressed = HashMap::new();
        let message = bincode::serialize(&ClientDesktopMsg::SetViewOnly(true)).unwrap();
        assert_eq!(&message[..4], &7u32.to_le_bytes());
        let ClientDesktopMsg::SetViewOnly(view_only) = bincode::deserialize(&message).unwrap()
        else {
            panic!("expected SetViewOnly");
        };
        let click = || InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        };
        let diag = RemoteInputDiagnostics::default();
        apply_desktop_input(
            &mut input,
            &mut pressed,
            click(),
            view_only.then_some(InputBlockReason::ViewOnly),
            &diag,
        )
        .await;
        assert!(pressed.is_empty());
        assert_eq!(diag.snapshot().blocked_view_only, 1);
        assert_eq!(diag.snapshot().injected_ok, 0);
        apply_desktop_input(&mut input, &mut pressed, click(), None, &diag).await;
        assert_eq!(pressed.len(), 1);
        assert_eq!(diag.snapshot().received_buttons, 2);
        assert_eq!(diag.snapshot().injected_ok, 1);
    }

    #[tokio::test]
    async fn input_diagnostics_separates_block_reasons_and_resets_cleanly() {
        let config = CaptureConfig {
            mock: true,
            ..CaptureConfig::default()
        };
        let display = Capture::new(config.clone()).displays().await.remove(0);
        let mut input = DesktopInput::new(
            config,
            display,
            #[cfg(target_os = "windows")]
            None,
        );
        let mut pressed = HashMap::new();
        let diag = RemoteInputDiagnostics::default();

        apply_desktop_input(
            &mut input,
            &mut pressed,
            InputEvent::MouseMove { x: 10, y: 20, normalized: true },
            Some(InputBlockReason::SessionLock),
            &diag,
        )
        .await;
        apply_desktop_input(
            &mut input,
            &mut pressed,
            InputEvent::MouseButton { button: MouseButton::Left, pressed: true },
            Some(InputBlockReason::OsLock),
            &diag,
        )
        .await;
        apply_desktop_input(
            &mut input,
            &mut pressed,
            InputEvent::Key {
                code: "KeyA".into(),
                pressed: true,
                ctrl: false,
                alt: false,
                shift: false,
                meta: false,
            },
            Some(InputBlockReason::Privacy),
            &diag,
        )
        .await;
        apply_desktop_input(
            &mut input,
            &mut pressed,
            InputEvent::MouseWheel { dx: 0, dy: 120 },
            None,
            &diag,
        )
        .await;

        diag.record_cursor_fallback();
        let snap = diag.snapshot();
        assert_eq!(snap.received_moves, 1);
        assert_eq!(snap.received_buttons, 1);
        assert_eq!(snap.received_keys, 1);
        assert_eq!(snap.received_wheels, 1);
        assert_eq!(snap.blocked_session_lock, 1);
        assert_eq!(snap.blocked_os_lock, 1);
        assert_eq!(snap.blocked_privacy, 1);
        assert_eq!(snap.injected_ok, 2);
        assert_eq!(snap.send_input_fallback_moves, 1);

        diag.reset();
        let cleared = diag.snapshot();
        assert_eq!(cleared.received_moves, 0);
        assert_eq!(cleared.blocked_session_lock, 0);
        assert_eq!(cleared.injected_ok, 0);
        assert_eq!(cleared.send_input_fallback_moves, 0);
    }

    #[test]
    fn high_fps_preserves_target_and_bounds_relay_backlog() {
        for relay in [true, false] {
            for fps in [15, 30, 60, 90, 120, 240] {
                let codec = CodecPreference::for_link(true, fps, relay);
                assert_eq!(codec.fps, fps.min(120));
            }
        }
        let mut flight = RelayWindow::default();
        for id in 1..=12 {
            assert!(!flight.full(120));
            flight.sent(id, false, time::Instant::now());
            assert_eq!(flight.full(60), id >= 6);
            assert_eq!(flight.full(90), id >= 9);
        }
        assert!(flight.full(120));
        flight.acknowledge(12);
        flight.sent(13, true, time::Instant::now());
        assert!(flight.full(120));
    }

    #[test]
    fn relay_window_tracks_sent_ids_and_expires_the_oldest_sample() {

        let mut flight = RelayWindow::default();
        let start = time::Instant::now();
        for id in [4, 7, 9] {
            assert!(!flight.full(30));
            flight.sent(id, false, start);
        }
        assert!(flight.full(30));
        assert_eq!(flight.deadline(), Some(start + Duration::from_secs(10)));
        assert!(flight.acknowledge(3).is_none());
        assert!(flight.full(30));
        assert!(flight.acknowledge(7).is_some());
        assert!(!flight.full(30));
        flight.sent(10, true, start);
        assert!(flight.full(30));
        flight.acknowledge(9);
        assert!(flight.full(30));
        flight.acknowledge(10);
        assert!(!flight.full(30));
        assert!(flight.deadline().is_none());
    }

    #[test]
    fn adaptive_bitrate_steps_down_on_congestion_and_recovers_when_healthy() {
        let t0 = Instant::now();
        let mut abr = AdaptiveBitrate::new(false);
        assert_eq!(abr.scale_pct(), 100);
        // Congestion drops bitrate scale by 25% immediately, with 400ms cooldown.
        assert_eq!(abr.observe(35.0, 40.0, t0), 75);
        assert_eq!(abr.observe(35.0, 40.0, t0 + Duration::from_millis(200)), 75);
        assert_eq!(abr.observe(35.0, 40.0, t0 + Duration::from_millis(500)), 56);
        // Healthy delivery ramps back up gently after 2s sustained health.
        assert_eq!(abr.observe(6.0, 20.0, t0 + Duration::from_secs(1)), 56);
        assert_eq!(abr.observe(6.0, 20.0, t0 + Duration::from_secs(3)), 66);
        assert_eq!(abr.observe(6.0, 20.0, t0 + Duration::from_secs(5)), 76);

        let relay = AdaptiveBitrate::new(true);
        assert_eq!(relay.scale_pct(), 75);
    }

    #[test]
    fn remote_lock_gate_system_lock_and_unlock_flow() {
        let t0 = Instant::now();
        let mut gate = RemoteLockGate::on_session_start(true, false, t0, || Ok(()));
        assert!(gate.is_blocked());
        assert_eq!(gate.status().mode, RemoteSessionLockMode::SystemLock);
        // Before Windows lock engages (still unlocked at 500ms), remains blocked in EngagingSystemLock.
        assert!(!gate.observe_os_lock(false, t0 + Duration::from_millis(500)));
        assert!(gate.is_blocked());
        // Once OS lock engages (Winlogon active), transitions to LockedBySystem.
        assert!(gate.observe_os_lock(true, t0 + Duration::from_millis(700)));
        assert!(gate.is_blocked());
        assert_eq!(gate.status().mode, RemoteSessionLockMode::SystemLock);
        // Once local user unlocks Windows, transitions to Unlocked.
        assert!(gate.observe_os_lock(false, t0 + Duration::from_secs(5)));
        assert!(!gate.is_blocked());
        assert_eq!(gate.status().mode, RemoteSessionLockMode::Unlocked);
    }

    #[test]
    fn remote_lock_gate_falls_back_when_os_lock_fails_or_times_out() {
        let t0 = Instant::now();
        // Immediate OS lock failure -> LocalFallback immediately.
        let mut gate = RemoteLockGate::on_session_start(true, false, t0, || {
            anyhow::bail!("policy disabled LockWorkStation")
        });
        assert!(gate.is_blocked());
        assert!(gate.needs_poll());
        assert_eq!(gate.status().mode, RemoteSessionLockMode::LocalFallback);
        assert!(gate.unlock_local());
        assert!(!gate.is_blocked());
        assert!(!gate.needs_poll());

        // OS lock returns Ok(()) but never locks within 3s -> LocalFallback.
        let mut delayed = RemoteLockGate::on_session_start(true, false, t0, || Ok(()));
        assert!(delayed.observe_os_lock(false, t0 + Duration::from_secs(4)));
        assert!(delayed.is_blocked());
        assert_eq!(delayed.status().mode, RemoteSessionLockMode::LocalFallback);
        assert!(delayed.unlock_local());
        assert!(!delayed.is_blocked());
    }

    #[test]
    fn remote_lock_gate_respects_already_locked_and_disabled() {
        let t0 = Instant::now();
        let mut locked_calls = 0;
        let mut already = RemoteLockGate::on_session_start(true, true, t0, || {
            locked_calls += 1;
            Ok(())
        });
        assert_eq!(locked_calls, 0);
        assert!(already.is_blocked());
        assert!(already.observe_os_lock(false, t0 + Duration::from_secs(2)));
        assert!(!already.is_blocked());

        let disabled = RemoteLockGate::on_session_start(false, false, t0, || {
            panic!("must not call lock_os when disabled");
        });
        assert!(!disabled.is_blocked());
    }
}

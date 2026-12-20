use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use miryn_proto::{
    normalize_device_id, read_frame, write_frame, DeviceRecord, DeviceStatus, MeshKind,
    PunchSignalRequest, PunchSignalResponse, RelayConnectRequest, RelayConnectResponse, RelayRole,
    RelayTicket,
};
use miryn_transport::{
    quic::{build_application_authenticated_client, BiStream},
    MtuController,
};
use quinn::{crypto::rustls::QuicClientConfig, Connection, Endpoint};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{task::JoinSet, time::timeout};
use uuid::Uuid;

pub use crate::auth::DirectPeerInfo;
use crate::iroh_bridge::{IrohRoomClient, IrohRoomTicket};
use crate::{
    auth::{
        authenticate_client, authenticate_client_v2, finish_client_auth, probe_peer,
        valid_device_id, ClientAuthHandshake, Credential, IncomingConnectionRequest, AUTH_TIMEOUT,
    },
    config::{api_token_from_env, mesh_endpoints_from_env, with_api_token, MeshEndpoints},
    easytier_bridge::{
        bridge_binary, EphemeralEasyTierGuard, EphemeralMeshInvite, PublicEasyTierRoomGuard,
        PublicRoomSpec,
    },
};
const SERVER_NAME: &str = "miryn.local";
const DIRECT_TIMEOUT: Duration = Duration::from_millis(1500);
const RELAY_START_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    IpDirect,
    Ipv6Direct,
    VirtualIp,
    Relay,
    TcpRelay,
    EasyTierEphemeral,
    IrohP2P,
    Mesh(MeshKind),
}

impl Route {
    pub fn desktop_label(self) -> &'static str {
        match self {
            Self::Direct => "LAN 直连",
            Self::IpDirect => "IP 直连",
            Self::Ipv6Direct => "IPv6 直连",
            Self::VirtualIp => "虚拟网直连",
            Self::Relay => "公网中继",
            Self::TcpRelay => "TCP 中继",
            Self::EasyTierEphemeral => "EasyTier 临时桥接",
            Self::IrohP2P => "iroh P2P 免服直连",
            Self::Mesh(kind) => kind.display_name(),
        }
    }

    pub fn ssh_label(self) -> &'static str {
        match self {
            Self::Direct => "Direct QUIC",
            Self::IpDirect => "Direct IP QUIC",
            Self::Ipv6Direct => "Direct IPv6 QUIC",
            Self::VirtualIp => "Virtual IP QUIC",
            Self::Relay => "Server QUIC Relay",
            Self::TcpRelay => "Server TCP/WS Relay",
            Self::EasyTierEphemeral => "EasyTier Ephemeral QUIC",
            Self::IrohP2P => "iroh P2P QUIC",
            Self::Mesh(kind) => kind.display_name(),
        }
    }
}

#[derive(Clone)]
pub struct RemoteConnection {
    pub connection: Connection,
    pub route: Route,
    _endpoint: Endpoint,
    _bridge: Option<Arc<BridgeTask>>,
}

struct BridgeTask {
    _closed: tokio::sync::oneshot::Sender<()>,
    finished: tokio::sync::watch::Receiver<()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTarget {
    pub device_id: String,
    pub server_url: Option<String>,
}

pub fn parse_target_code(raw: &str) -> Result<ParsedTarget> {
    let (code, server) = raw
        .trim()
        .split_once('@')
        .map_or((raw.trim(), None), |(code, server)| {
            (code.trim(), Some(server.trim()))
        });
    let code = code
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("MRN-"))
        .map_or(code, |_| &code[4..]);
    let device_id = normalize_device_id(code);
    ensure!(
        device_id.len() == 9
            && device_id.bytes().all(|byte| byte.is_ascii_digit())
            && code
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch.is_whitespace() || ch == '-'),
        "设备码必须包含九位数字"
    );
    Ok(ParsedTarget {
        device_id,
        server_url: server.map(parse_server_url).transpose()?,
    })
}

fn parse_server_url(server: &str) -> Result<String> {
    ensure!(
        !server.is_empty() && !server.chars().any(char::is_whitespace),
        "无效的节点地址"
    );
    let url = if server.contains("://") {
        reqwest::Url::parse(server)
    } else {
        reqwest::Url::parse(&format!("http://{server}"))
    }
    .context("无效的节点地址")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && !server.contains('@')
            && url.query().is_none()
            && url.fragment().is_none(),
        "无效的 HTTP 或 HTTPS 节点地址"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeMode {
    Auto,
    LanDirect,
    EasyTierEphemeral,
    Mesh(MeshKind),
    ServerRelay,
    TcpRelayOnly,
    UdpRelayOnly,
}

#[derive(Clone)]
pub enum ClientAuthCredential {
    Password(String),
    RequestApproval { caller_name: String },
}

pub struct BridgeConnectParams<'a> {
    pub http: &'a reqwest::Client,
    pub server_url: &'a str,
    pub client_id: &'a str,
    pub target_code: &'a str,
    /// Bearer token for the selected target server, including an explicit cross-server address.
    pub api_token: Option<&'a str>,
    pub mode: BridgeMode,
    pub auth: ClientAuthCredential,
    pub target_addrs: Vec<String>,
}

impl RemoteConnection {
    pub fn host_certificate_sha256(&self) -> Option<String> {
        if self.route == Route::Relay {
            return None;
        }
        let chain = self
            .connection
            .peer_identity()?
            .downcast::<Vec<CertificateDer<'static>>>()
            .ok()?;
        chain
            .first()
            .map(|leaf| hex::encode(Sha256::digest(leaf.as_ref())))
    }

    pub async fn open_stream(&self, tag: u8, priority: i32) -> Result<BiStream> {
        let (mut send, recv) = self.connection.open_bi().await?;
        send.set_priority(priority)?;
        send.write_all(&[tag]).await?;
        Ok((send, recv))
    }

    pub fn close(&self) {
        self.connection.close(0u32.into(), b"Miryn session closed");
    }

    pub fn retain_transport(&mut self, guard: impl Send + 'static) {
        let quic = self.connection.clone();
        let (closed, released) = tokio::sync::oneshot::channel();
        let (finished, completion) = tokio::sync::watch::channel(());
        self._bridge = Some(Arc::new(BridgeTask {
            _closed: closed,
            finished: completion,
        }));
        tokio::spawn(async move {
            tokio::select! {
                _ = quic.closed() => {}
                _ = released => quic.close(0u32.into(), b"Miryn session closed"),
            }
            drop(guard);
            drop(finished);
        });
    }
    pub async fn wait_for_bridge_shutdown(&self) {
        if let Some(bridge) = &self._bridge {
            let _ = bridge.finished.clone().changed().await;
        }
    }
}

pub async fn connect_remote(
    http: &reqwest::Client,
    server: &str,
    client_id: &str,
    target_id: &str,
    access_key: &str,
) -> Result<RemoteConnection> {
    let token = api_token_from_env();
    connect_remote_with_token(
        http,
        server,
        client_id,
        target_id,
        access_key,
        token.as_deref(),
    )
    .await
}

pub async fn connect_remote_with_token(
    http: &reqwest::Client,
    server: &str,
    client_id: &str,
    target_id: &str,
    access_key: &str,
    api_token: Option<&str>,
) -> Result<RemoteConnection> {
    let target = parse_target_code(target_id)?;
    let home = parse_server_url(server)?;
    let same_node = target.server_url.as_ref().is_none_or(|url| *url == home);
    connect_with_bridge(BridgeConnectParams {
        http,
        server_url: &home,
        client_id,
        target_code: target_id,
        api_token: if same_node { api_token } else { None },
        mode: BridgeMode::Auto,
        auth: ClientAuthCredential::Password(access_key.into()),
        target_addrs: Vec::new(),
    })
    .await
}

pub async fn connect_with_bridge(params: BridgeConnectParams<'_>) -> Result<RemoteConnection> {
    let meshes = mesh_endpoints_from_env();
    Box::pin(connect_with_bridge_and_meshes(params, &meshes)).await
}

pub async fn connect_with_bridge_and_meshes(
    params: BridgeConnectParams<'_>,
    meshes: &MeshEndpoints,
) -> Result<RemoteConnection> {
    Box::pin(connect_with_bridge_and_meshes_inner(params, meshes)).await
}

async fn connect_with_bridge_and_meshes_inner(
    params: BridgeConnectParams<'_>,
    meshes: &MeshEndpoints,
) -> Result<RemoteConnection> {
    let parsed = parse_target_code(params.target_code)?;
    let target = &parsed.device_id;
    let server = match parsed.server_url {
        Some(url) => url,
        None => parse_server_url(params.server_url)?,
    };
    let client = parse_target_code(params.client_id)?;
    ensure!(client.server_url.is_none(), "无效的本机设备码");
    let client_id = &client.device_id;
    let control = ControlPlane {
        http: params.http,
        server: &server,
        token: params.api_token,
        client: client_id,
        target,
    };
    if params.mode == BridgeMode::UdpRelayOnly {
        let (conn, id) = control.relay_transport().await?;
        return authenticate(conn, client_id, target, &params.auth, Some(&id), None).await;
    }
    if matches!(params.mode, BridgeMode::ServerRelay | BridgeMode::TcpRelayOnly) {
        return control.connect_relay_route(&params.auth, params.mode == BridgeMode::TcpRelayOnly).await;
    }
    let device: DeviceRecord = control.get(&format!("/api/v1/devices/{target}")).await?;
    ensure!(device.device_id == *target, "节点返回了其他设备的记录");
    ensure!(device.status == DeviceStatus::Online, "目标设备已离线");
    let auto = params.mode == BridgeMode::Auto;
    let pin = registered_fingerprint(params.http, &server, target, params.api_token).await;
    let pin = match pin {
        Ok(pin) => pin,
        Err(_) if auto => return control.connect_relay_route(&params.auth, false).await,
        Err(error) => return Err(error),
    };
    if auto {
        let direct = control.direct_routes(&device, pin, meshes);
        let relay = async {
            if device.quic_port != 0 && !device.lan_ips.is_empty() {
                tokio::time::sleep(RELAY_START_DELAY).await;
            }
            control.ready_relay(Some(pin), false).await
        };
        let winner = {
            tokio::pin!(direct, relay);
            tokio::select! {
                biased;
                route = &mut direct => match route {
                    Some((conn, invite)) => (conn, None, invite),
                    None => {
                        let (conn, relay_auth) = relay.await?;
                        (conn, Some(relay_auth), None)
                    }
                },
                route = &mut relay => match route {
                    Ok((conn, relay_auth)) => (conn, Some(relay_auth), None),
                    Err(error) => {
                        let (conn, invite) = direct.await.ok_or(error)?;
                        (conn, None, invite)
                    }
                },
            }
        };
        let (conn, relay, invite) = winner;
        if let Some((id, handshake)) = relay {
            let credential = client_credential(client_id, conn.route, &params.auth)?;
            finish_client_auth(
                handshake,
                &conn.connection,
                Some(target),
                credential,
                id.as_deref(),
                None,
            )
            .await?;
            return Ok(conn);
        }
        return authenticate(conn, client_id, target, &params.auth, None, invite).await;
    }
    if params.mode == BridgeMode::LanDirect {
        let addresses = if params.target_addrs.is_empty() {
            &device.lan_ips
        } else {
            &params.target_addrs
        };
        if let Some(conn) = try_direct(addresses, device.quic_port, pin, Route::Direct).await {
            return authenticate(conn, client_id, target, &params.auth, None, None).await;
        }
        bail!("局域网 QUIC 直连失败");
    }

    if let BridgeMode::Mesh(kind) = params.mode {
        let addresses = if params.target_addrs.is_empty() {
            if kind == MeshKind::EasyTier {
                device.mesh_ips
            } else {
                control
                    .preflight(false, meshes)
                    .await?
                    .into_iter()
                    .find(|item| item.mode == mesh_name(kind) && item.available)
                    .map(|item| item.target_addrs)
                    .unwrap_or_default()
            }
        } else {
            params.target_addrs
        };
        let conn = try_direct(&addresses, device.quic_port, pin, Route::Mesh(kind))
            .await
            .context("虚拟网络 QUIC 直连失败")?;
        return authenticate(conn, client_id, target, &params.auth, None, None).await;
    }
    let binary = bridge_binary()
        .await
        .context("本机缺少支持 UDP 端口转发的 easytier-core")?;
    let (conn, invitation) = control.ephemeral(&binary, pin).await?;
    authenticate(
        conn,
        client_id,
        target,
        &params.auth,
        None,
        Some(invitation),
    )
    .await
}

struct ControlPlane<'a> {
    http: &'a reqwest::Client,
    server: &'a str,
    token: Option<&'a str>,
    client: &'a str,
    target: &'a str,
}

#[derive(Deserialize)]
struct PreflightOption {
    mode: String,
    available: bool,
    target_addrs: Vec<String>,
}

// Short-lived routing hint only. It never stores credentials or authorizes a reconnect.
static UDP_TIMEOUTS: std::sync::Mutex<Vec<(String, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

pub fn note_udp_relay_timeout(device: &str) {
    let Ok(mut recent) = UDP_TIMEOUTS.lock() else { return };
    recent.retain(|(id, when)| id != device && when.elapsed() < Duration::from_secs(300));
    if recent.len() >= 64 { recent.remove(0); }
    recent.push((device.to_owned(), std::time::Instant::now()));
}

fn prefer_tcp(device: &str) -> bool {
    UDP_TIMEOUTS.lock().is_ok_and(|recent| recent.iter().any(|(id, when)| {
        id == device && when.elapsed() < Duration::from_secs(300)
    }))
}

// Compete only up to the target challenge. Never race passwords or approvals.
// Dropping the losing future releases its transport, including the WS guard.
async fn staggered<T>(
    primary: impl std::future::Future<Output = Result<T>>,
    backup: impl std::future::Future<Output = Result<T>>,
    delay: Duration,
) -> Result<T> {
    tokio::pin!(primary, backup);
    tokio::select! {
        biased;
        first = &mut primary => return match first {
            Ok(value) => Ok(value),
            Err(first) => backup.await.with_context(|| format!("首选线路失败（{first}），备用线路也失败")),
        },
        _ = tokio::time::sleep(delay) => {}
    }
    tokio::select! {
        biased;
        result = &mut primary => match result {
            Ok(value) => Ok(value),
            Err(err) => backup.await.with_context(|| format!("首选线路失败（{err}），备用线路也失败")),
        },
        result = &mut backup => match result {
            Ok(value) => Ok(value),
            Err(err) => primary.await.with_context(|| format!("备用线路失败（{err}），首选线路也失败")),
        },
    }
}

async fn race_relay<T>(
    device: &str,
    udp: impl std::future::Future<Output = Result<T>>,
    tcp: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    if prefer_tcp(device) {
        staggered(tcp, udp, Duration::from_millis(1200)).await
    } else {
        staggered(udp, tcp, Duration::from_millis(450)).await
    }
}

type ReadyRelay = (RemoteConnection, (Option<String>, ClientAuthHandshake));

impl ControlPlane<'_> {
    async fn direct_routes(
        &self,
        device: &DeviceRecord,
        pin: [u8; 32],
        meshes: &MeshEndpoints,
    ) -> Option<(RemoteConnection, Option<Uuid>)> {
        let candidates = collect_direct_candidates(device);
        if let Some(conn) = try_direct_candidates(&candidates, pin).await {
            return Some((conn, None));
        }

        let binary = bridge_binary().await;
        if binary.is_none() && meshes.is_empty() {
            return None;
        }
        let options = self.preflight(binary.is_some(), meshes).await.ok()?;
        for kind in [
            MeshKind::Tailscale,
            MeshKind::ZeroTier,
            MeshKind::NetBird,
            MeshKind::WireGuard,
        ] {
            if let Some(option) = options
                .iter()
                .find(|item| item.mode == mesh_name(kind) && item.available)
            {
                if let Some(conn) = try_direct(
                    &option.target_addrs,
                    device.quic_port,
                    pin,
                    Route::Mesh(kind),
                )
                .await
                {
                    return Some((conn, None));
                }
            }
        }
        let binary = binary.filter(|_| {
            options
                .iter()
                .any(|item| item.mode == "easytier_ephemeral" && item.available)
        })?;
        match self.ephemeral(&binary, pin).await {
            Ok((conn, invite)) => Some((conn, Some(invite))),
            Err(error) => {
                tracing::debug!(%error, "EasyTier bridge unavailable");
                None
            }
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(self.http.get(format!("{}{path}", self.server)))
            .await
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &impl serde::Serialize,
    ) -> Result<T> {
        self.request(self.http.post(format!("{}{path}", self.server)).json(body))
            .await
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        let response = with_api_token(request, self.token)
            .timeout(Duration::from_secs(5))
            .send()
            .await?;
        if let Err(error) = response.error_for_status_ref() {
            if let Ok(body) = response.json::<serde_json::Value>().await {
                if let Some(message) = body.get("error").and_then(serde_json::Value::as_str) {
                    return Err(anyhow::Error::new(error).context(message.to_owned()));
                }
            }
            return Err(error.into());
        }
        Ok(response.json().await?)
    }

    async fn preflight(
        &self,
        easytier: bool,
        meshes: &MeshEndpoints,
    ) -> Result<Vec<PreflightOption>> {
        #[derive(Deserialize)]
        struct Preflight {
            options: Vec<PreflightOption>,
        }
        let result: Preflight = self
            .post(
                "/api/v1/bridge/preflight",
                &json!({
                    "from_device_id": self.client, "to_device_id": self.target,
                    "caller_easytier_ready": easytier, "caller_meshes": meshes,
                    "caller_lan_ips": crate::lan_discovery::local_lan_ipv4s(),
                }),
            )
            .await?;
        Ok(result.options)
    }

    async fn connect_relay_route(
        &self,
        auth: &ClientAuthCredential,
        tcp_only: bool,
    ) -> Result<RemoteConnection> {
        let (conn, (id, handshake)) = self.ready_relay(None, tcp_only).await?;
        let credential = client_credential(self.client, conn.route, auth)?;
        finish_client_auth(
            handshake,
            &conn.connection,
            Some(self.target),
            credential,
            id.as_deref(),
            None,
        ).await?;
        Ok(conn)
    }

    async fn ready_relay(&self, pin: Option<[u8; 32]>, tcp_only: bool) -> Result<ReadyRelay> {
        let udp = async {
            let (conn, id) = self.relay_transport().await?;
            let handshake = ClientAuthHandshake::start(&conn.connection).await?;
            Ok((conn, (Some(id), handshake)))
        };
        let tcp = async {
            let pin = match pin {
                Some(pin) => pin,
                None => registered_fingerprint(self.http, self.server, self.target, self.token).await?,
            };
            let conn = self.tcp_relay_transport(pin).await?;
            let handshake = ClientAuthHandshake::start(&conn.connection).await?;
            Ok((conn, (None, handshake)))
        };
        timeout(Duration::from_secs(15), async {
            if tcp_only {
                return tcp.await;
            }
            race_relay(self.target, udp, tcp).await
        }).await.context("公网中继握手超时，请检查节点和被控端网络")?
    }

    async fn relay_transport(&self) -> Result<(RemoteConnection, String)> {
        let signal: PunchSignalResponse = self
            .post(
                "/api/v1/signaling/punch",
                &PunchSignalRequest {
                    from_device_id: self.client.into(),
                    to_device_id: self.target.into(),
                    candidates: vec![],
                },
            )
            .await?;
        ensure!(signal.target_online, "目标设备已离线");
        let ticket = signal.relay_ticket.context("节点未提供中继凭据")?;
        let conn = connect_relay(&ticket, self.client, RelayRole::Client).await?;
        Ok((conn, ticket.session_id))
    }

    async fn tcp_relay_transport(&self, pin: [u8; 32]) -> Result<RemoteConnection> {
        #[derive(Deserialize)]
        struct TcpRelayResp {
            target_online: bool,
            relay_ticket: Option<RelayTicket>,
        }
        let signal: TcpRelayResp = self
            .post(
                "/api/v1/signaling/relay-tcp",
                &json!({
                    "from_device_id": self.client,
                    "to_device_id": self.target,
                }),
            )
            .await?;
        ensure!(signal.target_online, "目标设备已离线");
        let ticket = signal.relay_ticket.context("节点未提供 TCP 中继凭据")?;
        let (guard, local_addr) =
            Box::pin(crate::ws_relay::connect_ws_client(self.server, &ticket)).await?;
        let mut conn = timeout(
            Duration::from_secs(6),
            Box::pin(dial(local_addr, Some(pin), Route::TcpRelay)),
        )
        .await
        .context("TCP 中继 QUIC 握手超时")??;
        conn.retain_transport(guard);
        Ok(conn)
    }

    async fn ephemeral(
        &self,
        binary: &std::path::Path,
        pin: [u8; 32],
    ) -> Result<(RemoteConnection, Uuid)> {
        let invite: EphemeralMeshInvite = self
            .post(
                "/api/v1/bridge/easytier",
                &json!({
                    "from_device_id": self.client, "to_device_id": self.target,
                }),
            )
            .await?;
        let id = Uuid::parse_str(&invite.invite_id)?;
        ensure!(
            invite.from_device_id == self.client,
            "EasyTier 邀请的发起设备不匹配"
        );
        let deadline = tokio::time::Instant::now() + invite.remaining()?;
        let (mut guard, addr) = EphemeralEasyTierGuard::join_client(binary, &invite)?;
        let limit = deadline.min(tokio::time::Instant::now() + Duration::from_secs(12));
        let mut conn = tokio::select! {
            stopped = guard.wait() => {
                stopped?;
                bail!("EasyTier 桥接进程提前退出");
            }
            result = tokio::time::timeout_at(limit, async {
                loop {
                    if let Ok(Ok(conn)) = timeout(DIRECT_TIMEOUT, dial(addr, Some(pin), Route::EasyTierEphemeral)).await {
                        break conn;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }) => result.context("等待 EasyTier 临时桥接超时")?,
        };
        let quic = conn.connection.clone();
        let endpoint = conn._endpoint.clone();
        let (closed, released) = tokio::sync::oneshot::channel();
        let (finished, completion) = tokio::sync::watch::channel(());
        conn._bridge = Some(Arc::new(BridgeTask {
            _closed: closed,
            finished: completion,
        }));
        tokio::spawn(async move {
            tokio::select! {
                _ = quic.closed() => {}
                _ = released => { quic.close(0u32.into(), b"Miryn session closed"); }
                _ = tokio::time::sleep_until(deadline) => { quic.close(0u32.into(), b"EasyTier bridge expired"); }
                _ = guard.wait() => { quic.close(0u32.into(), b"EasyTier bridge exited"); }
            }
            let _ = timeout(Duration::from_millis(750), endpoint.wait_idle()).await;
            guard.shutdown().await;
            drop(finished);
        });
        Ok((conn, id))
    }
}

fn mesh_name(kind: MeshKind) -> &'static str {
    match kind {
        MeshKind::EasyTier => "easytier",
        MeshKind::Tailscale => "tailscale",
        MeshKind::ZeroTier => "zerotier",
        MeshKind::NetBird => "netbird",
        MeshKind::WireGuard => "wireguard",
    }
}

async fn authenticate(
    conn: RemoteConnection,
    caller: &str,
    target: &str,
    auth: &ClientAuthCredential,
    relay_id: Option<&str>,
    invite_id: Option<Uuid>,
) -> Result<RemoteConnection> {
    let credential = client_credential(caller, conn.route, auth)?;
    authenticate_client(&conn.connection, target, credential, relay_id, invite_id).await?;
    Ok(conn)
}

fn client_credential<'a>(
    caller: &str,
    route: Route,
    auth: &'a ClientAuthCredential,
) -> Result<Credential<'a>> {
    Ok(match auth {
        ClientAuthCredential::Password(password) => Credential::Password(password),
        ClientAuthCredential::RequestApproval { caller_name } => {
            ensure!(
                valid_device_id(caller)
                    && caller_name.len() <= 200
                    && !caller_name.chars().any(char::is_control),
                "无效的访问者名称"
            );
            Credential::Approval(IncomingConnectionRequest {
                caller_device_id: caller.into(),
                caller_name: caller_name.clone(),
                route_label: route.desktop_label().into(),
            })
        }
    })
}

pub async fn registered_fingerprint(
    http: &reqwest::Client,
    server: &str,
    target: &str,
    api_token: Option<&str>,
) -> Result<[u8; 32]> {
    #[derive(Deserialize)]
    struct Fingerprint {
        device_id: String,
        cert_sha256: String,
    }
    let pin: Fingerprint = with_api_token(
        http.get(format!("{server}/api/v1/devices/{target}/cert")),
        api_token,
    )
    .timeout(DIRECT_TIMEOUT)
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
    ensure!(
        pin.device_id == target,
        "certificate registry returned another device"
    );
    let mut digest = [0; 32];
    hex::decode_to_slice(pin.cert_sha256, &mut digest)
        .context("invalid SHA-256 certificate pin")?;
    Ok(digest)
}

pub async fn connect_via_relay_ticket(
    ticket: &RelayTicket,
    client_id: &str,
    target_id: &str,
    access_key: &str,
) -> Result<RemoteConnection> {
    let conn = connect_relay(ticket, client_id, RelayRole::Client).await?;
    authenticate(
        conn,
        client_id,
        target_id,
        &ClientAuthCredential::Password(access_key.into()),
        Some(&ticket.session_id),
        None,
    )
    .await
}

pub async fn connect_via_tcp_relay(
    http: &reqwest::Client,
    server: &str,
    client_id: &str,
    target_id: &str,
    access_key: &str,
    api_token: Option<&str>,
) -> Result<RemoteConnection> {
    let server = parse_server_url(server)?;
    let target = parse_target_code(target_id)?.device_id;
    let client = parse_target_code(client_id)?.device_id;
    let pin = registered_fingerprint(http, &server, &target, api_token).await?;
    let control = ControlPlane {
        http,
        server: &server,
        token: api_token,
        client: &client,
        target: &target,
    };
    let conn = control.tcp_relay_transport(pin).await?;
    authenticate(
        conn,
        &client,
        &target,
        &ClientAuthCredential::Password(access_key.into()),
        None,
        None,
    )
    .await
}

fn collect_direct_candidates(device: &DeviceRecord) -> Vec<(SocketAddr, Route, u64)> {
    let mut candidates = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if device.quic_port != 0 {
        for address in device.lan_ips.iter().take(12) {
            if let Some(ip) = parse_usable_ip(address) {
                let addr = SocketAddr::new(ip, device.quic_port);
                if seen.insert(addr) {
                    let route = if ip.is_ipv6() {
                        Route::Ipv6Direct
                    } else {
                        Route::Direct
                    };
                    candidates.push((addr, route, 0));
                }
            }
        }
        for address in device.mesh_ips.iter().take(8) {
            if let Some(ip) = parse_usable_ip(address) {
                let addr = SocketAddr::new(ip, device.quic_port);
                if seen.insert(addr) {
                    candidates.push((addr, Route::Mesh(MeshKind::EasyTier), 45));
                }
            }
        }
    }
    if let Some(raw_public) = device.public_addr.as_deref() {
        let parsed = raw_public.trim().parse::<SocketAddr>().ok().or_else(|| {
            (device.quic_port != 0)
                .then(|| parse_usable_ip(raw_public).map(|ip| SocketAddr::new(ip, device.quic_port)))
                .flatten()
        });
        if let Some(addr) = parsed {
            let ip = addr.ip();
            if !ip.is_unspecified() && !ip.is_multicast() && addr.port() != 0 && seen.insert(addr) {
                let route = if ip.is_ipv6() {
                    Route::Ipv6Direct
                } else {
                    Route::IpDirect
                };
                candidates.push((addr, route, 60));
            }
        }
    }
    candidates
}

fn parse_usable_ip(raw: &str) -> Option<IpAddr> {
    let ip = raw
        .trim()
        .split('/')
        .next()
        .unwrap_or_default()
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
        .ok()?;
    if ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    Some(ip)
}

async fn try_direct_candidates(
    candidates: &[(SocketAddr, Route, u64)],
    fingerprint: [u8; 32],
) -> Option<RemoteConnection> {
    if candidates.is_empty() {
        return None;
    }
    let mut attempts = JoinSet::new();
    for &(addr, route, stagger_ms) in candidates.iter().take(20) {
        attempts.spawn(async move {
            if stagger_ms > 0 {
                tokio::time::sleep(Duration::from_millis(stagger_ms)).await;
            }
            timeout(DIRECT_TIMEOUT, dial(addr, Some(fingerprint), route)).await
        });
    }
    while let Some(result) = attempts.join_next().await {
        if let Ok(Ok(Ok(connection))) = result {
            return Some(connection);
        }
    }
    None
}

async fn try_direct(
    addresses: &[String],
    port: u16,
    fingerprint: [u8; 32],
    route: Route,
) -> Option<RemoteConnection> {
    if port == 0 {
        return None;
    }
    let candidates: Vec<_> = addresses
        .iter()
        .take(16)
        .filter_map(|address| parse_usable_ip(address).map(|ip| (SocketAddr::new(ip, port), route, 0)))
        .collect();
    try_direct_candidates(&candidates, fingerprint).await
}

pub async fn connect_direct(
    addr: SocketAddr,
    target_id: &str,
    key: &str,
    fingerprint: [u8; 32],
) -> Result<RemoteConnection> {
    let conn = timeout(DIRECT_TIMEOUT, dial(addr, Some(fingerprint), Route::Direct))
        .await
        .context("直连超时")??;
    authenticate(
        conn,
        "",
        target_id,
        &ClientAuthCredential::Password(key.into()),
        None,
        None,
    )
    .await
}

async fn direct_peer_info(conn: &RemoteConnection) -> Result<DirectPeerInfo> {
    let fingerprint = conn
        .host_certificate_sha256()
        .context("无法读取远端 QUIC 证书")?;
    let mut info = timeout(Duration::from_secs(4), probe_peer(&conn.connection))
        .await
        .context("等待远端探测结果超时")??;
    ensure!(
        fingerprint.eq_ignore_ascii_case(&info.cert_sha256),
        "远端公布的证书与 QUIC 证书不符"
    );
    info.cert_sha256 = fingerprint;
    Ok(info)
}

pub async fn probe_direct_peer(
    addr: SocketAddr,
    expected_pin: Option<[u8; 32]>,
) -> Result<DirectPeerInfo> {
    let conn = timeout(DIRECT_TIMEOUT, dial(addr, expected_pin, Route::Direct))
        .await
        .context("直连探测超时")??;
    let result = direct_peer_info(&conn).await;
    conn.close();
    result
}

pub async fn connect_direct_serverless(
    addr: SocketAddr,
    route: Route,
    caller_id: &str,
    auth: &ClientAuthCredential,
    expected_pin: Option<[u8; 32]>,
) -> Result<RemoteConnection> {
    let credential = client_credential(caller_id, route, auth)?;
    let budget = if route == Route::IrohP2P {
        Duration::from_secs(5)
    } else {
        DIRECT_TIMEOUT
    };
    let conn = timeout(budget, dial(addr, expected_pin, route))
        .await
        .context("直连超时")??;
    authenticate_client_v2(&conn.connection, credential).await?;
    Ok(conn)
}

pub async fn probe_iroh_room(ticket: &IrohRoomTicket) -> Result<DirectPeerInfo> {
    let (mut guard, addr) = IrohRoomClient::connect(ticket).await?;
    let result = async {
        let conn = timeout(Duration::from_secs(5), dial(addr, None, Route::IrohP2P)).await??;
        let info = direct_peer_info(&conn).await;
        conn.close();
        info
    }
    .await;
    guard.shutdown().await;
    result
}

pub async fn connect_via_iroh_room_pinned(
    ticket: &IrohRoomTicket,
    caller_id: &str,
    auth: &ClientAuthCredential,
    expected_pin: Option<[u8; 32]>,
) -> Result<RemoteConnection> {
    let (mut guard, addr) = IrohRoomClient::connect(ticket).await?;
    let mut conn = match connect_direct_serverless(
        addr,
        Route::IrohP2P,
        caller_id,
        auth,
        expected_pin,
    )
    .await
    {
        Ok(conn) => conn,
        Err(error) => {
            guard.shutdown().await;
            return Err(error);
        }
    };
    let quic = conn.connection.clone();
    let (closed, released) = tokio::sync::oneshot::channel();
    let (finished, completion) = tokio::sync::watch::channel(());
    conn._bridge = Some(Arc::new(BridgeTask {
        _closed: closed,
        finished: completion,
    }));
    tokio::spawn(async move {
        tokio::select! {
            _ = quic.closed() => {}
            _ = released => quic.close(0u32.into(), b"Miryn session closed"),
            _ = guard.wait() => quic.close(0u32.into(), b"iroh room closed"),
        }
        guard.shutdown().await;
        drop(finished);
    });
    Ok(conn)
}

async fn dial_public_room(
    spec: &PublicRoomSpec,
    expected_pin: Option<[u8; 32]>,
    wait: Duration,
) -> Result<(RemoteConnection, PublicEasyTierRoomGuard)> {
    let binary = bridge_binary()
        .await
        .context("缺少支持 UDP 转发的 easytier-core")?;
    let (mut guard, addr) = PublicEasyTierRoomGuard::client(&binary, spec)?;
    let result = tokio::select! {
        stopped = guard.wait() => {
            stopped?;
            bail!("EasyTier 免服房间进程提前退出");
        }
        result = timeout(wait, async {
            loop {
                if let Ok(Ok(conn)) = timeout(DIRECT_TIMEOUT, dial(addr, expected_pin, Route::EasyTierEphemeral)).await {
                    return conn;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }) => result.context("等待 EasyTier 免服房间超时"),
    };
    match result {
        Ok(conn) => Ok((conn, guard)),
        Err(error) => {
            guard.shutdown().await;
            Err(error)
        }
    }
}

pub async fn probe_public_room(spec: &PublicRoomSpec) -> Result<DirectPeerInfo> {
    probe_public_room_from_pool(std::slice::from_ref(spec), None)
        .await
        .map(|(info, _)| info)
}

pub async fn probe_public_room_from_pool(
    specs: &[PublicRoomSpec],
    expected_pin: Option<[u8; 32]>,
) -> Result<(DirectPeerInfo, String)> {
    let (conn, mut guard, peer) = dial_public_room_from_pool(specs, expected_pin).await?;
    let result = direct_peer_info(&conn).await;
    conn.close();
    guard.shutdown().await;
    Ok((result?, peer))
}

async fn dial_public_room_from_pool(
    specs: &[PublicRoomSpec],
    expected_pin: Option<[u8; 32]>,
) -> Result<(RemoteConnection, PublicEasyTierRoomGuard, String)> {
    let mut last_error = None;
    for spec in specs {
        let wait = Duration::from_secs(if specs.len() == 1 { 15 } else { 5 });
        match dial_public_room(spec, expected_pin, wait).await {
            Ok((conn, guard)) => return Ok((conn, guard, spec.bootstrap_peer().to_owned())),
            Err(error) => {
                tracing::debug!(%error, peer = spec.bootstrap_peer(), "EasyTier client path unavailable");
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("请配置 EasyTier 引导节点")))
}

pub async fn connect_via_public_room(
    spec: &PublicRoomSpec,
    caller_id: &str,
    auth: &ClientAuthCredential,
) -> Result<RemoteConnection> {
    connect_via_public_room_pinned(spec, caller_id, auth, None).await
}

pub async fn connect_via_public_room_pinned(
    spec: &PublicRoomSpec,
    caller_id: &str,
    auth: &ClientAuthCredential,
    expected_pin: Option<[u8; 32]>,
) -> Result<RemoteConnection> {
    connect_via_public_room_from_pool(std::slice::from_ref(spec), caller_id, auth, expected_pin)
        .await
}

pub async fn connect_via_public_room_from_pool(
    specs: &[PublicRoomSpec],
    caller_id: &str,
    auth: &ClientAuthCredential,
    expected_pin: Option<[u8; 32]>,
) -> Result<RemoteConnection> {
    let credential = client_credential(caller_id, Route::EasyTierEphemeral, auth)?;
    let (mut conn, mut guard, _) = dial_public_room_from_pool(specs, expected_pin).await?;
    if let Err(error) = authenticate_client_v2(&conn.connection, credential).await {
        conn.close();
        guard.shutdown().await;
        return Err(error);
    }
    let quic = conn.connection.clone();
    let (closed, released) = tokio::sync::oneshot::channel();
    let (finished, completion) = tokio::sync::watch::channel(());
    conn._bridge = Some(Arc::new(BridgeTask {
        _closed: closed,
        finished: completion,
    }));
    tokio::spawn(async move {
        tokio::select! {
            _ = quic.closed() => {}
            _ = released => { quic.close(0u32.into(), b"Miryn session closed"); }
            _ = guard.wait() => { quic.close(0u32.into(), b"EasyTier room exited"); }
        }
        guard.shutdown().await;
        drop(finished);
    });
    Ok(conn)
}

pub async fn connect_relay(
    ticket: &RelayTicket,
    id: &str,
    role: RelayRole,
) -> Result<RemoteConnection> {
    ensure!(
        ticket.expires_at > chrono::Utc::now(),
        "relay ticket expired"
    );
    timeout(AUTH_TIMEOUT, async {
        let addresses = tokio::net::lookup_host(&ticket.relay_addr).await?;
        let mut peer = None;
        for addr in addresses {
            if let Ok(Ok(connection)) =
                timeout(Duration::from_secs(4), dial(addr, None, Route::Relay)).await
            {
                peer = Some(connection);
                break;
            }
        }
        let peer = peer.context("无法连接 QUIC 中继")?;
        let (mut send, mut recv) = peer.connection.open_bi().await?;
        write_frame(
            &mut send,
            &RelayConnectRequest {
                session_id: ticket.session_id.clone(),
                token: ticket.token.clone(),
                device_id: id.into(),
                role,
            },
        )
        .await?;
        let response: RelayConnectResponse = read_frame(&mut recv).await?;
        ensure!(
            response.accepted,
            "{}",
            response.reason.as_deref().unwrap_or("中继拒绝连接")
        );
        send.finish()?;
        Ok(peer)
    })
    .await
    .context("QUIC 中继握手超时")?
}

async fn dial(addr: SocketAddr, pin: Option<[u8; 32]>, route: Route) -> Result<RemoteConnection> {
    let ip: IpAddr = if addr.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    let bind = SocketAddr::new(ip, 0);
    let mtu = if matches!(route, Route::Direct | Route::IpDirect | Route::Ipv6Direct) {
        MtuController::direct()
    } else {
        MtuController::mesh()
    };
    let endpoint = if let Some(pin) = pin {
        pinned_endpoint(bind, pin, &mtu)?
    } else {
        build_application_authenticated_client(bind, &mtu)?
    };
    let connection = endpoint.connect(addr, SERVER_NAME)?.await?;
    Ok(RemoteConnection {
        connection,
        route,
        _endpoint: endpoint,
        _bridge: None,
    })
}

fn pinned_endpoint(bind: SocketAddr, pin: [u8; 32], mtu: &MtuController) -> Result<Endpoint> {
    #[allow(deprecated, reason = "Match the transport crate's ring TLS provider")]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCertificate { pin, provider }))
        .with_no_client_auth();
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(mtu.transport_config());
    let mut endpoint_config = quinn::EndpointConfig::default();
    endpoint_config.max_udp_payload_size(mtu.quic_mtu())?;
    let mut endpoint = Endpoint::new(
        endpoint_config,
        None,
        UdpSocket::bind(bind)?,
        quinn::default_runtime().context("no QUIC runtime available")?,
    )?;
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

#[derive(Debug)]
struct PinnedCertificate {
    pin: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        if actual != self.pin {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod route_candidate_tests {
    use super::*;
    use miryn_proto::PlatformKind;

    #[tokio::test]
    async fn stalled_primary_does_not_block_backup() {
        let result = timeout(Duration::from_secs(1), staggered(
            std::future::pending::<Result<u8>>(), async { Ok(2) }, Duration::from_millis(10),
        )).await.unwrap().unwrap();
        assert_eq!(result, 2);
    }

    #[tokio::test]
    async fn fast_primary_never_opens_backup_and_failure_skips_delay() {
        let delay = Duration::from_secs(30);
        let result = staggered(async { Ok(1) }, async { panic!("unexpected backup") }, delay).await;
        assert_eq!(result.unwrap(), 1);
        let result = timeout(Duration::from_secs(1), staggered(
            async { bail!("offline") }, async { Ok(2) }, delay,
        )).await.unwrap();
        assert_eq!(result.unwrap(), 2);
    }

    #[tokio::test]
    async fn backup_failure_preserves_primary() {
        let result = staggered(
            async { tokio::time::sleep(Duration::from_millis(20)).await; Ok(1) },
            async { bail!("unavailable") }, Duration::ZERO,
        ).await;
        assert_eq!(result.unwrap(), 1);
    }

    #[tokio::test]
    async fn timeout_hint_only_applies_to_affected_peer() {
        let choose = |peer| race_relay(peer, async { Ok("udp") }, async { Ok("tcp") });
        assert_eq!(choose("test-timeout-peer").await.unwrap(), "udp");
        note_udp_relay_timeout("test-timeout-peer");
        assert_eq!(choose("test-timeout-peer").await.unwrap(), "tcp");
        assert_eq!(choose("test-another-peer").await.unwrap(), "udp");
        let fallback = race_relay("test-timeout-peer", async { Ok("udp") }, async {
            bail!("TCP unavailable")
        }).await;
        assert_eq!(fallback.unwrap(), "udp");
    }

    #[test]
    fn collects_and_deduplicates_lan_mesh_and_public_ipv6_candidates() {
        let record = DeviceRecord {
            device_id: "123456789".into(),
            name: "test".into(),
            platform: PlatformKind::Windows,
            os_detail: "Windows".into(),
            status: DeviceStatus::Online,
            lan_ips: vec!["192.168.1.10".into(), "2409:8a00::1".into(), "0.0.0.0".into()],
            mesh_ips: vec!["10.144.0.2/24".into(), "192.168.1.10".into()],
            public_addr: Some("[2409:8a00::2]:14435".into()),
            mac_address: None,
            quic_port: 14435,
            ssh_enabled: true,
            vdd_supported: true,
            link_quality: None,
            last_seen_at: chrono::Utc::now(),
        };
        let candidates = collect_direct_candidates(&record);
        assert_eq!(candidates.len(), 4);
        assert_eq!(candidates[0], ("192.168.1.10:14435".parse().unwrap(), Route::Direct, 0));
        assert_eq!(candidates[1], ("[2409:8a00::1]:14435".parse().unwrap(), Route::Ipv6Direct, 0));
        assert_eq!(
            candidates[2],
            ("10.144.0.2:14435".parse().unwrap(), Route::Mesh(MeshKind::EasyTier), 45)
        );
        assert_eq!(candidates[3], ("[2409:8a00::2]:14435".parse().unwrap(), Route::Ipv6Direct, 60));
    }
}

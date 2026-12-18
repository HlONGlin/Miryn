use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use chrono::{TimeDelta, Utc};
use miryn_proto::{
    normalize_device_id, AuthSigner, CandidateKind, DeviceRecord, DeviceStatus, EndpointCandidate,
    HeartbeatRequest, HeartbeatResponse, MeshKind, PunchSignalRequest, PunchSignalResponse,
    RegisterDeviceRequest, RegisterDeviceResponse, RelayTicket, ServerNodeInfo,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    sync::{Mutex, Notify},
    time,
};
use tower_http::cors::CorsLayer;
use uuid::Uuid;

use crate::{bridge, config::ServerConfig, db::Database, ws_relay};

#[derive(Clone)]
pub struct AppState {
    pub config: ServerConfig,
    pub db: Database,
    pub signer: AuthSigner,
    pub active_relays: Arc<AtomicUsize>,
    pub started_at: Instant,
    pub pending_relays: Arc<Mutex<HashMap<String, Vec<RelayTicket>>>>,
    pub relay_notifiers: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    pub cert_fingerprints: Arc<Mutex<HashMap<String, String>>>,
    pub bridge: bridge::BridgeState,
}

pub fn build_router(state: AppState) -> Router {
    router(state, None)
}

pub fn build_router_with_relay(
    state: AppState,
    relay: crate::quic_relay::QuicRelayServer,
) -> Router {
    router(state, Some(relay))
}

fn router(state: AppState, relay: Option<crate::quic_relay::QuicRelayServer>) -> Router {
    let ws = ws_relay::WsRelayState::new(Arc::clone(&state.active_relays));
    let mut api = Router::new();
    if let Some(relay) = relay {
        let ws_stats = ws.clone();
        api = api.route("/api/v1/relay/stats", get(move || async move {
            Json(json!({
                "forwarded_bytes": relay.forwarded_bytes().saturating_add(ws_stats.forwarded_bytes()),
                "active_relays": relay.active_relays(),
            }))
        }));
    }
    api.route("/api/v1/node", get(node_info))
        .route("/api/v1/devices/register", post(register))
        .route("/api/v1/devices/heartbeat", post(heartbeat))
        .route("/api/v1/devices", get(list_devices))
        .route("/api/v1/devices/{id}", get(get_device))
        .route("/api/v1/devices/{id}/cert", get(get_cert).post(set_cert))
        .route("/api/v1/signaling/punch", post(punch))
        .route("/api/v1/signaling/pending/{id}", get(pending_relays))
        .route("/api/v1/signaling/relay-tcp", post(ws_relay::request_tcp_relay))
        .route(
            "/api/v1/signaling/pending-tcp/{id}",
            get(ws_relay::pending_tcp_relays),
        )
        .route(
            "/api/v1/devices/{id}/capabilities",
            get(bridge::get_capabilities).post(bridge::set_capabilities),
        )
        .route("/api/v1/bridge/preflight", post(bridge::preflight))
        .route("/api/v1/bridge/easytier", post(bridge::invite))
        .route("/api/v1/bridge/easytier/pending/{id}", get(bridge::pending))
        .route_layer(middleware::from_fn_with_state(state.clone(), authorize))
        .route("/api/v1/relay/ws", get(ws_relay::ws_relay_upgrade))
        .route("/health", get(health))
        .route("/ready", get(ready))
        .layer(Extension(ws))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

#[derive(Clone)]
pub(crate) struct DeviceSubject(String);

impl DeviceSubject {
    pub(crate) fn check(subject: Option<Extension<Self>>, device_id: &str) -> Result<(), ApiError> {
        if subject.is_some_and(|Extension(subject)| subject.0 != device_id) {
            return Err(ApiError::Forbidden);
        }
        Ok(())
    }
}

async fn authorize(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let expected = state
        .config
        .api_token
        .as_deref()
        .filter(|token| !token.is_empty());
    if let Some(token) = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token)
    {
        if expected == Some(token) {
            return next.run(request).await;
        }
        if let Ok(claims) = state.signer.verify_token(token) {
            if claims.scope == "device" && !claims.subject.is_empty() {
                request
                    .extensions_mut()
                    .insert(DeviceSubject(claims.subject));
                return next.run(request).await;
            }
        }
    }
    if expected.is_none() {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
    )
        .into_response()
}

async fn ready(State(state): State<AppState>) -> Response {
    readiness(&state.db).await
}

pub(crate) async fn readiness(db: &Database) -> Response {
    let ok = matches!(
        time::timeout(Duration::from_secs(2), db.check_ready()).await,
        Ok(Ok(()))
    );
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(json!({ "ok": ok }))).into_response()
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({"ok": true, "node_name": state.config.node_name}))
}

async fn node_info(State(state): State<AppState>) -> Result<Json<ServerNodeInfo>, ApiError> {
    Ok(Json(ServerNodeInfo {
        node_name: state.config.node_name,
        control_url: state.config.control_url,
        quic_relay_addr: state.config.public_quic_addr,
        easytier_peer_url: state.config.easytier_peer,
        online_devices: state.db.count_online_devices().await?,
        active_relays: state.active_relays.load(Ordering::Relaxed),
        uptime_secs: state.started_at.elapsed().as_secs(),
    }))
}

async fn register(
    State(state): State<AppState>,
    subject: Option<Extension<DeviceSubject>>,
    Json(request): Json<RegisterDeviceRequest>,
) -> Result<Json<RegisterDeviceResponse>, ApiError> {
    let mut device = DeviceRecord {
        device_id: normalize_device_id(request.device_id.as_deref().unwrap_or_default()),
        name: request.name,
        platform: request.platform,
        os_detail: request.os_detail,
        status: DeviceStatus::Online,
        lan_ips: request.lan_ips,
        mesh_ips: request.mesh_ips,
        public_addr: None,
        mac_address: request.mac_address,
        quic_port: request.quic_port,
        ssh_enabled: request.ssh_enabled,
        vdd_supported: request.vdd_supported,
        link_quality: None,
        last_seen_at: Utc::now(),
    };
    DeviceSubject::check(subject, &device.device_id)?;
    let access_key_hash = request.access_key_hash.as_deref();
    if device.device_id.is_empty() {
        loop {
            device.device_id = (100_000_000 + Uuid::new_v4().as_u128() % 900_000_000).to_string();
            if state.db.insert_device(&device, access_key_hash).await? {
                break;
            }
        }
    } else {
        state.db.upsert_device(&device, access_key_hash).await?;
    }

    let session_token = state
        .signer
        .issue_token(&device.device_id, "device", TimeDelta::hours(24));
    Ok(Json(RegisterDeviceResponse {
        device,
        session_token,
        relay_quic_addr: state.config.public_quic_addr,
    }))
}

async fn heartbeat(
    State(state): State<AppState>,
    subject: Option<Extension<DeviceSubject>>,
    remote: Option<Extension<ConnectInfo<SocketAddr>>>,
    Json(mut request): Json<HeartbeatRequest>,
) -> Result<Json<HeartbeatResponse>, ApiError> {
    request.device_id = normalize_device_id(&request.device_id);
    DeviceSubject::check(subject, &request.device_id)?;
    let observed_addr = remote.map(|Extension(ConnectInfo(addr))| {
        SocketAddr::new(addr.ip(), request.quic_port).to_string()
    });
    if request.public_addr.is_none() {
        request.public_addr.clone_from(&observed_addr);
    }
    let server_time = Utc::now();
    if !state.db.update_heartbeat(&request, server_time).await? {
        return Err(ApiError::DeviceNotFound);
    }
    Ok(Json(HeartbeatResponse {
        ok: true,
        server_time,
        observed_addr,
    }))
}

async fn list_devices(State(state): State<AppState>) -> Result<Json<Vec<DeviceRecord>>, ApiError> {
    Ok(Json(state.db.list_devices().await?))
}

async fn get_device(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Result<Json<DeviceRecord>, ApiError> {
    let device = state
        .db
        .get_device(&normalize_device_id(&device_id))
        .await?;
    Ok(Json(device.ok_or(ApiError::DeviceNotFound)?))
}

async fn punch(
    State(state): State<AppState>,
    subject: Option<Extension<DeviceSubject>>,
    Json(request): Json<PunchSignalRequest>,
) -> Result<Json<PunchSignalResponse>, ApiError> {
    let from_device_id = normalize_device_id(&request.from_device_id);
    DeviceSubject::check(subject, &from_device_id)?;
    if from_device_id.is_empty() {
        return Err(ApiError::InvalidSource);
    }
    let to_device_id = normalize_device_id(&request.to_device_id);
    let target = state
        .db
        .get_device(&to_device_id)
        .await?
        .ok_or(ApiError::DeviceNotFound)?;

    let session_id = Uuid::new_v4().to_string();
    let ttl = TimeDelta::minutes(10);
    let created_at = Utc::now();
    let expires_at = created_at + ttl;
    let token = state.signer.issue_token(&session_id, "relay", ttl);
    state
        .db
        .record_relay_session(
            &session_id,
            &from_device_id,
            &to_device_id,
            created_at,
            expires_at,
        )
        .await?;
    let relay_ticket = RelayTicket {
        session_id: session_id.clone(),
        relay_addr: state.config.public_quic_addr,
        token,
        expires_at,
    };
    let mut pending = state.pending_relays.lock().await;
    pending.retain(|_, tickets| {
        tickets.retain(|ticket| ticket.expires_at > created_at);
        !tickets.is_empty()
    });
    let tickets = pending.entry(to_device_id.clone()).or_default();
    if tickets.len() >= 64 {
        tickets.remove(0);
    }
    tickets.push(relay_ticket.clone());
    drop(pending);
    if let Some(notifier) = state.relay_notifiers.lock().await.get(&to_device_id) {
        notifier.notify_waiters();
    }
    Ok(Json(PunchSignalResponse {
        session_id,
        target_online: target.status == DeviceStatus::Online,
        target_candidates: device_candidates(&target),
        relay_ticket: Some(relay_ticket),
    }))
}

#[derive(Deserialize)]
pub(crate) struct PendingQuery {
    pub(crate) wait_ms: Option<u64>,
}

async fn pending_relays(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<PendingQuery>,
    subject: Option<Extension<DeviceSubject>>,
) -> Result<Json<Vec<RelayTicket>>, ApiError> {
    let id = normalize_device_id(&id);
    DeviceSubject::check(subject, &id)?;
    let wait = Duration::from_millis(query.wait_ms.unwrap_or(0).min(30_000));
    if wait.is_zero() {
        return Ok(Json(drain_relays(&state, &id).await));
    }
    let notifier = {
        let mut notifiers = state.relay_notifiers.lock().await;
        // An active waiter owns a reference. Discard entries left by cancelled requests.
        notifiers.retain(|_, notifier| Arc::strong_count(notifier) > 1);
        notifiers.entry(id.clone()).or_default().clone()
    };
    let deadline = time::Instant::now() + wait;
    let tickets = loop {
        let notified = notifier.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let tickets = drain_relays(&state, &id).await;
        if !tickets.is_empty() || time::timeout_at(deadline, notified).await.is_err() {
            break tickets;
        }
    };
    let mut notifiers = state.relay_notifiers.lock().await;
    if Arc::strong_count(&notifier) == 2 {
        notifiers.remove(&id);
    }
    drop(notifiers);
    Ok(Json(if tickets.is_empty() {
        drain_relays(&state, &id).await
    } else {
        tickets
    }))
}

async fn drain_relays(state: &AppState, id: &str) -> Vec<RelayTicket> {
    let mut tickets = state
        .pending_relays
        .lock()
        .await
        .remove(id)
        .unwrap_or_default();
    let now = Utc::now();
    tickets.retain(|ticket| ticket.expires_at > now);
    tickets
}

#[derive(Deserialize)]
struct CertRegistration {
    cert_sha256: String,
}

#[derive(Serialize)]
struct CertFingerprint {
    device_id: String,
    cert_sha256: String,
}

async fn set_cert(
    State(state): State<AppState>,
    Path(id): Path<String>,
    subject: Option<Extension<DeviceSubject>>,
    Json(request): Json<CertRegistration>,
) -> Result<Json<CertFingerprint>, ApiError> {
    let device_id = normalize_device_id(&id);
    DeviceSubject::check(subject, &device_id)?;
    if device_id.is_empty()
        || request.cert_sha256.len() != 64
        || !request
            .cert_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ApiError::InvalidFingerprint);
    }
    let cert_sha256 = request.cert_sha256.to_ascii_lowercase();
    let mut cache = state.cert_fingerprints.lock().await;
    cache.remove(&device_id);
    state
        .db
        .upsert_device_cert(&device_id, &cert_sha256)
        .await?;
    cache.insert(device_id.clone(), cert_sha256.clone());
    Ok(Json(CertFingerprint {
        device_id,
        cert_sha256,
    }))
}

async fn get_cert(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CertFingerprint>, ApiError> {
    let device_id = normalize_device_id(&id);
    let mut cache = state.cert_fingerprints.lock().await;
    let cert_sha256 = if let Some(cert) = cache.get(&device_id) {
        cert.clone()
    } else {
        let cert = state
            .db
            .get_device_cert(&device_id)
            .await?
            .ok_or(ApiError::DeviceNotFound)?;
        cache.insert(device_id.clone(), cert.clone());
        cert
    };
    Ok(Json(CertFingerprint {
        device_id,
        cert_sha256,
    }))
}

fn device_candidates(device: &DeviceRecord) -> Vec<EndpointCandidate> {
    let mut candidates = Vec::new();
    for (ips, kind) in [
        (&device.lan_ips, CandidateKind::Lan),
        (&device.mesh_ips, CandidateKind::Mesh(MeshKind::EasyTier)),
    ] {
        candidates.extend(ips.iter().map(|addr| EndpointCandidate {
            addr: addr.clone(),
            port: device.quic_port,
            kind,
        }));
    }
    if let Some(addr) = device.public_addr.as_deref().and_then(|addr| {
        addr.parse::<SocketAddr>().ok().or_else(|| {
            addr.parse::<IpAddr>()
                .ok()
                .map(|ip| SocketAddr::new(ip, device.quic_port))
        })
    }) {
        candidates.push(EndpointCandidate {
            addr: addr.ip().to_string(),
            port: addr.port(),
            kind: CandidateKind::PublicReflexive,
        });
    }
    candidates
}

pub(crate) enum ApiError {
    DeviceNotFound,
    InvalidSource,
    InvalidFingerprint,
    Forbidden,
    DeviceTokenRequired,
    BridgeUnavailable(&'static str),
    InvalidCapabilities,
    Database(anyhow::Error),
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::Database(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::DeviceNotFound => (StatusCode::NOT_FOUND, "device not found"),
            Self::InvalidSource => (StatusCode::BAD_REQUEST, "invalid source device ID"),
            Self::InvalidFingerprint => (
                StatusCode::BAD_REQUEST,
                "invalid device ID or certificate fingerprint",
            ),
            Self::Forbidden => (
                StatusCode::FORBIDDEN,
                "device token belongs to another device",
            ),
            Self::DeviceTokenRequired => (StatusCode::UNAUTHORIZED, "device token required"),
            Self::BridgeUnavailable(reason) => (StatusCode::CONFLICT, reason),
            Self::InvalidCapabilities => (StatusCode::BAD_REQUEST, "invalid device capabilities"),
            Self::Database(error) => {
                tracing::error!(%error, "database request failed");
                (StatusCode::INTERNAL_SERVER_ERROR, "database request failed")
            }
        };
        (status, Json(json!({"error": message}))).into_response()
    }
}

//! TCP/WebSocket packet relay fallback mounted on the HTTP control plane port.
//!
//! When UDP QUIC relay (port 14433) is blocked or throttled by firewalls/NATs,
//! Miryn hosts and clients pair over `/api/v1/relay/ws` on the existing HTTP/HTTPS
//! port and tunnel end-to-end encrypted QUIC datagrams (TLS 1.3 + pinned host cert)
//! through WebSocket binary frames.

use std::{
    collections::{hash_map::Entry, HashMap},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use chrono::{TimeDelta, Utc};
use futures_util::{SinkExt, StreamExt};
use miryn_proto::{normalize_device_id, DeviceStatus, RelayRole, RelayTicket};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{oneshot, Mutex, Notify},
    time,
};
use uuid::Uuid;

use crate::http_api::{ApiError, AppState, DeviceSubject, PendingQuery};

const PEER_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DATAGRAM_BYTES: usize = 2048;

struct PendingWsPeer {
    peer_id: u64,
    role: RelayRole,
    pair_with: oneshot::Sender<WebSocket>,
}

#[derive(Clone)]
pub struct WsRelayState {
    next_id: Arc<AtomicU64>,
    pending_pairs: Arc<Mutex<HashMap<String, PendingWsPeer>>>,
    pending_tickets: Arc<Mutex<HashMap<String, Vec<RelayTicket>>>>,
    ticket_notifiers: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    active_relays: Arc<AtomicUsize>,
    forwarded: Arc<AtomicU64>,
}

impl WsRelayState {
    pub fn new(active_relays: Arc<AtomicUsize>) -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            pending_pairs: Default::default(),
            pending_tickets: Default::default(),
            ticket_notifiers: Default::default(),
            active_relays,
            forwarded: Default::default(),
        }
    }

    pub fn forwarded_bytes(&self) -> u64 {
        self.forwarded.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Deserialize)]
pub struct TcpRelayRequest {
    pub from_device_id: String,
    pub to_device_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TcpRelayResponse {
    pub session_id: String,
    pub target_online: bool,
    pub relay_ticket: Option<RelayTicket>,
}

pub(crate) async fn request_tcp_relay(
    State(state): State<AppState>,
    Extension(ws_relay): Extension<WsRelayState>,
    subject: Option<Extension<DeviceSubject>>,
    Json(request): Json<TcpRelayRequest>,
) -> Result<Json<TcpRelayResponse>, ApiError> {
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

    let mut pending = ws_relay.pending_tickets.lock().await;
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
    if let Some(notifier) = ws_relay.ticket_notifiers.lock().await.get(&to_device_id) {
        notifier.notify_waiters();
    }

    Ok(Json(TcpRelayResponse {
        session_id,
        target_online: target.status == DeviceStatus::Online,
        relay_ticket: Some(relay_ticket),
    }))
}

pub(crate) async fn pending_tcp_relays(
    Extension(ws_relay): Extension<WsRelayState>,
    Path(id): Path<String>,
    Query(query): Query<PendingQuery>,
    subject: Option<Extension<DeviceSubject>>,
) -> Result<Json<Vec<RelayTicket>>, ApiError> {
    let id = normalize_device_id(&id);
    DeviceSubject::check(subject, &id)?;
    let wait = Duration::from_millis(query.wait_ms.unwrap_or(0).min(30_000));
    if wait.is_zero() {
        return Ok(Json(drain_tcp_relays(&ws_relay, &id).await));
    }
    let notifier = {
        let mut notifiers = ws_relay.ticket_notifiers.lock().await;
        notifiers.retain(|_, notifier| Arc::strong_count(notifier) > 1);
        notifiers.entry(id.clone()).or_default().clone()
    };
    let deadline = time::Instant::now() + wait;
    let tickets = loop {
        let notified = notifier.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let tickets = drain_tcp_relays(&ws_relay, &id).await;
        if !tickets.is_empty() || time::timeout_at(deadline, notified).await.is_err() {
            break tickets;
        }
    };
    let mut notifiers = ws_relay.ticket_notifiers.lock().await;
    if Arc::strong_count(&notifier) == 2 {
        notifiers.remove(&id);
    }
    drop(notifiers);
    Ok(Json(if tickets.is_empty() {
        drain_tcp_relays(&ws_relay, &id).await
    } else {
        tickets
    }))
}

async fn drain_tcp_relays(ws_relay: &WsRelayState, id: &str) -> Vec<RelayTicket> {
    let mut tickets = ws_relay
        .pending_tickets
        .lock()
        .await
        .remove(id)
        .unwrap_or_default();
    let now = Utc::now();
    tickets.retain(|ticket| ticket.expires_at > now);
    tickets
}

#[derive(Deserialize)]
pub(crate) struct WsRelayQuery {
    session_id: String,
    role: String,
    token: String,
}

pub(crate) async fn ws_relay_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Extension(ws_relay): Extension<WsRelayState>,
    Query(query): Query<WsRelayQuery>,
) -> Response {
    let role = match query.role.as_str() {
        "host" => RelayRole::Host,
        "client" => RelayRole::Client,
        _ => return (StatusCode::BAD_REQUEST, "invalid relay role").into_response(),
    };
    let Ok(claims) = state.signer.verify_token(&query.token) else {
        return (StatusCode::UNAUTHORIZED, "invalid relay token").into_response();
    };
    if query.session_id.is_empty()
        || claims.scope != "relay"
        || claims.subject != query.session_id
    {
        return (StatusCode::UNAUTHORIZED, "token does not match session").into_response();
    }
    let remaining = claims
        .expires_at
        .saturating_sub(Utc::now().timestamp())
        .saturating_add(1);
    let wait = PEER_TIMEOUT.min(Duration::from_secs(remaining.max(0) as u64));
    let session_id = query.session_id;
    ws.max_message_size(MAX_DATAGRAM_BYTES + 64)
        .on_upgrade(move |socket| async move {
            handle_ws_peer(ws_relay, session_id, role, wait, socket).await;
        })
}

async fn handle_ws_peer(
    ws_relay: WsRelayState,
    session_id: String,
    role: RelayRole,
    wait: Duration,
    mut socket: WebSocket,
) {
    let peer_id = ws_relay.next_id.fetch_add(1, Ordering::Relaxed);
    let (pair_with, paired) = oneshot::channel();
    let waiting = PendingWsPeer {
        peer_id,
        role,
        pair_with,
    };

    let mut pending = ws_relay.pending_pairs.lock().await;
    match pending.entry(session_id.clone()) {
        Entry::Vacant(slot) => {
            slot.insert(waiting);
        }
        Entry::Occupied(mut slot) if slot.get().pair_with.is_closed() => {
            slot.insert(waiting);
        }
        Entry::Occupied(slot) if slot.get().role == role => {
            drop(pending);
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
        Entry::Occupied(slot) => {
            let partner = slot.remove();
            drop(pending);
            if let Err(mut returned) = partner.pair_with.send(socket) {
                let _ = returned.send(Message::Close(None)).await;
            }
            return;
        }
    }
    drop(pending);

    let partner = tokio::select! {
        result = time::timeout(wait, paired) => match result {
            Ok(Ok(partner)) => Some(partner),
            _ => None,
        },
        incoming = socket.recv() => {
            match incoming {
                Some(Ok(Message::Ping(payload))) => {
                    let _ = socket.send(Message::Pong(payload)).await;
                    None
                }
                _ => None,
            }
        }
    };

    let mut pending = ws_relay.pending_pairs.lock().await;
    if let Entry::Occupied(slot) = pending.entry(session_id) {
        if slot.get().peer_id == peer_id {
            slot.remove();
        }
    }
    drop(pending);

    let Some(partner) = partner else {
        let _ = socket.send(Message::Close(None)).await;
        return;
    };

    relay_ws_pair(socket, partner, ws_relay.active_relays, ws_relay.forwarded).await;
}

struct ActiveRelayGuard(Arc<AtomicUsize>);

impl Drop for ActiveRelayGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn relay_ws_pair(
    mut a: WebSocket,
    mut b: WebSocket,
    active_relays: Arc<AtomicUsize>,
    forwarded: Arc<AtomicU64>,
) {
    active_relays.fetch_add(1, Ordering::Relaxed);
    let _active = ActiveRelayGuard(active_relays);

    if a.send(Message::Text("ready".into())).await.is_err()
        || b.send(Message::Text("ready".into())).await.is_err()
    {
        return;
    }

    let (mut a_tx, mut a_rx) = a.split();
    let (mut b_tx, mut b_rx) = b.split();
    let forwarded_ab = Arc::clone(&forwarded);
    let forwarded_ba = forwarded;

    let ab = async {
        while let Some(Ok(msg)) = a_rx.next().await {
            match msg {
                Message::Binary(data) if data.len() <= MAX_DATAGRAM_BYTES => {
                    let len = data.len() as u64;
                    if b_tx.send(Message::Binary(data)).await.is_err() {
                        break;
                    }
                    forwarded_ab.fetch_add(len, Ordering::Relaxed);
                }
                Message::Ping(payload) => {
                    let _ = b_tx.send(Message::Ping(payload)).await;
                }
                Message::Pong(payload) => {
                    let _ = b_tx.send(Message::Pong(payload)).await;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = b_tx.send(Message::Close(None)).await;
    };

    let ba = async {
        while let Some(Ok(msg)) = b_rx.next().await {
            match msg {
                Message::Binary(data) if data.len() <= MAX_DATAGRAM_BYTES => {
                    let len = data.len() as u64;
                    if a_tx.send(Message::Binary(data)).await.is_err() {
                        break;
                    }
                    forwarded_ba.fetch_add(len, Ordering::Relaxed);
                }
                Message::Ping(payload) => {
                    let _ = a_tx.send(Message::Ping(payload)).await;
                }
                Message::Pong(payload) => {
                    let _ = a_tx.send(Message::Pong(payload)).await;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = a_tx.send(Message::Close(None)).await;
    };

    tokio::select! {
        _ = ab => {},
        _ = ba => {},
    }
}

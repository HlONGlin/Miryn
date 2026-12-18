use std::{
    net::SocketAddr,
    sync::{atomic::AtomicUsize, Arc},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use miryn_proto::{
    read_frame, write_frame, AuthSigner, CandidateKind, DeviceRecord, DeviceStatus,
    EndpointCandidate, HeartbeatRequest, HeartbeatResponse, LinkQuality, MeshKind, PlatformKind,
    PunchSignalRequest, PunchSignalResponse, RegisterDeviceRequest, RegisterDeviceResponse,
    RelayConnectRequest, RelayConnectResponse, RelayRole, RelayTicket, ServerNodeInfo,
};
use miryn_server::{
    bridge::{BridgePreflightResponse, DeviceCapabilities, EphemeralMeshInvite},
    config::ServerConfig,
    db::Database,
    http_api::{build_router, AppState},
    quic_relay::{build_insecure_quic_client, QuicRelayServer},
};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const BRIDGE_API: &str = "bridge-control-plane-token";
const BRIDGE_HOST: &str = "518204901";
const BRIDGE_CLIENT: &str = "518204902";
const BOOTSTRAP: &str = "tcp://127.0.0.1:11010";

#[tokio::test]
async fn device_certificate_survives_server_restart() -> Result<()> {
    let file = std::env::temp_dir().join(format!("miryn-certs-{}.db", uuid::Uuid::new_v4()));
    let db_url = format!(
        "sqlite://{}?mode=rwc",
        file.to_string_lossy().replace('\\', "/")
    );
    let cert_url = format!("/api/v1/devices/{BRIDGE_HOST}/cert");
    let fingerprint = "a5".repeat(32);
    let result = async {
        for restart in [false, true] {
            let db = Database::connect(&db_url).await?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let app = build_router(AppState {
                config: ServerConfig {
                    http_bind: addr,
                    quic_bind: "127.0.0.1:0".parse()?,
                    db_url: db_url.clone(),
                    secret: "cert persistence fixture signing key".into(),
                    api_token: Some(BRIDGE_API.into()),
                    node_name: "cert fixture".into(),
                    public_quic_addr: "127.0.0.1:8788".into(),
                    control_url: format!("http://{addr}"),
                    easytier_peer: None,
                },
                db,
                signer: AuthSigner::new(b"cert persistence fixture signing key"),
                active_relays: Default::default(),
                started_at: Instant::now(),
                pending_relays: Default::default(),
                relay_notifiers: Default::default(),
                cert_fingerprints: Default::default(),
                bridge: Default::default(),
            });
            let http = tokio::spawn(async move { axum::serve(listener, app).await });
            let _stop = AbortOnDrop(http.abort_handle());
            if !restart {
                let body = serde_json::to_vec(&json!({ "cert_sha256": fingerprint }))?;
                let (status, _) =
                    request_with_token::<Value>(addr, "POST", &cert_url, &body, Some(BRIDGE_API))
                        .await?;
                assert_eq!(status, 200);
            }
            let (status, cert) =
                request_with_token::<Value>(addr, "GET", &cert_url, &[], Some(BRIDGE_API)).await?;
            assert_eq!(status, 200);
            assert_eq!(
                cert,
                json!({ "device_id": BRIDGE_HOST, "cert_sha256": fingerprint })
            );
            http.abort();
            let _ = http.await;
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_file(file);
    result
}

struct BridgeFixture {
    addr: SocketAddr,
    device_token: String,
    caller_token: String,
    _server: AbortOnDrop,
}

impl BridgeFixture {
    async fn start(bootstrap: Option<&str>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let signer = AuthSigner::new(b"bridge fixture signing key");
        let state = AppState {
            config: ServerConfig {
                http_bind: addr,
                quic_bind: "127.0.0.1:0".parse()?,
                db_url: "sqlite::memory:".into(),
                secret: "bridge fixture signing key".into(),
                api_token: Some(BRIDGE_API.into()),
                node_name: "bridge fixture".into(),
                public_quic_addr: "127.0.0.1:8788".into(),
                control_url: format!("http://{addr}"),
                easytier_peer: bootstrap.map(str::to_owned),
            },
            db: Database::connect_in_memory().await?,
            signer: signer.clone(),
            active_relays: Default::default(),
            started_at: Instant::now(),
            pending_relays: Default::default(),
            relay_notifiers: Default::default(),
            cert_fingerprints: Default::default(),
            bridge: Default::default(),
        };
        let server = tokio::spawn(async move { axum::serve(listener, build_router(state)).await });
        let stop = AbortOnDrop(server.abort_handle());
        let (status, host): (_, RegisterDeviceResponse) = request_with_token(
            addr,
            "POST",
            "/api/v1/devices/register",
            &serde_json::to_vec(&RegisterDeviceRequest {
                device_id: Some(BRIDGE_HOST.into()),
                name: "Bridge host".into(),
                platform: PlatformKind::Windows,
                os_detail: "DXGI".into(),
                lan_ips: vec!["192.168.1.23".into()],
                mesh_ips: vec![],
                mac_address: None,
                quic_port: 14435,
                ssh_enabled: true,
                vdd_supported: false,
                access_key_hash: None,
            })?,
            Some(BRIDGE_API),
        )
        .await?;
        assert_eq!(status, 200);
        Ok(Self {
            addr,
            device_token: host.session_token,
            caller_token: signer.issue_token(BRIDGE_CLIENT, "device", TimeDelta::minutes(1)),
            _server: stop,
        })
    }

    async fn publish(&self) -> Result<DeviceCapabilities> {
        let profile = "/api/v1/devices/518-204-901/capabilities";
        let body = serde_json::to_vec(&json!({
            "device_id": BRIDGE_HOST,
            "easytier_ready": true,
            "accepts_interactive_approval": true,
            "has_temp_password": true,
            "mesh_endpoints": {
                "tailscale": ["100.64.3.9/24", "100.64.4.9/24"],
                "zerotier": ["172.25.31.8/24"],
                "wireguard": ["fd00::12/64"]
            }
        }))?;
        for (token, expected) in [(None, 401), (Some(self.caller_token.as_str()), 403)] {
            assert_eq!(
                request_with_token::<Value>(self.addr, "POST", profile, &body, token)
                    .await?
                    .0,
                expected
            );
        }
        let (status, value): (_, DeviceCapabilities) =
            request_with_token(self.addr, "POST", profile, &body, Some(&self.device_token)).await?;
        assert_eq!(status, 200);
        assert_eq!(value.device_id, BRIDGE_HOST);
        assert!(value.updated_at <= Utc::now());
        let (status, stored): (_, DeviceCapabilities) =
            request_with_token(self.addr, "GET", profile, &[], Some(&self.caller_token)).await?;
        assert_eq!(status, 200);
        assert_eq!(value.mesh_endpoints, stored.mesh_endpoints);
        Ok(value)
    }
}

#[tokio::test]
async fn preflight_proposes_available_paths_from_capability_profiles() -> Result<()> {
    timeout(TEST_TIMEOUT, async {
        let fixture = BridgeFixture::start(Some(BOOTSTRAP)).await?;
        fixture.publish().await?;
        let mut body = json!({
            "from_device_id": BRIDGE_CLIENT, "to_device_id": BRIDGE_HOST,
            "caller_easytier_ready": true,
            "caller_meshes": {
                "tailscale": ["100.64.3.8/24"], "zerotier": ["172.25.99.8/24"],
                "wireguard": ["fd00::22/64"]
            }
        });
        let path = "/api/v1/bridge/preflight";
        let (status, result): (_, BridgePreflightResponse) = request_with_token(
            fixture.addr,
            "POST",
            path,
            &serde_json::to_vec(&body)?,
            Some(&fixture.caller_token),
        )
        .await?;
        assert_eq!(status, 200);
        assert!(
            result.target_online && result.accepts_interactive_approval && result.has_temp_password
        );
        assert_eq!(result.target_device.unwrap().device_id, BRIDGE_HOST);
        assert_eq!(result.easytier_peer_url.as_deref(), Some(BOOTSTRAP));
        assert_eq!(result.options.len(), 8);
        for (mode, expected, addrs, encrypted) in [
            ("auto", true, &[][..], false),
            ("lan_direct", true, &["192.168.1.23"][..], false),
            ("easytier_ephemeral", true, &[][..], true),
            ("tailscale", true, &["100.64.3.9"][..], true),
            ("zerotier", false, &[][..], true),
            ("netbird", false, &[][..], true),
            ("wireguard", true, &["fd00::12"][..], true),
            ("server_relay", true, &[][..], false),
        ] {
            let option = result
                .options
                .iter()
                .find(|item| item.mode == mode)
                .context("missing bridge mode")?;
            assert_eq!(option.available, expected, "{mode}");
            assert_eq!(option.reason.is_none(), expected, "{mode}");
            assert_eq!(option.target_addrs, addrs, "{mode}");
            assert_eq!(option.encrypted_tunnel, encrypted, "{mode}");
            assert_eq!(option.recommended, mode == "auto");
        }
        for (caller, compatible) in [
            ("192.168.1.52", true),
            ("192.168.0.52", false),
            ("198.18.0.1", true),
        ] {
            body["caller_lan_ips"] = json!([caller]);
            let (status, result): (_, BridgePreflightResponse) = request_with_token(
                fixture.addr,
                "POST",
                path,
                &serde_json::to_vec(&body)?,
                Some(&fixture.caller_token),
            )
            .await?;
            assert_eq!(status, 200);
            let lan = result
                .options
                .iter()
                .find(|option| option.mode == "lan_direct")
                .unwrap();
            assert_eq!(lan.available, compatible, "{caller}");
            if !compatible {
                assert_eq!(lan.reason.as_deref(), Some("双方不在同一局域网网段"));
                assert!(result
                    .options
                    .iter()
                    .any(|option| option.mode == "server_relay" && option.available));
            }
        }
        body["to_device_id"] = json!("999999999");
        let (status, missing): (_, BridgePreflightResponse) = request_with_token(
            fixture.addr,
            "POST",
            path,
            &serde_json::to_vec(&body)?,
            Some(&fixture.caller_token),
        )
        .await?;
        assert_eq!(status, 200);
        assert!(!missing.target_online && missing.target_device.is_none());
        assert!(missing
            .options
            .iter()
            .all(|option| !option.available && option.reason.is_some()));
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn easytier_invites_wake_the_bound_device_and_are_consumed_once() -> Result<()> {
    timeout(TEST_TIMEOUT, async {
        let fixture = BridgeFixture::start(Some(BOOTSTRAP)).await?;
        fixture.publish().await?;
        let path = "/api/v1/bridge/easytier";
        let pending = "/api/v1/bridge/easytier/pending/518204901";
        let body = serde_json::to_vec(
            &json!({"from_device_id": BRIDGE_CLIENT, "to_device_id": BRIDGE_HOST}),
        )?;
        for (token, expected) in [
            (None, 401),
            (Some(BRIDGE_API), 401),
            (Some(fixture.caller_token.as_str()), 403),
        ] {
            assert_eq!(
                request_with_token::<Value>(fixture.addr, "GET", pending, &[], token)
                    .await?
                    .0,
                expected
            );
        }
        let addr = fixture.addr;
        let token = fixture.device_token.clone();
        let poll = tokio::spawn(async move {
            request_with_token::<Vec<EphemeralMeshInvite>>(
                addr,
                "GET",
                &format!("{pending}?wait_ms=2000"),
                &[],
                Some(&token),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!poll.is_finished());
        let started = Instant::now();
        let (status, invite): (_, EphemeralMeshInvite) =
            request_with_token(addr, "POST", path, &body, Some(&fixture.caller_token)).await?;
        assert_eq!(status, 200);
        let (status, invites) = timeout(Duration::from_millis(500), poll).await???;
        assert_eq!(status, 200);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(invites.len(), 1);
        assert_eq!(invites[0].invite_id, invite.invite_id);
        assert_eq!(invites[0].network_secret, invite.network_secret);
        assert_eq!(invite.from_device_id, BRIDGE_CLIENT);
        assert_eq!(invite.bootstrap_peer, BOOTSTRAP);
        assert_eq!(invite.target_quic_port, 14435);
        assert!(invite.network_name.starts_with("miryn-b-") && invite.network_name.len() == 16);
        assert_eq!(invite.network_secret.len(), 24);
        assert!(invite
            .network_secret
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit()));
        let prefix = invite
            .host_virtual_ip
            .strip_suffix(".1")
            .context("invalid host IP")?;
        assert!(prefix.starts_with("10.199."));
        assert_eq!(invite.client_virtual_ip, format!("{prefix}.2"));
        assert!(invite.expires_at > Utc::now());
        let (_, empty): (_, Vec<EphemeralMeshInvite>) =
            request_with_token(addr, "GET", pending, &[], Some(&fixture.device_token)).await?;
        assert!(empty.is_empty());

        let (_, next): (_, EphemeralMeshInvite) =
            request_with_token(addr, "POST", path, &body, Some(&fixture.caller_token)).await?;
        assert_ne!(next.network_name, invite.network_name);
        assert_ne!(next.host_virtual_ip, invite.host_virtual_ip);
        let no_bootstrap = BridgeFixture::start(None).await?;
        let (status, error): (_, Value) = request_with_token(
            no_bootstrap.addr,
            "POST",
            path,
            &body,
            Some(&no_bootstrap.caller_token),
        )
        .await?;
        assert_eq!(status, 409);
        assert!(error["error"]
            .as_str()
            .unwrap_or_default()
            .contains("MIRYN_EASYTIER_PEER"));
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn authenticates_control_plane_and_wakes_pending_relay() -> Result<()> {
    const TOKEN: &str = "integration-api-token";
    const TARGET: &str = "842910335";
    const SOURCE: &str = "842910336";
    timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let signer = AuthSigner::new(b"auth-integration-secret");
        let state = AppState {
            config: ServerConfig {
                http_bind: addr,
                quic_bind: "127.0.0.1:0".parse()?,
                db_url: "sqlite::memory:".into(),
                secret: "auth-integration-secret".into(),
                api_token: Some(TOKEN.into()),
                node_name: "authenticated-node".into(),
                public_quic_addr: "127.0.0.1:8788".into(),
                control_url: format!("http://{addr}"),
                easytier_peer: None,
            },
            db: Database::connect_in_memory().await?,
            signer: signer.clone(),
            active_relays: Default::default(),
            started_at: Instant::now(),
            pending_relays: Default::default(),
            relay_notifiers: Default::default(),
            cert_fingerprints: Default::default(),
            bridge: Default::default(),
        };
        let notifiers = state.relay_notifiers.clone();
        let relay = QuicRelayServer::bind(state.config.quic_bind, signer.clone())?;
        let router = miryn_server::http_api::build_router_with_relay(state, relay);
        let http = tokio::spawn(async move { axum::serve(listener, router).await });
        let _stop = AbortOnDrop(http.abort_handle());
        let path = "/api/v1/devices";
        assert_eq!(request::<Value>(addr, "GET", path, &[]).await?.0, 401);
        let relay_token = signer.issue_token("session", "relay", TimeDelta::minutes(1));
        let expired_token = signer.issue_token(TARGET, "device", TimeDelta::seconds(-60));
        for invalid in ["wrong", &relay_token, &expired_token] {
            assert_eq!(
                request_with_token::<Value>(addr, "GET", path, &[], Some(invalid))
                    .await?
                    .0,
                401
            );
        }
        assert_eq!(
            request_with_token::<Vec<DeviceRecord>>(addr, "GET", path, &[], Some(TOKEN))
                .await?
                .0,
            200
        );
        assert_eq!(get::<Value>(addr, "/health").await?["ok"], true);
        assert_eq!(get::<Value>(addr, "/ready").await?["ok"], true);
        let stats = "/api/v1/relay/stats";
        assert_eq!(request::<Value>(addr, "GET", stats, &[]).await?.0, 401);
        let (status, payload) =
            request_with_token::<Value>(addr, "GET", stats, &[], Some(TOKEN)).await?;
        assert_eq!(status, 200);
        assert_eq!(payload, json!({"active_relays": 0, "forwarded_bytes": 0}));

        let registration = RegisterDeviceRequest {
            device_id: Some("842-910-335".into()),
            name: "Target".into(),
            platform: PlatformKind::LinuxX11,
            os_detail: "Xorg".into(),
            lan_ips: vec![],
            mesh_ips: vec![],
            mac_address: None,
            quic_port: 9000,
            ssh_enabled: true,
            vdd_supported: false,
            access_key_hash: None,
        };
        let (status, response) = request_with_token::<Value>(
            addr,
            "POST",
            "/api/v1/devices/register",
            &serde_json::to_vec(&registration)?,
            Some(TOKEN),
        )
        .await?;
        assert_eq!(status, 200, "{response}");
        let registered: RegisterDeviceResponse = serde_json::from_value(response)?;
        let device_token = &registered.session_token;
        assert_eq!(
            request_with_token::<Vec<DeviceRecord>>(addr, "GET", path, &[], Some(device_token))
                .await?
                .0,
            200
        );
        let cert = "/api/v1/devices/842-910-335/cert";
        assert_eq!(
            request_with_token::<Value>(addr, "GET", cert, &[], Some(TOKEN))
                .await?
                .0,
            404
        );
        let invalid_pin = br#"{"cert_sha256":"short"}"#;
        assert_eq!(
            request_with_token::<Value>(addr, "POST", cert, invalid_pin, Some(TOKEN))
                .await?
                .0,
            400
        );
        let fingerprint = "AB".repeat(32);
        let body = serde_json::to_vec(&json!({"cert_sha256": fingerprint}))?;
        let other = format!("/api/v1/devices/{SOURCE}/cert");
        assert_eq!(
            request_with_token::<Value>(addr, "POST", &other, &body, Some(device_token))
                .await?
                .0,
            403
        );
        assert_eq!(
            request_with_token::<Value>(addr, "POST", cert, &body, Some(device_token))
                .await?
                .0,
            200
        );
        let (status, value) = request_with_token::<Value>(
            addr,
            "GET",
            &format!("/api/v1/devices/{TARGET}/cert"),
            &[],
            Some(TOKEN),
        )
        .await?;
        assert_eq!(status, 200);
        assert_eq!(
            value,
            json!({"device_id": TARGET, "cert_sha256": fingerprint.to_ascii_lowercase()})
        );

        let pending = tokio::spawn({
            let token = device_token.clone();
            async move {
                let path = format!("/api/v1/signaling/pending/{TARGET}?wait_ms=5000");
                let (status, tickets) =
                    request_with_token::<Vec<RelayTicket>>(addr, "GET", &path, &[], Some(&token))
                        .await?;
                assert_eq!(status, 200);
                Ok::<_, anyhow::Error>((Instant::now(), tickets))
            }
        });
        while !notifiers.lock().await.contains_key(TARGET) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let body = serde_json::to_vec(&PunchSignalRequest {
            from_device_id: SOURCE.into(),
            to_device_id: TARGET.into(),
            candidates: vec![],
        })?;
        let started = Instant::now();
        let (status, signal) = request_with_token::<PunchSignalResponse>(
            addr,
            "POST",
            "/api/v1/signaling/punch",
            &body,
            Some(TOKEN),
        )
        .await?;
        assert_eq!(status, 200);
        let (woke_at, tickets) = pending.await??;
        let elapsed = woke_at - started;
        eprintln!("loopback punch to pending response: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(500),
            "pending relay woke after {elapsed:?}"
        );
        assert_eq!(tickets.len(), 1);
        assert_eq!(tickets[0].session_id, signal.session_id);
        let path = format!("/api/v1/signaling/pending/{TARGET}?wait_ms=20");
        let started = Instant::now();
        let (status, tickets) =
            request_with_token::<Vec<RelayTicket>>(addr, "GET", &path, &[], Some(device_token))
                .await?;
        assert_eq!(status, 200);
        assert!(tickets.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(20));
        Ok(())
    })
    .await
    .context("authenticated HTTP integration test timed out")?
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
async fn http_api_full_flow() -> Result<()> {
    timeout(TEST_TIMEOUT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let config = ServerConfig {
            http_bind: addr,
            quic_bind: "127.0.0.1:0".parse()?,
            db_url: "sqlite::memory:".into(),
            secret: "http-integration-secret".into(),
            api_token: None,
            node_name: "integration-node".into(),
            public_quic_addr: "127.0.0.1:8788".into(),
            control_url: format!("http://{addr}"),
            easytier_peer: Some("udp://127.0.0.1:11010".into()),
        };
        let db = Database::connect_in_memory().await?;
        let signer = AuthSigner::new(config.secret.as_bytes());
        let router = build_router(AppState {
            config: config.clone(),
            db: db.clone(),
            signer: signer.clone(),
            active_relays: Arc::new(AtomicUsize::new(0)),
            started_at: Instant::now(),
            pending_relays: Default::default(),
            relay_notifiers: Default::default(),
            cert_fingerprints: Default::default(),
            bridge: Default::default(),
        });
        let (shutdown, stopping) = oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = stopping.await;
            })
            .await
        });

        assert_eq!(get::<Value>(addr, "/ready").await?, json!({"ok": true}));
        let health: Value = get(addr, "/health").await?;
        assert_eq!(health, json!({"ok": true, "node_name": config.node_name}));

        let mut registration = RegisterDeviceRequest {
            device_id: Some("842 910 335".into()),
            name: "Target".into(),
            platform: PlatformKind::LinuxWayland,
            os_detail: "Linux".into(),
            lan_ips: vec!["192.168.1.8".into()],
            mesh_ips: vec![],
            mac_address: Some("02:00:00:00:00:08".into()),
            quic_port: 9000,
            ssh_enabled: true,
            vdd_supported: false,
            access_key_hash: Some("test-access-key-hash".into()),
        };
        let target: RegisterDeviceResponse =
            post(addr, "/api/v1/devices/register", &registration).await?;
        assert_eq!(target.device.device_id, "842910335");
        assert_eq!(target.device.status, DeviceStatus::Online);
        assert_eq!(target.relay_quic_addr, config.public_quic_addr);
        let claims = signer.verify_token(&target.session_token)?;
        assert_eq!(claims.subject, target.device.device_id);
        assert_eq!(claims.scope, "device");
        assert_eq!(claims.expires_at - claims.issued_at, 24 * 60 * 60);

        registration.device_id = None;
        registration.name = "Source".into();
        let source: RegisterDeviceResponse =
            post(addr, "/api/v1/devices/register", &registration).await?;
        let source_id = source.device.device_id;
        assert_eq!(source_id.len(), 9);
        assert!(source_id.bytes().all(|byte| byte.is_ascii_digit()));
        assert_ne!(source_id, target.device.device_id);

        let heartbeat = HeartbeatRequest {
            device_id: "842-910-335".into(),
            lan_ips: vec!["192.168.1.9".into()],
            mesh_ips: vec!["10.20.30.9".into()],
            public_addr: Some("[2001:db8::8]:51234".into()),
            quic_port: 9001,
            link_quality: Some(LinkQuality::MeshP2P {
                provider: MeshKind::EasyTier,
                rtt_ms: 11,
            }),
        };
        let response: HeartbeatResponse =
            post(addr, "/api/v1/devices/heartbeat", &heartbeat).await?;
        assert!(response.ok);
        assert_eq!(response.observed_addr.as_deref(), Some("127.0.0.1:9001"));

        let devices: Vec<DeviceRecord> = get(addr, "/api/v1/devices").await?;
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().any(|device| device.device_id == source_id));
        let device: DeviceRecord = get(addr, "/api/v1/devices/842%20910%20335").await?;
        assert_eq!(device.lan_ips, heartbeat.lan_ips);
        assert_eq!(device.mesh_ips, heartbeat.mesh_ips);
        assert_eq!(device.public_addr, heartbeat.public_addr);
        assert_eq!(device.quic_port, heartbeat.quic_port);
        assert_eq!(device.link_quality, heartbeat.link_quality);
        assert_eq!(device.last_seen_at, response.server_time);
        let (status, error): (_, Value) =
            request(addr, "GET", "/api/v1/devices/missing", &[]).await?;
        assert_eq!(status, 404);
        assert_eq!(error, json!({"error": "device not found"}));

        let punch: PunchSignalResponse = post(
            addr,
            "/api/v1/signaling/punch",
            &PunchSignalRequest {
                from_device_id: source_id,
                to_device_id: "842 910 335".into(),
                candidates: vec![],
            },
        )
        .await?;
        assert!(punch.target_online);
        assert_eq!(
            punch.target_candidates,
            vec![
                EndpointCandidate {
                    addr: "192.168.1.9".into(),
                    port: 9001,
                    kind: CandidateKind::Lan
                },
                EndpointCandidate {
                    addr: "10.20.30.9".into(),
                    port: 9001,
                    kind: CandidateKind::Mesh(MeshKind::EasyTier)
                },
                EndpointCandidate {
                    addr: "2001:db8::8".into(),
                    port: 51234,
                    kind: CandidateKind::PublicReflexive
                },
            ]
        );
        let ticket = punch.relay_ticket.context("missing relay ticket")?;
        assert_eq!(ticket.session_id, punch.session_id);
        assert_eq!(ticket.relay_addr, config.public_quic_addr);
        let claims = signer.verify_token(&ticket.token)?;
        assert_eq!(claims.subject, ticket.session_id);
        assert_eq!(claims.scope, "relay");
        assert_eq!(claims.expires_at - claims.issued_at, 600);
        assert!((ticket.expires_at.timestamp() - claims.expires_at).abs() <= 1);
        let pending: Vec<RelayTicket> =
            get(addr, "/api/v1/signaling/pending/842%20910%20335").await?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].session_id, ticket.session_id);
        assert_eq!(pending[0].token, ticket.token);
        let pending: Vec<RelayTicket> = get(addr, "/api/v1/signaling/pending/842910335").await?;
        assert!(pending.is_empty());

        let node: ServerNodeInfo = get(addr, "/api/v1/node").await?;
        assert_eq!(node.node_name, config.node_name);
        assert_eq!(node.control_url, config.control_url);
        assert_eq!(node.quic_relay_addr, config.public_quic_addr);
        assert_eq!(node.easytier_peer_url, config.easytier_peer);
        assert_eq!(node.online_devices, 2);
        assert_eq!(node.active_relays, 0);

        let heartbeat = HeartbeatRequest {
            device_id: device.device_id,
            ..heartbeat
        };
        assert!(
            db.update_heartbeat(&heartbeat, Utc::now() - TimeDelta::minutes(5))
                .await?
        );
        assert_eq!(db.mark_stale_devices_offline(60).await?, 1);
        let node: ServerNodeInfo = get(addr, "/api/v1/node").await?;
        assert_eq!(node.online_devices, 1);
        let response: HeartbeatResponse =
            post(addr, "/api/v1/devices/heartbeat", &heartbeat).await?;
        assert!(response.ok);
        let node: ServerNodeInfo = get(addr, "/api/v1/node").await?;
        assert_eq!(node.online_devices, 2);

        shutdown.send(()).expect("HTTP server stopped unexpectedly");
        server.await??;
        Ok(())
    })
    .await
    .context("HTTP integration test timed out")?
}

#[tokio::test]
async fn quic_relay_loopback() -> Result<()> {
    timeout(TEST_TIMEOUT, async {
        let signer = AuthSigner::new(b"quic-integration-secret".as_slice());
        let relay = QuicRelayServer::bind("127.0.0.1:0".parse()?, signer.clone())?;
        let addr = relay.local_addr()?;
        let running = relay.clone();
        let server = tokio::spawn(async move { running.run().await });
        let host_endpoint = build_insecure_quic_client()?;
        let client_endpoint = build_insecure_quic_client()?;
        let session_id = uuid::Uuid::new_v4().to_string();
        let token = signer.issue_token(&session_id, "relay", TimeDelta::minutes(10));
        let host_request = RelayConnectRequest {
            session_id: session_id.clone(),
            token: token.clone(),
            device_id: "842910335".into(),
            role: RelayRole::Host,
        };
        let client_request = RelayConnectRequest {
            session_id,
            token,
            device_id: "187601284".into(),
            role: RelayRole::Client,
        };

        let invalid = RelayConnectRequest {
            token: signer.issue_token("different-session", "relay", TimeDelta::minutes(10)),
            ..client_request.clone()
        };
        let (_, _, rejected) = relay_connect(&client_endpoint, addr, &invalid).await?;
        assert!(!rejected.accepted);

        let (host, (mut host_send, mut host_recv), response) =
            relay_connect(&host_endpoint, addr, &host_request).await?;
        assert!(response.accepted);
        assert!(!response.peer_connected);
        assert_eq!(relay.active_relays(), 0);
        host_send.write_all(b"host before pairing").await?;

        let (_, _, duplicate) = relay_connect(&client_endpoint, addr, &host_request).await?;
        assert!(!duplicate.accepted);
        let (client, (mut client_send, mut client_recv), response) =
            relay_connect(&client_endpoint, addr, &client_request).await?;
        assert!(response.accepted);
        assert!(response.peer_connected);
        assert_eq!(relay.active_relays(), 1);

        host_send.finish()?;
        assert_eq!(client_recv.read_to_end(64).await?, b"host before pairing");
        client_send.write_all(b"client reply").await?;
        client_send.finish()?;
        assert_eq!(host_recv.read_to_end(64).await?, b"client reply");

        tokio::try_join!(
            assert_stream_round_trip(&host, &client, b"host stream"),
            assert_stream_round_trip(&client, &host, b"client stream"),
        )?;

        host.send_datagram(bytes::Bytes::from_static(b"host datagram"))?;
        client.send_datagram(bytes::Bytes::from_static(b"client datagram"))?;
        assert_eq!(client.read_datagram().await?.as_ref(), b"host datagram");
        assert_eq!(host.read_datagram().await?.as_ref(), b"client datagram");

        let expected = b"host before pairing".len()
            + b"client reply".len()
            + 2 * (b"host stream".len() + b"client stream".len())
            + b"host datagram".len()
            + b"client datagram".len();
        assert_eq!(relay.forwarded_bytes(), expected as u64);
        client.close(0u32.into(), b"test complete");
        host.closed().await;
        assert_eq!(relay.active_relays(), 0);
        relay.close();
        server.await??;
        Ok(())
    })
    .await
    .context("QUIC integration test timed out")?
}

async fn relay_connect(
    endpoint: &Endpoint,
    addr: SocketAddr,
    hello: &RelayConnectRequest,
) -> Result<(Connection, (SendStream, RecvStream), RelayConnectResponse)> {
    let connection = endpoint.connect(addr, "miryn.local")?.await?;
    let (mut send, mut recv) = connection.open_bi().await?;
    write_frame(&mut send, hello).await?;
    let response = read_frame(&mut recv).await?;
    Ok((connection, (send, recv), response))
}

async fn assert_stream_round_trip(
    source: &Connection,
    destination: &Connection,
    payload: &[u8],
) -> Result<()> {
    let (mut send, mut recv) = source.open_bi().await?;
    send.write_all(payload).await?;
    send.finish()?;
    let (mut reply, mut incoming) = destination.accept_bi().await?;
    assert_eq!(incoming.read_to_end(64).await?, payload);
    reply.write_all(payload).await?;
    reply.finish()?;
    assert_eq!(recv.read_to_end(64).await?, payload);
    Ok(())
}

async fn get<T: DeserializeOwned>(addr: SocketAddr, path: &str) -> Result<T> {
    let (status, response) = request(addr, "GET", path, &[]).await?;
    assert_eq!(status, 200, "GET {path}");
    Ok(response)
}

async fn post<T: DeserializeOwned>(
    addr: SocketAddr,
    path: &str,
    body: &impl Serialize,
) -> Result<T> {
    let (status, response) = request(addr, "POST", path, &serde_json::to_vec(body)?).await?;
    assert_eq!(status, 200, "POST {path}");
    Ok(response)
}

async fn request<T: DeserializeOwned>(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, T)> {
    request_with_token(addr, method, path, body, None).await
}

async fn request_with_token<T: DeserializeOwned>(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
    token: Option<&str>,
) -> Result<(u16, T)> {
    let mut stream = TcpStream::connect(addr).await?;
    let authorization = token.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    let headers = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{authorization}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes()).await?;
    stream.write_all(body).await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let response = std::str::from_utf8(&response)?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .context("malformed HTTP response")?;
    let status = headers
        .split_whitespace()
        .nth(1)
        .context("missing status code")?
        .parse()?;
    let decoded = serde_json::from_str(if body.is_empty() { "null" } else { body })
        .with_context(|| format!("{method} {path} returned {status}: {body}"))?;
    Ok((status, decoded))
}

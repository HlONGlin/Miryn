use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use miryn_host::{
    auth::AuthPolicy,
    config::{CaptureConfig, HostConfig},
    connection::{
        connect_direct, connect_direct_serverless, connect_remote_with_token,
        connect_via_public_room_pinned, connect_with_bridge, parse_target_code, probe_direct_peer,
        BridgeConnectParams, BridgeMode, ClientAuthCredential, RemoteConnection, Route,
    },
    easytier_bridge::{PublicEasyTierRoomGuard, PublicRoomSpec},
    file::{download_remote_file, list_remote_files, send_file, send_file_from_path, FileReceipt},
    protocol::{
        AudioPacket, ClientDesktopMsg, DesktopFrame, DesktopOptions, FramePixels, HostDesktopMsg,
        QuicIo, TunnelOpenRequest, TunnelOpenResponse, RELAY_FEEDBACK_V1, STREAM_TAG_AUDIO, STREAM_TAG_DESKTOP,
        STREAM_TAG_FILE, STREAM_TAG_FILE_DOWNLOAD, STREAM_TAG_FILE_LIST, STREAM_TAG_MIC,
        STREAM_TAG_SSH, STREAM_TAG_TUNNEL,
    },
    session::Host,
};
use miryn_proto::{read_frame, write_frame, AuthSigner, DeviceRecord, FileTransferMessage};
use miryn_server::{
    config::ServerConfig,
    db::Database,
    http_api::{build_router, AppState},
    quic_relay::QuicRelayServer,
};
use miryn_ssh::SshClientTunnel;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout},
};
use uuid::Uuid;

const HOST_ID: &str = "842910335";
const CLIENT_ID: &str = "842910336";
const KEY: &str = "fixture-key-for-loopback-test";
const TOKEN: &str = "fixture-control-plane-token";

struct Fixture {
    base: String,
    host: Host,
    relay: QuicRelayServer,
    workers: Vec<JoinHandle<()>>,
    files: PathBuf,
    pin: [u8; 32],
}

impl Fixture {
    async fn launch(route: Route) -> Result<Self> {
        Self::launch_with(
            route,
            None,
            AuthPolicy {
                fixed_password: Some(KEY.into()),
                approval_handler: None,
            },
        )
        .await
    }

    async fn launch_with(
        route: Route,
        easytier_peer: Option<String>,
        auth: AuthPolicy,
    ) -> Result<Self> {
        let lan_ips = if route == Route::Direct {
            vec!["127.0.0.1".into()]
        } else {
            vec![]
        };
        Self::launch_with_lan(lan_ips, easytier_peer, auth).await
    }

    async fn launch_with_lan(
        lan_ips: Vec<String>,
        easytier_peer: Option<String>,
        auth: AuthPolicy,
    ) -> Result<Self> {
        Self::launch_with_capture(lan_ips, easytier_peer, auth, CaptureConfig {
            mock: true,
            width: 64,
            height: 48,
            fps: 10,
            ..CaptureConfig::default()
        }).await
    }

    async fn launch_with_capture(
        lan_ips: Vec<String>,
        easytier_peer: Option<String>,
        auth: AuthPolicy,
        capture: CaptureConfig,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let http_bind = listener.local_addr()?;
        let base = format!("http://{http_bind}");
        let signer = AuthSigner::new(b"test-relay-signer".as_slice());
        let relay = QuicRelayServer::bind("127.0.0.1:0".parse()?, signer.clone())?;
        let files = std::env::temp_dir().join(format!("miryn-host-test-{}", Uuid::new_v4()));
        let router = build_router(AppState {
            config: ServerConfig {
                http_bind,
                quic_bind: relay.local_addr()?,
                db_url: "sqlite::memory:".into(),
                secret: "test-relay-signer".into(),
                api_token: Some(TOKEN.into()),
                node_name: "test".into(),
                public_quic_addr: relay.local_addr()?.to_string(),
                control_url: base.clone(),
                easytier_peer,
            },
            db: Database::connect_in_memory().await?,
            signer,
            active_relays: relay.active_relays_counter(),
            started_at: Instant::now(),
            pending_relays: Arc::default(),
            relay_notifiers: Arc::default(),
            cert_fingerprints: Arc::default(),
            bridge: Default::default(),
        });
        let host = Host::bind_with_auth(
            HostConfig {
                server_url: base.clone(),
                api_token: Some(TOKEN.into()),
                bind: "127.0.0.1:0".parse()?,
                device_id: HOST_ID.into(),
                name: "Integration desktop".into(),
                access_key: auth.fixed_password.clone().unwrap_or_default(),
                recv_dir: files.join("shared"),
                lan_ips,
                capture,
            },
            auth,
        )?;
        let h = host.clone();
        let r = relay.clone();
        let workers = vec![
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
            tokio::spawn(async move { r.run().await.unwrap() }),
            tokio::spawn(async move { h.run().await.unwrap() }),
        ];
        let mut fixture = Self {
            base,
            host,
            relay,
            workers,
            files,
            pin: [0; 32],
        };
        let http = reqwest::Client::new();
        let pin = loop {
            let response = http
                .get(format!("{}/api/v1/devices/{HOST_ID}/cert", fixture.base))
                .bearer_auth(TOKEN)
                .send()
                .await?;
            if response.status().is_success() {
                let pin: serde_json::Value = response.json().await?;
                assert_eq!(pin["device_id"], HOST_ID);
                break pin["cert_sha256"]
                    .as_str()
                    .context("fingerprint missing")?
                    .to_owned();
            }
            sleep(Duration::from_millis(20)).await;
        };
        hex::decode_to_slice(pin, &mut fixture.pin)?;
        let device: DeviceRecord = http
            .get(format!("{}/api/v1/devices/{HOST_ID}", fixture.base))
            .bearer_auth(TOKEN)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(device.quic_port, fixture.host.local_addr()?.port());
        Ok(fixture)
    }

    async fn connect(&self) -> Result<RemoteConnection> {
        connect_remote_with_token(
            &reqwest::Client::new(),
            &self.base,
            CLIENT_ID,
            HOST_ID,
            KEY,
            Some(TOKEN),
        )
        .await
    }

    async fn bridge(
        &self,
        mode: BridgeMode,
        auth: ClientAuthCredential,
    ) -> Result<RemoteConnection> {
        connect_with_bridge(BridgeConnectParams {
            http: &reqwest::Client::new(),
            server_url: &self.base,
            client_id: CLIENT_ID,
            target_code: HOST_ID,
            api_token: Some(TOKEN),
            mode,
            auth,
            target_addrs: Vec::new(),
        })
        .await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_stalled_receiver_releases_desktop_for_reconnect() -> Result<()> {
    let fixture = Fixture::launch(Route::Relay).await?;
    let conn = fixture.bridge(BridgeMode::ServerRelay, password(KEY)).await?;
    let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 10).await?;
    write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444: false, vdd: false }).await?;
    write_frame(&mut send, &ClientDesktopMsg::Ping { seq: RELAY_FEEDBACK_V1, sent_ms: 0 }).await?;
    let start = Instant::now();
    timeout(Duration::from_secs(15), async {
        let mut negotiated = false;
        let mut frames = 0;
        loop {
            match read_frame::<_, HostDesktopMsg>(&mut recv).await {
                Ok(HostDesktopMsg::Status(_)) => negotiated = true,
                Ok(HostDesktopMsg::Frame(_)) => frames += 1,
                Ok(HostDesktopMsg::Error(e)) => anyhow::bail!("{e}"),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(negotiated && frames > 0);
        assert!(start.elapsed() >= Duration::from_secs(9));
        // No FrameAck was sent. The old stream must release the single desktop permit.
        desktop(&conn).await
    }).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_feedback_limits_backlog_without_blocking_input() -> Result<()> {
    for tcp in [false, true] {
        timeout(Duration::from_secs(15), async {
            let fixture = Fixture::launch(Route::Relay).await?;
            let conn = if tcp {
                miryn_host::connection::connect_via_tcp_relay(
                    &reqwest::Client::new(), &fixture.base, CLIENT_ID, HOST_ID, KEY, Some(TOKEN),
                ).await?
            } else {
                fixture.bridge(BridgeMode::ServerRelay, password(KEY)).await?
            };
            let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 10).await?;
            write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444: false, vdd: false }).await?;
            write_frame(&mut send, &ClientDesktopMsg::Ping { seq: RELAY_FEEDBACK_V1, sent_ms: 0 }).await?;
            let mut id = 0;
            let mut negotiated = false;
            while id == 0 || !negotiated {
                match read_frame(&mut recv).await? {
                    HostDesktopMsg::Frame(frame) => id = frame.frame_id,
                    HostDesktopMsg::Status(_) => negotiated = true,
                    HostDesktopMsg::Error(e) => anyhow::bail!("{e}"),
                    _ => {}
                }
            }
            // Model a reader limited to 128 KiB/s with 120 ms additional ACK delay.
            for _ in 0..3 {
                sleep(Duration::from_millis(120)).await;
                write_frame(&mut send, &ClientDesktopMsg::FrameAck(id)).await?;
                let len = recv.read_u32().await? as usize;
                assert!(len <= miryn_proto::stream::MAX_FRAME_SIZE);
                let mut buf = vec![0; len];
                for chunk in buf.chunks_mut(4096) {
                    recv.read_exact(chunk).await?;
                    sleep(Duration::from_millis(32)).await;
                }
                let HostDesktopMsg::Frame(frame) = bincode::deserialize(&buf)? else {
                    anyhow::bail!("expected frame");
                };
                assert!(frame.frame_id > id);
                id = frame.frame_id;
            }
            // Stop draining video. Control and ordered key/button transitions must still work.
            sleep(Duration::from_millis(700)).await;
            for pressed in [true, false] {
                for event in [
                    miryn_proto::InputEvent::Key {
                        code: "KeyA".into(), pressed, ctrl: false, alt: false, shift: false, meta: false,
                    },
                    miryn_proto::InputEvent::MouseButton { button: miryn_proto::MouseButton::Left, pressed },
                ] {
                    write_frame(&mut send, &ClientDesktopMsg::Input(event)).await?;
                }
            }
            write_frame(&mut send, &ClientDesktopMsg::SetViewOnly(true)).await?;
            write_frame(&mut send, &ClientDesktopMsg::Input(miryn_proto::InputEvent::MouseWheel { dx: 0, dy: 1 })).await?;
            write_frame(&mut send, &ClientDesktopMsg::Ping { seq: 42, sent_ms: 124 }).await?;
            assert!(matches!(read_frame(&mut recv).await?, HostDesktopMsg::Pong { seq: 42, .. }));
            let HostDesktopMsg::Status(stats) = read_frame(&mut recv).await? else {
                anyhow::bail!("missing input receipt");
            };
            assert!(stats.view_only);
            assert_eq!((stats.received, stats.injected, stats.blocked, stats.failed), (5, 4, 1, 0));
            write_frame(&mut send, &ClientDesktopMsg::FrameAck(id)).await?;
            let HostDesktopMsg::Frame(frame) = read_frame(&mut recv).await? else {
                anyhow::bail!("missing resumed frame");
            };
            assert!(frame.frame_id > id);
            write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
            Ok::<_, anyhow::Error>(())
        }).await??;
    }
    Ok(())
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses the unlocked Windows desktop in memory through a local QUIC relay"]
async fn windows_relay_feedback_video_recovery() -> Result<()> {
    miryn_media::input::enable_dpi_awareness();
    anyhow::ensure!(!miryn_media::desktop_state::is_desktop_locked(), "unlock Windows first");
    let fixture = Fixture::launch_with_capture(
        vec![], None, AuthPolicy { fixed_password: Some(KEY.into()), approval_handler: None },
        CaptureConfig::default(),
    ).await?;
    fixture.host.set_capabilities(miryn_host::config::HostCapabilities {
        clipboard: false, ..Default::default()
    }).await;
    let conn = fixture.bridge(BridgeMode::ServerRelay, password(KEY)).await?;
    assert_eq!(conn.route, Route::Relay);
    let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 10).await?;
    write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444: true, vdd: false }).await?;
    write_frame(&mut send, &ClientDesktopMsg::Ping { seq: RELAY_FEEDBACK_V1, sent_ms: 0 }).await?;
    let mut negotiated = false;
    let mut last_id = 0;
    for phase in 0..8 {
        let privacy = phase == 2 || phase == 5;
        if phase == 1 || phase == 7 {
            let (width, height) = if phase == 1 { (1600u64, 900u64) } else { (1280, 720) };
            write_frame(&mut send, &ClientDesktopMsg::Ping {
                seq: miryn_host::protocol::VIEWPORT_V1, sent_ms: (width << 32) | height,
            }).await?;
        }
        if matches!(phase, 1 | 4 | 7) {
            write_frame(&mut send, &ClientDesktopMsg::SetCodecPreference {
                prefer_h264: phase != 4, target_fps: if phase == 4 { 15 } else { 120 },
            }).await?;
        }
        if matches!(phase, 2 | 3 | 5 | 6) {
            write_frame(&mut send, &ClientDesktopMsg::SetOptions(DesktopOptions {
                sharp_444: true, vdd: false, privacy_curtain: privacy,
            })).await?;
        }
        write_frame(&mut send, &ClientDesktopMsg::RequestKeyframe).await?;
        let start = Instant::now();
        timeout(Duration::from_secs(8), async {
            let mut count = 0;
            loop {
                match read_frame::<_, HostDesktopMsg>(&mut recv).await? {
                    HostDesktopMsg::Status(_) => {
                        negotiated = true;
                        if last_id != 0 {
                            write_frame(&mut send, &ClientDesktopMsg::FrameAck(last_id)).await?;
                        }
                    }
                    HostDesktopMsg::Frame(frame) => {
                        assert!(frame.frame_id > last_id);
                        last_id = frame.frame_id;
                        if negotiated {
                            sleep(Duration::from_millis(90)).await;
                            write_frame(&mut send, &ClientDesktopMsg::FrameAck(last_id)).await?;
                        }
                        if frame.options.privacy_curtain != privacy { continue; }
                        assert!(frame.width <= 1920 && frame.height <= 1080);
                        let kind = match frame.pixels {
                            FramePixels::Black if privacy => "privacy",
                            FramePixels::Black => continue,
                            FramePixels::Jpeg(data) if !privacy => {
                                if matches!(phase, 4 | 6) && (frame.width > 1600 || frame.height > 900) {
                                    continue;
                                }
                                if matches!(phase, 4 | 6) {
                                    let sof = data.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
                                    assert_eq!(data[sof + 11], 0x11, "sharp JPEG must use 4:4:4");
                                }
                                let rgb = image::load_from_memory(&data)?.into_rgb8();
                                anyhow::ensure!(rgb.as_raw().iter().any(|v| *v > 8), "empty JPEG");
                                "JPEG"
                            }
                            FramePixels::H264 { keyframe, data } if !privacy => {
                                if matches!(phase, 4 | 6) { continue; }
                                assert!(!data.is_empty());
                                if phase == 7 && (frame.width > 1280 || frame.height > 720) { continue; }
                                if phase == 3 && count == 0 { assert!(keyframe); }
                                if keyframe { "IDR" } else { "delta" }
                            }
                            _ => anyhow::bail!("unexpected desktop content"),
                        };
                        println!("phase {phase}, frame {last_id}, {kind}, {:?}", start.elapsed());
                        count += 1;
                        if count >= if matches!(phase, 1 | 3 | 6 | 7) { 4 } else { 1 } { break; }
                    }
                    HostDesktopMsg::Error(e) => anyhow::bail!("{e}"),
                    _ => {}
                }
            }
            Ok::<_, anyhow::Error>(())
        }).await??;
    }
    assert!(negotiated);
    write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    Ok(())
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "captures the unlocked Windows desktop in memory and briefly moves the cursor over a loopback QUIC relay"]
async fn windows_desktop_quic_relay_recovers_after_privacy() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::POINT,
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON},
            WindowsAndMessaging::{GetCursorPos, SetCursorPos},
        },
    };
    miryn_media::input::enable_dpi_awareness();
    anyhow::ensure!(!miryn_media::desktop_state::is_desktop_locked(), "unlock Windows first");
    let fixture = Fixture::launch_with_capture(
        vec![],
        None,
        AuthPolicy { fixed_password: Some(KEY.into()), approval_handler: None },
        CaptureConfig::default(),
    ).await?;
    fixture.host.set_capabilities(miryn_host::config::HostCapabilities {
        clipboard: false,
        ..Default::default()
    }).await;
    let connection = fixture.bridge(BridgeMode::ServerRelay, password(KEY)).await?;
    assert_eq!(connection.route, Route::Relay);
    let (mut send, mut recv) = connection.open_stream(STREAM_TAG_DESKTOP, 10).await?;
    write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444: true, vdd: false }).await?;
    for (i, privacy) in [false, true, false].into_iter().enumerate() {
        if i != 0 {
            write_frame(&mut send, &ClientDesktopMsg::SetOptions(DesktopOptions {
                sharp_444: true, vdd: false, privacy_curtain: privacy,
            })).await?;
        }
        let start = Instant::now();
        timeout(Duration::from_secs(8), async {
            loop {
                match read_frame::<_, HostDesktopMsg>(&mut recv).await? {
                    HostDesktopMsg::Displays(displays) => println!("Displays: {displays:?}"),
                    HostDesktopMsg::Error(error) => anyhow::bail!("{error}"),
                    HostDesktopMsg::Frame(frame) if frame.options.privacy_curtain == privacy => {
                        match frame.pixels {
                            FramePixels::Black if privacy => break,
                            FramePixels::Black => continue,
                            FramePixels::Jpeg(bytes) if !privacy => {
                                println!("JPEG {}x{}, {} bytes in {:?}", frame.width, frame.height, bytes.len(), start.elapsed());
                                let rgb = image::load_from_memory(&bytes)?.into_rgb8();
                                anyhow::ensure!(rgb.as_raw().iter().any(|&v| v > 8), "empty desktop");
                                break;
                            }
                            _ => anyhow::bail!("unexpected frame type"),
                        }
                    }
                    _ => {}
                }
            }
            Ok::<_, anyhow::Error>(())
        }).await.context("no usable desktop frame")??;
        // Exercise the input path and lock checks without sending a real scroll or click.
        write_frame(&mut send, &ClientDesktopMsg::Input(miryn_proto::InputEvent::MouseWheel {
            dx: 0, dy: 0,
        })).await?;
    }
    timeout(Duration::from_secs(3), async {
        while fixture.host.input_diagnostics().received_wheels < 3 {
            sleep(Duration::from_millis(20)).await;
        }
    }).await?;
    let stats = fixture.host.input_diagnostics();
    assert_eq!(stats.blocked_privacy, 1);
    assert_eq!(stats.injected_ok, 2);
    let position = || -> Result<POINT> {
        let mut p = POINT::default();
        anyhow::ensure!(unsafe { GetCursorPos(&mut p) } != 0);
        Ok(p)
    };
    let original = position()?;
    anyhow::ensure!([VK_LBUTTON, VK_MBUTTON, VK_RBUTTON].into_iter()
        .all(|vk| unsafe { GetAsyncKeyState(i32::from(vk)) } >= 0), "mouse button held");
    let x = original.x + if original.x > 12 { -8 } else { 8 };
    write_frame(&mut send, &ClientDesktopMsg::Input(miryn_proto::InputEvent::MouseMove {
        x, y: original.y, normalized: false,
    })).await?;
    timeout(Duration::from_secs(3), async {
        while fixture.host.input_diagnostics().injected_ok == stats.injected_ok {
            sleep(Duration::from_millis(10)).await;
        }
    }).await?;
    let after = position()?;
    if (after.x - x).abs() <= 2 && (after.y - original.y).abs() <= 2 {
        anyhow::ensure!(unsafe { SetCursorPos(original.x, original.y) } != 0);
    } else {
        anyhow::bail!("expected ({x}, {}), got ({}, {}): {:?}", original.y, after.x, after.y, fixture.host.input_diagnostics());
    }
    println!("Input diagnostics: {:?}", fixture.host.input_diagnostics());
    write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    Ok(())
}

#[test]
fn parses_local_and_cross_server_target_codes() -> Result<()> {
    for (raw, server) in [
        ("518 204 901", None),
        ("518204901", None),
        ("MRN-518-204-901", None),
        (
            "518204901@8.133.212.142:8787",
            Some("http://8.133.212.142:8787"),
        ),
        (
            "518 204 901@http://8.133.212.142:8787",
            Some("http://8.133.212.142:8787"),
        ),
        (
            "518204901@https://node.example.com/",
            Some("https://node.example.com"),
        ),
        ("518204901@[::1]:8787", Some("http://[::1]:8787")),
    ] {
        let parsed = parse_target_code(raw)?;
        assert_eq!(parsed.device_id, "518204901");
        assert_eq!(parsed.server_url.as_deref(), server);
    }
    for invalid in [
        "51820490",
        "518/204901",
        "518204901@",
        "518204901@ftp://node",
        "518204901@https://name:secret@node",
        "518204901@http://node?token=b",
        "abc518204901",
    ] {
        assert!(parse_target_code(invalid).is_err(), "{invalid}");
    }
    Ok(())
}

#[tokio::test]
async fn bridge_modes_and_qualified_target_use_selected_routes() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let fixture = Fixture::launch(Route::Direct).await?;
        for (mode, expected) in [
            (BridgeMode::Auto, Route::Direct),
            (BridgeMode::LanDirect, Route::Direct),
            (BridgeMode::ServerRelay, Route::Relay),
        ] {
            let connection = fixture.bridge(mode, password(KEY)).await?;
            assert_eq!(connection.route, expected);
            connection.close();
        }
        let target = format!("MRN-842-910-335@{}", fixture.base);
        let connection = connect_with_bridge(BridgeConnectParams {
            http: &reqwest::Client::new(),
            server_url: "http://127.0.0.1:1",
            client_id: CLIENT_ID,
            target_code: &target,
            api_token: Some(TOKEN),
            mode: BridgeMode::Mesh(miryn_proto::MeshKind::Tailscale),
            auth: password(KEY),
            target_addrs: vec!["127.0.0.1".into()],
        })
        .await?;
        assert_eq!(
            connection.route,
            Route::Mesh(miryn_proto::MeshKind::Tailscale)
        );
        connection.close();

        let relay_only = Fixture::launch(Route::Relay).await?;
        assert!(relay_only
            .bridge(BridgeMode::LanDirect, password(KEY))
            .await
            .is_err());
        let connection = relay_only.bridge(BridgeMode::Auto, password(KEY)).await?;
        assert_eq!(connection.route, Route::Relay);
        connection.close();
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn temporary_password_rotation_preserves_fixed_password() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let fixture = Fixture::launch_with(
            Route::Direct,
            None,
            AuthPolicy {
                fixed_password: Some(KEY.into()),
                approval_handler: Some(Arc::new(|_| Box::pin(async { false }))),
            },
        )
        .await?;
        let state = fixture.host.auth_state();
        let old = state.read().await.temp_password.clone();
        assert_eq!(old.len(), 6);
        assert!(old
            .bytes()
            .all(|byte| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&byte)));
        fixture
            .bridge(BridgeMode::LanDirect, password(&old))
            .await?
            .close();
        let new = state.write().await.refresh_temp_password();
        assert_ne!(new, old);
        let rejected = fixture.bridge(BridgeMode::LanDirect, password(&old)).await;
        assert_rejection(rejected, "远端设备访问密钥不匹配");
        let lowercase = format!(" {} ", new.to_ascii_lowercase());
        for access_key in [new.as_str(), lowercase.as_str(), KEY] {
            fixture
                .bridge(BridgeMode::ServerRelay, password(access_key))
                .await?
                .close();
        }
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn auto_starts_relay_before_the_lan_timeout() -> Result<()> {
    let (requests, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let fixture = timeout(
        Duration::from_secs(10),
        Fixture::launch_with_lan(
            vec!["127.0.0.2".into()],
            None,
            AuthPolicy {
                fixed_password: Some(KEY.into()),
                approval_handler: Some(Arc::new(move |request| {
                    let requests = requests.clone();
                    Box::pin(async move { requests.send(request).is_ok() })
                })),
            },
        ),
    )
    .await??;
    // Drop incoming datagrams by leaving the bound socket unread.
    let _unresponsive =
        std::net::UdpSocket::bind(("127.0.0.2", fixture.host.local_addr()?.port()))?;
    let started = Instant::now();
    let connection = timeout(
        Duration::from_millis(1350),
        fixture.bridge(
            BridgeMode::Auto,
            ClientAuthCredential::RequestApproval {
                caller_name: "Controller".into(),
            },
        ),
    )
    .await??;
    assert_eq!(connection.route, Route::Relay);
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert_eq!(seen.try_recv()?.route_label, "公网中继");
    assert!(seen.try_recv().is_err());
    connection.close();
    Ok(())
}

#[tokio::test]
async fn unattended_host_only_accepts_its_fixed_password() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let fixture = Fixture::launch(Route::Direct).await?;
        let addr = fixture.host.local_addr()?;
        let state = fixture.host.auth_state();
        assert!(
            !probe_direct_peer(addr, Some(fixture.pin))
                .await?
                .has_temp_password
        );
        assert!(state.write().await.refresh_temp_password().is_empty());
        // A stale temporary value must remain disabled when a host has no approval UI.
        state.write().await.temp_password = "A7K9P2".into();
        for mode in [BridgeMode::LanDirect, BridgeMode::ServerRelay] {
            assert_rejection(
                fixture.bridge(mode, password("A7K9P2")).await,
                "远端设备访问密钥不匹配",
            );
            fixture.bridge(mode, password(KEY)).await?.close();
        }
        assert_rejection(
            connect_direct_serverless(
                addr,
                Route::Direct,
                CLIENT_ID,
                &password("A7K9P2"),
                Some(fixture.pin),
            )
            .await,
            "远端设备访问密钥不匹配",
        );
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn approval_callbacks_accept_reject_and_require_password_on_headless_hosts() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let (requests, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let fixture = Fixture::launch_with(
            Route::Direct,
            None,
            AuthPolicy {
                fixed_password: None,
                approval_handler: Some(Arc::new(move |request| {
                    let requests = requests.clone();
                    Box::pin(async move {
                        let accept = request.caller_name == "Trusted controller";
                        requests.send(request).unwrap();
                        accept
                    })
                })),
            },
        )
        .await?;
        let approval = |name: &str| ClientAuthCredential::RequestApproval {
            caller_name: name.into(),
        };
        let connection = fixture
            .bridge(BridgeMode::ServerRelay, approval("Trusted controller"))
            .await?;
        let request = seen.recv().await.context("approval did not reach host")?;
        assert_eq!(request.caller_device_id, CLIENT_ID);
        assert_eq!(request.route_label, "公网中继");
        desktop(&connection).await?;
        connection.close();
        for mode in [BridgeMode::LanDirect, BridgeMode::ServerRelay] {
            assert_rejection(
                fixture.bridge(mode, approval("Declined controller")).await,
                "对方拒绝了连接请求",
            );
            let request = seen.recv().await.context("rejection did not reach host")?;
            assert_eq!(request.caller_name, "Declined controller");
        }
        let state = fixture.host.auth_state();
        state.write().await.approval_handler = None;
        assert_rejection(
            fixture
                .bridge(BridgeMode::Auto, approval("Trusted controller"))
                .await,
            "该无人值守主机需要访问密码",
        );
        let temp = state.read().await.temp_password.clone();
        fixture
            .bridge(BridgeMode::LanDirect, password(&temp))
            .await?
            .close();
        Ok(())
    })
    .await?
}

#[tokio::test]
#[ignore = "requires an EasyTier binary with --no-tun UDP port forwarding"]
async fn real_easytier_userspace_bridge_roundtrip() -> Result<()> {
    timeout(Duration::from_secs(40), async {
        let binary = miryn_host::easytier_bridge::find_easytier_binary()
            .context("set MIRYN_EASYTIER_BIN")?;
        let coordinator_binary = std::env::var_os("MIRYN_EASYTIER_TEST_BOOTSTRAP_BIN")
            .map(PathBuf::from)
            .unwrap_or(binary);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let peer = format!("tcp://{}", listener.local_addr()?);
        drop(listener);
        let mut coordinator = tokio::process::Command::new(coordinator_binary)
            .args([
                "--no-tun",
                "--network-name",
                "miryn-bridge-fixture",
                "--network-secret",
                "fixture-only",
                "-l",
                &peer,
                "--rpc-portal",
                "0",
                "--relay-all-peer-rpc",
            ])
            .kill_on_drop(true)
            .spawn()?;
        let address = peer.trim_start_matches("tcp://");
        loop {
            if tokio::net::TcpStream::connect(address).await.is_ok() {
                break;
            }
            anyhow::ensure!(
                coordinator.try_wait()?.is_none(),
                "EasyTier bootstrap stopped"
            );
            sleep(Duration::from_millis(75)).await;
        }
        let fixture = Fixture::launch_with(
            Route::Relay,
            Some(peer),
            AuthPolicy {
                fixed_password: Some(KEY.into()),
                approval_handler: Some(Arc::new(|_| Box::pin(async { false }))),
            },
        )
        .await?;
        let auth = fixture.host.auth_state();
        let temporary = format!(" {} ", auth.read().await.temp_password.to_ascii_lowercase());
        let conn = fixture
            .bridge(BridgeMode::EasyTierEphemeral, password(&temporary))
            .await?;
        assert_eq!(conn.route, Route::EasyTierEphemeral);
        let forward = conn.connection.remote_address();
        desktop(&conn).await?;
        conn.close();
        timeout(Duration::from_secs(3), async {
            while std::net::UdpSocket::bind(forward).is_err() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("EasyTier sidecar did not release the UDP forward on session close")?;
        Ok(())
    })
    .await?
}

fn password(key: &str) -> ClientAuthCredential {
    ClientAuthCredential::Password(key.into())
}

fn serverless_host(auth: AuthPolicy) -> Result<Host> {
    Host::bind_with_auth(
        HostConfig {
            server_url: String::new(),
            api_token: None,
            bind: "0.0.0.0:0".parse()?,
            device_id: HOST_ID.into(),
            name: "Direct fixture".into(),
            access_key: String::new(),
            lan_ips: Vec::new(),
            capture: CaptureConfig {
                width: 64,
                height: 48,
                mock: true,
                ..Default::default()
            },
            recv_dir: std::env::temp_dir().join(format!("miryn-direct-{}", Uuid::new_v4())),
        },
        auth,
    )
}

#[tokio::test]
async fn serverless_direct_probe_and_v2_authenticate_on_both_ip_families() -> Result<()> {
    let (requests, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let host = serverless_host(AuthPolicy {
        fixed_password: Some(KEY.into()),
        approval_handler: Some(Arc::new(move |request| {
            let requests = requests.clone();
            Box::pin(async move {
                let accepted = request.caller_name == "Approved";
                let _ = requests.send(request);
                accepted
            })
        })),
    })?;
    let bind = host.local_addr()?;
    let worker = tokio::spawn({
        let host = host.clone();
        async move { host.run().await }
    });
    let result = timeout(Duration::from_secs(20), async {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, bind.port()));
        let info = probe_direct_peer(address, None).await?;
        assert_eq!(info.device_id, HOST_ID);
        assert_eq!(info.name, "Direct fixture");
        assert!(
            info.has_desktop && info.has_ssh && info.accepts_approval && info.has_temp_password
        );
        assert!(seen.try_recv().is_err());
        let mut pin = [0; 32];
        hex::decode_to_slice(&info.cert_sha256, &mut pin)?;
        let mut wrong_pin = pin;
        wrong_pin[0] ^= 1;
        assert!(probe_direct_peer(address, Some(wrong_pin)).await.is_err());
        assert_eq!(
            probe_direct_peer(address, Some(pin)).await?.cert_sha256,
            info.cert_sha256
        );
        if bind.is_ipv6() {
            let ipv6 = SocketAddr::from((Ipv6Addr::LOCALHOST, bind.port()));
            assert_eq!(probe_direct_peer(ipv6, Some(pin)).await?.device_id, HOST_ID);
            connect_direct_serverless(
                ipv6,
                Route::Ipv6Direct,
                CLIENT_ID,
                &password(KEY),
                Some(pin),
            )
            .await?
            .close();
        }
        let auth = host.auth_state();
        let temporary = auth.read().await.temp_password.clone();
        let lowercase = format!(" {} ", temporary.to_ascii_lowercase());
        let conn = connect_direct_serverless(
            address,
            Route::Direct,
            CLIENT_ID,
            &password(&lowercase),
            Some(pin),
        )
        .await?;
        desktop(&conn).await?;
        auth.write().await.fixed_password = Some("Hot-Updated-Key".into());
        connect_direct_serverless(
            address,
            Route::Direct,
            CLIENT_ID,
            &password(" \tHot-Updated-Key "),
            Some(pin),
        )
        .await?
        .close();
        desktop(&conn).await?;
        conn.close();
        assert_rejection(
            connect_direct_serverless(
                address,
                Route::Direct,
                CLIENT_ID,
                &password("wrong"),
                Some(pin),
            )
            .await,
            "远端设备访问密钥不匹配",
        );
        for name in ["Approved", "Rejected"] {
            let result = connect_direct_serverless(
                address,
                Route::Direct,
                CLIENT_ID,
                &ClientAuthCredential::RequestApproval {
                    caller_name: name.into(),
                },
                Some(pin),
            )
            .await;
            let request = seen.recv().await.context("missing approval request")?;
            assert_eq!(request.caller_device_id, CLIENT_ID);
            assert_eq!(request.caller_name, name);
            if name == "Approved" {
                result?.close();
            } else {
                assert_rejection(result, "对方拒绝了连接请求");
            }
        }
        Ok(())
    })
    .await;
    worker.abort();
    result?
}

#[tokio::test]
#[ignore = "requires an EasyTier binary with --no-tun UDP port forwarding"]
async fn real_public_room_roundtrip_without_miryn_server() -> Result<()> {
    timeout(Duration::from_secs(45), async {
        let binary = miryn_host::easytier_bridge::find_easytier_binary()
            .context("set MIRYN_EASYTIER_BIN")?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let bootstrap = listener.local_addr()?;
        let peer = format!("tcp://{bootstrap}");
        drop(listener);
        let coordinator_binary = std::env::var_os("MIRYN_EASYTIER_TEST_BOOTSTRAP_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| binary.clone());
        let mut command = tokio::process::Command::new(coordinator_binary);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut bootstrap_process = command
            .args([
                "--no-tun",
                "--network-name",
                "miryn-public-room-test",
                "--network-secret",
                "local-only",
                "-l",
                &peer,
                "--rpc-portal",
                "0",
                "--relay-all-peer-rpc",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        while tokio::net::TcpStream::connect(bootstrap).await.is_err() {
            anyhow::ensure!(
                bootstrap_process.try_wait()?.is_none(),
                "EasyTier bootstrap stopped"
            );
            sleep(Duration::from_millis(75)).await;
        }
        let host = serverless_host(AuthPolicy {
            fixed_password: Some(KEY.into()),
            approval_handler: Some(Arc::new(|_| Box::pin(async { false }))),
        })?;
        let host_port = host.local_addr()?.port();
        let auth = host.auth_state();
        let temporary = format!(" {} ", auth.read().await.temp_password.to_ascii_lowercase());
        let blackhole = TcpListener::bind("127.0.0.1:0").await?;
        let slow_peer = format!("tcp://{}", blackhole.local_addr()?);
        let worker = tokio::spawn(async move { host.run().await });
        let result = async {
            let credentials = PublicRoomSpec::generate_credentials();
            let (mut room, spec, rtt) = timeout(
                Duration::from_secs(3),
                PublicEasyTierRoomGuard::host_from_pool_with_credentials(
                    &binary,
                    host_port,
                    &[slow_peer.clone(), peer.clone()],
                    None,
                    (&credentials.0, &credentials.1),
                ),
            )
            .await??;
            assert_eq!(spec.bootstrap_peer(), peer);
            assert!(room.is_connected());
            assert_eq!(spec.room_id(), credentials.0);
            eprintln!("Local EasyTier pool winner handshake: {rtt} ms");
            let original_invite = spec.with_bootstrap_peer(&slow_peer)?.share_code();
            let stale = PublicRoomSpec::parse(&original_invite, None)?;
            let (info, winner) =
                miryn_host::connection::probe_public_room_from_pool(&[stale, spec.clone()], None)
                    .await?;
            assert_eq!(winner, peer);
            assert_eq!(info.device_id, HOST_ID);
            let mut pin = [0; 32];
            hex::decode_to_slice(info.cert_sha256, &mut pin)?;
            let conn =
                connect_via_public_room_pinned(&spec, CLIENT_ID, &password(&temporary), Some(pin))
                    .await?;
            assert_eq!(conn.route, Route::EasyTierEphemeral);
            desktop(&conn).await?;
            let forward = conn.connection.remote_address();
            conn.close();
            timeout(Duration::from_secs(3), async {
                while std::net::UdpSocket::bind(forward).is_err() {
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .context("EasyTier room client did not release its UDP forward")?;
            bootstrap_process.kill().await?;
            timeout(Duration::from_secs(12), async {
                while room.is_connected() {
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .context("EasyTier room did not report the loss of its bootstrap connection")?;
            assert!(room.is_running());
            room.shutdown().await;
            let refused = TcpListener::bind("127.0.0.1:0").await?;
            let refused_peer = format!("tcp://{}", refused.local_addr()?);
            let refused_spec = PublicRoomSpec::generate(spec.port(), Some(&refused_peer))?;
            let reject = tokio::spawn(async move {
                while let Ok((stream, _)) = refused.accept().await {
                    drop(stream);
                }
            });
            let failure = timeout(
                Duration::from_secs(5),
                PublicEasyTierRoomGuard::host_ready(&binary, &refused_spec),
            )
            .await;
            reject.abort();
            let Err(error) = failure? else {
                anyhow::bail!("An endpoint that closes the TCP handshake must not start a room");
            };
            assert!(error
                .to_string()
                .contains(&format!("无法连接 EasyTier 引导节点 {refused_peer}")));
            Ok(())
        }
        .await;
        worker.abort();
        result
    })
    .await?
}

fn assert_rejection(result: Result<RemoteConnection>, reason: &str) {
    let Err(error) = result else {
        panic!("unexpected successful authentication");
    };
    assert!(error.to_string().contains(reason), "{error:#}");
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.relay.close();
        for worker in &self.workers {
            worker.abort();
        }
        let _ = std::fs::remove_dir_all(&self.files);
    }
}

#[tokio::test]
async fn direct_desktop_pty_and_verified_file() -> Result<()> {
    timeout(Duration::from_secs(30), exercise(Route::Direct))
        .await
        .context("direct host E2E timed out")?
}

#[tokio::test]
async fn relay_desktop_and_pty_through_real_server() -> Result<()> {
    timeout(Duration::from_secs(30), exercise(Route::Relay))
        .await
        .context("relayed host E2E timed out")?
}

#[tokio::test]
async fn virtual_resolution_and_wireless_display_roundtrip_over_quic() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let fixture = Fixture::launch(Route::Direct).await?;
        let connection = connect_direct_serverless(
            (Ipv4Addr::LOCALHOST, fixture.host.local_addr()?.port()).into(),
            Route::Direct,
            CLIENT_ID,
            &password(KEY),
            Some(fixture.pin),
        )
        .await?;
        let (mut send, mut recv) = connection.open_stream(STREAM_TAG_DESKTOP, 5).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Start {
                sharp_444: false,
                vdd: false,
            },
        )
        .await?;
        let HostDesktopMsg::Displays(physical) = read_frame(&mut recv).await? else {
            anyhow::bail!("expected initial display list");
        };
        let primary = physical
            .iter()
            .find(|display| display.primary)
            .context("no primary display")?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::SetVirtualResolution {
                width: 2560,
                height: 1440,
                refresh_hz: 60,
            },
        )
        .await?;
        let frame = wait_for_desktop_size(&mut recv, (2560, 1440), true).await?;
        assert!(frame.vdd_simulated);
        let FramePixels::Jpeg(jpeg) = frame.pixels else {
            anyhow::bail!("expected JPEG");
        };
        let image = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)?;
        assert_eq!((image.width(), image.height()), (2560, 1440));

        // The mock host must accept codec negotiation and keyframe requests and keep sending JPEG.
        write_frame(
            &mut send,
            &ClientDesktopMsg::SetCodecPreference {
                prefer_h264: true,
                target_fps: 120,
            },
        )
        .await?;
        write_frame(&mut send, &ClientDesktopMsg::RequestKeyframe).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Ping {
                seq: 120,
                sent_ms: 0,
            },
        )
        .await?;
        loop {
            if matches!(
                read_frame(&mut recv).await?,
                HostDesktopMsg::Pong { seq: 120, .. }
            ) {
                break;
            }
        }
        let fallback = wait_for_desktop_size(&mut recv, (2560, 1440), true).await?;
        assert!(matches!(fallback.pixels, FramePixels::Jpeg(_)));

        write_frame(
            &mut send,
            &ClientDesktopMsg::SetOptions(DesktopOptions {
                sharp_444: false,
                vdd: false,
                privacy_curtain: true,
            }),
        )
        .await?;
        let frame = wait_for_desktop_size(&mut recv, (2560, 1440), true).await?;
        // A frame may already be in flight when the options change.
        if !frame.options.privacy_curtain {
            loop {
                let frame = wait_for_desktop_size(&mut recv, (2560, 1440), true).await?;
                if frame.options.privacy_curtain {
                    assert!(matches!(frame.pixels, FramePixels::Black));
                    break;
                }
            }
        } else {
            assert!(matches!(frame.pixels, FramePixels::Black));
        }
        write_frame(&mut send, &ClientDesktopMsg::ClearVirtualResolution).await?;
        wait_for_desktop_size(&mut recv, (primary.width, primary.height), false).await?;

        write_frame(
            &mut send,
            &ClientDesktopMsg::ExtendVirtualDisplay {
                width: 960,
                height: 540,
                refresh_hz: 75,
            },
        )
        .await?;
        let mut announced = None;
        let extended = loop {
            match read_frame(&mut recv).await? {
                HostDesktopMsg::Displays(displays) => announced = Some(displays),
                HostDesktopMsg::VirtualDisplayReady(display) => break display,
                HostDesktopMsg::Error(error) => anyhow::bail!("{error}"),
                _ => {}
            }
        };
        let announced = announced.context("ready arrived before the display list")?;
        assert_eq!(&announced[..physical.len()], &physical);
        assert_eq!(announced.last(), Some(&extended));
        assert_ne!(extended.index, primary.index);
        assert!(!extended.primary);
        assert_eq!((extended.width, extended.height), (960, 540));
        wait_for_desktop_size(&mut recv, (960, 540), true).await?;

        write_frame(&mut send, &ClientDesktopMsg::SelectDisplay(primary.index)).await?;
        wait_for_desktop_size(&mut recv, (primary.width, primary.height), true).await?;
        write_frame(&mut send, &ClientDesktopMsg::SelectDisplay(extended.index)).await?;
        wait_for_desktop_size(&mut recv, (960, 540), true).await?;
        write_frame(&mut send, &ClientDesktopMsg::RemoveVirtualDisplay).await?;
        loop {
            match read_frame(&mut recv).await? {
                HostDesktopMsg::Displays(displays) => {
                    assert_eq!(displays, physical);
                    break;
                }
                HostDesktopMsg::Error(error) => anyhow::bail!("{error}"),
                _ => {}
            }
        }
        let frame =
            wait_for_desktop_size(&mut recv, (primary.width, primary.height), false).await?;
        assert!(!frame.vdd_simulated);
        write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
        send.finish()?;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

async fn wait_for_desktop_size(
    recv: &mut quinn::RecvStream,
    dimensions: (u32, u32),
    active: bool,
) -> Result<DesktopFrame> {
    loop {
        match read_frame(recv).await? {
            HostDesktopMsg::Frame(frame)
                if (frame.width, frame.height) == dimensions && frame.vdd_active == active =>
            {
                return Ok(frame)
            }
            HostDesktopMsg::Error(error) => anyhow::bail!("{error}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn mock_microphone_drains_pcm_and_finishes_without_audio_hardware() -> Result<()> {
    timeout(Duration::from_secs(10), async {
        let host = serverless_host(AuthPolicy {
            fixed_password: Some(KEY.into()),
            ..Default::default()
        })?;
        let port = host.local_addr()?.port();
        let host_task = tokio::spawn(async move { host.run().await });
        let connection = connect_direct_serverless(
            (Ipv4Addr::LOCALHOST, port).into(),
            Route::Direct,
            CLIENT_ID,
            &password(KEY),
            None,
        )
        .await?;
        let (mut send, mut recv) = connection.open_stream(STREAM_TAG_MIC, 5).await?;
        for seq in 0..4 {
            write_frame(
                &mut send,
                &AudioPacket {
                    seq,
                    sample_rate: 48_000,
                    channels: 2,
                    pcm_i16_le: vec![seq as u8; 3_840],
                },
            )
            .await?;
        }
        send.finish()?;
        assert!(recv.read_chunk(1, true).await?.is_none());

        let (mut send, mut recv) = connection.open_stream(STREAM_TAG_MIC, 5).await?;
        write_frame(
            &mut send,
            &AudioPacket {
                seq: 0,
                sample_rate: 44_100,
                channels: 2,
                pcm_i16_le: vec![0; 3_840],
            },
        )
        .await?;
        assert!(matches!(
            recv.read_chunk(1, true).await,
            Err(quinn::ReadError::Reset(_))
        ));
        connection.close();
        host_task.abort();
        Ok(())
    })
    .await
    .context("mock microphone E2E timed out")?
}

#[tokio::test]
async fn tunnel_streams_roundtrip_and_leave_capacity_for_core_streams() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let host = serverless_host(AuthPolicy {
            fixed_password: Some(KEY.into()),
            ..Default::default()
        })?;
        let port = host.local_addr()?.port();
        let host_run = host.clone();
        let host_task = tokio::spawn(async move { host_run.run().await });
        let connection = connect_direct_serverless(
            (Ipv4Addr::LOCALHOST, port).into(),
            Route::Direct,
            CLIENT_ID,
            &password(KEY),
            None,
        )
        .await?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let target_port = listener.local_addr()?.port();
        let (mut send, mut recv) = connection.open_stream(STREAM_TAG_TUNNEL, 10).await?;
        write_frame(
            &mut send,
            &TunnelOpenRequest {
                target_host: "localhost".into(),
                target_port,
                tcp: false,
            },
        )
        .await?;
        let rejected: TunnelOpenResponse = timeout(Duration::from_secs(3), read_frame(&mut recv))
            .await
            .context("reject non-TCP tunnel")??;
        assert!(!rejected.accepted);
        assert_eq!(rejected.reason.as_deref(), Some("暂仅支持 TCP 隧道"));
        assert!(timeout(Duration::from_secs(3), recv.read_chunk(1, true))
            .await
            .context("finish rejected non-TCP tunnel")??
            .is_none());

        let mut open = Vec::new();
        let mut targets = Vec::new();
        for index in 0..128 {
            let (mut send, mut recv) = timeout(
                Duration::from_secs(3),
                connection.open_stream(STREAM_TAG_TUNNEL, 10),
            )
            .await
            .with_context(|| format!("open tunnel stream {index}"))??;
            write_frame(
                &mut send,
                &TunnelOpenRequest {
                    target_host: "127.0.0.1".into(),
                    target_port,
                    tcp: true,
                },
            )
            .await?;
            let response: TunnelOpenResponse =
                timeout(Duration::from_secs(3), read_frame(&mut recv))
                    .await
                    .with_context(|| format!("read tunnel response {index}"))??;
            assert!(response.accepted, "{response:?}");
            open.push(QuicIo(send, recv));
            targets.push(
                timeout(Duration::from_secs(3), listener.accept())
                    .await
                    .with_context(|| format!("accept TCP target {index}"))??
                    .0,
            );
        }
        let (mut send, mut recv) = timeout(
            Duration::from_secs(3),
            connection.open_stream(STREAM_TAG_TUNNEL, 10),
        )
        .await
        .context("open stream above tunnel quota")??;
        assert!(matches!(
            timeout(Duration::from_secs(3), recv.read_chunk(1, true))
                .await
                .context("reject tunnel above quota")?,
            Err(quinn::ReadError::Reset(_))
        ));
        let _ = send.reset(1u32.into());
        timeout(Duration::from_secs(5), desktop(&connection))
            .await
            .context("desktop with full tunnel quota")??;

        let quic = open.last_mut().unwrap();
        let tcp = targets.last_mut().unwrap();
        let mut bytes = [0; 4];
        quic.write_all(b"ping").await?;
        timeout(Duration::from_secs(3), tcp.read_exact(&mut bytes))
            .await
            .context("forward ping to TCP")??;
        assert_eq!(&bytes, b"ping");
        tcp.write_all(b"pong").await?;
        timeout(Duration::from_secs(3), quic.read_exact(&mut bytes))
            .await
            .context("forward pong to QUIC")??;
        assert_eq!(&bytes, b"pong");
        timeout(Duration::from_secs(3), quic.shutdown())
            .await
            .context("send QUIC FIN")??;
        assert_eq!(
            timeout(Duration::from_secs(3), tcp.read(&mut bytes))
                .await
                .context("TCP half-close")??,
            0
        );
        tcp.shutdown().await?;
        assert_eq!(
            timeout(Duration::from_secs(3), quic.read(&mut bytes))
                .await
                .context("QUIC half-close")??,
            0
        );
        connection.close();
        host_task.abort();
        Ok(())
    })
    .await
    .context("host tunnel E2E timed out")?
}

async fn exercise(route: Route) -> Result<()> {
    let fixture = Fixture::launch(route).await?;
    if route == Route::Direct {
        assert!(connect_direct(
            fixture.host.local_addr()?,
            HOST_ID,
            "incorrect-key",
            fixture.pin
        )
        .await
        .is_err());
        let mut wrong_pin = fixture.pin;
        wrong_pin[0] ^= 1;
        let error = match connect_direct(fixture.host.local_addr()?, HOST_ID, KEY, wrong_pin).await
        {
            Ok(_) => anyhow::bail!("unexpected direct connection with a mismatched pin"),
            Err(error) => error,
        };
        assert!(
            error.downcast_ref::<quinn::ConnectionError>().is_some(),
            "{error:#}"
        );
    }
    let started = Instant::now();
    let connection = fixture.connect().await?;
    assert_eq!(connection.route, route);
    if route == Route::Relay {
        let elapsed = started.elapsed();
        eprintln!("loopback relay setup: {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "relayed host connected after {elapsed:?}"
        );
    }
    tokio::try_join!(desktop(&connection), pty(&connection))?;
    if route == Route::Relay {
        let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let (mut send, mut recv) = connection.open_stream(STREAM_TAG_TUNNEL, 10).await?;
        write_frame(
            &mut send,
            &TunnelOpenRequest {
                target_host: Ipv4Addr::LOCALHOST.to_string(),
                target_port: target.local_addr()?.port(),
                tcp: true,
            },
        )
        .await?;
        let response: TunnelOpenResponse = read_frame(&mut recv).await?;
        assert!(response.accepted, "{response:?}");
        let (mut tcp, _) = target.accept().await?;
        let mut quic = QuicIo(send, recv);
        let mut bytes = [0; 4];
        quic.write_all(b"ping").await?;
        tcp.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"ping");
        tcp.write_all(b"pong").await?;
        quic.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"pong");
    }
    let (mut send, mut recv) = connection.open_stream(STREAM_TAG_AUDIO, 5).await?;
    send.finish()?;
    assert!(recv.read_chunk(1, true).await?.is_none());
    if route == Route::Direct {
        let data = (0..150_000)
            .map(|byte| (byte % 251) as u8)
            .collect::<Vec<_>>();
        let (send, recv) = connection.open_stream(STREAM_TAG_FILE, -10).await?;
        let mut transferred = 0;
        let receipt = send_file(send, recv, "verified.txt", &data, |bytes, _| {
            transferred = bytes
        })
        .await?;
        assert_eq!(receipt.sha256, hex::encode(Sha256::digest(&data)));
        assert_eq!(receipt.bytes, transferred);
        assert_eq!(
            tokio::fs::read(fixture.files.join("shared/verified.txt")).await?,
            data
        );
    }
    connection.close();
    Ok(())
}

#[tokio::test]
async fn streams_and_resumes_upload_and_download_over_64_mib() -> Result<()> {
    timeout(Duration::from_secs(90), async {
        const CHUNK: usize = 64 * 1024;
        const FILE_SIZE: u64 = 65 * 1024 * 1024 + 17;
        const NAME: &str = "large.bin";
        let fixture = Fixture::launch(Route::Direct).await?;
        let connection = fixture.connect().await?;
        assert_eq!(connection.route, Route::Direct);
        tokio::fs::create_dir_all(&fixture.files).await?;
        let source = fixture.files.join(NAME);
        let mut file = tokio::fs::File::create(&source).await?;
        let block: Vec<_> = (0..CHUNK).map(|i| (i % 251) as u8).collect();
        let mut remaining = FILE_SIZE;
        while remaining > 0 {
            let count = (remaining as usize).min(CHUNK);
            file.write_all(&block[..count]).await?;
            remaining -= count as u64;
        }
        file.sync_all().await?;
        drop(file);
        let sha256 = file_sha256(&source).await?;

        let (mut send, mut recv) = connection.open_stream(STREAM_TAG_FILE, -10).await?;
        let transfer_id = Uuid::new_v4().to_string();
        write_frame(
            &mut send,
            &FileTransferMessage::ResumeFrom {
                transfer_id: transfer_id.clone(),
                offset: 0,
            },
        )
        .await?;
        write_frame(
            &mut send,
            &FileTransferMessage::Offer {
                transfer_id: transfer_id.clone(),
                file_name: NAME.into(),
                total_bytes: FILE_SIZE,
                sha256: sha256.clone(),
            },
        )
        .await?;
        let response: Result<FileTransferMessage, String> = read_frame(&mut recv).await?;
        assert!(matches!(
            response,
            Ok(FileTransferMessage::ResumeFrom { offset: 0, .. })
        ));
        write_frame(
            &mut send,
            &FileTransferMessage::Chunk {
                transfer_id,
                offset: 0,
                data: block.clone(),
            },
        )
        .await?;
        send.finish()?;
        let response: Result<FileReceipt, String> = read_frame(&mut recv).await?;
        assert!(
            response.is_err(),
            "interrupted upload unexpectedly completed"
        );

        let (send, recv) = connection.open_stream(STREAM_TAG_FILE, -10).await?;
        let mut start_at = None;
        let uploaded = send_file_from_path(send, recv, &source, |offset, total| {
            start_at.get_or_insert(offset);
            assert_eq!(total, FILE_SIZE);
        })
        .await?;
        assert_eq!(start_at, Some(CHUNK as u64));
        assert_eq!(uploaded.bytes, FILE_SIZE);
        assert_eq!(uploaded.sha256, sha256);
        let shared = fixture.files.join("shared");
        assert_eq!(file_sha256(&shared.join(NAME)).await?, sha256);

        let (send, recv) = connection.open_stream(STREAM_TAG_FILE_LIST, -5).await?;
        let list = list_remote_files(send, recv, None).await?;
        assert!(list.dir.is_empty());
        assert_eq!(list.entries.len(), 1);
        let entry = &list.entries[0];
        assert_eq!(entry.name, NAME);
        assert_eq!(entry.size, FILE_SIZE);
        assert!(!entry.is_dir);
        let (send, recv) = connection.open_stream(STREAM_TAG_FILE_LIST, -5).await?;
        assert!(list_remote_files(send, recv, Some("..")).await.is_err());

        let local = fixture.files.join("downloaded.bin");
        let partial_key = hex::encode(Sha256::digest(format!(
            "downloaded.bin\0{sha256}\0{FILE_SIZE}"
        )));
        tokio::fs::write(
            fixture.files.join(format!(".{partial_key}.miryn.part")),
            &block,
        )
        .await?;
        let (send, recv) = connection
            .open_stream(STREAM_TAG_FILE_DOWNLOAD, -10)
            .await?;
        let mut start_at = None;
        let downloaded = download_remote_file(send, recv, &entry.path, &local, |offset, total| {
            start_at.get_or_insert(offset);
            assert_eq!(total, FILE_SIZE);
        })
        .await?;
        assert_eq!(start_at, Some(CHUNK as u64));
        assert_eq!(downloaded.bytes, FILE_SIZE);
        assert_eq!(downloaded.sha256, sha256);
        assert_eq!(file_sha256(&local).await?, sha256);
        assert!(!fixture
            .files
            .join(format!(".{partial_key}.miryn.part"))
            .exists());
        let (send, recv) = connection
            .open_stream(STREAM_TAG_FILE_DOWNLOAD, -10)
            .await?;
        assert!(
            download_remote_file(send, recv, "../large.bin", &local, |_, _| {})
                .await
                .is_err()
        );
        connection.close();
        Ok(())
    })
    .await
    .context("streaming file integration test timed out")?
}

async fn file_sha256(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let size = file.read(&mut buffer).await?;
        if size == 0 {
            break;
        }
        hasher.update(&buffer[..size]);
    }
    Ok(hex::encode(hasher.finalize()))
}

async fn desktop(connection: &RemoteConnection) -> Result<()> {
    let (mut send, mut recv) = connection.open_stream(STREAM_TAG_DESKTOP, 5).await?;
    write_frame(
        &mut send,
        &ClientDesktopMsg::Start {
            sharp_444: true,
            vdd: false,
        },
    )
    .await?;
    let HostDesktopMsg::Displays(displays) = read_frame(&mut recv).await? else {
        anyhow::bail!("expected desktop display list");
    };
    assert_eq!(displays.len(), 1);
    assert!(displays[0].primary);
    write_frame(
        &mut send,
        &ClientDesktopMsg::SelectDisplay(displays[0].index),
    )
    .await?;
    let HostDesktopMsg::Frame(frame) = read_frame(&mut recv).await? else {
        anyhow::bail!("expected desktop frame");
    };
    assert_eq!((frame.width, frame.height), (64, 48));
    assert!(matches!(frame.pixels, FramePixels::Rgba(data) if data.len() == 64 * 48 * 4));
    write_frame(
        &mut send,
        &ClientDesktopMsg::SetOptions(DesktopOptions {
            sharp_444: false,
            vdd: true,
            privacy_curtain: true,
        }),
    )
    .await?;
    write_frame(
        &mut send,
        &ClientDesktopMsg::Ping {
            seq: 42,
            sent_ms: 123,
        },
    )
    .await?;
    let mut black = false;
    let mut pong = false;
    while !black || !pong {
        match read_frame(&mut recv).await? {
            HostDesktopMsg::Frame(frame) if frame.options.privacy_curtain => {
                assert!(frame.vdd_active && !frame.options.sharp_444);
                assert!(matches!(frame.pixels, FramePixels::Black));
                black = true;
            }
            HostDesktopMsg::Pong {
                seq: 42,
                echo_ms: 123,
            } => pong = true,
            _ => {}
        }
    }
    write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    send.finish()?;
    Ok(())
}

async fn pty(connection: &RemoteConnection) -> Result<()> {
    let (send, recv) = connection.open_stream(STREAM_TAG_SSH, 0).await?;
    let mut tunnel = SshClientTunnel::open(QuicIo(send, recv), 80, 24, "xterm-256color").await?;
    tunnel.resize(120, 40).await?;
    let command = if cfg!(windows) {
        "echo MIRYN_HOST_O^K\r"
    } else {
        "echo MIRYN_HOST_O''K\r"
    };
    tunnel.send_data(command.as_bytes()).await?;
    let mut output = Vec::new();
    while !String::from_utf8_lossy(&output).contains("MIRYN_HOST_OK") {
        output.extend(
            tunnel
                .recv_output()
                .await?
                .context("PTY closed before echo")?,
        );
    }
    tunnel.close().await?;
    while tunnel.recv_output().await?.is_some() {}
    assert!(tunnel.exit_code().is_some());
    Ok(())
}

async fn iroh_roundtrip(local: bool) -> Result<()> {
    use miryn_host::{
        connection::{connect_via_iroh_room_pinned, probe_iroh_room},
        iroh_bridge::{IrohRoomHost, IrohRoomTicket},
    };
    let (requests, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let host = serverless_host(AuthPolicy {
        fixed_password: Some(KEY.into()),
        approval_handler: Some(Arc::new(move |request| {
            let requests = requests.clone();
            Box::pin(async move {
                let _ = requests.send(request);
                true
            })
        })),
    })?;
    let port = host.local_addr()?.port();
    let auth = host.auth_state();
    let temporary = format!(" {} ", auth.read().await.temp_password.to_ascii_lowercase());
    let worker = AbortTask(tokio::spawn(async move {
        let _ = host.run().await;
    }));
    let mut room = if local {
        IrohRoomHost::start_local(port).await?
    } else {
        IrohRoomHost::start(port).await?
    };
    let mut ticket = IrohRoomTicket::parse(&room.ticket().share_code()?)?;
    if !local {
        let relay = ticket
            .endpoint
            .relay_urls()
            .next()
            .cloned()
            .context("no public iroh relay")?;
        ticket.endpoint = iroh::EndpointAddr::new(ticket.endpoint.id).with_relay_url(relay);
    }
    let info = probe_iroh_room(&ticket).await?;
    assert_eq!(info.device_id, HOST_ID);
    assert!(info.accepts_approval);
    assert!(seen.try_recv().is_err());
    let mut pin = [0; 32];
    hex::decode_to_slice(&info.cert_sha256, &mut pin)?;
    assert_rejection(
        connect_via_iroh_room_pinned(&ticket, CLIENT_ID, &password("wrong"), Some(pin)).await,
        "远端设备访问密钥不匹配",
    );
    let conn =
        connect_via_iroh_room_pinned(&ticket, CLIENT_ID, &password(&temporary), Some(pin)).await?;
    assert_eq!(conn.route, Route::IrohP2P);
    desktop(&conn).await?;
    conn.close();
    timeout(Duration::from_secs(5), conn.wait_for_bridge_shutdown()).await?;
    let conn = connect_via_iroh_room_pinned(
        &ticket,
        CLIENT_ID,
        &ClientAuthCredential::RequestApproval {
            caller_name: "iroh fixture".into(),
        },
        Some(pin),
    )
    .await?;
    assert_eq!(
        seen.recv()
            .await
            .context("missing iroh approval")?
            .caller_device_id,
        CLIENT_ID
    );
    room.shutdown().await;
    timeout(Duration::from_secs(5), conn.wait_for_bridge_shutdown()).await?;
    assert!(!room.is_running());
    drop(worker);
    Ok(())
}

struct AbortTask(tokio::task::JoinHandle<()>);

impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
async fn rapid_desktop_reconnect_waits_for_previous_session_release() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let fixture = Fixture::launch(Route::Direct).await?;
        let first = fixture.connect().await?;
        let (mut send1, mut recv1) = first.open_stream(STREAM_TAG_DESKTOP, 10).await?;
        write_frame(
            &mut send1,
            &ClientDesktopMsg::Start {
                sharp_444: false,
                vdd: false,
            },
        )
        .await?;
        // Wait for first frame so host holds the desktop permit.
        loop {
            if matches!(read_frame::<_, HostDesktopMsg>(&mut recv1).await?, HostDesktopMsg::Frame(_)) {
                break;
            }
        }
        let second = fixture.connect().await?;
        // Release the first session slightly after the second client requests desktop.
        let stopper = tokio::spawn(async move {
            sleep(Duration::from_millis(200)).await;
            let _ = write_frame(&mut send1, &ClientDesktopMsg::Stop).await;
            first.close();
        });
        let (mut send2, mut recv2) = second.open_stream(STREAM_TAG_DESKTOP, 10).await?;
        write_frame(
            &mut send2,
            &ClientDesktopMsg::Start {
                sharp_444: false,
                vdd: false,
            },
        )
        .await?;
        let mut got_frame = false;
        for _ in 0..8 {
            match read_frame::<_, HostDesktopMsg>(&mut recv2).await? {
                HostDesktopMsg::Frame(_) => {
                    got_frame = true;
                    break;
                }
                HostDesktopMsg::Error(error) => anyhow::bail!("unexpected error on reconnect: {error}"),
                _ => {}
            }
        }
        assert!(got_frame, "second desktop session should seamlessly acquire permit");
        let _ = write_frame(&mut send2, &ClientDesktopMsg::Stop).await;
        second.close();
        stopper.await?;
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn host_capabilities_enforce_disabled_streams() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let fixture = Fixture::launch(Route::Direct).await?;
        fixture
            .host
            .set_capabilities(miryn_host::config::HostCapabilities {
                desktop: false,
                tunnel: false,
                ..miryn_host::config::HostCapabilities::default()
            })
            .await;
        let conn = fixture.connect().await?;

        // Disabled desktop stream returns policy error cleanly.
        let (mut d_send, mut d_recv) = conn.open_stream(STREAM_TAG_DESKTOP, 10).await?;
        write_frame(
            &mut d_send,
            &ClientDesktopMsg::Start {
                sharp_444: false,
                vdd: false,
            },
        )
        .await?;
        let HostDesktopMsg::Error(err) = read_frame(&mut d_recv).await? else {
            anyhow::bail!("expected policy error for disabled desktop stream");
        };
        assert!(err.contains("禁用远程桌面"), "unexpected error: {err}");

        // Disabled tunnel stream returns TunnelOpenResponse { accepted: false }.
        let (mut t_send, mut t_recv) = conn.open_stream(miryn_host::protocol::STREAM_TAG_TUNNEL, 1).await?;
        write_frame(
            &mut t_send,
            &miryn_host::protocol::TunnelOpenRequest {
                target_host: "127.0.0.1".into(),
                target_port: 80,
                tcp: true,
            },
        )
        .await?;
        let resp: miryn_host::protocol::TunnelOpenResponse = read_frame(&mut t_recv).await?;
        assert!(!resp.accepted);
        assert!(resp.reason.as_deref().unwrap_or_default().contains("禁用"));

        conn.close();
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authenticated_standby_can_take_over_a_relay_desktop() -> Result<()> {
    for (primary, backup) in [
        (BridgeMode::UdpRelayOnly, BridgeMode::TcpRelayOnly),
        (BridgeMode::TcpRelayOnly, BridgeMode::UdpRelayOnly),
    ] {
        timeout(Duration::from_secs(18), async {
            let fixture = Fixture::launch(Route::Relay).await?;
            let active = fixture.bridge(primary, password(KEY)).await?;
            let (mut send, mut recv) = active.open_stream(STREAM_TAG_DESKTOP, 10).await?;
            write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444: true, vdd: false }).await?;
            loop {
                if matches!(read_frame::<_, HostDesktopMsg>(&mut recv).await?, HostDesktopMsg::Frame(_)) {
                    break;
                }
            }
            let spare = fixture.bridge(backup, password(KEY)).await?;
            assert_ne!(active.route, spare.route);
            active.close();
            drop((send, recv));
            desktop(&spare).await?;
            spare.close();
            Ok::<_, anyhow::Error>(())
        }).await??;
    }
    Ok(())
}

#[tokio::test]
async fn tcp_ws_relay_desktop_input_and_fallback() -> Result<()> {
    timeout(Duration::from_secs(20), async {
        let fixture = Fixture::launch(Route::Relay).await?;
        let http = reqwest::Client::new();
        let conn = miryn_host::connection::connect_via_tcp_relay(
            &http,
            &fixture.base,
            CLIENT_ID,
            HOST_ID,
            KEY,
            Some(TOKEN),
        )
        .await?;
        assert_eq!(conn.route, Route::TcpRelay);
        assert!(
            conn.host_certificate_sha256().is_some(),
            "TCP/WS relay must preserve end-to-end pinned host TLS certificate"
        );
        desktop(&conn).await?;
        conn.close();
        timeout(Duration::from_secs(5), conn.wait_for_bridge_shutdown()).await?;

        // Manual selection must skip UDP even while the UDP relay is healthy.
        let forced = fixture.bridge(BridgeMode::TcpRelayOnly, password(KEY)).await?;
        assert_eq!(forced.route, Route::TcpRelay);
        forced.close();
        timeout(Duration::from_secs(5), forced.wait_for_bridge_shutdown()).await?;

        // Close UDP QUIC relay so UDP 14433 is unreachable -> ServerRelay must seamlessly fall back to TCP/WS relay!
        fixture.relay.close();
        let fallback = connect_with_bridge(BridgeConnectParams {
            http: &http,
            server_url: &fixture.base,
            client_id: CLIENT_ID,
            target_code: HOST_ID,
            api_token: Some(TOKEN),
            mode: BridgeMode::ServerRelay,
            auth: password(KEY),
            target_addrs: vec![],
        })
        .await?;
        assert_eq!(fallback.route, Route::TcpRelay);
        desktop(&fallback).await?;
        fallback.close();
        timeout(Duration::from_secs(5), fallback.wait_for_bridge_shutdown()).await?;
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn iroh_room_authenticates_over_offline_loopback() -> Result<()> {
    timeout(Duration::from_secs(45), iroh_roundtrip(true)).await?
}

#[tokio::test]
#[ignore = "requires access to the public iroh relay network"]
async fn iroh_room_authenticates_through_public_relay() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("iroh=info,iroh_relay=debug")
            }),
        )
        .try_init();
    timeout(Duration::from_secs(75), iroh_roundtrip(false)).await?
}

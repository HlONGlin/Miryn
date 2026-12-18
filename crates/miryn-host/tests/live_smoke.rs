use std::{env, fs, time::Duration};

use anyhow::{Context, Result};
use miryn_host::{
    config::{api_token_from_env, with_api_token},
    connection::{
        connect_direct_serverless, connect_remote, connect_via_public_room_pinned,
        connect_via_relay_ticket, connect_with_bridge, probe_direct_peer, probe_public_room,
        BridgeConnectParams, BridgeMode, ClientAuthCredential, Route,
    },
    easytier_bridge::PublicRoomSpec,
    file::send_file,
    lan_discovery::discover_lan_peers,
    protocol::{
        ClientDesktopMsg, DesktopOptions, FramePixels, HostDesktopMsg, QuicIo, STREAM_TAG_DESKTOP,
        STREAM_TAG_FILE, STREAM_TAG_SSH,
    },
};
use miryn_proto::{read_frame, write_frame, InputEvent, PunchSignalRequest, PunchSignalResponse};
use miryn_ssh::SshClientTunnel;
use tokio::time::timeout;

#[tokio::test]
#[ignore = "Requires live miryn-server and miryn-host instances (run with --ignored --nocapture)"]
async fn live_field_test_direct_and_public_relay() -> Result<()> {
    let server =
        env::var("MIRYN_LIVE_SERVER").unwrap_or_else(|_| "http://8.133.212.142:8787".into());
    let target_id = env::var("MIRYN_LIVE_TARGET_ID").unwrap_or_else(|_| "518204901".into());
    let access_key =
        env::var("MIRYN_LIVE_ACCESS_KEY").unwrap_or_else(|_| "miryn-live-test-2026".into());
    let out_dir = env::var("MIRYN_LIVE_OUT_DIR")
        .unwrap_or_else(|_| env::temp_dir().to_string_lossy().into_owned());
    let http = reqwest::Client::new();

    // =========================================================================
    // 1. DIRECT LAN QUIC PATH (Windows -> 192.168.1.16:14434)
    // =========================================================================
    println!("=== [LIVE 1] DIRECT LAN QUIC ===");
    let direct = connect_remote(&http, &server, "842910335", &target_id, &access_key).await?;
    println!(
        "Connected via route: {:?} ({})",
        direct.route,
        direct.route.desktop_label()
    );
    assert_eq!(
        direct.route,
        Route::Direct,
        "Expected Direct LAN QUIC route"
    );

    // 1a. Live Desktop Frame + Privacy Curtain + Mouse Input
    {
        let (mut send, mut recv) = direct.open_stream(STREAM_TAG_DESKTOP, 1).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Start {
                sharp_444: true,
                vdd: false,
            },
        )
        .await?;

        let frame = loop {
            let msg: HostDesktopMsg = timeout(Duration::from_secs(10), read_frame(&mut recv))
                .await
                .context("waiting for first live X11 frame")??;
            if let HostDesktopMsg::Frame(f) = msg {
                break f;
            }
        };
        let FramePixels::Jpeg(jpeg) = &frame.pixels else {
            anyhow::bail!(
                "expected real JPEG frame from Linux X11 host, got {:?}",
                std::mem::discriminant(&frame.pixels)
            );
        };
        let direct_jpg = format!("{out_dir}/live-direct-desktop.jpg");
        fs::write(&direct_jpg, jpeg)?;
        println!(
            "Direct Desktop Frame #{}: {}x{}, {} bytes JPEG, capture={:.1}ms, encode={:.1}ms -> saved {}",
            frame.frame_id, frame.width, frame.height, jpeg.len(), frame.capture_ms, frame.encode_ms, direct_jpg
        );

        // Send MouseMove to center of screen (normalized 32768, 32768 -> 1920x1080 on 4K display)
        write_frame(
            &mut send,
            &ClientDesktopMsg::Input(InputEvent::MouseMove {
                x: 32768,
                y: 32768,
                normalized: true,
            }),
        )
        .await?;

        // Toggle Privacy Curtain ON and verify Black frame arrives
        write_frame(
            &mut send,
            &ClientDesktopMsg::SetOptions(DesktopOptions {
                sharp_444: true,
                vdd: false,
                privacy_curtain: true,
            }),
        )
        .await?;
        let mut saw_black = false;
        for _ in 0..15 {
            let msg: HostDesktopMsg =
                timeout(Duration::from_secs(5), read_frame(&mut recv)).await??;
            if let HostDesktopMsg::Frame(f) = msg {
                if matches!(f.pixels, FramePixels::Black) {
                    saw_black = true;
                    println!(
                        "Direct Privacy Curtain verified: received FramePixels::Black (frame #{})",
                        f.frame_id
                    );
                    break;
                }
            }
        }
        assert!(saw_black, "expected privacy curtain black frame");

        // Restore Privacy Curtain OFF & stop
        write_frame(
            &mut send,
            &ClientDesktopMsg::SetOptions(DesktopOptions {
                sharp_444: true,
                vdd: false,
                privacy_curtain: false,
            }),
        )
        .await?;
        write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    }

    // 1b. Live Remote SSH PTY over Direct QUIC
    {
        let (send, recv) = direct.open_stream(STREAM_TAG_SSH, 2).await?;
        let mut ssh = SshClientTunnel::open(QuicIo(send, recv), 100, 30, "xterm-256color").await?;
        ssh.send_data(b"uname -a && hostname && printf 'MIRYN_%s_OK\\n' DIRECT_SSH\n")
            .await?;
        let mut out = String::new();
        timeout(Duration::from_secs(10), async {
            while !out.contains("MIRYN_DIRECT_SSH_OK") {
                if let Some(chunk) = ssh.recv_output().await? {
                    out.push_str(&String::from_utf8_lossy(&chunk));
                } else {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        println!("Direct Remote SSH PTY output:\n{}", out.trim());
        assert!(out.contains("Linux") && out.contains("MIRYN_DIRECT_SSH_OK"));
        let _ = ssh.send_data(b"exit\n").await;
        let _ = ssh.close().await;
    }

    // 1c. Live File Transfer over Direct QUIC
    {
        let (send, recv) = direct.open_stream(STREAM_TAG_FILE, 0).await?;
        let payload =
            b"Miryn live cross-host file transfer test from Windows to Debian 13 LAN desktop!\n";
        let receipt = send_file(send, recv, "miryn-live-direct.txt", payload, |_, _| {}).await?;
        println!(
            "Direct File Transfer OK: ok={}, remote_path={}, bytes={}, sha256={}",
            receipt.ok, receipt.remote_path, receipt.bytes, receipt.sha256
        );
        assert_eq!(receipt.bytes, payload.len() as u64);
    }
    direct.close();

    // =========================================================================
    // 2. PUBLIC SERVER QUIC RELAY PATH (Windows -> 8.133.212.142:14433 -> cf.yfff.de)
    // =========================================================================
    println!("\n=== [LIVE 2] PUBLIC SERVER QUIC RELAY (8.133.212.142:14433) ===");
    let token = api_token_from_env();
    let signal: PunchSignalResponse = with_api_token(
        http.post(format!("{server}/api/v1/signaling/punch")),
        token.as_deref(),
    )
    .json(&PunchSignalRequest {
        from_device_id: "842910335".into(),
        to_device_id: target_id.clone(),
        candidates: vec![],
    })
    .send()
    .await?
    .error_for_status()?
    .json()
    .await?;
    let ticket = signal
        .relay_ticket
        .context("missing relay ticket from public server")?;
    println!(
        "Obtained public relay ticket: session={}, addr={}",
        ticket.session_id, ticket.relay_addr
    );
    let relayed = connect_via_relay_ticket(&ticket, "842910335", &target_id, &access_key).await?;
    assert_eq!(relayed.route, Route::Relay);
    println!("Connected through PUBLIC SERVER QUIC RELAY!");

    // 2a. Live Desktop Frame over Public Relay
    {
        let (mut send, mut recv) = relayed.open_stream(STREAM_TAG_DESKTOP, 1).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Start {
                sharp_444: false,
                vdd: false,
            },
        )
        .await?;
        let frame = loop {
            let msg: HostDesktopMsg =
                timeout(Duration::from_secs(12), read_frame(&mut recv)).await??;
            if let HostDesktopMsg::Frame(f) = msg {
                break f;
            }
        };
        let FramePixels::Jpeg(jpeg) = &frame.pixels else {
            anyhow::bail!("expected JPEG frame over relay");
        };
        let relay_jpg = format!("{out_dir}/live-relay-desktop.jpg");
        fs::write(&relay_jpg, jpeg)?;
        println!(
            "Public Relay Desktop Frame #{}: {}x{}, {} bytes JPEG -> saved {}",
            frame.frame_id,
            frame.width,
            frame.height,
            jpeg.len(),
            relay_jpg
        );
        write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    }

    // 2b. Live Remote SSH PTY over Public Relay
    {
        let (send, recv) = relayed.open_stream(STREAM_TAG_SSH, 2).await?;
        let mut ssh = SshClientTunnel::open(QuicIo(send, recv), 100, 30, "xterm-256color").await?;
        ssh.send_data(b"printf 'MIRYN_%s_OK\\n' PUBLIC_RELAY_SSH\n")
            .await?;
        let mut out = String::new();
        timeout(Duration::from_secs(10), async {
            while !out.contains("MIRYN_PUBLIC_RELAY_SSH_OK") {
                if let Some(chunk) = ssh.recv_output().await? {
                    out.push_str(&String::from_utf8_lossy(&chunk));
                } else {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        println!("Public Relay Remote SSH PTY output:\n{}", out.trim());
        assert!(out.contains("MIRYN_PUBLIC_RELAY_SSH_OK"));
        let _ = ssh.send_data(b"exit\n").await;
        let _ = ssh.close().await;
    }
    relayed.close();

    println!("\n=== ALL LIVE CROSS-HOST TESTS PASSED ===");
    Ok(())
}

#[tokio::test]
#[ignore = "Requires live Win10-Test-VM behind QEMU NAT registered on public miryn-server"]
async fn live_field_test_win10_vm_behind_nat_via_public_relay() -> Result<()> {
    let server =
        env::var("MIRYN_LIVE_SERVER").unwrap_or_else(|_| "http://8.133.212.142:8787".into());
    let target_id = env::var("MIRYN_LIVE_VM_ID").unwrap_or_else(|_| "391042888".into());
    let access_key =
        env::var("MIRYN_LIVE_ACCESS_KEY").unwrap_or_else(|_| "miryn-live-test-2026".into());
    let out_dir = env::var("MIRYN_LIVE_OUT_DIR")
        .unwrap_or_else(|_| env::temp_dir().to_string_lossy().into_owned());
    let http = reqwest::Client::new();

    println!("=== [LIVE VM] CONNECTING TO Win10-Test-VM ({target_id}) BEHIND QEMU NAT ===");
    let started = std::time::Instant::now();
    let conn = connect_remote(&http, &server, "842910335", &target_id, &access_key).await?;
    println!(
        "Connected to Win10-Test-VM via {:?} ({}) in {:.1}ms!",
        conn.route,
        conn.route.desktop_label(),
        started.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(
        conn.route,
        Route::Relay,
        "Win10 VM behind QEMU NAT should route via Public QUIC Relay"
    );

    // 1. Live Windows DXGI -> JPEG Desktop Frame over Public Relay
    {
        let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 1).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Start {
                sharp_444: true,
                vdd: false,
            },
        )
        .await?;
        let frame = loop {
            let msg: HostDesktopMsg =
                timeout(Duration::from_secs(12), read_frame(&mut recv)).await??;
            if let HostDesktopMsg::Frame(f) = msg {
                break f;
            }
        };
        match &frame.pixels {
            FramePixels::Jpeg(jpeg) => {
                let path = format!("{out_dir}/live-win10-vm-relay.jpg");
                fs::write(&path, jpeg)?;
                println!(
                    "Win10-Test-VM Frame #{}: {}x{}, {} bytes JPEG, capture={:.1}ms, encode={:.1}ms -> saved {}",
                    frame.frame_id, frame.width, frame.height, jpeg.len(), frame.capture_ms, frame.encode_ms, path
                );
            }
            FramePixels::Rgba(rgba) => {
                println!(
                    "Win10-Test-VM Frame #{}: {}x{}, {} bytes RGBA (mock fallback)",
                    frame.frame_id,
                    frame.width,
                    frame.height,
                    rgba.len()
                );
            }
            FramePixels::Black => anyhow::bail!("unexpected black frame"),
            FramePixels::H264 { .. } => anyhow::bail!("H.264 must be explicitly requested"),
        }
        write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    }

    // 2. Live Windows ConPTY Remote SSH over Public Relay
    {
        let (send, recv) = conn.open_stream(STREAM_TAG_SSH, 2).await?;
        let mut ssh = SshClientTunnel::open(QuicIo(send, recv), 100, 30, "xterm-256color").await?;
        ssh.send_data(b"hostname\r\necho MIRYN_WIN10_VM_OK\r\n")
            .await?;
        let mut out = String::new();
        timeout(Duration::from_secs(12), async {
            while !out.contains("MIRYN_WIN10_VM_OK") || out.matches("MIRYN_WIN10_VM_OK").count() < 2
            {
                if let Some(chunk) = ssh.recv_output().await? {
                    out.push_str(&String::from_utf8_lossy(&chunk));
                } else {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        println!("Win10-Test-VM ConPTY SSH output:\n{}", out.trim());
        assert!(out.contains("MIRYN_WIN10_VM_OK"));
        let _ = ssh.send_data(b"exit\r\n").await;
        let _ = ssh.close().await;
    }

    // 3. Live File Transfer to Win10-Test-VM over Public Relay
    {
        let (send, recv) = conn.open_stream(STREAM_TAG_FILE, 0).await?;
        let payload =
            b"Miryn live Windows 11 -> Public Relay -> Win10-Test VM file transfer OK!\r\n";
        let receipt = send_file(send, recv, "miryn-win10-vm-test.txt", payload, |_, _| {}).await?;
        println!(
            "Win10-Test-VM File Transfer OK: ok={}, remote_path={}, bytes={}, sha256={}",
            receipt.ok, receipt.remote_path, receipt.bytes, receipt.sha256
        );
        assert!(receipt.ok);
    }

    conn.close();
    println!("=== ALL LIVE Win10-Test-VM RELAY TESTS PASSED ===");
    Ok(())
}

#[tokio::test]
#[ignore = "Requires live miryn-server with MIRYN_EASYTIER_PEER and Linux miryn-host with easytier-core v2.6.4"]
async fn live_field_test_easytier_ephemeral_and_cross_server() -> Result<()> {
    let target_code =
        env::var("MIRYN_LIVE_CROSS_CODE").unwrap_or_else(|_| "518204901@8.133.212.142:8787".into());
    let access_key =
        env::var("MIRYN_LIVE_ACCESS_KEY").unwrap_or_else(|_| "miryn-live-test-2026".into());
    let api_token = env::var("MIRYN_API_TOKEN").unwrap_or_else(|_| "miryn-api-2026".into());
    let out_dir = env::var("MIRYN_LIVE_OUT_DIR")
        .unwrap_or_else(|_| env::temp_dir().to_string_lossy().into_owned());
    let http = reqwest::Client::new();

    println!("=== [LIVE EASYTIER] CROSS-SERVER EPHEMERAL BRIDGE ({target_code}) ===");
    let started = std::time::Instant::now();
    let conn = connect_with_bridge(BridgeConnectParams {
        http: &http,
        server_url: "http://127.0.0.1:19999",
        client_id: "842910335",
        target_code: &target_code,
        api_token: Some(&api_token),
        mode: BridgeMode::EasyTierEphemeral,
        auth: ClientAuthCredential::Password(access_key),
        target_addrs: vec![],
    })
    .await?;
    println!(
        "Connected via {:?} ({}) in {:.1}ms!",
        conn.route,
        conn.route.desktop_label(),
        started.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(conn.route, Route::EasyTierEphemeral);

    {
        let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 1).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Start {
                sharp_444: true,
                vdd: false,
            },
        )
        .await?;
        let frame = loop {
            let msg: HostDesktopMsg =
                timeout(Duration::from_secs(12), read_frame(&mut recv)).await??;
            if let HostDesktopMsg::Frame(f) = msg {
                break f;
            }
        };
        let FramePixels::Jpeg(jpeg) = &frame.pixels else {
            anyhow::bail!("expected JPEG frame over EasyTier ephemeral bridge");
        };
        let jpg_path = format!("{out_dir}/live-easytier-desktop.jpg");
        fs::write(&jpg_path, jpeg)?;
        println!(
            "EasyTier Ephemeral Desktop Frame #{}: {}x{}, {} bytes JPEG -> saved {}",
            frame.frame_id,
            frame.width,
            frame.height,
            jpeg.len(),
            jpg_path
        );
        write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    }

    {
        let (send, recv) = conn.open_stream(STREAM_TAG_SSH, 2).await?;
        let mut ssh = SshClientTunnel::open(QuicIo(send, recv), 100, 30, "xterm-256color").await?;
        ssh.send_data(b"printf 'MIRYN_%s_OK\\n' EASYTIER_LIVE\n")
            .await?;
        let mut out = String::new();
        timeout(Duration::from_secs(12), async {
            while !out.contains("MIRYN_EASYTIER_LIVE_OK") {
                if let Some(chunk) = ssh.recv_output().await? {
                    out.push_str(&String::from_utf8_lossy(&chunk));
                } else {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        println!("EasyTier Ephemeral SSH PTY output:\n{}", out.trim());
        assert!(out.contains("MIRYN_EASYTIER_LIVE_OK"));
        let _ = ssh.send_data(b"exit\n").await;
        let _ = ssh.close().await;
    }

    conn.close();
    println!("=== ALL LIVE EASYTIER EPHEMERAL & CROSS-SERVER TESTS PASSED ===");
    Ok(())
}

#[tokio::test]
#[ignore = "Requires live LAN Linux miryn-host (192.168.1.16:14434) with UDP 14436 discovery and optional public EasyTier room"]
async fn live_field_test_serverless_lan_direct_and_public_room() -> Result<()> {
    let target_id = env::var("MIRYN_LIVE_TARGET_ID").unwrap_or_else(|_| "518204901".into());
    let access_key =
        env::var("MIRYN_LIVE_ACCESS_KEY").unwrap_or_else(|_| "miryn-live-test-2026".into());
    let direct_addr: std::net::SocketAddr = env::var("MIRYN_LIVE_DIRECT_ADDR")
        .unwrap_or_else(|_| "192.168.1.16:14434".into())
        .parse()?;

    // =========================================================================
    // 1. SCHEME A: SMART LAN AUTO-DISCOVERY (ZERO miryn-server!)
    // =========================================================================
    println!("=== [LIVE SERVERLESS A] SMART LAN AUTO-DISCOVERY (UDP 14436) ===");
    let peers = discover_lan_peers("842910335", Duration::from_millis(900)).await;
    println!("Discovered {} LAN peer(s):", peers.len());
    for peer in &peers {
        println!(
            "  - {} ({}) @ {} rtt={}ms cert={}",
            peer.info.name,
            peer.info.device_id,
            peer.address(),
            peer.rtt_ms,
            &peer.info.cert_sha256[..12]
        );
    }
    let found = peers
        .iter()
        .find(|p| p.info.device_id == target_id)
        .context("LAN UDP 14436 discovery did not find target Debian host")?;
    let mut lan_pin = [0u8; 32];
    hex::decode_to_slice(&found.info.cert_sha256, &mut lan_pin)?;

    let lan_conn = connect_direct_serverless(
        found.address(),
        Route::Direct,
        "842910335",
        &ClientAuthCredential::Password(access_key.clone()),
        Some(lan_pin),
    )
    .await?;
    println!(
        "Scheme A Connected via {:?} with pinned SHA-256 {}!",
        lan_conn.route,
        &found.info.cert_sha256[..12]
    );
    {
        let (mut send, mut recv) = lan_conn.open_stream(STREAM_TAG_DESKTOP, 1).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Start {
                sharp_444: true,
                vdd: false,
            },
        )
        .await?;
        let frame = loop {
            let msg: HostDesktopMsg =
                timeout(Duration::from_secs(10), read_frame(&mut recv)).await??;
            if let HostDesktopMsg::Frame(f) = msg {
                break f;
            }
        };
        let FramePixels::Jpeg(jpeg) = &frame.pixels else {
            anyhow::bail!("expected real X11 JPEG frame over serverless LAN");
        };
        println!(
            "Scheme A Real X11 Frame: {}x{}, {} bytes JPEG",
            frame.width,
            frame.height,
            jpeg.len()
        );
        write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    }
    lan_conn.close();

    // =========================================================================
    // 2. SCHEME C: DIRECT IP:PORT PROBE + TOFU PINNED CONNECT (ZERO miryn-server!)
    // =========================================================================
    println!("\n=== [LIVE SERVERLESS C] DIRECT IP:PORT PROBE & TOFU PINNED CONNECT ===");
    let probed = probe_direct_peer(direct_addr, None).await?;
    println!(
        "Probed {}: name={}, id={}, os={}, cert={}",
        direct_addr,
        probed.name,
        probed.device_id,
        probed.os_detail,
        &probed.cert_sha256[..12]
    );
    assert_eq!(probed.device_id, target_id);
    let mut tofu_pin = [0u8; 32];
    hex::decode_to_slice(&probed.cert_sha256, &mut tofu_pin)?;
    let ip_conn = connect_direct_serverless(
        direct_addr,
        Route::Direct,
        "842910335",
        &ClientAuthCredential::Password(access_key.clone()),
        Some(tofu_pin),
    )
    .await?;
    {
        let (send, recv) = ip_conn.open_stream(STREAM_TAG_SSH, 2).await?;
        let mut ssh = SshClientTunnel::open(QuicIo(send, recv), 100, 30, "xterm-256color").await?;
        ssh.send_data(b"printf 'MIRYN_%s_OK\\n' SERVERLESS_IP\n")
            .await?;
        let mut out = String::new();
        timeout(Duration::from_secs(10), async {
            while !out.contains("MIRYN_SERVERLESS_IP_OK") {
                if let Some(chunk) = ssh.recv_output().await? {
                    out.push_str(&String::from_utf8_lossy(&chunk));
                } else {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert!(out.contains("MIRYN_SERVERLESS_IP_OK"));
        println!("Scheme C SSH PTY verified: MIRYN_SERVERLESS_IP_OK");
        let _ = ssh.send_data(b"exit\n").await;
        let _ = ssh.close().await;
    }
    ip_conn.close();

    // =========================================================================
    // 3. SCHEME B: EASYTIER PUBLIC NODE SERVERLESS ROOM (ZERO miryn-server!)
    // =========================================================================
    if let Ok(room_code) = env::var("MIRYN_LIVE_PUBLIC_ROOM") {
        println!("\n=== [LIVE SERVERLESS B] EASYTIER PUBLIC ROOM ({room_code}) ===");
        let spec = PublicRoomSpec::parse(&room_code, None)?;
        let room_peer = probe_public_room(&spec).await?;
        println!(
            "Probed Public Room peer: {} ({}) cert={} via {}",
            room_peer.name,
            room_peer.device_id,
            &room_peer.cert_sha256[..12],
            spec.bootstrap_peer()
        );
        let mut room_pin = [0u8; 32];
        hex::decode_to_slice(&room_peer.cert_sha256, &mut room_pin)?;
        let room_conn = connect_via_public_room_pinned(
            &spec,
            "842910335",
            &ClientAuthCredential::Password(access_key.clone()),
            Some(room_pin),
        )
        .await?;
        {
            let (send, recv) = room_conn.open_stream(STREAM_TAG_SSH, 2).await?;
            let mut ssh =
                SshClientTunnel::open(QuicIo(send, recv), 100, 30, "xterm-256color").await?;
            ssh.send_data(b"printf 'MIRYN_%s_OK\\n' PUBLIC_ROOM_ET\n")
                .await?;
            let mut out = String::new();
            timeout(Duration::from_secs(12), async {
                while !out.contains("MIRYN_PUBLIC_ROOM_ET_OK") {
                    if let Some(chunk) = ssh.recv_output().await? {
                        out.push_str(&String::from_utf8_lossy(&chunk));
                    } else {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            assert!(out.contains("MIRYN_PUBLIC_ROOM_ET_OK"));
            println!("Scheme B EasyTier Public Room SSH PTY verified: MIRYN_PUBLIC_ROOM_ET_OK");
            let _ = ssh.send_data(b"exit\n").await;
            let _ = ssh.close().await;
        }
        room_conn.close();
    }

    println!("\n=== ALL LIVE SERVERLESS TESTS PASSED ===");
    Ok(())
}

async fn wait_for_sync_file(dir: &std::path::Path, name: &str, max_wait: Duration) -> Result<()> {
    let path = dir.join(name);
    let deadline = tokio::time::Instant::now() + max_wait;
    while tokio::time::Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("timed out waiting for sync file {}", path.display());
}

fn write_sync_file(dir: &std::path::Path, name: &str, content: &str) -> Result<()> {
    fs::write(dir.join(name), content)?;
    Ok(())
}

fn save_live_frame(dir: &std::path::Path, stem: &str, pixels: &FramePixels) -> Result<String> {
    match pixels {
        FramePixels::Jpeg(bytes) => {
            let path = dir.join(format!("{stem}.jpg"));
            fs::write(&path, bytes)?;
            Ok(format!("Jpeg({} bytes) -> {}", bytes.len(), path.display()))
        }
        FramePixels::H264 {
            data, keyframe, ..
        } => {
            let path = dir.join(format!("{stem}.h264"));
            fs::write(&path, data)?;
            Ok(format!(
                "H264({} bytes, keyframe={keyframe}) -> {}",
                data.len(),
                path.display()
            ))
        }
        FramePixels::Black => Ok("Black".into()),
        FramePixels::Rgba(bytes) => Ok(format!("Rgba({} bytes)", bytes.len())),
    }
}

#[tokio::test]
#[ignore = "Requires live Win10-Test VM and local miryn-server (run with --ignored --nocapture)"]
async fn vm_lock_and_reconnect_e2e() -> Result<()> {
    use miryn_proto::MouseButton;
    use std::path::PathBuf;

    let server =
        env::var("MIRYN_LIVE_SERVER").unwrap_or_else(|_| "http://192.168.1.3:18787".into());
    let target_id = env::var("MIRYN_LIVE_TARGET_ID").unwrap_or_else(|_| "700001001".into());
    let access_key =
        env::var("MIRYN_LIVE_ACCESS_KEY").unwrap_or_else(|_| "vm-test-key-2026".into());
    let sync_dir = PathBuf::from(env::var("MIRYN_VM_SYNC_DIR")?);
    fs::create_dir_all(&sync_dir)?;
    let http = reqwest::Client::new();

    // =========================================================================
    // PHASE 1: Normal Connect + Real DXGI Capture + Remote Mouse/Keyboard Input
    // =========================================================================
    println!("[PHASE 1] Connecting to VM host {target_id} via {server}...");
    let conn1 = connect_remote(&http, &server, "800001001", &target_id, &access_key).await?;
    println!("[PHASE 1] Connected via route {:?}", conn1.route);
    let (mut send1, mut recv1) = conn1.open_stream(STREAM_TAG_DESKTOP, 1).await?;
    write_frame(
        &mut send1,
        &ClientDesktopMsg::Start {
            sharp_444: true,
            vdd: false,
        },
    )
    .await?;

    let frame1 = loop {
        let msg: HostDesktopMsg = timeout(Duration::from_secs(10), read_frame(&mut recv1))
            .await
            .context("phase1 waiting for first live VM frame")??;
        if let HostDesktopMsg::Frame(f) = msg {
            if matches!(f.pixels, FramePixels::Rgba(_)) {
                anyhow::bail!("unexpected MockCapturer RGBA frame on real Windows VM!");
            }
            if matches!(f.pixels, FramePixels::Jpeg(_) | FramePixels::H264 { .. }) {
                break f;
            }
        }
    };
    let saved1 = save_live_frame(&sync_dir, "phase1_live_frame", &frame1.pixels)?;
    println!(
        "[PHASE 1] Real frame #{}: {}x{} ({saved1})",
        frame1.frame_id, frame1.width, frame1.height
    );

    // Move cursor to center of VM desktop (512, 384 on 1024x768), click, and type MIRYNOK
    write_frame(
        &mut send1,
        &ClientDesktopMsg::Input(InputEvent::MouseMove {
            x: 32768,
            y: 32768,
            normalized: true,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(120)).await;
    write_frame(
        &mut send1,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }),
    )
    .await?;
    write_frame(
        &mut send1,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(120)).await;
    for code in ["KeyM", "KeyI", "KeyR", "KeyY", "KeyN", "KeyO", "KeyK"] {
        write_frame(
            &mut send1,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: true,
                ctrl: false,
                alt: false,
                shift: true,
                meta: false,
            }),
        )
        .await?;
        write_frame(
            &mut send1,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: false,
                ctrl: false,
                alt: false,
                shift: true,
                meta: false,
            }),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(35)).await;
    }
    println!("[PHASE 1] Sent MouseMove(32768,32768) + Click + Keys(MIRYNOK)");
    write_sync_file(&sync_dir, "phase1_done.txt", "ok")?;

    // =========================================================================
    // PHASE 2: Mid-Session Windows Lock (Win+L) -> Black Placeholder + Blocked Input
    // =========================================================================
    println!("[PHASE 2] Waiting for orchestrator to lock VM (Win+L)...");
    wait_for_sync_file(&sync_dir, "trigger_lock_done.txt", Duration::from_secs(60)).await?;
    let lock_t0 = tokio::time::Instant::now();
    let black_frame = timeout(Duration::from_secs(6), async {
        loop {
            let msg: HostDesktopMsg = read_frame(&mut recv1).await?;
            if let HostDesktopMsg::Frame(f) = msg {
                match f.pixels {
                    FramePixels::Rgba(_) => {
                        anyhow::bail!("BUG: MockCapturer RGBA frame received during Windows lock!")
                    }
                    FramePixels::Black => return Ok::<_, anyhow::Error>(f),
                    _ => {}
                }
            }
        }
    })
    .await
    .context("phase2 waiting for FramePixels::Black after Win+L")??;
    println!(
        "[PHASE 2] Received FramePixels::Black (frame #{}) in {}ms after lock!",
        black_frame.frame_id,
        lock_t0.elapsed().as_millis()
    );

    // Attempt input injection and options update while VM is locked
    write_frame(
        &mut send1,
        &ClientDesktopMsg::Input(InputEvent::MouseMove {
            x: 10000,
            y: 10000,
            normalized: true,
        }),
    )
    .await?;
    write_frame(
        &mut send1,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }),
    )
    .await?;
    write_frame(
        &mut send1,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        }),
    )
    .await?;
    for code in ["Space", "Enter", "KeyA"] {
        write_frame(
            &mut send1,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: true,
                ctrl: false,
                alt: false,
                shift: false,
                meta: false,
            }),
        )
        .await?;
        write_frame(
            &mut send1,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: false,
                ctrl: false,
                alt: false,
                shift: false,
                meta: false,
            }),
        )
        .await?;
    }
    write_frame(
        &mut send1,
        &ClientDesktopMsg::SetOptions(DesktopOptions {
            sharp_444: true,
            vdd: false,
            privacy_curtain: false,
        }),
    )
    .await?;
    let ack_black = timeout(Duration::from_secs(4), async {
        loop {
            let msg: HostDesktopMsg = read_frame(&mut recv1).await?;
            if let HostDesktopMsg::Frame(f) = msg {
                if matches!(f.pixels, FramePixels::Rgba(_)) {
                    anyhow::bail!("BUG: MockCapturer RGBA frame received after SetOptions while locked!");
                }
                if matches!(f.pixels, FramePixels::Black) {
                    return Ok::<_, anyhow::Error>(f);
                }
                anyhow::bail!(
                    "BUG: Non-black frame {:?} leaked while VM is locked!",
                    std::mem::discriminant(&f.pixels)
                );
            }
        }
    })
    .await
    .context("phase2 waiting for Black keepalive after SetOptions while locked")??;
    println!(
        "[PHASE 2] Options responsive while locked, confirmed FramePixels::Black (frame #{})",
        ack_black.frame_id
    );
    write_sync_file(&sync_dir, "phase2_done.txt", "ok")?;
    drop(send1);
    drop(recv1);
    conn1.close();

    // =========================================================================
    // PHASE 3: Fresh Connection While VM Is ALREADY Locked
    // =========================================================================
    wait_for_sync_file(&sync_dir, "trigger_phase3.txt", Duration::from_secs(60)).await?;
    println!("[PHASE 3] Opening brand-new connection while VM is ALREADY locked...");
    let conn3 = connect_remote(&http, &server, "800001001", &target_id, &access_key).await?;
    let (mut send3, mut recv3) = conn3.open_stream(STREAM_TAG_DESKTOP, 1).await?;
    write_frame(
        &mut send3,
        &ClientDesktopMsg::Start {
            sharp_444: true,
            vdd: false,
        },
    )
    .await?;
    let first_locked = timeout(Duration::from_secs(5), async {
        loop {
            let msg: HostDesktopMsg = read_frame(&mut recv3).await?;
            if let HostDesktopMsg::Frame(f) = msg {
                return Ok::<_, anyhow::Error>(f);
            }
        }
    })
    .await
    .context("phase3 waiting for first frame while locked")??;
    anyhow::ensure!(
        matches!(first_locked.pixels, FramePixels::Black),
        "BUG: expected FramePixels::Black on connect-while-locked, got {:?}",
        std::mem::discriminant(&first_locked.pixels)
    );
    println!(
        "[PHASE 3] Fresh connect-while-locked cleanly received FramePixels::Black (frame #{})",
        first_locked.frame_id
    );
    write_sync_file(&sync_dir, "phase3_done.txt", "ok")?;

    // =========================================================================
    // PHASE 4: Unlock Recovery on Existing Open Desktop Stream
    // =========================================================================
    println!("[PHASE 4] Waiting for orchestrator to unlock VM...");
    wait_for_sync_file(&sync_dir, "trigger_unlock_done.txt", Duration::from_secs(60)).await?;
    let unlock_t0 = tokio::time::Instant::now();
    let resumed_frame = timeout(Duration::from_secs(10), async {
        loop {
            let msg: HostDesktopMsg = read_frame(&mut recv3).await?;
            if let HostDesktopMsg::Frame(f) = msg {
                if matches!(f.pixels, FramePixels::Rgba(_)) {
                    anyhow::bail!("BUG: MockCapturer RGBA frame received after unlock!");
                }
                if matches!(f.pixels, FramePixels::Jpeg(_) | FramePixels::H264 { .. }) {
                    return Ok::<_, anyhow::Error>(f);
                }
            }
        }
    })
    .await
    .context("phase4 waiting for real desktop frame after Windows unlock")??;
    let saved4 = save_live_frame(&sync_dir, "phase4_unlocked_frame", &resumed_frame.pixels)?;
    println!(
        "[PHASE 4] Auto-recovered real frame #{} ({}x{}, {saved4}) in {}ms after unlock!",
        resumed_frame.frame_id,
        resumed_frame.width,
        resumed_frame.height,
        unlock_t0.elapsed().as_millis()
    );
    // Verify post-unlock mouse control resumes (move to 256, 192 on 1024x768)
    write_frame(
        &mut send3,
        &ClientDesktopMsg::Input(InputEvent::MouseMove {
            x: 16384,
            y: 16384,
            normalized: true,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    write_sync_file(&sync_dir, "phase4_done.txt", "ok")?;
    drop(send3);
    drop(recv3);
    conn3.close();

    // =========================================================================
    // PHASE 5: Rapid Disconnect & Reconnect (x3 back-to-back, 0ms delay)
    // =========================================================================
    println!("[PHASE 5] Testing 3x rapid back-to-back reconnects (0ms delay)...");
    for round in 1..=3 {
        let t0 = tokio::time::Instant::now();
        let conn = connect_remote(&http, &server, "800001001", &target_id, &access_key).await?;
        let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 1).await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Start {
                sharp_444: true,
                vdd: false,
            },
        )
        .await?;
        let frame = timeout(Duration::from_secs(6), async {
            loop {
                let msg: HostDesktopMsg = read_frame(&mut recv).await?;
                if let HostDesktopMsg::Frame(f) = msg {
                    if matches!(f.pixels, FramePixels::Jpeg(_) | FramePixels::H264 { .. }) {
                        return Ok::<_, anyhow::Error>(f);
                    }
                }
            }
        })
        .await
        .with_context(|| format!("phase5 rapid reconnect round {round} failed"))??;
        println!(
            "[PHASE 5] Rapid reconnect #{round} OK in {}ms (frame #{}, {}x{})",
            t0.elapsed().as_millis(),
            frame.frame_id,
            frame.width,
            frame.height
        );
        drop(send);
        drop(recv);
        conn.close();
    }
    write_sync_file(&sync_dir, "phase5_done.txt", "ok")?;
    println!("=== ALL VM LOCK & RECONNECT E2E PHASES PASSED ===");
    Ok(())
}

#[tokio::test]
#[ignore = "Requires live VM miryn-desktop instance (run with --ignored --nocapture)"]
async fn vm_approval_probe() -> Result<()> {
    let server =
        env::var("MIRYN_LIVE_SERVER").unwrap_or_else(|_| "http://192.168.1.3:18787".into());
    let target_id = env::var("MIRYN_LIVE_TARGET_ID")?;
    let http = reqwest::Client::new();
    let t0 = tokio::time::Instant::now();
    let result = connect_with_bridge(BridgeConnectParams {
        http: &http,
        server_url: &server,
        client_id: "800001002",
        target_code: &target_id,
        api_token: None,
        mode: BridgeMode::Auto,
        auth: ClientAuthCredential::RequestApproval {
            caller_name: "Host-Verifier".into(),
        },
        target_addrs: Vec::new(),
    })
    .await;
    let elapsed_ms = t0.elapsed().as_millis();
    match result {
        Ok(conn) => {
            println!("APPROVAL_ACCEPTED elapsed_ms={elapsed_ms} route={:?}", conn.route);
            conn.close();
        }
        Err(error) => {
            println!("APPROVAL_REJECTED elapsed_ms={elapsed_ms} error={error:#}");
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "Requires live VM miryn-desktop instance with lock_on_connect enabled"]
async fn vm_lock_on_connect_and_input_e2e() -> Result<()> {
    use miryn_proto::MouseButton;
    use std::path::PathBuf;

    let server =
        env::var("MIRYN_LIVE_SERVER").unwrap_or_else(|_| "http://192.168.1.3:18787".into());
    let target_id = env::var("MIRYN_LIVE_TARGET_ID").unwrap_or_else(|_| "700001001".into());
    let access_key =
        env::var("MIRYN_LIVE_ACCESS_KEY").unwrap_or_else(|_| "vm-test-key-2026".into());
    let sync_dir = PathBuf::from(env::var("MIRYN_VM_SYNC_DIR")?);
    fs::create_dir_all(&sync_dir)?;
    let http = reqwest::Client::new();

    println!("[LOCK-ON-CONNECT 1] Connecting to unlocked VM host {target_id} via {server}...");
    let conn = connect_remote(&http, &server, "800001003", &target_id, &access_key).await?;
    let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 1).await?;
    write_frame(
        &mut send,
        &ClientDesktopMsg::Start {
            sharp_444: true,
            vdd: false,
        },
    )
    .await?;

    // Expect the very first frame to be FramePixels::Black (never leak live desktop before local unlock).
    let first = loop {
        match timeout(Duration::from_secs(10), read_frame::<_, HostDesktopMsg>(&mut recv))
            .await
            .context("waiting for initial locked placeholder frame")??
        {
            HostDesktopMsg::Frame(f) => break f,
            HostDesktopMsg::Displays(list) => {
                println!("[LOCK-ON-CONNECT 1] Host displays: {} entries", list.len());
            }
            _ => {}
        }
    };
    anyhow::ensure!(
        matches!(first.pixels, FramePixels::Black),
        "expected FramePixels::Black on connect when lock_on_connect=true, got {:?}",
        std::mem::discriminant(&first.pixels)
    );
    println!(
        "[LOCK-ON-CONNECT 1] Verified initial Black placeholder frame #{} ({}x{})",
        first.frame_id, first.width, first.height
    );

    // Send mouse click & keyboard input while locked — MUST be blocked.
    write_frame(
        &mut send,
        &ClientDesktopMsg::Input(InputEvent::MouseMove {
            x: 25600,
            y: 27300,
            normalized: true,
        }),
    )
    .await?;
    write_frame(
        &mut send,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }),
    )
    .await?;
    write_frame(
        &mut send,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        }),
    )
    .await?;
    for code in ["KeyB", "KeyL", "KeyO", "KeyC", "KeyK"] {
        write_frame(
            &mut send,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: true,
                ctrl: false,
                alt: false,
                shift: true,
                meta: false,
            }),
        )
        .await?;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: false,
                ctrl: false,
                alt: false,
                shift: false,
                meta: false,
            }),
        )
        .await?;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    fs::write(sync_dir.join("locked_phase_done.txt"), "locked_input_sent")?;
    println!("[LOCK-ON-CONNECT 2] Waiting for local VM unlock trigger...");
    wait_for_sync_file(&sync_dir, "local_unlock_done.txt", Duration::from_secs(30)).await?;

    // Expect live video frame to resume automatically after local unlock.
    let live = loop {
        match timeout(Duration::from_secs(12), read_frame::<_, HostDesktopMsg>(&mut recv))
            .await
            .context("waiting for live frame after local unlock")??
        {
            HostDesktopMsg::Frame(f)
                if matches!(f.pixels, FramePixels::Jpeg(_) | FramePixels::H264 { .. }) =>
            {
                break f;
            }
            HostDesktopMsg::Frame(f) if matches!(f.pixels, FramePixels::Rgba(_)) => {
                anyhow::bail!("unexpected mock RGBA frame on real Windows host");
            }
            _ => {}
        }
    };
    println!(
        "[LOCK-ON-CONNECT 3] Live frame #{} resumed after local unlock ({}x{})",
        live.frame_id, live.width, live.height
    );

    // Move mouse inside Notepad (400, 320 on 1024x768 -> norm x=25625, y=27342), click to focus, and type MIRYNOK!
    write_frame(
        &mut send,
        &ClientDesktopMsg::Input(InputEvent::MouseMove {
            x: 25625,
            y: 27342,
            normalized: true,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(120)).await;
    write_frame(
        &mut send,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(40)).await;
    write_frame(
        &mut send,
        &ClientDesktopMsg::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(180)).await;
    for code in ["KeyM", "KeyI", "KeyR", "KeyY", "KeyN", "KeyO", "KeyK"] {
        write_frame(
            &mut send,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: true,
                ctrl: false,
                alt: false,
                shift: true,
                meta: false,
            }),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(25)).await;
        write_frame(
            &mut send,
            &ClientDesktopMsg::Input(InputEvent::Key {
                code: code.into(),
                pressed: false,
                ctrl: false,
                alt: false,
                shift: false,
                meta: false,
            }),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    fs::write(sync_dir.join("unlocked_input_done.txt"), "ok")?;
    write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    conn.close();
    println!("=== VM LOCK-ON-CONNECT & REMOTE INPUT E2E PASSED ===");
    Ok(())
}

#[tokio::test]
#[ignore = "Live QUIC relay loopback probe against an external miryn-server"]
async fn live_quic_relay_input_loopback() -> Result<()> {
    use miryn_host::{
        config::{CaptureConfig, HostConfig},
        session::Host,
    };
    use miryn_proto::MouseButton;
    use std::net::{IpAddr, Ipv4Addr};

    let server = env::var("MIRYN_LIVE_SERVER").unwrap_or_else(|_| "http://8.133.212.142:8787".into());
    let api_token = env::var("MIRYN_API_TOKEN").ok();
    let host_id = "999888776";
    let client_id = "999888775";
    let access_key = "miryn-relay-probe-2026";
    let dir = env::temp_dir().join("miryn-relay-probe");
    let _ = fs::create_dir_all(&dir);

    let cfg = HostConfig {
        server_url: server.clone(),
        api_token: api_token.clone(),
        bind: (IpAddr::V4(Ipv4Addr::LOCALHOST), 0).into(),
        device_id: host_id.into(),
        name: "Miryn-Relay-Probe".into(),
        lan_ips: vec!["127.0.0.1".into()],
        access_key: access_key.into(),
        capture: CaptureConfig {
            mock: true,
            width: 640,
            height: 360,
            fps: 30,
            lock_on_connect: false,
            ..CaptureConfig::default()
        },
        recv_dir: dir,
    };

    let host = Host::bind(cfg)?;
    let host_clone = host.clone();
    let server_task = tokio::spawn(async move {
        let _ = host_clone.run().await;
    });
    tokio::time::sleep(Duration::from_secs(2)).await;

    let http = reqwest::Client::new();
    let conn = connect_with_bridge(BridgeConnectParams {
        http: &http,
        server_url: &server,
        client_id,
        target_code: host_id,
        api_token: api_token.as_deref(),
        mode: BridgeMode::ServerRelay,
        auth: ClientAuthCredential::Password(access_key.into()),
        target_addrs: vec![],
    })
    .await?;
    println!("Relay connected via {:?} (rtt={:?})", conn.route, conn.connection.rtt());
    assert_eq!(conn.route, Route::Relay);

    let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 10).await?;
    write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444: true, vdd: false }).await?;
    let first = loop {
        match timeout(Duration::from_secs(8), read_frame::<_, HostDesktopMsg>(&mut recv)).await?? {
            HostDesktopMsg::Frame(f) => break f,
            HostDesktopMsg::Displays(d) => println!("Displays: {}", d.len()),
            HostDesktopMsg::Error(e) => anyhow::bail!("host error: {e}"),
            _ => {}
        }
    };
    println!("First relay frame #{}: {}x{}", first.frame_id, first.width, first.height);

    // Send codec preference + 3 moves + click down/up + key down/up
    write_frame(&mut send, &ClientDesktopMsg::SetCodecPreference { prefer_h264: true, target_fps: 60 }).await?;
    for i in 0..3 {
        write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::MouseMove { x: 10000 + i * 5000, y: 20000, normalized: true })).await?;
    }
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::MouseButton { button: MouseButton::Left, pressed: true })).await?;
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::MouseButton { button: MouseButton::Left, pressed: false })).await?;
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::Key { code: "KeyA".into(), pressed: true, ctrl: false, alt: false, shift: false, meta: false })).await?;
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::Key { code: "KeyA".into(), pressed: false, ctrl: false, alt: false, shift: false, meta: false })).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let diag = host.input_diagnostics();
    println!("Relay Host Input Diagnostics: {diag:?}");
    assert_eq!(diag.received_moves, 3, "expected 3 moves over live QUIC relay");
    assert_eq!(diag.received_buttons, 2, "expected 2 buttons over live QUIC relay");
    assert_eq!(diag.received_keys, 2, "expected 2 keys over live QUIC relay");
    assert_eq!(diag.injected_ok, 7, "expected 7 injected events");

    write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    conn.close();
    server_task.abort();
    println!("=== LIVE QUIC RELAY INPUT LOOPBACK PASSED ===");
    Ok(())
}

#[tokio::test]
#[ignore = "Live TCP/WebSocket relay loopback probe against an external miryn-server"]
async fn live_tcp_ws_relay_input_loopback() -> Result<()> {
    use miryn_host::{
        config::{CaptureConfig, HostConfig},
        connection::connect_via_tcp_relay,
        session::Host,
    };
    use miryn_proto::MouseButton;
    use std::net::{IpAddr, Ipv4Addr};

    let server = env::var("MIRYN_LIVE_SERVER").unwrap_or_else(|_| "http://8.133.212.142:8787".into());
    let api_token = env::var("MIRYN_API_TOKEN").ok();
    let host_id = "999888774";
    let client_id = "999888773";
    let access_key = "miryn-tcp-relay-probe-2026";
    let dir = env::temp_dir().join("miryn-tcp-relay-probe");
    let _ = fs::create_dir_all(&dir);

    let cfg = HostConfig {
        server_url: server.clone(),
        api_token: api_token.clone(),
        bind: (IpAddr::V4(Ipv4Addr::LOCALHOST), 0).into(),
        device_id: host_id.into(),
        name: "Miryn-TCP-Relay-Probe".into(),
        lan_ips: vec!["127.0.0.1".into()],
        access_key: access_key.into(),
        capture: CaptureConfig {
            mock: true,
            width: 640,
            height: 360,
            fps: 30,
            lock_on_connect: false,
            ..CaptureConfig::default()
        },
        recv_dir: dir,
    };

    let host = Host::bind(cfg)?;
    let host_clone = host.clone();
    let server_task = tokio::spawn(async move {
        let _ = host_clone.run().await;
    });
    tokio::time::sleep(Duration::from_secs(2)).await;

    let http = reqwest::Client::new();
    let conn = connect_via_tcp_relay(
        &http,
        &server,
        client_id,
        host_id,
        access_key,
        api_token.as_deref(),
    )
    .await?;
    println!(
        "TCP/WS Relay connected via {:?} (rtt={:?}, cert={:?})",
        conn.route,
        conn.connection.rtt(),
        conn.host_certificate_sha256().as_deref().map(|s| &s[..12])
    );
    assert_eq!(conn.route, Route::TcpRelay);
    assert!(conn.host_certificate_sha256().is_some());

    let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 10).await?;
    write_frame(&mut send, &ClientDesktopMsg::Start { sharp_444: true, vdd: false }).await?;
    let first = loop {
        match timeout(Duration::from_secs(8), read_frame::<_, HostDesktopMsg>(&mut recv)).await?? {
            HostDesktopMsg::Frame(f) => break f,
            HostDesktopMsg::Displays(d) => println!("Displays: {}", d.len()),
            HostDesktopMsg::Error(e) => anyhow::bail!("host error: {e}"),
            _ => {}
        }
    };
    println!("First TCP/WS relay frame #{}: {}x{}", first.frame_id, first.width, first.height);

    for i in 0..3 {
        write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::MouseMove { x: 12000 + i * 4000, y: 22000, normalized: true })).await?;
    }
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::MouseButton { button: MouseButton::Left, pressed: true })).await?;
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::MouseButton { button: MouseButton::Left, pressed: false })).await?;
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::Key { code: "KeyT".into(), pressed: true, ctrl: false, alt: false, shift: false, meta: false })).await?;
    write_frame(&mut send, &ClientDesktopMsg::Input(InputEvent::Key { code: "KeyT".into(), pressed: false, ctrl: false, alt: false, shift: false, meta: false })).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let diag = host.input_diagnostics();
    println!("TCP/WS Relay Host Input Diagnostics: {diag:?}");
    assert_eq!(diag.received_moves, 3);
    assert_eq!(diag.received_buttons, 2);
    assert_eq!(diag.received_keys, 2);
    assert_eq!(diag.injected_ok, 7);

    write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
    conn.close();
    server_task.abort();
    println!("=== LIVE TCP/WS RELAY INPUT LOOPBACK PASSED ===");
    Ok(())
}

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

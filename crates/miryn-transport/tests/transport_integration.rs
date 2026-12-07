use std::{
    net::{SocketAddr, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use chrono::{TimeDelta, Utc};
use miryn_proto::{
    AsyncTransport, AudioFramePacket, AuthSigner, CandidateKind, ControlMessage, EndpointCandidate,
    InputEvent, LinkQuality, MeshKind, MeshPeer, MeshProvider, QualityMode, RelayRole, RelayTicket,
    StreamChannel, VideoCodec, VideoFramePacket, MESH_SAFE_QUIC_MTU,
};
use miryn_server::quic_relay::QuicRelayServer;
use miryn_transport::{
    happy_eyeballs::{RouteCandidate, RouteProber, TransportEngine},
    mtu::MtuController,
    quic::{build_server_endpoint, MirynQuicSession},
    AbrController,
};
use quinn::Endpoint;
use tokio::time::timeout;

const TEST_TIMEOUT: Duration = Duration::from_secs(12);

struct EncryptedLoopback;

#[async_trait::async_trait]
impl MeshProvider for EncryptedLoopback {
    fn kind(&self) -> MeshKind {
        MeshKind::EasyTier
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn discover_peers(&self) -> Result<Vec<MeshPeer>> {
        Ok(Vec::new())
    }

    async fn dial_peer(&self, _: &str, _: u16) -> Result<Box<dyn AsyncTransport>> {
        anyhow::bail!("loopback fixture exposes QUIC directly")
    }
}

fn video(frame_id: u64, is_keyframe: bool, size: usize) -> VideoFramePacket {
    VideoFramePacket {
        frame_id,
        timestamp_us: 100,
        width: 1920,
        height: 1080,
        codec: VideoCodec::H264,
        quality_mode: QualityMode::SmoothMotion420,
        is_keyframe,
        payload: vec![0xa5; size],
        lightweight_tag: None,
    }
}

fn audio() -> AudioFramePacket {
    AudioFramePacket {
        seq: 5,
        timestamp_us: 200,
        sample_rate: 48000,
        channels: 2,
        opus_payload: vec![4, 5, 6],
    }
}

fn endpoint(addr: SocketAddr, kind: CandidateKind) -> EndpointCandidate {
    EndpointCandidate {
        addr: addr.ip().to_string(),
        port: addr.port(),
        kind,
    }
}

async fn accept_direct(
    server: Endpoint,
    signer: AuthSigner,
    skip_app_encryption: bool,
    mtu: MtuController,
) -> Result<MirynQuicSession> {
    let connection = server
        .accept()
        .await
        .context("direct server closed")?
        .await?;
    MirynQuicSession::accept_direct(connection, signer, skip_app_encryption, &mtu).await
}

async fn exchange_control(
    client: &MirynQuicSession,
    host: &MirynQuicSession,
    link: LinkQuality,
) -> Result<()> {
    client
        .send_control(&ControlMessage::LinkHeartbeat {
            seq: 4,
            sent_ms: 900,
            link_quality: link.clone(),
        })
        .await?;
    assert!(
        matches!(host.recv_control().await?, ControlMessage::LinkHeartbeat {
        seq: 4, sent_ms: 900, link_quality,
    } if link_quality == link)
    );
    host.send_control(&ControlMessage::LinkHeartbeatAck {
        seq: 4,
        echo_ms: 900,
    })
    .await?;
    assert!(matches!(
        client.recv_control().await?,
        ControlMessage::LinkHeartbeatAck {
            seq: 4,
            echo_ms: 900
        }
    ));
    Ok(())
}

async fn exchange_input(client: &MirynQuicSession, host: &MirynQuicSession) -> Result<()> {
    client
        .send_input(&InputEvent::MouseMove {
            x: 11,
            y: 22,
            normalized: true,
        })
        .await?;
    client
        .send_input(&InputEvent::MouseWheel { dx: 0, dy: 3 })
        .await?;
    assert!(matches!(
        host.recv_input().await?,
        InputEvent::MouseMove {
            x: 11,
            y: 22,
            normalized: true
        }
    ));
    assert!(matches!(
        host.recv_input().await?,
        InputEvent::MouseWheel { dx: 0, dy: 3 }
    ));
    Ok(())
}

#[tokio::test]
async fn direct_quic_multistream_and_mesh_authentication() -> Result<()> {
    timeout(TEST_TIMEOUT, async {
        let signer = AuthSigner::new(b"integration-mesh-auth".as_slice());
        let mtu = MtuController::mesh();
        let (server, certificate) = build_server_endpoint("127.0.0.1:0".parse()?, &mtu)?;
        let addr = server.local_addr()?;
        let engine =
            TransportEngine::new(RouteProber::default().with_direct_roots(vec![certificate]));
        let candidate = RouteCandidate::Mesh {
            endpoint: endpoint(addr, CandidateKind::Mesh(MeshKind::EasyTier)),
            provider: Arc::new(EncryptedLoopback),
            direct: true,
        };
        let candidates = [candidate];
        let (route, host) = tokio::try_join!(
            engine.connect_best(&candidates, signer.clone()),
            accept_direct(server.clone(), signer.clone(), true, mtu),
        )?;
        assert!(matches!(
            route.quality,
            LinkQuality::MeshP2P {
                provider: MeshKind::EasyTier,
                ..
            }
        ));
        let client = route.session;
        assert!(client.skip_app_encryption);
        exchange_control(&client, &host, route.quality).await?;

        let frame = video(1, false, 128);
        client.send_video_frame(&frame).await?;
        let received = host.recv_video_frame().await?;
        assert_eq!(received.frame_id, 1);
        assert_eq!(received.payload, frame.payload);
        assert!(host.verify_video_frame(&received));
        assert_eq!(
            received.lightweight_tag,
            Some(signer.compute_lightweight_tag(1, &frame.payload))
        );

        let mut forged = received;
        forged.payload[0] ^= 1;
        let mut wire = vec![StreamChannel::Video as u8];
        bincode::serialize_into(&mut wire, &forged)?;
        client.connection().send_datagram(wire.into())?;
        let error = host
            .recv_video_frame()
            .await
            .expect_err("tampered video tag was accepted");
        assert!(error.to_string().contains("authentication tag"));

        for frame in [video(2, true, 40), video(3, false, 8000)] {
            host.send_video_frame(&frame).await?;
            let received = client.recv_video_frame().await?;
            assert_eq!(received.frame_id, frame.frame_id);
            assert_eq!(received.is_keyframe, frame.is_keyframe);
            assert_eq!(received.payload, frame.payload);
            assert!(client.verify_video_frame(&received));
        }
        assert_eq!(host.connection().stats().frame_tx.datagram, 0);
        assert!(client.connection().stats().frame_tx.datagram >= 2);

        host.send_audio_frame(&audio()).await?;
        assert_eq!(
            client.recv_audio_frame().await?.opus_payload,
            audio().opus_payload
        );
        exchange_input(&client, &host).await?;

        let (mut file, mut file_reply) = client.open_file_stream().await?;
        let (mut ssh, mut ssh_reply) = client.open_ssh_stream().await?;
        file.write_all(b"file").await?;
        ssh.write_all(b"ssh").await?;
        file.finish()?;
        ssh.finish()?;
        let (mut ssh_return, mut ssh_data) = host.accept_ssh_stream().await?;
        let (mut file_return, mut file_data) = host.accept_file_stream().await?;
        assert_eq!(ssh_data.read_to_end(16).await?, b"ssh");
        assert_eq!(file_data.read_to_end(16).await?, b"file");
        ssh_return.write_all(b"ssh ack").await?;
        file_return.write_all(b"file ack").await?;
        ssh_return.finish()?;
        file_return.finish()?;
        assert_eq!(ssh_reply.read_to_end(16).await?, b"ssh ack");
        assert_eq!(file_reply.read_to_end(16).await?, b"file ack");

        client.rebind(UdpSocket::bind("127.0.0.1:0")?)?;
        exchange_control(&client, &host, LinkQuality::LanDirect { rtt_ms: 1 }).await?;
        server.close(0u32.into(), b"test complete");
        Ok(())
    })
    .await
    .context("direct QUIC test timed out")?
}

fn ticket(addr: SocketAddr, id: &str, signer: &AuthSigner) -> RelayTicket {
    let ttl = TimeDelta::minutes(10);
    RelayTicket {
        session_id: id.into(),
        relay_addr: addr.to_string(),
        token: signer.issue_token(id, "relay", ttl),
        expires_at: Utc::now() + ttl,
    }
}

#[tokio::test]
async fn happy_eyeballs_selects_direct_and_falls_back_to_real_relay() -> Result<()> {
    timeout(TEST_TIMEOUT, async {
        let signer = AuthSigner::new(b"integration-relay-auth".as_slice());
        let relay = QuicRelayServer::bind("127.0.0.1:0".parse()?, signer.clone())?;
        let relay_addr = relay.local_addr()?;
        let relay_task = {
            let relay = relay.clone();
            tokio::spawn(async move { relay.run().await })
        };
        let direct_mtu = MtuController::direct();
        let (direct_server, certificate) =
            build_server_endpoint("127.0.0.1:0".parse()?, &direct_mtu)?;
        let direct_addr = direct_server.local_addr()?;
        let mut engine = TransportEngine::new(
            RouteProber::default()
                .with_direct_roots(vec![certificate])
                .with_timeout(Duration::from_millis(600)),
        );
        let lan = RouteCandidate::Direct(endpoint(direct_addr, CandidateKind::Lan));
        let relay_candidate = |ticket| RouteCandidate::Relay {
            endpoint: endpoint(relay_addr, CandidateKind::ServerRelay),
            ticket,
            device_id: "222333444".into(),
            role: RelayRole::Client,
            node: "loopback".into(),
        };

        let first_ticket = ticket(relay_addr, "direct-race", &signer);
        let waiting = engine
            .connect_via_relay(
                relay_addr,
                &first_ticket,
                "111222333",
                RelayRole::Host,
                signer.clone(),
            )
            .await?;
        let candidates = [relay_candidate(first_ticket), lan.clone()];
        let (direct, direct_host) = tokio::try_join!(
            engine.connect_best(&candidates, signer.clone()),
            accept_direct(direct_server.clone(), signer.clone(), false, direct_mtu),
        )?;
        assert!(matches!(direct.quality, LinkQuality::LanDirect { .. }));
        exchange_control(&direct.session, &direct_host, direct.quality.clone()).await?;
        assert!(engine.update_link(&direct.quality, 0.0).is_none());
        waiting.connection().closed().await;
        direct_server.close(0u32.into(), b"force relay fallback");

        let second_ticket = ticket(relay_addr, "relay-fallback", &signer);
        let host = engine
            .connect_via_relay(
                relay_addr,
                &second_ticket,
                "111222333",
                RelayRole::Host,
                signer.clone(),
            )
            .await?;
        let candidates = [lan, relay_candidate(second_ticket)];
        assert!(!AbrController::should_migrate(0.05));
        assert!(AbrController::should_migrate(0.051));
        let relayed = engine
            .reprobe_on_loss(0.051, &candidates, signer.clone())
            .await?
            .context("packet loss did not trigger a route probe")?;
        assert!(
            matches!(&relayed.quality, LinkQuality::ServerRelay { node, .. } if node == "loopback")
        );
        assert_eq!(relay.active_relays(), 1);
        assert!(!relayed.session.skip_app_encryption);
        exchange_control(&relayed.session, &host, relayed.quality.clone()).await?;

        let started = Instant::now();
        let downshift = engine.update_link(&relayed.quality, 0.051);
        assert!(started.elapsed() < Duration::from_millis(10));
        assert!(matches!(
            downshift,
            Some(ControlMessage::AbrHint {
                target_bitrate_kbps: 2500,
                target_fps: 30,
                ..
            })
        ));
        relayed
            .session
            .send_control(&downshift.context("missing relay ABR hint")?)
            .await?;
        assert!(matches!(
            host.recv_control().await?,
            ControlMessage::AbrHint {
                target_bitrate_kbps: 2500,
                target_fps: 30,
                ..
            }
        ));
        assert!(matches!(
            engine.update_link(&direct.quality, 0.0),
            Some(ControlMessage::AbrHint {
                target_bitrate_kbps: 15000,
                target_fps: 60,
                ..
            })
        ));

        relayed
            .session
            .send_video_frame(&video(4, false, 128))
            .await?;
        let datagram = host.recv_video_frame().await?;
        assert_eq!(datagram.frame_id, 4);
        assert!(datagram.lightweight_tag.is_none());
        host.send_video_frame(&video(5, true, 4000)).await?;
        assert_eq!(relayed.session.recv_video_frame().await?.frame_id, 5);
        host.send_audio_frame(&audio()).await?;
        assert_eq!(relayed.session.recv_audio_frame().await?.seq, 5);
        exchange_input(&relayed.session, &host).await?;

        let mesh = MtuController::for_link(
            &LinkQuality::MeshP2P {
                provider: MeshKind::EasyTier,
                rtt_ms: 7,
            },
            false,
        );
        assert_eq!(mesh.payload_mtu(), MESH_SAFE_QUIC_MTU);
        assert_eq!(mesh.quic_mtu(), 1200);
        assert_eq!(MtuController::mesh_with_mtu(900).payload_mtu(), 1180);
        assert_eq!(MtuController::mesh_with_mtu(1600).payload_mtu(), 1200);
        let mut direct_mtu = MtuController::direct();
        assert_eq!(direct_mtu.payload_mtu(), 1350);
        for _ in 0..10 {
            direct_mtu.record_packet_loss(0.06);
        }
        assert_eq!(direct_mtu.payload_mtu(), 1180);
        assert_eq!(direct_mtu.quic_mtu(), 1200);

        relay.close();
        relay_task.await??;
        Ok(())
    })
    .await
    .context("dual-path QUIC test timed out")?
}

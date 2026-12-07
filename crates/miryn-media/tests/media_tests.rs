use miryn_media::{
    encoder::{EncoderProber, SoftwareFallbackEncoder, VideoEncoder},
    input::{InputInjector, MockInputInjector},
    vdd::VddController,
    wol::{build_magic_packet, parse_mac_address, send_wol_packet},
};
use miryn_proto::{InputEvent, PlatformKind, VddAction, VideoEncoderKind};
use std::time::Duration;

#[cfg(feature = "mock")]
#[tokio::test]
async fn sixty_hz_mock_pipeline_roundtrips_both_quality_modes() -> anyhow::Result<()> {
    use miryn_media::{
        capture::mock::MockCapturer, encoder::MockEncoder, MediaEngine, ScreenCapturer,
    };
    use miryn_proto::QualityMode;
    use tokio::time::{interval, timeout};

    let mut engine = MediaEngine::new(
        Box::new(MockCapturer::new(320, 180)),
        Box::new(SoftwareFallbackEncoder::new()),
    );
    let mut reference = MockCapturer::new(320, 180);
    engine.set_quality_mode(QualityMode::SharpText444);
    let mut cadence = interval(Duration::from_nanos(1_000_000_000 / MockCapturer::FPS));
    let mut first_timestamp = 0;
    timeout(Duration::from_secs(5), async {
        for index in 0..MockCapturer::FPS {
            cadence.tick().await;
            if index == 30 {
                engine.set_quality_mode(QualityMode::SmoothMotion420);
                engine.set_bitrate_kbps(4_000);
            }
            let (packet, sender_latency) = engine.capture_and_encode(false)?;
            if index == 0 {
                first_timestamp = packet.timestamp_us;
            }
            assert_eq!(packet.frame_id, index);
            assert_eq!(
                packet.timestamp_us - first_timestamp,
                index * 1_000_000 / MockCapturer::FPS
            );
            assert_eq!(
                packet.quality_mode,
                if index < 30 {
                    QualityMode::SharpText444
                } else {
                    QualityMode::SmoothMotion420
                }
            );
            assert!(packet.is_keyframe);
            assert!(packet.payload.len() < 320 * 180 * 4);

            let (decoded, latency) =
                MediaEngine::decode(&packet, sender_latency, Duration::from_millis(4))?;
            let expected = reference.capture_frame()?;
            assert_eq!(decoded.rgba, expected.rgba);
            assert_eq!(
                (decoded.width, decoded.height, decoded.stride),
                (320, 180, 1280)
            );
            assert_eq!(decoded.timestamp_us, packet.timestamp_us);
            for measured in [latency.capture_ms, latency.encode_ms, latency.decode_ms] {
                assert!(measured.is_finite() && measured > 0.0);
            }
            assert_eq!(latency.network_ms, 4.0);
            assert_eq!(
                latency.total_ms,
                latency.capture_ms + latency.encode_ms + latency.network_ms + latency.decode_ms
            );
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(reference.frame_count(), 60);

    let frame = reference.capture_frame()?;
    let mut mock = MockEncoder::new();
    let packet = mock.encode(&frame, false)?;
    assert_eq!(packet.payload, frame.rgba);
    assert_eq!(miryn_media::decode_frame_packet(&packet)?, frame);
    Ok(())
}

#[tokio::test]
async fn hardware_probe_times_out_then_tries_next_candidate_and_falls_back() {
    use std::{future, sync::Mutex, time::Instant};
    use VideoEncoderKind::*;

    let attempts = Mutex::new(Vec::new());
    let start = Instant::now();
    let encoder = tokio::time::timeout(
        Duration::from_secs(3),
        EncoderProber::probe_with(PlatformKind::LinuxWayland, |kind| {
            attempts.lock().unwrap().push((kind, start.elapsed()));
            async move {
                if kind == VaApi {
                    future::pending::<()>().await;
                }
                anyhow::bail!("test hardware is unavailable");
            }
        }),
    )
    .await
    .expect("unresponsive hardware must not block the fallback");
    let attempts = attempts.into_inner().unwrap();
    assert_eq!(EncoderProber::PROBE_TIMEOUT, Duration::from_millis(100));
    assert_eq!(
        attempts.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
        [VaApi, Nvenc]
    );
    assert!(attempts[1].1 - attempts[0].1 >= Duration::from_millis(99));
    assert_eq!(encoder.kind(), OpenH264Software);
    assert_eq!(
        EncoderProber::candidates(PlatformKind::Windows),
        [Nvenc, IntelQsv, AmdAmf, OpenH264Software]
    );
}

#[test]
fn software_frame_padding_and_corruption() -> anyhow::Result<()> {
    let frame = miryn_media::RawFrame {
        width: 1,
        height: 2,
        timestamp_us: 123,
        stride: 8,
        rgba: vec![1, 2, 3, 255, 99, 99, 99, 99, 4, 5, 6, 255],
    };
    let mut packet = SoftwareFallbackEncoder::new().encode(&frame, true)?;
    assert_eq!(
        miryn_media::decode_frame_packet(&packet)?.rgba,
        [1, 2, 3, 255, 4, 5, 6, 255]
    );
    packet.payload.truncate(3);
    assert!(miryn_media::decode_frame_packet(&packet).is_err());
    Ok(())
}

#[tokio::test]
async fn wol_magic_packet_over_udp() -> anyhow::Result<()> {
    use tokio::{net::UdpSocket, time::timeout};

    let address = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
    assert_eq!(parse_mac_address("AA:BB:CC:DD:EE:FF")?, address);
    assert_eq!(parse_mac_address("aa-bb-cc-dd-ee-ff")?, address);
    assert!(parse_mac_address("AA:BB-CC:DD:EE:FF").is_err());
    assert!(parse_mac_address("+A:BB:CC:DD:EE:FF").is_err());
    let packet = build_magic_packet(address);
    assert_eq!(packet.len(), 102);
    assert_eq!(&packet[..6], &[0xff; 6]);
    assert_eq!(&packet[6..], &address.repeat(16));

    let listener = UdpSocket::bind("127.0.0.1:0").await?;
    send_wol_packet("AA:BB:CC:DD:EE:FF", Some(listener.local_addr()?)).await?;
    let mut received = [0; 128];
    for _ in 0..2 {
        let (len, _) = timeout(Duration::from_secs(2), listener.recv_from(&mut received)).await??;
        assert_eq!(&received[..len], &packet);
    }
    Ok(())
}

#[test]
fn vdd_state_and_mock_input() -> anyhow::Result<()> {
    let mut vdd = VddController::with_driver_status(false);
    assert!(!vdd.apply(VddAction::QueryStatus)?.active);
    let status = vdd.apply(VddAction::CreateVirtualDisplay {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
    })?;
    assert!(status.active);
    assert!(!status.driver_installed);
    assert_eq!(
        (status.width, status.height, status.refresh_hz),
        (1920, 1080, 60)
    );
    vdd.set_privacy_curtain(true);
    assert!(vdd.privacy_curtain());
    let removed = vdd.apply(VddAction::RemoveVirtualDisplay)?;
    assert!(!removed.active);
    assert_eq!(
        (removed.width, removed.height, removed.refresh_hz),
        (0, 0, 0)
    );
    vdd.set_privacy_curtain(false);
    assert!(!vdd.privacy_curtain());

    let input = MockInputInjector::default();
    input.inject(&InputEvent::MouseMove {
        x: 123,
        y: 456,
        normalized: true,
    })?;
    input.inject(&InputEvent::Key {
        code: "KeyA".into(),
        pressed: true,
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
    })?;
    let events = input.events();
    assert_eq!(events.len(), 2);
    assert!(matches!(
        events[0],
        InputEvent::MouseMove {
            x: 123,
            y: 456,
            normalized: true
        }
    ));
    assert!(matches!(&events[1], InputEvent::Key { code, pressed: true, .. } if code == "KeyA"));
    Ok(())
}

#[cfg(feature = "mock")]
#[test]
fn privacy_curtain_blacks_out_encoded_frames_and_restores_capture() -> anyhow::Result<()> {
    use miryn_media::{capture::mock::MockCapturer, MediaEngine};

    let mut engine = MediaEngine::new(
        Box::new(MockCapturer::new(32, 24)),
        Box::new(SoftwareFallbackEncoder::new()),
    );
    let (visible, _) = engine.capture_and_encode(false)?;
    engine.vdd().set_privacy_curtain(true);
    let (black, _) = engine.capture_and_encode(false)?;
    assert_ne!(black.payload, visible.payload);
    assert!(miryn_media::decode_frame_packet(&black)?
        .rgba
        .as_chunks::<4>().0.iter()
        .all(|pixel| *pixel == [0, 0, 0, 255]));
    engine.vdd().set_privacy_curtain(false);
    let (restored, _) = engine.capture_and_encode(false)?;
    assert!(miryn_media::decode_frame_packet(&restored)?
        .rgba
        .as_chunks::<4>().0.iter()
        .any(|pixel| *pixel != [0, 0, 0, 255]));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn linux_session_routing_honors_explicit_session_then_display_variables() {
    use miryn_media::capture::linux_capture::{
        create_capturer, session_kind, HeadlessSessionError,
    };
    use PlatformKind::*;

    assert_eq!(session_kind(Some("x11"), true, true), LinuxX11);
    assert_eq!(session_kind(Some("wayland"), false, true), LinuxWayland);
    assert_eq!(session_kind(None, true, true), LinuxWayland);
    assert_eq!(session_kind(None, false, true), LinuxX11);
    let result = create_capturer(session_kind(Some("tty"), false, false));
    let error = result.err().expect("headless error");
    assert_eq!(
        error
            .downcast_ref::<HeadlessSessionError>()
            .unwrap()
            .platform(),
        LinuxHeadless
    );
}

#[cfg(target_os = "windows")]
#[test]
fn windows_virtual_key_mapping() {
    use miryn_media::input::virtual_key;

    assert_eq!(virtual_key("KeyA").unwrap().0, 0x41);
    assert_eq!(virtual_key("Digit9").unwrap().0, 0x39);
    assert_eq!(virtual_key("ArrowLeft").unwrap().0, 0x25);
    assert_eq!(virtual_key("Numpad1").unwrap().0, 0x61);
    assert!(virtual_key("Unknown").is_none());
}

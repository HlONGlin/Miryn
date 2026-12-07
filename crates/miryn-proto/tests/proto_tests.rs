use chrono::Duration;
use miryn_proto::{
    format_device_id, hash_access_key, normalize_device_id, read_frame, write_frame, AuthSigner,
    ControlMessage, LinkQuality, MeshKind, QualityMode, PROTOCOL_VERSION,
};

#[test]
fn device_id_normalization_and_formatting() {
    assert_eq!(normalize_device_id("842 910-335"), "842910335");
    assert_eq!(format_device_id("842910335"), "842 910 335");
    assert_eq!(format_device_id("842 910 335"), "842 910 335");
}

#[test]
fn link_quality_ordering_prefers_direct_paths() {
    let lan = LinkQuality::LanDirect { rtt_ms: 2 };
    let mesh_p2p = LinkQuality::MeshP2P {
        provider: MeshKind::EasyTier,
        rtt_ms: 14,
    };
    let server_p2p = LinkQuality::ServerP2P { rtt_ms: 18 };
    let mesh_relay = LinkQuality::MeshRelay {
        provider: MeshKind::Tailscale,
        rtt_ms: 30,
    };
    let server_relay = LinkQuality::ServerRelay {
        node: "cn-shanghai".into(),
        rtt_ms: 25,
    };

    assert!(lan.preference_score() < mesh_p2p.preference_score());
    assert!(mesh_p2p.preference_score() < server_p2p.preference_score());
    assert!(server_p2p.preference_score() < mesh_relay.preference_score());
    assert!(mesh_relay.preference_score() < server_relay.preference_score());
    assert!(!lan.is_relay());
    assert!(server_relay.is_relay());
    assert!(mesh_p2p.is_mesh_encrypted());
}

#[test]
fn auth_signer_tokens_and_lightweight_tags() {
    let signer = AuthSigner::new(b"miryn-test-secret");
    let token = signer.issue_token("842910335", "device", Duration::minutes(5));
    let claims = signer.verify_token(&token).expect("token should verify");
    assert_eq!(claims.subject, "842910335");
    assert_eq!(claims.scope, "device");

    let tag = signer.compute_lightweight_tag(42, b"frame-payload");
    assert!(signer.verify_lightweight_tag(42, b"frame-payload", &tag));
    assert!(!signer.verify_lightweight_tag(43, b"frame-payload", &tag));

    let h1 = hash_access_key("842910335", "s3cr3t");
    let h2 = hash_access_key("842910335", "s3cr3t");
    assert_eq!(h1, h2);
    assert_ne!(h1, hash_access_key("842910335", "other"));
}

#[tokio::test]
async fn framed_bincode_roundtrip() {
    let (mut client, mut server) = tokio::io::duplex(4096);
    let msg = ControlMessage::AuthHello {
        protocol_version: PROTOCOL_VERSION,
        device_id: "842910335".into(),
        token: "tok".into(),
        skip_app_encryption: true,
    };
    let send_task = tokio::spawn(async move {
        write_frame(&mut client, &msg).await.unwrap();
        write_frame(
            &mut client,
            &ControlMessage::QualityModeChange(QualityMode::SharpText444),
        )
        .await
        .unwrap();
    });

    let first: ControlMessage = read_frame(&mut server).await.unwrap();
    let second: ControlMessage = read_frame(&mut server).await.unwrap();
    send_task.await.unwrap();

    assert!(matches!(
        first,
        ControlMessage::AuthHello {
            skip_app_encryption: true,
            ..
        }
    ));
    assert!(matches!(
        second,
        ControlMessage::QualityModeChange(QualityMode::SharpText444)
    ));
}

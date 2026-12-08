use std::sync::Arc;

use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use miryn_mesh::{
    easytier::{EasyTierConfig, ForwardProtocol, PortForwardRule},
    netbird::parse_peers_json,
    tailscale::{parse_status, parse_status_json},
    wireguard::parse_wg_conf,
    zerotier::parse_networks_json,
    EasyTierProvider, MeshManager, WireGuardProvider,
};
use miryn_proto::{MeshKind, MeshProvider};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};

#[test]
fn easytier_builds_driverless_cli_arguments() -> Result<()> {
    let provider = EasyTierProvider::new(EasyTierConfig {
        network_name: "test-mesh".into(),
        network_secret: "test-secret".into(),
        peers: vec![
            "udp://127.0.0.1:11010".into(),
            "ws://127.0.0.1:11011".into(),
        ],
        listeners: vec!["tcp://0.0.0.0:11012".into()],
        port_forwards: vec![
            PortForwardRule {
                protocol: ForwardProtocol::Tcp,
                bind_addr: "127.0.0.1:9000".parse()?,
                destination: "10.44.0.2:22".parse()?,
            },
            PortForwardRule {
                protocol: ForwardProtocol::Udp,
                bind_addr: "127.0.0.1:9001".parse()?,
                destination: "10.44.0.2:8788".parse()?,
            },
        ],
        ..EasyTierConfig::default()
    });
    assert!(provider.is_encrypted_tunnel());
    assert_eq!(
        provider.build_cli_args(),
        [
            "--no-tun",
            "--network-name",
            "test-mesh",
            "--network-secret",
            "test-secret",
            "--rpc-portal",
            "127.0.0.1:15888",
            "--peers",
            "udp://127.0.0.1:11010",
            "ws://127.0.0.1:11011",
            "--listeners",
            "tcp://0.0.0.0:11012",
            "--port-forward",
            "tcp://127.0.0.1:9000/10.44.0.2:22",
            "udp://127.0.0.1:9001/10.44.0.2:8788",
        ]
    );
    Ok(())
}

#[test]
fn tailscale_parses_direct_and_derp_routes() -> Result<()> {
    let peers = parse_status_json(
        r#"{
      "Self": {"ID": "local", "TailscaleIPs": ["100.70.0.1"]},
      "Peer": {
        "nodekey:a": {"ID": "direct", "HostName": "workstation", "TailscaleIPs": ["fd7a::2", "100.70.0.2"], "CurAddr": "10.0.0.20:41641", "Relay": "ord"},
        "nodekey:b": {"DNSName": "laptop.example.ts.net.", "TailscaleIPs": ["fd7a::3"], "CurAddr": "", "Relay": "iad"},
        "nodekey:c": {"ID": "local", "TailscaleIPs": ["100.70.0.1"]},
        "nodekey:d": {"ID": "without-address", "TailscaleIPs": null}
      }
    }"#,
    )?;
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].provider, MeshKind::Tailscale);
    assert_eq!(peers[0].peer_id, "direct");
    assert_eq!(peers[0].virtual_ip, "100.70.0.2");
    assert!(peers[0].direct);
    assert!(peers[0].relay_node.is_none());
    assert_eq!(peers[1].peer_id, "nodekey:b");
    assert_eq!(peers[1].hostname, "laptop.example.ts.net.");
    assert_eq!(peers[1].virtual_ip, "fd7a::3");
    assert_eq!(peers[1].relay_node.as_deref(), Some("iad"));
    assert!(!peers[1].direct);
    assert!(parse_status_json(r#"{"Peer": null}"#)?.is_empty());
    Ok(())
}

#[test]
fn tailscale_filters_offline_peers_and_reads_both_local_address_fields() -> Result<()> {
    let status = parse_status(
        r#"{
      "BackendState":"Running",
      "TailscaleIPs":["fd7a:115c:a1e0::1"],
      "Self":{"ID":"self","TailscaleIPs":["100.70.0.1","fd7a:115c:a1e0::1"]},
      "Peer":{
        "online":{"Online":true,"TailscaleIPs":["100.70.0.2"]},
        "offline":{"Online":false,"TailscaleIPs":["100.70.0.3"]}
      }
    }"#,
    )?;
    assert!(status.running);
    assert_eq!(status.addresses.len(), 2);
    assert_eq!(status.addresses[0].to_string(), "100.70.0.1");
    assert_eq!(status.peers.len(), 1);
    assert_eq!(status.peers[0].peer_id, "online");
    Ok(())
}

#[test]
fn zerotier_parses_local_network_memberships() -> Result<()> {
    let peers = parse_networks_json(
        r#"[
      {"id": "abcdef0123456789", "name": "lab", "status": "OK", "assignedAddresses": ["fd12::8/64", "192.168.192.8/24"]},
      {"nwid": "1234567890abcdef", "name": "ipv6", "status": "OK", "assignedAddresses": ["fd12::9/64"]},
      {"id": "pending", "status": "REQUESTING_CONFIGURATION", "assignedAddresses": []}
    ]"#,
    )?;
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].provider, MeshKind::ZeroTier);
    assert_eq!(peers[0].peer_id, "abcdef0123456789");
    assert_eq!(peers[0].hostname, "lab");
    assert_eq!(peers[0].virtual_ip, "192.168.192.8");
    assert_eq!(peers[1].virtual_ip, "fd12::9");
    Ok(())
}

#[test]
fn netbird_parses_daemon_peer_details() -> Result<()> {
    let peers = parse_peers_json(
        r#"{"peers":{"total":2,"details":[
      {"fqdn":"direct.mesh","netbirdIp":"100.90.0.5","publicKey":"pub1","connectionType":"P2P","latency":12000000},
      {"fqdn":"relay.mesh","netbirdIpv6":"fd00::6","publicKey":"pub2","connectionType":"Relayed","relayAddress":"relay.mesh:443"}
    ]}}"#,
    )?;
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].provider, MeshKind::NetBird);
    assert!(peers[0].direct);
    assert_eq!(peers[0].rtt_ms, Some(12));
    assert_eq!(peers[1].virtual_ip, "fd00::6");
    assert_eq!(peers[1].relay_node.as_deref(), Some("relay.mesh:443"));
    assert!(!peers[1].direct);
    Ok(())
}

fn wireguard_config() -> String {
    let private = STANDARD.encode([1; 32]);
    let public_a = STANDARD.encode([2; 32]);
    let public_b = STANDARD.encode([3; 32]);
    let preshared = STANDARD.encode([4; 32]);
    format!(
        r#"
# Dual-stack interface
[Interface]
PrivateKey = {private}
Address = 10.8.0.1/24, fd00::1/64
MTU = 1400
ListenPort = 51821

[Peer]
PublicKey = {public_a}
PresharedKey = {preshared}
AllowedIPs = 10.8.0.2/32, 172.16.0.0/16
Endpoint = mesh.example.net:51820
PersistentKeepalive = 25

[Peer]
PublicKey = {public_b}
AllowedIPs = fd00::3/128
Endpoint = [2001:db8::3]:51820
PersistentKeepalive = off
"#
    )
}

#[test]
fn wireguard_parses_wireguard_and_wg_quick_configuration() -> Result<()> {
    let config = parse_wg_conf(&wireguard_config())?;
    assert_eq!(config.addresses, ["10.8.0.1/24", "fd00::1/64"]);
    assert_eq!(config.mtu, Some(1400));
    assert_eq!(config.suggested_inner_mtu(), 1200);
    assert_eq!(
        config.interface_options,
        [("ListenPort".into(), "51821".into())]
    );
    assert_eq!(config.peers.len(), 2);
    assert_eq!(
        config.peers[0].allowed_ips,
        ["10.8.0.2/32", "172.16.0.0/16"]
    );
    assert_eq!(
        config.peers[0].endpoint.as_deref(),
        Some("mesh.example.net:51820")
    );
    assert_eq!(config.peers[0].persistent_keepalive, Some(25));
    assert!(config.peers[0].preshared_key.is_some());
    assert_eq!(config.peers[1].persistent_keepalive, Some(0));
    assert!(parse_wg_conf(&wireguard_config().replace("10.8.0.2/32", "10.8.0.2/33")).is_err());
    Ok(())
}

#[tokio::test]
async fn manager_toggles_providers_and_dials_wireguard_forward() -> Result<()> {
    let mut manager = MeshManager::default();
    let enabled = |manager: &MeshManager| {
        manager
            .enabled_providers()
            .iter()
            .map(|provider| provider.kind())
            .collect::<Vec<_>>()
    };
    assert_eq!(enabled(&manager), [MeshKind::EasyTier]);
    manager.set_provider_enabled(MeshKind::Tailscale, true);
    manager.set_provider_enabled(MeshKind::Tailscale, true);
    assert_eq!(enabled(&manager), [MeshKind::EasyTier, MeshKind::Tailscale]);
    manager.set_provider_enabled(MeshKind::EasyTier, false);
    manager.set_provider_enabled(MeshKind::Tailscale, false);

    let config = parse_wg_conf(&wireguard_config())?;
    let peer_id = config.peers[0].public_key.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut wireguard = WireGuardProvider::new(config);
    wireguard.add_tcp_forward(&peer_id, 22, listener.local_addr()?)?;
    manager.set_provider(Arc::new(wireguard));
    manager.set_provider_enabled(MeshKind::WireGuard, true);
    assert_eq!(enabled(&manager), [MeshKind::WireGuard]);
    let peers = manager.discover_all_peers().await?;
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].virtual_ip, "10.8.0.2");
    assert_eq!(peers[1].virtual_ip, "fd00::3");

    let provider = manager.enabled_providers().remove(0);
    let mut stream = provider.dial_peer(&peer_id, 22).await?;
    stream.write_all(b"mesh").await?;
    let (mut connected, _) = listener.accept().await?;
    let mut received = [0; 4];
    timeout(
        std::time::Duration::from_secs(3),
        connected.read_exact(&mut received),
    )
    .await??;
    assert_eq!(&received, b"mesh");
    Ok(())
}

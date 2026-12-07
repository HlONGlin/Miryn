use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use miryn_media::wol::{format_mac_address, local_lan_interfaces, parse_mac_address, LanInterface};
use serde::{Deserialize, Serialize};
use tokio::{
    net::UdpSocket,
    task::JoinSet,
    time::{self, Instant, MissedTickBehavior},
};
use uuid::Uuid;

use crate::auth::{valid_device_id, DirectPeerInfo};

pub const LAN_DISCOVERY_PROTOCOL: &str = "miryn-lan-v1";
pub const DEFAULT_LAN_DISCOVERY_PORT: u16 = 14436;
const MAX_PACKET: usize = 1400;
const UDP_RECEIVE_BUFFER: usize = u16::MAX as usize;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LanDiscoveryPacket {
    Probe {
        protocol: String,
        from_device_id: String,
        nonce: Uuid,
    },
    Announce {
        protocol: String,
        #[serde(flatten)]
        peer: DirectPeerInfo,
        quic_port: u16,
        nonce: Uuid,
    },
}

#[derive(Clone, Debug)]
pub struct LanDiscoveredPeer {
    pub info: DirectPeerInfo,
    pub peer_ip: IpAddr,
    pub quic_port: u16,
    pub rtt_ms: u32,
    pub mac_address: Option<String>,
}

impl LanDiscoveredPeer {
    pub fn address(&self) -> SocketAddr {
        SocketAddr::new(self.peer_ip, self.quic_port)
    }
}

fn discovery_port() -> u16 {
    std::env::var("MIRYN_LAN_DISCOVERY_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|port| *port != 0)
        .unwrap_or(DEFAULT_LAN_DISCOVERY_PORT)
}

fn decode(bytes: &[u8]) -> Option<LanDiscoveryPacket> {
    if bytes.len() > MAX_PACKET {
        return None;
    }
    let packet: LanDiscoveryPacket = serde_json::from_slice(bytes).ok()?;
    let valid = match &packet {
        LanDiscoveryPacket::Probe {
            protocol,
            from_device_id,
            nonce,
        } => {
            protocol == LAN_DISCOVERY_PROTOCOL && valid_device_id(from_device_id) && !nonce.is_nil()
        }
        LanDiscoveryPacket::Announce {
            protocol,
            peer,
            quic_port,
            ..
        } => {
            protocol == LAN_DISCOVERY_PROTOCOL
                && valid_device_id(&peer.device_id)
                && *quic_port != 0
                && peer.name.len() <= 200
                && peer.os_detail.len() <= 200
                && peer.cert_sha256.len() == 64
                && peer
                    .cert_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
        }
    };
    valid.then_some(packet)
}

pub(crate) async fn listen_lan_discovery(
    info: DirectPeerInfo,
    quic_port: u16,
) -> anyhow::Result<()> {
    let port = discovery_port();
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
    socket.set_broadcast(true)?;
    listen(
        socket,
        info,
        quic_port,
        SocketAddr::from((Ipv4Addr::BROADCAST, port)),
    )
    .await
}

async fn listen(
    socket: UdpSocket,
    info: DirectPeerInfo,
    quic_port: u16,
    broadcast: SocketAddr,
) -> anyhow::Result<()> {
    let mut interval = time::interval(Duration::from_secs(8));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Receive the full datagram before rejecting oversized packets. Winsock reports
    // a receive error when the datagram does not fit in the supplied buffer.
    let mut buffer = vec![0; UDP_RECEIVE_BUFFER];
    let mut interfaces = Vec::new();
    loop {
        let (addr, nonce) = tokio::select! {
            _ = interval.tick() => {
                interfaces = local_lan_interfaces();
                (broadcast, Uuid::nil())
            }
            received = socket.recv_from(&mut buffer) => {
                let (len, sender) = received?;
                match decode(&buffer[..len]) {
                    Some(LanDiscoveryPacket::Probe { from_device_id, nonce, .. })
                        if from_device_id != info.device_id => (sender, nonce),
                    _ => continue,
                }
            }
        };
        let targets = if addr == broadcast {
            let mut list = vec![broadcast];
            for interface in &interfaces {
                let target = SocketAddr::from((interface.broadcast, broadcast.port()));
                if !list.contains(&target) {
                    list.push(target);
                }
            }
            list
        } else {
            vec![addr]
        };
        for target in targets {
            let mut peer = info.clone();
            peer.mac_address = select_mac(&interfaces, target.ip());
            let announcement = LanDiscoveryPacket::Announce {
                protocol: LAN_DISCOVERY_PROTOCOL.into(),
                peer,
                quic_port,
                nonce,
            };
            let data = serde_json::to_vec(&announcement)?;
            if let Err(error) = socket.send_to(&data, target).await {
                tracing::debug!(%error, %target, "could not send LAN announcement");
            }
        }
    }
}

pub async fn discover_lan_peers(
    self_device_id: &str,
    listen_wait: Duration,
) -> Vec<LanDiscoveredPeer> {
    let port = discovery_port();
    let mut probes = JoinSet::new();
    for interface in local_lan_interfaces() {
        let local_ip = interface.ip;
        let bcast_ip = interface.broadcast;
        let id = self_device_id.to_owned();
        probes.spawn(async move {
            discover_on_interface(
                &id,
                listen_wait,
                local_ip,
                vec![
                    SocketAddr::from((bcast_ip, port)),
                    SocketAddr::from((Ipv4Addr::BROADCAST, port)),
                ],
            )
            .await
        });
    }
    let id = self_device_id.to_owned();
    probes.spawn(async move {
        discover_on_interface(
            &id,
            listen_wait,
            Ipv4Addr::UNSPECIFIED,
            vec![SocketAddr::from((Ipv4Addr::BROADCAST, port))],
        )
        .await
    });

    let mut peers: HashMap<String, LanDiscoveredPeer> = HashMap::new();
    while let Some(result) = probes.join_next().await {
        if let Ok(Ok(found)) = result {
            for peer in found {
                peers
                    .entry(peer.info.device_id.clone())
                    .and_modify(|existing| {
                        if peer.rtt_ms < existing.rtt_ms {
                            *existing = peer.clone();
                        }
                    })
                    .or_insert(peer);
            }
        }
    }
    peers.into_values().collect()
}

#[cfg(test)]
async fn discover(
    id: &str,
    wait: Duration,
    target: SocketAddr,
) -> anyhow::Result<Vec<LanDiscoveredPeer>> {
    discover_on_interface(id, wait, Ipv4Addr::UNSPECIFIED, vec![target]).await
}

async fn discover_on_interface(
    id: &str,
    wait: Duration,
    bind_ip: Ipv4Addr,
    targets: Vec<SocketAddr>,
) -> anyhow::Result<Vec<LanDiscoveredPeer>> {
    let socket = UdpSocket::bind((bind_ip, 0)).await?;
    socket.set_broadcast(true)?;
    let nonce = Uuid::new_v4();
    let data = serde_json::to_vec(&LanDiscoveryPacket::Probe {
        protocol: LAN_DISCOVERY_PROTOCOL.into(),
        from_device_id: id.into(),
        nonce,
    })?;
    let started = Instant::now();
    let deadline = started + wait;
    let mut sent = false;
    for target in targets {
        if time::timeout_at(deadline, socket.send_to(&data, target))
            .await
            .is_ok_and(|sent| sent.is_ok())
        {
            sent = true;
        }
    }
    if !sent {
        return Ok(Vec::new());
    }
    let mut buffer = vec![0; UDP_RECEIVE_BUFFER];
    let mut peers = HashMap::new();
    while Instant::now() < deadline {
        let Ok(result) = time::timeout_at(deadline, socket.recv_from(&mut buffer)).await else {
            break;
        };
        let (len, sender) = result?;
        if let Some(LanDiscoveryPacket::Announce {
            peer,
            quic_port,
            nonce: received,
            ..
        }) = decode(&buffer[..len])
        {
            if received == nonce
                && peer.device_id != id
                && !sender.ip().is_unspecified()
                && !sender.ip().is_multicast()
            {
                peers
                    .entry(peer.device_id.clone())
                    .or_insert_with(|| LanDiscoveredPeer {
                        mac_address: peer
                            .mac_address
                            .as_deref()
                            .and_then(|mac| parse_mac_address(mac).ok())
                            .filter(|mac| *mac != [0; 6] && mac[0] & 1 == 0)
                            .map(format_mac_address),
                        info: peer,
                        peer_ip: sender.ip(),
                        quic_port,
                        rtt_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
                    });
            }
        }
    }
    Ok(peers.into_values().collect())
}

pub fn local_lan_ipv4s() -> Vec<String> {
    let mut addresses: Vec<_> = local_lan_interfaces()
        .into_iter()
        .map(|interface| interface.ip)
        .collect();
    addresses.sort_unstable_by_key(|ip| {
        let priority = match ip.octets() {
            [192, 168, ..] => 0,
            [10, ..] => 1,
            [172, 16..=31, ..] => 2,
            _ => 3,
        };
        (priority, *ip)
    });
    addresses.dedup();
    addresses.into_iter().map(|ip| ip.to_string()).collect()
}

fn select_mac(interfaces: &[LanInterface], destination: IpAddr) -> Option<String> {
    let IpAddr::V4(destination) = destination else {
        return None;
    };
    interfaces
        .iter()
        .filter_map(|interface| interface.mac.map(|mac| (interface, mac)))
        .min_by_key(|(interface, _)| (!interface.contains(destination), !interface.has_gateway))
        .map(|(_, mac)| format_mac_address(mac))
}

pub(crate) fn primary_lan_mac() -> Option<String> {
    select_mac(&local_lan_interfaces(), Ipv4Addr::BROADCAST.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use miryn_proto::PlatformKind;

    #[test]
    fn ignores_invalid_discovery_packets() {
        let mut packet = LanDiscoveryPacket::Probe {
            protocol: LAN_DISCOVERY_PROTOCOL.into(),
            from_device_id: "123456789".into(),
            nonce: Uuid::new_v4(),
        };
        assert!(decode(&serde_json::to_vec(&packet).unwrap()).is_some());
        if let LanDiscoveryPacket::Probe { protocol, .. } = &mut packet {
            *protocol = "unrelated".into();
        }
        assert!(decode(&serde_json::to_vec(&packet).unwrap()).is_none());
        assert!(decode(&[b' '; MAX_PACKET + 1]).is_none());
    }

    #[tokio::test]
    async fn unicast_reply_echoes_probe_and_excludes_self() -> anyhow::Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = socket.local_addr()?;
        let id = "123456789";
        let info = DirectPeerInfo {
            device_id: id.into(),
            name: "LAN fixture".into(),
            platform: PlatformKind::Windows,
            os_detail: "Windows".into(),
            has_desktop: true,
            has_ssh: true,
            accepts_approval: true,
            has_temp_password: true,
            cert_sha256: "a1".repeat(32),
            mac_address: None,
        };
        let mut packet = LanDiscoveryPacket::Announce {
            protocol: LAN_DISCOVERY_PROTOCOL.into(),
            peer: info.clone(),
            quic_port: 14435,
            nonce: Uuid::new_v4(),
        };
        let legacy = serde_json::to_value(&packet)?;
        assert!(legacy.get("mac_address").is_none());
        assert!(matches!(
            serde_json::from_value(legacy)?,
            LanDiscoveryPacket::Announce {
                peer: DirectPeerInfo {
                    mac_address: None,
                    ..
                },
                ..
            }
        ));
        if let LanDiscoveryPacket::Announce { peer, .. } = &mut packet {
            peer.mac_address = Some("02:11:22:33:44:55".into());
        }
        assert!(matches!(
            decode(&serde_json::to_vec(&packet)?),
            Some(LanDiscoveryPacket::Announce {
                peer: DirectPeerInfo {
                    mac_address: Some(_),
                    ..
                },
                ..
            })
        ));
        let listener = tokio::spawn(listen(socket, info, 14435, addr));
        let result = async {
            let unrelated = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            unrelated.send_to(&[0; 4096], addr).await?;
            let peers = discover("123456780", Duration::from_millis(300), addr).await?;
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].info.device_id, id);
            assert_eq!(peers[0].info.cert_sha256, "a1".repeat(32));
            assert_eq!(
                peers[0].address(),
                SocketAddr::from((Ipv4Addr::LOCALHOST, 14435))
            );
            assert!(discover(id, Duration::from_millis(30), addr)
                .await?
                .is_empty());
            anyhow::Ok(())
        }
        .await;
        listener.abort();
        result
    }
}

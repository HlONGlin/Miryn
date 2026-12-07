//! Driverless WireGuard transport for Miryn UDP traffic. The OS routing table remains untouched.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use boringtun::{
    noise::{handshake::parse_handshake_anon, Packet, Tunn, TunnResult},
    x25519::{PublicKey, StaticSecret},
};
use tokio::{
    net::{lookup_host, UdpSocket},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use crate::wireguard::WireGuardConfig;

const LIMIT: usize = 4096;
const IDLE: Duration = Duration::from_secs(120);
const CAPACITY: usize = 128;

type Port = (Ipv4Addr, u16);

pub struct WireGuardUdp {
    command: mpsc::Sender<Command>,
    task: JoinHandle<()>,
    listen_addr: SocketAddr,
    host_port: Arc<AtomicU16>,
    connected: Arc<AtomicBool>,
}

impl WireGuardUdp {
    pub async fn start(
        config: &WireGuardConfig,
        service_port: u16,
        host_port: Option<u16>,
    ) -> Result<Self> {
        let address = config
            .addresses
            .iter()
            .find_map(|s| s.split('/').next()?.parse::<Ipv4Addr>().ok())
            .context("WireGuard 需配置本机 IPv4 Address")?;
        ensure!(
            !address.is_unspecified() && !address.is_multicast() && !address.is_loopback(),
            "无效的 WireGuard IPv4 Address"
        );
        ensure!(
            !config.peers.is_empty() && config.peers.len() <= CAPACITY,
            "WireGuard 配置须包含 1–128 台对端"
        );
        let listen_port = config
            .interface_options
            .iter()
            .find(|(key, _)| key == "ListenPort")
            .map(|(_, value)| value.parse::<u16>())
            .transpose()?
            .unwrap_or_default();
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, listen_port))
            .await
            .context("无法绑定 WireGuard UDP 监听端口")?;
        let listen_addr = socket.local_addr()?;
        let private = StaticSecret::from(decode_key(&config.private_key)?);
        let public = PublicKey::from(&private);
        let mut peers = Vec::new();
        for (index, peer) in config.peers.iter().enumerate() {
            let key = decode_key(&peer.public_key)?;
            ensure!(
                key != *public.as_bytes() && key != [0; 32],
                "无效或重复的 WireGuard 对端公钥"
            );
            ensure!(
                !peers.iter().any(|other: &Peer| other.key == key),
                "WireGuard 对端公钥重复"
            );
            let endpoint = match &peer.endpoint {
                Some(value) => tokio::time::timeout(Duration::from_secs(3), lookup_host(value))
                    .await
                    .ok()
                    .and_then(|result| result.ok())
                    .and_then(|mut addrs| addrs.find(SocketAddr::is_ipv4)),
                None => None,
            };
            let allowed = peer
                .allowed_ips
                .iter()
                .filter_map(|value| {
                    let (ip, mask) = value.split_once('/').unwrap_or((value, "32"));
                    Some((
                        u32::from(ip.parse::<Ipv4Addr>().ok()?),
                        mask.parse::<u32>().ok()?,
                    ))
                })
                .collect();
            let tunnel = Tunn::new(
                private.clone(),
                PublicKey::from(key),
                peer.preshared_key.as_deref().map(decode_key).transpose()?,
                peer.persistent_keepalive,
                index as u32 + 1,
                None,
            );
            peers.push(Peer {
                key,
                tunnel,
                endpoint,
                allowed,
            });
        }
        let (command, commands) = mpsc::channel(256);
        let host_port = Arc::new(AtomicU16::new(host_port.unwrap_or_default()));
        let connected = Arc::new(AtomicBool::new(false));
        let mut actor = Actor {
            socket,
            address,
            service_port,
            peers,
            private,
            public,
            clients: HashMap::new(),
            sessions: HashMap::new(),
            connected: connected.clone(),
            host_port: host_port.clone(),
        };
        let command_for_host = command.clone();
        let task = tokio::spawn(async move { actor.run(commands, command_for_host).await });
        Ok(Self {
            command,
            task,
            listen_addr,
            connected,
            host_port,
        })
    }

    pub fn set_host_port(&self, port: Option<u16>) {
        self.host_port
            .store(port.unwrap_or_default(), Ordering::Relaxed);
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed) && self.is_running()
    }

    pub fn is_running(&self) -> bool {
        !self.task.is_finished()
    }

    pub async fn shutdown(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub async fn forward(&self, remote: Ipv4Addr, port: u16) -> Result<WireGuardUdpForward> {
        ensure!(port != 0, "无效的 WireGuard 目标端口");
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = socket.local_addr()?;
        let (packets, mut recv) = mpsc::channel::<Vec<u8>>(64);
        let (reply, ready) = oneshot::channel();
        let remote = (remote, port);
        let virtual_port = addr.port();
        self.command
            .send(Command::Register {
                remote,
                virtual_port,
                packets,
                reply,
            })
            .await?;
        ensure!(ready.await?, "该 WireGuard 对端没有可用路由或外网端点");
        let command = self.command.clone();
        let task = tokio::spawn(async move {
            let mut buffer = [0; LIMIT];
            let Ok((len, local)) = socket.recv_from(&mut buffer).await else {
                return;
            };
            if socket.connect(local).await.is_err() {
                return;
            }
            if command
                .send(Command::Send {
                    remote,
                    local_port: virtual_port,
                    body: buffer[..len].to_vec(),
                })
                .await
                .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    len = socket.recv(&mut buffer) => {
                        let Ok(len) = len else { break };
                        if command.send(Command::Send { remote, local_port: virtual_port, body: buffer[..len].to_vec() }).await.is_err() { break }
                    }
                    packet = recv.recv() => {
                        let Some(packet) = packet else { break };
                        if socket.send(&packet).await.is_err() { break }
                    }
                }
            }
        });
        Ok(WireGuardUdpForward { task, addr })
    }
}

impl Drop for WireGuardUdp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct WireGuardUdpForward {
    task: JoinHandle<()>,
    addr: SocketAddr,
}

impl WireGuardUdpForward {
    pub fn address(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for WireGuardUdpForward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Peer {
    key: [u8; 32],
    tunnel: Tunn,
    endpoint: Option<SocketAddr>,
    allowed: Vec<(u32, u32)>,
}

impl Peer {
    fn prefix(&self, ip: Ipv4Addr) -> Option<u32> {
        self.allowed
            .iter()
            .filter_map(|&(addr, bits)| {
                ((addr ^ u32::from(ip)).leading_zeros() >= bits).then_some(bits)
            })
            .max()
    }
}

enum Command {
    Register {
        remote: Port,
        virtual_port: u16,
        packets: mpsc::Sender<Vec<u8>>,
        reply: oneshot::Sender<bool>,
    },
    Send {
        remote: Port,
        local_port: u16,
        body: Vec<u8>,
    },
}

struct Session {
    socket: Arc<UdpSocket>,
    activity: Instant,
    reader: JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

struct Actor {
    socket: UdpSocket,
    address: Ipv4Addr,
    service_port: u16,
    peers: Vec<Peer>,
    private: StaticSecret,
    public: PublicKey,
    clients: HashMap<(Port, u16), mpsc::Sender<Vec<u8>>>,
    sessions: HashMap<Port, Session>,
    connected: Arc<AtomicBool>,
    host_port: Arc<AtomicU16>,
}

impl Actor {
    fn route(&self, ip: Ipv4Addr) -> Option<usize> {
        self.peers
            .iter()
            .enumerate()
            .filter_map(|(index, peer)| Some((peer.prefix(ip)?, index)))
            .max_by_key(|&(bits, _)| bits)
            .map(|(_, index)| index)
    }

    async fn run(
        &mut self,
        mut commands: mpsc::Receiver<Command>,
        response: mpsc::Sender<Command>,
    ) {
        let mut timer = tokio::time::interval(Duration::from_millis(250));
        let mut packet = [0; LIMIT + 256];
        let mut output = [0; LIMIT + 256];
        let mut inner = [0; LIMIT + 28];
        let mut active_host = self.host_port.load(Ordering::Relaxed);
        loop {
            let port = self.host_port.load(Ordering::Relaxed);
            if active_host != port {
                self.sessions.clear();
                active_host = port;
            }
            tokio::select! {
                _ = timer.tick() => {
                    self.sessions.retain(|_, session| session.activity.elapsed() < IDLE);
                    self.clients.retain(|_, client| !client.is_closed());
                    for peer in &mut self.peers {
                        if let Some(endpoint) = peer.endpoint {
                            let result = peer.tunnel.update_timers(&mut output);
                            let result = if matches!(result, TunnResult::Done) && peer.tunnel.stats().0.is_none() {
                                peer.tunnel.format_handshake_initiation(&mut output, false)
                            } else {
                                result
                            };
                            if let TunnResult::WriteToNetwork(bytes) = result {
                                let _ = self.socket.send_to(bytes, endpoint).await;
                            }
                        }
                    }
                    self.connected.store(self.peers.iter().any(|peer| peer.tunnel.stats().0.is_some_and(|age| age < IDLE)), Ordering::Relaxed);
                }
                command = commands.recv() => match command {
                    None => break,
                    Some(Command::Register { remote, virtual_port, packets, reply }) => {
                        self.clients.retain(|_, client| !client.is_closed());
                        let found = self.clients.len() < CAPACITY
                            && self.route(remote.0).is_some_and(|index| self.peers[index].endpoint.is_some());
                        if found { self.clients.insert((remote, virtual_port), packets); }
                        let _ = reply.send(found);
                    }
                    Some(Command::Send { remote, local_port, body }) => {
                        if let Some(index) = self.route(remote.0) {
                            let peer = &mut self.peers[index];
                            if let Some(endpoint) = peer.endpoint {
                                let packet = encode_ipv4_udp(&mut inner, (self.address, local_port), remote, &body);
                                if let TunnResult::WriteToNetwork(bytes) = peer.tunnel.encapsulate(packet, &mut output) {
                                    let _ = self.socket.send_to(bytes, endpoint).await;
                                }
                            }
                        }
                    }
                },
                received = self.socket.recv_from(&mut packet) => {
                    if let Ok((len, from)) = received {
                        self.receive(&packet[..len], from, &mut output, &response).await;
                    }
                }
            }
        }
    }

    async fn receive(
        &mut self,
        packet: &[u8],
        from: SocketAddr,
        output: &mut [u8],
        response: &mpsc::Sender<Command>,
    ) {
        let index = match Tunn::parse_incoming_packet(packet) {
            Ok(Packet::HandshakeInit(init)) => {
                parse_handshake_anon(&self.private, &self.public, &init)
                    .ok()
                    .and_then(|hello| {
                        self.peers
                            .iter()
                            .position(|peer| peer.key == hello.peer_static_public)
                    })
            }
            Ok(Packet::HandshakeResponse(packet)) => {
                ((packet.receiver_idx >> 8) as usize).checked_sub(1)
            }
            Ok(Packet::PacketCookieReply(packet)) => {
                ((packet.receiver_idx >> 8) as usize).checked_sub(1)
            }
            Ok(Packet::PacketData(packet)) => ((packet.receiver_idx >> 8) as usize).checked_sub(1),
            Err(_) => None,
        };
        let Some(peer) = index.and_then(|index| self.peers.get_mut(index)) else {
            return;
        };
        match peer.tunnel.decapsulate(Some(from.ip()), packet, output) {
            TunnResult::WriteToNetwork(bytes) => {
                let cookie = bytes.first() == Some(&3);
                let _ = self.socket.send_to(bytes, from).await;
                if !cookie {
                    peer.endpoint = Some(from);
                    while let TunnResult::WriteToNetwork(bytes) =
                        peer.tunnel.decapsulate(None, &[], output)
                    {
                        let _ = self.socket.send_to(bytes, from).await;
                    }
                }
            }
            TunnResult::WriteToTunnelV4(bytes, ip) if peer.prefix(ip).is_some() => {
                peer.endpoint = Some(from);
                let Some((source, destination, body)) = decode_ipv4_udp(bytes) else {
                    return;
                };
                if destination.0 != self.address || self.route(source.0) != index {
                    return;
                }
                if let Some(client) = self.clients.get(&(source, destination.1)) {
                    let _ = client.try_send(body.to_vec());
                } else if destination.1 == self.service_port {
                    self.send_to_host(source, body, response).await;
                }
            }
            _ => {}
        }
    }

    async fn send_to_host(&mut self, remote: Port, body: &[u8], response: &mpsc::Sender<Command>) {
        let port = self.host_port.load(Ordering::Relaxed);
        if port == 0 {
            return;
        }
        if let Some(session) = self.sessions.get_mut(&remote) {
            session.activity = Instant::now();
            let _ = session.socket.send(body).await;
        } else if self.sessions.len() < CAPACITY {
            let Ok(socket) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await else {
                return;
            };
            if socket.connect((Ipv4Addr::LOCALHOST, port)).await.is_err()
                || socket.send(body).await.is_err()
            {
                return;
            }
            let socket = Arc::new(socket);
            let reader = tokio::spawn({
                let socket = socket.clone();
                let response = response.clone();
                let local_port = self.service_port;
                async move {
                    let mut buffer = [0; LIMIT];
                    while let Ok(len) = socket.recv(&mut buffer).await {
                        if response
                            .send(Command::Send {
                                remote,
                                local_port,
                                body: buffer[..len].to_vec(),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
            self.sessions.insert(
                remote,
                Session {
                    socket,
                    reader,
                    activity: Instant::now(),
                },
            );
        }
    }
}

fn decode_key(value: &str) -> Result<[u8; 32]> {
    STANDARD
        .decode(value)?
        .try_into()
        .ok()
        .context("无效的 WireGuard 密钥长度")
}

fn encode_ipv4_udp<'a>(buffer: &'a mut [u8], source: Port, target: Port, body: &[u8]) -> &'a [u8] {
    let total = 28 + body.len();
    let packet = &mut buffer[..total];
    packet[..28].fill(0);
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    packet[6] = 0x40;
    packet[8] = 64;
    packet[9] = 17;
    packet[12..16].copy_from_slice(&source.0.octets());
    packet[16..20].copy_from_slice(&target.0.octets());
    let mut checksum: u32 = packet[..20]
        .as_chunks::<2>().0.iter()
        .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
        .sum();
    while checksum > 0xffff {
        checksum = (checksum & 0xffff) + (checksum >> 16);
    }
    packet[10..12].copy_from_slice(&(!(checksum as u16)).to_be_bytes());
    packet[20..22].copy_from_slice(&source.1.to_be_bytes());
    packet[22..24].copy_from_slice(&target.1.to_be_bytes());
    packet[24..26].copy_from_slice(&((total - 20) as u16).to_be_bytes());
    // IPv4 permits a zero UDP checksum. WireGuard already authenticates the complete packet.
    packet[28..].copy_from_slice(body);
    packet
}

fn decode_ipv4_udp(packet: &[u8]) -> Option<(Port, Port, &[u8])> {
    if packet.len() < 28
        || packet[0] != 0x45
        || packet[9] != 17
        || u16::from_be_bytes(packet[6..8].try_into().ok()?) & 0x3fff != 0
    {
        return None;
    }
    let total = u16::from_be_bytes(packet[2..4].try_into().ok()?) as usize;
    let udp_len = u16::from_be_bytes(packet[24..26].try_into().ok()?) as usize;
    if udp_len < 8 || total != 20 + udp_len || total > packet.len() {
        return None;
    }
    let source = (
        Ipv4Addr::from(<[u8; 4]>::try_from(&packet[12..16]).ok()?),
        u16::from_be_bytes(packet[20..22].try_into().ok()?),
    );
    let target = (
        Ipv4Addr::from(<[u8; 4]>::try_from(&packet[16..20]).ok()?),
        u16::from_be_bytes(packet[22..24].try_into().ok()?),
    );
    Some((source, target, &packet[28..total]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wireguard::parse_wg_conf;

    #[tokio::test]
    async fn exchanges_udp_via_authenticated_wireguard_without_a_system_interface() -> Result<()> {
        let a = StaticSecret::from([13; 32]);
        let b = StaticSecret::from([18; 32]);
        let key_a = STANDARD.encode(a.to_bytes());
        let key_b = STANDARD.encode(b.to_bytes());
        let pub_a = STANDARD.encode(PublicKey::from(&a).as_bytes());
        let pub_b = STANDARD.encode(PublicKey::from(&b).as_bytes());
        let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = echo.local_addr()?.port();
        let host_conf = format!("[Interface]\nPrivateKey={key_a}\nAddress=10.72.0.1/24\n[Peer]\nPublicKey={pub_b}\nAllowedIPs=10.72.0.2/32");
        let host = WireGuardUdp::start(&parse_wg_conf(&host_conf)?, 14435, Some(port)).await?;
        let port = host.listen_addr().port();
        let client_conf = format!("[Interface]\nPrivateKey={key_b}\nAddress=10.72.0.2/24\n[Peer]\nPublicKey={pub_a}\nAllowedIPs=10.72.0.1/32\nEndpoint=127.0.0.1:{port}");
        let client = WireGuardUdp::start(&parse_wg_conf(&client_conf)?, 14435, None).await?;
        let fwd = client.forward("10.72.0.1".parse()?, 14435).await?;
        let local = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        local.connect(fwd.address()).await?;
        local.send(b"Miryn").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut packet = [0; 64];
            let (len, address) = echo.recv_from(&mut packet).await?;
            assert_eq!(&packet[..len], b"Miryn");
            echo.send_to(&packet[..len], address).await?;
            let len = local.recv(&mut packet).await?;
            assert_eq!(&packet[..len], b"Miryn");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}

use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use iroh::{
    endpoint::{presets, Builder},
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UdpSocket,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const MIRYN_IROH_ALPN: &[u8] = b"miryn/udp-bridge/1";
const MAX_UDP_PACKET: usize = 4096;
const PREFIX: &str = "MRN-P2P-";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct IrohRoomTicket {
    pub endpoint: EndpointAddr,
}

impl IrohRoomTicket {
    pub fn share_code(&self) -> Result<String> {
        Ok(format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        ))
    }

    /// Stable, compact share code containing the permanent EndpointId and
    /// optional stable relay host (never volatile IP addresses).
    pub fn permanent_share_code(&self) -> String {
        if let Some(relay) = self.endpoint.relay_urls().next() {
            let raw = relay.to_string();
            let compact = raw
                .strip_prefix("https://")
                .unwrap_or(&raw)
                .trim_end_matches('/');
            if !compact.is_empty() {
                return format!("{PREFIX}{}@{compact}", self.endpoint.id);
            }
        }
        format!("{PREFIX}{}", self.endpoint.id)
    }

    pub fn parse(input: &str) -> Result<Self> {
        let (input, _) = unwrap_instant_link(input)?;
        let encoded = input
            .get(PREFIX.len()..)
            .filter(|value| value.len() <= 16384)
            .filter(|_| input[..PREFIX.len()].eq_ignore_ascii_case(PREFIX))
            .context("无效的 iroh 连接指令码")?;
        if let Some((id_part, relay_part)) = encoded.split_once('@') {
            if let Ok(id) = id_part.parse::<EndpointId>() {
                let relay_str = if relay_part.contains("://") {
                    relay_part.to_owned()
                } else {
                    format!("https://{relay_part}")
                };
                let relay_url: iroh::RelayUrl = relay_str.parse().context("无效的 iroh 中继地址")?;
                return Ok(Self {
                    endpoint: EndpointAddr::new(id).with_relay_url(relay_url),
                });
            }
        }
        if let Ok(id) = encoded.parse::<EndpointId>() {
            return Ok(Self {
                endpoint: EndpointAddr::new(id),
            });
        }
        Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?)
    }

    /// Returns true if `input` is a one-time ephemeral Base64 P2P ticket (as opposed
    /// to a permanent `MRN-P2P-<EndpointId>` or `MRN-P2P-<EndpointId>@<relay>` code).
    pub fn is_ephemeral_share_code(input: &str) -> bool {
        let Ok((bare, _)) = unwrap_instant_link(input) else {
            return false;
        };
        let Some(encoded) = bare
            .get(PREFIX.len()..)
            .filter(|_| bare.len() >= PREFIX.len() && bare[..PREFIX.len()].eq_ignore_ascii_case(PREFIX))
        else {
            return false;
        };
        if let Some((id_part, _)) = encoded.split_once('@') {
            if id_part.parse::<EndpointId>().is_ok() {
                return false;
            }
        }
        if encoded.parse::<EndpointId>().is_ok() {
            return false;
        }
        URL_SAFE_NO_PAD
            .decode(encoded)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .is_some()
    }
}

/// The fingerprint in a share link is a prefix of the Miryn QUIC leaf certificate.
pub fn unwrap_instant_link(input: &str) -> Result<(String, Option<String>)> {
    let input = input.trim();
    if !input
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("miryn://"))
    {
        return Ok((input.into(), None));
    }
    let url = reqwest::Url::parse(input).context("无效的 Miryn 即时链接")?;
    ensure!(
        url.host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("connect"))
            && matches!(url.path(), "" | "/")
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.fragment().is_none(),
        "无效的 Miryn 即时链接"
    );
    let mut target = None;
    let mut prefix = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "target" if target.is_none() => {
                let value = value.trim();
                ensure!(!value.is_empty() && value.len() <= 16400, "无效的连接目标");
                target = Some(value.to_owned());
            }
            "fp" if prefix.is_none() => {
                ensure!(
                    value.len() == 12 && value.bytes().all(|b| b.is_ascii_hexdigit()),
                    "无效的证书指纹提示"
                );
                prefix = Some(value.to_ascii_lowercase());
            }
            _ => anyhow::bail!("无效的 Miryn 即时链接参数"),
        }
    }
    Ok((target.context("即时链接缺少连接目标")?, prefix))
}

fn online_endpoint(relay: Option<&str>) -> Builder {
    // The N0 relay uses HTTPS. Respect the same proxy settings as other desktop HTTPS traffic.
    let builder = Endpoint::builder(presets::N0);
    let default_relay = format!(
        "https://{}",
        iroh::defaults::prod::AP_RELAY_HOSTNAME.trim_end_matches('.')
    );
    let Ok(destination) = relay.unwrap_or(&default_relay).parse() else {
        return builder;
    };
    let matcher = hyper_util::client::proxy::matcher::Matcher::from_system();
    let Some(intercept) = matcher.intercept(&destination) else {
        return builder;
    };
    let Ok(mut proxy) = reqwest::Url::parse(&intercept.uri().to_string()) else {
        return builder;
    };
    if !matches!(proxy.scheme(), "http" | "https") {
        return builder;
    }
    if let Some((user, password)) = intercept.raw_auth() {
        let _ = proxy.set_username(user);
        let _ = proxy.set_password(Some(password));
    }
    builder.proxy_url(proxy)
}

pub struct IrohRoomHost {
    endpoint: Endpoint,
    task: JoinHandle<()>,
    ticket: IrohRoomTicket,
}

impl IrohRoomHost {
    pub async fn start(port: u16) -> Result<Self> {
        Self::bind(port, false, None).await
    }

    /// Starts an iroh room with a persisted 32-byte secret key so the host's
    /// EndpointId and permanent P2P share code remain fixed across restarts.
    pub async fn start_with_secret_key(port: u16, secret_key_bytes: [u8; 32]) -> Result<Self> {
        Self::bind(port, false, Some(SecretKey::from_bytes(&secret_key_bytes))).await
    }

    /// A relay-free room for a local network or an offline integration test.
    pub async fn start_local(port: u16) -> Result<Self> {
        Self::bind(port, true, None).await
    }

    async fn bind(port: u16, local: bool, secret_key: Option<SecretKey>) -> Result<Self> {
        ensure!(port != 0, "无效的宿主 QUIC 端口");
        let alpn = vec![MIRYN_IROH_ALPN.to_vec()];
        let endpoint = if local {
            let mut builder = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .alpns(alpn);
            if let Some(key) = secret_key {
                builder = builder.secret_key(key);
            }
            builder.bind().await.context("无法启动本地 iroh 房间")?
        } else {
            let mut builder = online_endpoint(None).alpns(alpn);
            if let Some(key) = secret_key {
                builder = builder.secret_key(key);
            }
            builder.bind().await.context("无法启动 iroh 房间")?
        };
        let addr = if local {
            let socket = endpoint
                .bound_sockets()
                .into_iter()
                .find(SocketAddr::is_ipv4)
                .context("iroh 未绑定 IPv4 地址")?;
            EndpointAddr::new(endpoint.id())
                .with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, socket.port())))
        } else {
            let _ = timeout(Duration::from_secs(12), endpoint.online()).await;
            endpoint.addr()
        };
        let task = tokio::spawn(serve(endpoint.clone(), port));
        Ok(Self {
            endpoint,
            task,
            ticket: IrohRoomTicket { endpoint: addr },
        })
    }

    pub fn ticket(&self) -> &IrohRoomTicket {
        &self.ticket
    }

    pub fn is_running(&self) -> bool {
        !self.task.is_finished() && !self.endpoint.is_closed()
    }

    pub fn is_online(&self) -> bool {
        use iroh::Watcher;

        self.endpoint
            .home_relay_status()
            .get()
            .into_iter()
            .any(|relay| relay.is_connected())
    }

    pub async fn shutdown(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
        self.endpoint.close().await;
    }
}

impl Drop for IrohRoomHost {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(endpoint: Endpoint, port: u16) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            incoming = endpoint.accept(), if clients.len() < 64 => {
                let Some(incoming) = incoming else { break };
                clients.spawn(async move {
                    let result = async {
                        let conn = timeout(Duration::from_secs(10), incoming).await??;
                        let (send, recv) = timeout(Duration::from_secs(10), conn.accept_bi()).await??;
                        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                        socket.connect((Ipv4Addr::LOCALHOST, port)).await?;
                        forward(socket, None, send, recv).await
                    }.await;
                    if let Err(error) = result {
                        tracing::debug!(%error, "iroh host bridge closed");
                    }
                });
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
    clients.shutdown().await;
}

pub struct IrohRoomClient {
    endpoint: Endpoint,
    task: JoinHandle<()>,
}

impl IrohRoomClient {
    pub async fn connect(ticket: &IrohRoomTicket) -> Result<(Self, SocketAddr)> {
        let local = ticket.endpoint.relay_urls().next().is_none()
            && ticket.endpoint.ip_addrs().next().is_some()
            && ticket
                .endpoint
                .ip_addrs()
                .all(|addr| addr.ip().is_loopback());
        let endpoint = if local {
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
        } else {
            let relay = ticket.endpoint.relay_urls().next().map(ToString::to_string);
            online_endpoint(relay.as_deref()).bind().await
        }
        .context("无法启动 iroh 客户端")?;
        let conn = match timeout(
            Duration::from_secs(15),
            endpoint.connect(ticket.endpoint.clone(), MIRYN_IROH_ALPN),
        )
        .await
        {
            Ok(Ok(conn)) => conn,
            first_err => {
                // When a bare MRN-P2P-<EndpointId> has no relay hint and pkarr/DNS
                // discovery is blocked (e.g. mainland China), fall back to the
                // client's own home relay and default production relays.
                let needs_relay_fallback = !local
                    && ticket.endpoint.relay_urls().next().is_none()
                    && ticket.endpoint.ip_addrs().next().is_none();
                if !needs_relay_fallback {
                    first_err.context("连接 iroh 房间超时")??
                } else {
                    let _ = timeout(Duration::from_secs(6), endpoint.online()).await;
                    let mut candidates: Vec<iroh::RelayUrl> = Vec::new();
                    if let Some(home) = endpoint.addr().relay_urls().next().cloned() {
                        candidates.push(home);
                    }
                    for url in iroh::defaults::prod::default_relay_map().urls::<Vec<_>>() {
                        if !candidates.contains(&url) {
                            candidates.push(url);
                        }
                    }
                    let mut connected = None;
                    let mut last_error: Option<anyhow::Error> = None;
                    for relay_url in candidates {
                        let addr =
                            EndpointAddr::new(ticket.endpoint.id).with_relay_url(relay_url);
                        match timeout(
                            Duration::from_secs(8),
                            endpoint.connect(addr, MIRYN_IROH_ALPN),
                        )
                        .await
                        {
                            Ok(Ok(conn)) => {
                                connected = Some(conn);
                                break;
                            }
                            Ok(Err(err)) => last_error = Some(err.into()),
                            Err(err) => last_error = Some(err.into()),
                        }
                    }
                    match connected {
                        Some(conn) => conn,
                        None => {
                            if let Some(err) = last_error {
                                return Err(err).context("无法通过中继连接到 iroh 节点");
                            }
                            first_err.context("连接 iroh 房间超时")??
                        }
                    }
                }
            }
        };
        let (send, recv) = conn.open_bi().await?;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = socket.local_addr()?;
        let task = tokio::spawn(async move {
            if let Err(error) = forward(socket, Some(()), send, recv).await {
                tracing::debug!(%error, "iroh client bridge closed");
            }
            conn.close(0u32.into(), b"Miryn bridge closed");
        });
        Ok((Self { endpoint, task }, addr))
    }

    pub(crate) async fn wait(&mut self) {
        let _ = (&mut self.task).await;
    }

    pub async fn shutdown(&mut self) {
        self.task.abort();
        self.endpoint.close().await;
    }
}

impl Drop for IrohRoomClient {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn write_packet(send: &mut (impl AsyncWrite + Unpin), packet: &[u8]) -> Result<()> {
    ensure!(
        !packet.is_empty() && packet.len() <= MAX_UDP_PACKET,
        "无效的桥接 UDP 包长度"
    );
    send.write_u16_le(packet.len() as u16).await?;
    send.write_all(packet).await?;
    Ok(())
}

async fn forward(
    socket: UdpSocket,
    listen_for_client: Option<()>,
    mut send: impl AsyncWrite + Unpin,
    mut recv: impl AsyncRead + Unpin,
) -> Result<()> {
    let to_stream = async {
        let mut packet = [0u8; MAX_UDP_PACKET + 1];
        if listen_for_client.is_some() {
            let (len, peer) = socket.recv_from(&mut packet).await?;
            socket.connect(peer).await?;
            write_packet(&mut send, &packet[..len]).await?;
        }
        loop {
            let len = socket.recv(&mut packet).await?;
            if (1..=MAX_UDP_PACKET).contains(&len) {
                write_packet(&mut send, &packet[..len]).await?;
            }
        }
    };
    let to_udp = async {
        let mut packet = [0u8; MAX_UDP_PACKET];
        loop {
            let len = usize::from(recv.read_u16_le().await?);
            ensure!((1..=MAX_UDP_PACKET).contains(&len), "无效的桥接 UDP 包长度");
            recv.read_exact(&mut packet[..len]).await?;
            socket.send(&packet[..len]).await?;
        }
    };
    tokio::select! {
        result = to_stream => result,
        result = to_udp => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ticket_and_share_link_roundtrip() -> Result<()> {
        let mut host = IrohRoomHost::start_local(14435).await?;
        let code = host.ticket().share_code()?;
        let url = format!("miryn://connect?target={code}&fp=012345ABCDEF");
        assert_eq!(IrohRoomTicket::parse(&url)?, *host.ticket());
        assert_eq!(
            unwrap_instant_link(&url)?,
            (code, Some("012345abcdef".into()))
        );
        assert!(unwrap_instant_link("miryn://connect?target=A&target=B").is_err());
        assert!(unwrap_instant_link("miryn://connect?target=A&fp=abc").is_err());
        let permanent = host.ticket().permanent_share_code();
        assert_eq!(
            IrohRoomTicket::parse(&permanent)?.endpoint.id,
            host.ticket().endpoint.id
        );
        let perm_url = format!("miryn://connect?target={permanent}&fp=012345ABCDEF");
        assert_eq!(
            IrohRoomTicket::parse(&perm_url)?.endpoint.id,
            host.ticket().endpoint.id
        );
        let relay: iroh::RelayUrl = "https://aps1-1.relay.n0.iroh-canary.iroh.link/".parse()?;
        let with_relay = IrohRoomTicket {
            endpoint: EndpointAddr::new(host.ticket().endpoint.id).with_relay_url(relay.clone()),
        };
        let relay_code = with_relay.permanent_share_code();
        assert!(relay_code.contains('@'));
        let parsed_relay = IrohRoomTicket::parse(&relay_code)?;
        assert_eq!(parsed_relay.endpoint.id, host.ticket().endpoint.id);
        assert_eq!(parsed_relay.endpoint.relay_urls().next(), Some(&relay));
        host.shutdown().await;
        assert!(!host.is_running());
        Ok(())
    }
}

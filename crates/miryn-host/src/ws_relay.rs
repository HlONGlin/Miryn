//! Client and host UDP-over-WebSocket relay tunnel.
//!
//! Tunnels end-to-end encrypted QUIC datagrams (TLS 1.3 + pinned host certificate)
//! over a standard WebSocket connection on the control plane's HTTP/HTTPS port,
//! providing a ToDesk-style TCP fallback whenever UDP/QUIC relay is blocked.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use miryn_proto::RelayTicket;
use tokio::{net::UdpSocket, sync::oneshot, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const CLIENT_PAIR_TIMEOUT: Duration = Duration::from_secs(12);
const HOST_PAIR_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PACKET_BYTES: usize = 2048;

pub struct WsUdpGuard {
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for WsUdpGuard {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

pub fn http_to_ws_url(
    server_url: &str,
    session_id: &str,
    role: &str,
    token: &str,
) -> Result<String> {
    let mut url = reqwest::Url::parse(server_url).context("无效的节点地址")?;
    let ws_scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        other => bail!("不支持的中继协议: {other}"),
    };
    url.set_scheme(ws_scheme)
        .map_err(|_| anyhow::anyhow!("无法切换到 WebSocket 协议"))?;
    url.set_path("/api/v1/relay/ws");
    url.query_pairs_mut()
        .clear()
        .append_pair("session_id", session_id)
        .append_pair("role", role)
        .append_pair("token", token);
    Ok(url.into())
}

fn loopback_target(bound: SocketAddr) -> SocketAddr {
    match bound.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bound.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), bound.port())
        }
        _ => bound,
    }
}

async fn wait_for_ready<S, E>(ws: &mut S, limit: Duration) -> Result<()>
where
    S: futures_util::Stream<Item = std::result::Result<Message, E>>
        + futures_util::Sink<Message, Error = E>
        + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    timeout(limit, async {
        while let Some(msg) = ws.next().await {
            match msg.context("TCP 中继信令中断")? {
                Message::Text(text) if text == "ready" => return Ok(()),
                Message::Ping(payload) => {
                    ws.send(Message::Pong(payload)).await.ok();
                }
                Message::Close(_) => bail!("TCP 中继对端已关闭"),
                _ => {}
            }
        }
        bail!("TCP 中继连接在对端就绪前关闭")
    })
    .await
    .context("等待 TCP 中继配对超时")?
}

/// Opens the client side of a TCP/WebSocket relay tunnel and returns a local
/// loopback UDP address that a standard `quinn` endpoint can dial directly.
pub async fn connect_ws_client(
    server_url: &str,
    ticket: &RelayTicket,
) -> Result<(WsUdpGuard, SocketAddr)> {
    let url = http_to_ws_url(server_url, &ticket.session_id, "client", &ticket.token)?;
    // Keep the large rustls/WebSocket handshake state off caller stacks (Windows GUI threads have 1 MiB stacks).
    Box::pin(connect_ws_client_inner(url)).await
}

async fn connect_ws_client_inner(url: String) -> Result<(WsUdpGuard, SocketAddr)> {
    let (mut ws, _) = timeout(WS_CONNECT_TIMEOUT, connect_async(&url))
        .await
        .context("连接 TCP 中继超时")?
        .context("连接 TCP 中继失败")?;
    wait_for_ready(&mut ws, CLIENT_PAIR_TIMEOUT).await?;

    let udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
    let local_addr = udp.local_addr()?;
    let (stop_tx, mut stop_rx) = oneshot::channel();
    let (mut ws_tx, mut ws_rx) = ws.split();

    tokio::spawn(async move {
        let mut peer: Option<SocketAddr> = None;
        let mut buf = vec![0u8; MAX_PACKET_BYTES];
        loop {
            tokio::select! {
                _ = &mut stop_rx => {
                    // Drain final QUIC Stop / CONNECTION_CLOSE datagrams before closing WebSocket.
                    let deadline = tokio::time::Instant::now() + Duration::from_millis(80);
                    while let Ok(Ok((len, _))) = tokio::time::timeout_at(deadline, udp.recv_from(&mut buf)).await {
                        if len > 0 && len <= MAX_PACKET_BYTES {
                            if ws_tx.send(Message::Binary(buf[..len].to_vec().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
                recv = udp.recv_from(&mut buf) => {
                    let Ok((len, from)) = recv else { break };
                    peer = Some(from);
                    if len == 0 || len > MAX_PACKET_BYTES { continue; }
                    if ws_tx.send(Message::Binary(buf[..len].to_vec().into())).await.is_err() {
                        break;
                    }
                }
                msg = ws_rx.next() => {
                    match msg {
                        Some(Ok(Message::Binary(data))) => {
                            if let Some(target) = peer {
                                if udp.send_to(&data, target).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = ws_tx.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
            }
        }
    });

    Ok((WsUdpGuard { stop: Some(stop_tx) }, local_addr))
}

/// Runs the host side of a TCP/WebSocket relay tunnel, pumping encrypted QUIC
/// datagrams between the control plane's WebSocket relay and the host's local
/// QUIC listener (`host_bound_addr`).
pub async fn run_ws_host(
    server_url: &str,
    ticket: &RelayTicket,
    host_bound_addr: SocketAddr,
) -> Result<()> {
    let target = loopback_target(host_bound_addr);
    let url = http_to_ws_url(server_url, &ticket.session_id, "host", &ticket.token)?;
    Box::pin(run_ws_host_inner(url, target)).await
}

async fn run_ws_host_inner(url: String, target: SocketAddr) -> Result<()> {
    let (mut ws, _) = timeout(WS_CONNECT_TIMEOUT, connect_async(&url))
        .await
        .context("主机连接 TCP 中继超时")?
        .context("主机连接 TCP 中继失败")?;
    wait_for_ready(&mut ws, HOST_PAIR_TIMEOUT).await?;

    let bind_ip = if target.is_ipv6() {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    let udp = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
    udp.connect(target).await?;

    let (mut ws_tx, mut ws_rx) = ws.split();
    let mut buf = vec![0u8; MAX_PACKET_BYTES];
    loop {
        tokio::select! {
            recv = udp.recv(&mut buf) => {
                let Ok(len) = recv else { break };
                if len == 0 || len > MAX_PACKET_BYTES { continue; }
                if ws_tx.send(Message::Binary(buf[..len].to_vec().into())).await.is_err() {
                    break;
                }
            }
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Binary(data))) => {
                        ensure!(data.len() <= MAX_PACKET_BYTES, "TCP 中继包过大");
                        if udp.send(&data).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = ws_tx.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }
    let _ = ws_tx.send(Message::Close(None)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_http_and_https_urls_to_ws_relay_endpoint() {
        let ws = http_to_ws_url("http://8.133.212.142:8787", "sess-1", "client", "tok+1").unwrap();
        assert_eq!(
            ws,
            "ws://8.133.212.142:8787/api/v1/relay/ws?session_id=sess-1&role=client&token=tok%2B1"
        );
        let wss = http_to_ws_url("https://relay.example.com/", "sess-2", "host", "abc").unwrap();
        assert_eq!(
            wss,
            "wss://relay.example.com/api/v1/relay/ws?session_id=sess-2&role=host&token=abc"
        );
    }

    #[test]
    fn resolves_unspecified_bind_addresses_to_loopback() {
        assert_eq!(
            loopback_target("0.0.0.0:14435".parse().unwrap()),
            "127.0.0.1:14435".parse().unwrap()
        );
        assert_eq!(
            loopback_target("[::]:14435".parse().unwrap()),
            "[::1]:14435".parse().unwrap()
        );
    }

    #[test]
    fn ws_relay_futures_stay_small_on_caller_stack() {
        let ticket = RelayTicket {
            session_id: "s".into(),
            relay_addr: "127.0.0.1:14433".parse().unwrap(),
            token: "t".into(),
            expires_at: chrono::Utc::now(),
        };
        let client_fut = connect_ws_client("http://127.0.0.1:8787", &ticket);
        let host_fut = run_ws_host("http://127.0.0.1:8787", &ticket, "127.0.0.1:14435".parse().unwrap());
        assert!(
            std::mem::size_of_val(&client_fut) < 4096,
            "connect_ws_client future too large: {} bytes",
            std::mem::size_of_val(&client_fut)
        );
        assert!(
            std::mem::size_of_val(&host_fut) < 4096,
            "run_ws_host future too large: {} bytes",
            std::mem::size_of_val(&host_fut)
        );
    }
}

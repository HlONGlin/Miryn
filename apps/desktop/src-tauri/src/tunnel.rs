use std::{future::Future, net::Ipv4Addr, sync::Arc, time::Duration};

use anyhow::{ensure, Context, Result};
use fast_socks5::{
    server::{Config, DenyAuthentication, Socks5Socket},
    util::target_addr::TargetAddr,
    ReplyError, Socks5Command,
};
use miryn_host::{
    connection::RemoteConnection,
    protocol::{QuicIo, TunnelOpenRequest, TunnelOpenResponse, STREAM_TAG_TUNNEL},
};
use miryn_proto::{read_frame, write_frame};
use serde::Serialize;
use tokio::{
    io::{copy_bidirectional, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use uuid::Uuid;

const DEFAULT_SOCKS_PORT: u16 = 10808;
const MAX_CLIENTS_PER_LISTENER: usize = 128;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelRuleInfo {
    id: String,
    local_port: u16,
    target_host: String,
    target_port: u16,
    active: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Socks5Status {
    running: bool,
    port: u16,
    listen_addr: String,
}

struct ListenerTask {
    connection_id: usize,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl ListenerTask {
    fn running(&self) -> bool {
        !self.task.is_finished()
    }

    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = (&mut self.task).await;
    }
}

impl Drop for ListenerTask {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct TunnelManager {
    rules: Vec<(TunnelRuleInfo, ListenerTask)>,
    socks: Option<ListenerTask>,
    socks_port: u16,
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            socks: None,
            socks_port: DEFAULT_SOCKS_PORT,
        }
    }
}

impl TunnelManager {
    pub(crate) fn list_rules(&self) -> Vec<TunnelRuleInfo> {
        self.rules
            .iter()
            .map(|(rule, task)| TunnelRuleInfo {
                active: task.running(),
                ..rule.clone()
            })
            .collect()
    }

    pub(crate) async fn add_rule(
        &mut self,
        connection: RemoteConnection,
        local_port: u16,
        target_host: String,
        target_port: u16,
    ) -> Result<TunnelRuleInfo> {
        let target_host = target_host.trim().to_owned();
        ensure!(
            !target_host.is_empty() && target_port != 0,
            "无效的隧道目标地址或端口"
        );
        let listener = bind_loopback(local_port).await?;
        let rule = TunnelRuleInfo {
            id: Uuid::new_v4().to_string(),
            local_port: listener.local_addr()?.port(),
            target_host: target_host.clone(),
            target_port,
            active: true,
        };
        let task = spawn_listener(listener, connection, move |mut tcp, connection| {
            let target_host = target_host.clone();
            async move {
                let mut quic = open_tunnel(&connection, target_host, target_port).await?;
                copy_bidirectional(&mut tcp, &mut quic).await?;
                Ok(())
            }
        });
        self.rules.push((rule.clone(), task));
        Ok(rule)
    }

    pub(crate) async fn remove_rule(&mut self, id: &str) -> Vec<TunnelRuleInfo> {
        if let Some(index) = self.rules.iter().position(|(rule, _)| rule.id == id) {
            let (_, task) = self.rules.remove(index);
            task.stop().await;
        }
        self.list_rules()
    }

    pub(crate) fn socks_status(&self) -> Socks5Status {
        Socks5Status {
            running: self.socks.as_ref().is_some_and(ListenerTask::running),
            port: self.socks_port,
            listen_addr: format!("{}:{}", Ipv4Addr::LOCALHOST, self.socks_port),
        }
    }

    pub(crate) async fn start_socks(
        &mut self,
        connection: RemoteConnection,
        port: u16,
    ) -> Result<Socks5Status> {
        if port == self.socks_port {
            if self.socks.as_ref().is_some_and(|task| {
                task.running() && task.connection_id == connection.connection.stable_id()
            }) {
                return Ok(self.socks_status());
            }
            // Release the old listener before binding the requested port again.
            self.stop_socks().await;
        }
        let listener = bind_loopback(port).await?;
        let port = listener.local_addr()?.port();
        self.stop_socks().await;
        self.socks_port = port;
        self.socks = Some(spawn_listener(listener, connection, serve_socks_client));
        Ok(self.socks_status())
    }

    pub(crate) async fn stop_socks(&mut self) -> Socks5Status {
        if let Some(task) = self.socks.take() {
            task.stop().await;
        }
        self.socks_status()
    }

    pub(crate) async fn shutdown(&mut self) {
        self.stop_socks().await;
        for (_, task) in std::mem::take(&mut self.rules) {
            task.stop().await;
        }
    }
}

async fn bind_loopback(port: u16) -> Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("无法监听 127.0.0.1:{port}"))
}

fn spawn_listener<F, Fut>(
    listener: TcpListener,
    connection: RemoteConnection,
    serve: F,
) -> ListenerTask
where
    F: Fn(TcpStream, RemoteConnection) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let connection_id = connection.connection.stable_id();
    let (stop, mut stopping) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = &mut stopping => break,
                _ = connection.connection.closed() => break,
                Some(_) = clients.join_next() => {},
                incoming = listener.accept() => match incoming {
                    Ok((tcp, _)) if clients.len() < MAX_CLIENTS_PER_LISTENER => {
                        let work = serve(tcp, connection.clone());
                        clients.spawn(async move {
                            if let Err(error) = work.await {
                                tracing::debug!(%error, "local tunnel client ended");
                            }
                        });
                    }
                    Ok(_) => {},
                    Err(error) => {
                        tracing::debug!(%error, "local tunnel listener ended");
                        break;
                    }
                },
            }
        }
        drop(listener);
        clients.shutdown().await;
    });
    ListenerTask {
        connection_id,
        stop: Some(stop),
        task,
    }
}

async fn open_tunnel(
    connection: &RemoteConnection,
    target_host: String,
    target_port: u16,
) -> Result<QuicIo> {
    timeout(Duration::from_secs(16), async {
        let (mut send, mut recv) = connection.open_stream(STREAM_TAG_TUNNEL, 10).await?;
        write_frame(
            &mut send,
            &TunnelOpenRequest {
                target_host,
                target_port,
                tcp: true,
            },
        )
        .await?;
        let response: TunnelOpenResponse = read_frame(&mut recv).await?;
        ensure!(
            response.accepted,
            "{}",
            response.reason.as_deref().unwrap_or("宿主拒绝隧道请求")
        );
        Ok(QuicIo(send, recv))
    })
    .await
    .context("打开隧道超时")?
}

async fn serve_socks_client(tcp: TcpStream, connection: RemoteConnection) -> Result<()> {
    let mut config = Config::<DenyAuthentication>::default();
    config.set_dns_resolve(false).set_execute_command(false);
    let request = timeout(
        Duration::from_secs(5),
        Socks5Socket::new(tcp, Arc::new(config)).upgrade_to_socks5(),
    )
    .await??;
    let target = match (request.cmd(), request.target_addr()) {
        (Some(Socks5Command::TCPConnect), Some(TargetAddr::Ip(addr))) => {
            Some((addr.ip().to_string(), addr.port()))
        }
        (Some(Socks5Command::TCPConnect), Some(TargetAddr::Domain(domain, port))) => {
            Some((domain.clone(), *port))
        }
        _ => None,
    };
    let mut tcp = request.into_inner();
    let Some((host, port)) = target else {
        socks_reply(&mut tcp, ReplyError::CommandNotSupported).await?;
        return Ok(());
    };
    let mut quic = match open_tunnel(&connection, host, port).await {
        Ok(quic) => quic,
        Err(error) => {
            socks_reply(&mut tcp, ReplyError::GeneralFailure).await?;
            return Err(error);
        }
    };
    socks_reply(&mut tcp, ReplyError::Succeeded).await?;
    copy_bidirectional(&mut tcp, &mut quic).await?;
    Ok(())
}

async fn socks_reply(tcp: &mut TcpStream, reply: ReplyError) -> std::io::Result<()> {
    // The remote bind address is not reported by the tunnel protocol.
    tcp.write_all(&[5, reply.as_u8(), 0, 1, 0, 0, 0, 0, 0, 0])
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use miryn_host::{
        config::{CaptureConfig, HostConfig},
        connection::{connect_direct_serverless, ClientAuthCredential, Route},
        session::Host,
    };
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn rules_and_socks_connect_forward_and_release_listeners() -> Result<()> {
        timeout(Duration::from_secs(15), async {
            let key = "test-tunnel-access-key";
            let dir = std::env::temp_dir().join(format!("miryn-tunnel-{}", Uuid::new_v4()));
            let host = Host::bind(HostConfig {
                server_url: String::new(),
                api_token: None,
                bind: (Ipv4Addr::LOCALHOST, 0).into(),
                device_id: "842910335".into(),
                name: "Tunnel fixture".into(),
                access_key: key.into(),
                lan_ips: Vec::new(),
                capture: CaptureConfig {
                    mock: true,
                    ..Default::default()
                },
                recv_dir: dir,
            })?;
            let addr = host.local_addr()?;
            let host_task = tokio::spawn(async move { host.run().await });
            let connection = connect_direct_serverless(
                addr,
                Route::Direct,
                "842910336",
                &ClientAuthCredential::Password(key.into()),
                None,
            )
            .await?;
            let target = bind_loopback(0).await?;
            let target_port = target.local_addr()?.port();
            let mut tunnels = TunnelManager::default();
            let rule = tunnels
                .add_rule(connection.clone(), 0, "127.0.0.1".into(), target_port)
                .await?;
            let rules = tunnels.list_rules();
            assert_eq!(rules.len(), 1);
            assert!(rules[0].active);
            let rule_addr = (Ipv4Addr::LOCALHOST, rule.local_port);
            let mut tcp = TcpStream::connect(rule_addr).await?;
            let (mut server, _) = target.accept().await?;
            let mut bytes = [0; 4];
            tcp.write_all(b"ping").await?;
            server.read_exact(&mut bytes).await?;
            assert_eq!(&bytes, b"ping");
            assert!(tunnels.remove_rule(&rule.id).await.is_empty());
            assert!(TcpStream::connect(rule_addr).await.is_err());

            let proxy = tunnels.start_socks(connection.clone(), 0).await?;
            assert!(proxy.running);
            let mut sock = TcpStream::connect(proxy.listen_addr.as_str()).await?;
            sock.write_all(&[5, 1, 0]).await?;
            let mut method = [0; 2];
            sock.read_exact(&mut method).await?;
            assert_eq!(method, [5, 0]);
            let mut request = b"\x05\x01\x00\x03\x09localhost".to_vec();
            request.extend_from_slice(&target_port.to_be_bytes());
            sock.write_all(&request).await?;
            let mut reply = [0; 10];
            sock.read_exact(&mut reply).await?;
            assert_eq!(reply[..4], [5, 0, 0, 1]);
            let (mut server, _) = target.accept().await?;
            server.write_all(b"pong").await?;
            sock.read_exact(&mut bytes).await?;
            assert_eq!(&bytes, b"pong");

            let mut refused = TcpStream::connect(proxy.listen_addr.as_str()).await?;
            refused.write_all(&[5, 1, 0]).await?;
            refused.read_exact(&mut method).await?;
            let len = request.len();
            request[len - 2..].copy_from_slice(&0u16.to_be_bytes());
            refused.write_all(&request).await?;
            refused.read_exact(&mut reply).await?;
            assert_eq!(reply[1], ReplyError::GeneralFailure.as_u8());

            let next = connect_direct_serverless(
                addr,
                Route::Direct,
                "842910337",
                &ClientAuthCredential::Password(key.into()),
                None,
            )
            .await?;
            assert!(tunnels.start_socks(next.clone(), proxy.port).await?.running);
            assert_eq!(
                tunnels.socks.as_ref().unwrap().connection_id,
                next.connection.stable_id(),
            );
            connection.close();
            assert!(TcpStream::connect(proxy.listen_addr.as_str()).await.is_ok());

            tunnels.shutdown().await;
            assert!(!tunnels.socks_status().running);
            assert!(TcpStream::connect(proxy.listen_addr).await.is_err());
            next.close();
            host_task.abort();
            Ok(())
        })
        .await
        .context("desktop TCP tunnel test timed out")?
    }
}

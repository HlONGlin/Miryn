use std::{
    collections::{hash_map::Entry, HashMap},
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Utc;
use miryn_proto::{
    read_frame, write_frame, AuthSigner, RelayConnectRequest, RelayConnectResponse, RelayRole,
};
use quinn::{
    crypto::rustls::QuicClientConfig, Connection, Endpoint, Incoming, RecvStream, SendStream,
};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use tokio::{
    io,
    sync::{oneshot, Mutex},
    task::JoinSet,
    time,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const PEER_TIMEOUT: Duration = Duration::from_secs(60);

type BiStream = (SendStream, RecvStream);

struct RelayPeer {
    connection: Connection,
    stream: BiStream,
}

struct PendingPeer {
    connection_id: usize,
    role: RelayRole,
    pair_with: oneshot::Sender<RelayPeer>,
}

#[derive(Clone)]
pub struct QuicRelayServer {
    endpoint: Endpoint,
    signer: AuthSigner,
    pending: Arc<Mutex<HashMap<String, PendingPeer>>>,
    active_relays: Arc<AtomicUsize>,
}

impl QuicRelayServer {
    pub fn bind(addr: SocketAddr, signer: AuthSigner) -> Result<Self> {
        let _ = ring_provider().install_default();
        let rcgen::CertifiedKey { cert, key_pair } = rcgen::generate_simple_self_signed(vec![
            "miryn.local".to_owned(),
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])?;
        let mut config = quinn::ServerConfig::with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
        )?;
        let mut transport = quinn::TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(10)));
        config.transport_config(Arc::new(transport));

        Ok(Self {
            endpoint: Endpoint::server(config, addr)?,
            signer,
            pending: Arc::new(Mutex::new(HashMap::new())),
            active_relays: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn active_relays(&self) -> usize {
        self.active_relays.load(Ordering::Relaxed)
    }

    pub fn active_relays_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.active_relays)
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"server shutdown");
    }

    pub async fn run(&self) -> Result<()> {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else { break };
                    let relay = self.clone();
                    connections.spawn(async move {
                        if let Err(error) = relay.handle_connection(incoming).await {
                            tracing::debug!(%error, "QUIC relay connection ended");
                        }
                    });
                }
                Some(result) = connections.join_next() => result?,
            }
        }
        while let Some(result) = connections.join_next().await {
            result?;
        }
        self.endpoint.wait_idle().await;
        Ok(())
    }

    async fn handle_connection(&self, incoming: Incoming) -> Result<()> {
        let (mut peer, request) = time::timeout(HANDSHAKE_TIMEOUT, async {
            let connection = incoming.await?;
            let (send, mut recv) = connection.accept_bi().await?;
            let request: RelayConnectRequest = read_frame(&mut recv).await?;
            Ok::<_, anyhow::Error>((
                RelayPeer {
                    connection,
                    stream: (send, recv),
                },
                request,
            ))
        })
        .await
        .context("relay handshake timed out")??;

        let Ok(claims) = self.signer.verify_token(&request.token) else {
            return reject(&mut peer.stream.0, "invalid relay token").await;
        };
        if request.session_id.is_empty()
            || claims.scope != "relay"
            || claims.subject != request.session_id
        {
            return reject(
                &mut peer.stream.0,
                "token is not valid for this relay session",
            )
            .await;
        }

        let connection_id = peer.connection.stable_id();
        let (pair_with, paired) = oneshot::channel();
        let waiting = PendingPeer {
            connection_id,
            role: request.role,
            pair_with,
        };
        let mut pending = self.pending.lock().await;
        match pending.entry(request.session_id.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(waiting);
            }
            Entry::Occupied(mut slot) if slot.get().pair_with.is_closed() => {
                slot.insert(waiting);
            }
            Entry::Occupied(slot) if slot.get().role == request.role => {
                drop(pending);
                return reject(&mut peer.stream.0, "relay role is already waiting").await;
            }
            Entry::Occupied(slot) => {
                let partner = slot.remove();
                drop(pending);
                return match partner.pair_with.send(peer) {
                    Ok(()) => Ok(()),
                    Err(mut peer) => {
                        reject(&mut peer.stream.0, "relay peer is no longer waiting").await
                    }
                };
            }
        }
        drop(pending);

        // The first peer gets one acknowledgment before waiting. Its next bytes are relay data.
        let remaining = claims
            .expires_at
            .saturating_sub(Utc::now().timestamp())
            .saturating_add(1);
        let wait = PEER_TIMEOUT.min(Duration::from_secs(remaining.max(0) as u64));
        let partner = tokio::select! {
            result = time::timeout(wait, async {
                accept(&mut peer.stream.0, false).await?;
                paired.await.context("relay peer handoff failed")
            }) => result.context("relay peer timed out").and_then(|result| result),
            error = peer.connection.closed() => Err(error.into()),
        };
        let mut pending = self.pending.lock().await;
        if let Entry::Occupied(slot) = pending.entry(request.session_id) {
            if slot.get().connection_id == connection_id {
                slot.remove();
            }
        }
        drop(pending);
        match partner {
            Ok(partner) => self.relay_pair(peer, partner).await,
            Err(error) => {
                peer.connection
                    .close(1u32.into(), b"relay peer unavailable");
                Err(error)
            }
        }
    }

    async fn relay_pair(&self, first: RelayPeer, mut second: RelayPeer) -> Result<()> {
        self.active_relays.fetch_add(1, Ordering::Relaxed);
        let _active = ActiveRelay(&self.active_relays);
        time::timeout(HANDSHAKE_TIMEOUT, accept(&mut second.stream.0, true)).await??;

        let a = first.connection;
        let b = second.connection;
        tokio::select! {
            _ = a.closed() => {},
            _ = b.closed() => {},
            _ = relay_streams(&a, &b, first.stream, second.stream) => {},
            _ = relay_datagrams(&a, &b) => {},
            _ = relay_datagrams(&b, &a) => {},
        }
        a.close(0u32.into(), b"relay ended");
        b.close(0u32.into(), b"relay ended");
        Ok(())
    }
}

struct ActiveRelay<'a>(&'a AtomicUsize);

impl Drop for ActiveRelay<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn accept(send: &mut SendStream, peer_connected: bool) -> Result<()> {
    write_frame(
        send,
        &RelayConnectResponse {
            accepted: true,
            peer_connected,
            reason: None,
        },
    )
    .await?;
    Ok(())
}

async fn reject(send: &mut SendStream, reason: &str) -> Result<()> {
    time::timeout(HANDSHAKE_TIMEOUT, async {
        write_frame(
            send,
            &RelayConnectResponse {
                accepted: false,
                peer_connected: false,
                reason: Some(reason.to_owned()),
            },
        )
        .await?;
        send.finish()?;
        send.stopped().await?;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(())
}

async fn relay_streams(
    a: &Connection,
    b: &Connection,
    first: BiStream,
    second: BiStream,
) -> Result<()> {
    let mut streams = JoinSet::new();
    streams.spawn(copy_bi(first, second));
    loop {
        tokio::select! {
            stream = a.accept_bi() => { streams.spawn(open_and_copy(stream?, b.clone())); }
            stream = b.accept_bi() => { streams.spawn(open_and_copy(stream?, a.clone())); }
            Some(result) = streams.join_next() => {
                if let Err(error) = result? {
                    tracing::debug!(%error, "QUIC relay stream ended");
                }
            }
        }
    }
}

async fn open_and_copy(stream: BiStream, dest: Connection) -> Result<()> {
    copy_bi(stream, dest.open_bi().await?).await
}

async fn copy_bi(
    (mut a_send, mut a_recv): BiStream,
    (mut b_send, mut b_recv): BiStream,
) -> Result<()> {
    async fn copy(source: &mut RecvStream, dest: &mut SendStream) -> Result<()> {
        io::copy(source, dest).await?;
        dest.finish()?;
        Ok(())
    }
    tokio::try_join!(
        copy(&mut a_recv, &mut b_send),
        copy(&mut b_recv, &mut a_send)
    )?;
    Ok(())
}

async fn relay_datagrams(source: &Connection, dest: &Connection) {
    while let Ok(datagram) = source.read_datagram().await {
        if let Err(error) = dest.send_datagram(datagram) {
            tracing::trace!(%error, "QUIC relay dropped datagram");
        }
    }
}

/// Builds a loopback client for development with self-signed relay certificates.
pub fn build_insecure_quic_client() -> Result<Endpoint> {
    let provider = ring_provider();
    let _ = provider.clone().install_default();
    let verifier = SkipServerCertificate(provider);
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    let mut endpoint = Endpoint::client(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(config)?,
    )));
    Ok(endpoint)
}

#[allow(
    deprecated,
    reason = "The server contract selects rustls's ring provider"
)]
fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Debug)]
struct SkipServerCertificate(CryptoProvider);

impl ServerCertVerifier for SkipServerCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

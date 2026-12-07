use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use miryn_proto::{
    read_frame, write_frame, AuthSigner, CandidateKind, ControlMessage, EndpointCandidate,
    LinkQuality, MeshKind, MeshProvider, RelayConnectRequest, RelayConnectResponse, RelayRole,
    RelayTicket,
};
use quinn::{Connection, Endpoint};
use rustls::pki_types::CertificateDer;
use tokio::{net::lookup_host, task::JoinSet, time::timeout};

use crate::{
    abr::AbrController,
    mtu::MtuController,
    quic::{client_endpoint, connect, MirynQuicSession},
};

#[derive(Clone)]
pub enum RouteCandidate {
    Direct(EndpointCandidate),
    Mesh {
        endpoint: EndpointCandidate,
        provider: Arc<dyn MeshProvider>,
        direct: bool,
    },
    Relay {
        endpoint: EndpointCandidate,
        ticket: RelayTicket,
        device_id: String,
        role: RelayRole,
        node: String,
    },
}

impl RouteCandidate {
    fn endpoint(&self) -> &EndpointCandidate {
        match self {
            Self::Direct(endpoint) | Self::Mesh { endpoint, .. } | Self::Relay { endpoint, .. } => {
                endpoint
            }
        }
    }

    fn tiebreak(&self) -> u8 {
        match self.endpoint().kind {
            CandidateKind::Lan => 0,
            CandidateKind::Mesh(MeshKind::EasyTier) => 1,
            CandidateKind::Mesh(_) => 2,
            CandidateKind::PublicReflexive => 3,
            CandidateKind::ServerRelay => 4,
        }
    }
}

pub struct ProbedRoute {
    pub candidate: RouteCandidate,
    pub quality: LinkQuality,
    pub session: MirynQuicSession,
}

#[derive(Clone)]
pub struct RouteProber {
    timeout: Duration,
    direct_mtu: MtuController,
    mesh_mtu: MtuController,
    direct_roots: Vec<CertificateDer<'static>>,
    relay_roots: Vec<CertificateDer<'static>>,
}

impl Default for RouteProber {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(2),
            direct_mtu: MtuController::direct(),
            mesh_mtu: MtuController::mesh(),
            direct_roots: Vec::new(),
            relay_roots: Vec::new(),
        }
    }
}

impl RouteProber {
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_direct_roots(mut self, certificates: Vec<CertificateDer<'static>>) -> Self {
        self.direct_roots = certificates;
        self
    }

    pub fn with_relay_roots(mut self, certificates: Vec<CertificateDer<'static>>) -> Self {
        self.relay_roots = certificates;
        self
    }

    pub async fn probe(
        &self,
        candidate: RouteCandidate,
        signer: AuthSigner,
    ) -> Result<ProbedRoute> {
        let (session, quality) = timeout(self.timeout, self.probe_route(&candidate, signer))
            .await
            .context("route probe timed out")??;
        Ok(ProbedRoute {
            candidate,
            quality,
            session,
        })
    }

    async fn probe_route(
        &self,
        candidate: &RouteCandidate,
        signer: AuthSigner,
    ) -> Result<(MirynQuicSession, LinkQuality)> {
        let mut attempts = JoinSet::new();
        let endpoint = candidate.endpoint();
        for addr in lookup_host((endpoint.addr.as_str(), endpoint.port)).await? {
            let prober = self.clone();
            let candidate = candidate.clone();
            let signer = signer.clone();
            attempts.spawn(async move { prober.dial_candidate(&candidate, addr, signer).await });
        }
        let mut last_error = None;
        while let Some(attempt) = attempts.join_next().await {
            match attempt? {
                Ok(route) => return Ok(route),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("candidate resolved to no addresses")))
    }

    async fn dial_candidate(
        &self,
        candidate: &RouteCandidate,
        addr: SocketAddr,
        signer: AuthSigner,
    ) -> Result<(MirynQuicSession, LinkQuality)> {
        match candidate {
            RouteCandidate::Direct(endpoint) => {
                let (session, rtt_ms) = self
                    .dial_direct(addr, signer, false, &self.direct_mtu)
                    .await?;
                let quality = match endpoint.kind {
                    CandidateKind::Lan => LinkQuality::LanDirect { rtt_ms },
                    CandidateKind::PublicReflexive => LinkQuality::ServerP2P { rtt_ms },
                    _ => bail!("direct route requires a LAN or public endpoint"),
                };
                Ok((session, quality))
            }
            RouteCandidate::Mesh {
                endpoint,
                provider,
                direct,
            } => {
                let kind = provider.kind();
                ensure!(
                    endpoint.kind == CandidateKind::Mesh(kind),
                    "mesh candidate and provider disagree"
                );
                let (session, rtt_ms) = self
                    .dial_direct(addr, signer, provider.is_encrypted_tunnel(), &self.mesh_mtu)
                    .await?;
                let quality = if *direct {
                    LinkQuality::MeshP2P {
                        provider: kind,
                        rtt_ms,
                    }
                } else {
                    LinkQuality::MeshRelay {
                        provider: kind,
                        rtt_ms,
                    }
                };
                Ok((session, quality))
            }
            RouteCandidate::Relay {
                endpoint,
                ticket,
                device_id,
                role,
                node,
            } => {
                ensure!(
                    endpoint.kind == CandidateKind::ServerRelay,
                    "relay candidate requires a relay endpoint"
                );
                let (session, rtt_ms) = self
                    .dial_relay(addr, ticket, device_id, *role, signer)
                    .await?;
                Ok((
                    session,
                    LinkQuality::ServerRelay {
                        node: node.clone(),
                        rtt_ms,
                    },
                ))
            }
        }
    }

    async fn dial_direct(
        &self,
        addr: SocketAddr,
        signer: AuthSigner,
        skip_app_encryption: bool,
        mtu: &MtuController,
    ) -> Result<(MirynQuicSession, u32)> {
        let endpoint = endpoint_for_peer(addr, mtu, &self.direct_roots)?;
        let started = Instant::now();
        let connection = connect(&endpoint, addr).await?;
        let session =
            MirynQuicSession::open_direct(connection, signer, skip_app_encryption, mtu).await?;
        Ok((session.with_endpoint(endpoint), rtt_ms(started)))
    }

    async fn dial_relay(
        &self,
        addr: SocketAddr,
        ticket: &RelayTicket,
        device_id: &str,
        role: RelayRole,
        signer: AuthSigner,
    ) -> Result<(MirynQuicSession, u32)> {
        let endpoint = endpoint_for_peer(addr, &self.direct_mtu, &self.relay_roots)?;
        let started = Instant::now();
        let connection = connect(&endpoint, addr).await?;
        let control = relay_control(&connection, ticket, device_id, role).await?;
        let session = MirynQuicSession::from_control(
            connection,
            control,
            signer,
            false,
            &self.direct_mtu,
            true,
        )?;
        Ok((session.with_endpoint(endpoint), rtt_ms(started)))
    }
}

fn endpoint_for_peer(
    addr: SocketAddr,
    mtu: &MtuController,
    certificates: &[CertificateDer<'static>],
) -> Result<Endpoint> {
    ensure!(
        addr.ip().is_loopback() || !certificates.is_empty(),
        "remote QUIC peers require a trusted certificate"
    );
    let bind_ip = match addr.ip() {
        IpAddr::V4(_) if certificates.is_empty() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(_) if certificates.is_empty() => Ipv6Addr::LOCALHOST.into(),
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    client_endpoint(SocketAddr::new(bind_ip, 0), mtu, certificates)
}

fn rtt_ms(started: Instant) -> u32 {
    started.elapsed().as_millis().try_into().unwrap_or(u32::MAX)
}

async fn relay_control(
    connection: &Connection,
    ticket: &RelayTicket,
    device_id: &str,
    role: RelayRole,
) -> Result<crate::quic::BiStream> {
    let (mut send, mut recv) = connection.open_bi().await?;
    write_frame(
        &mut send,
        &RelayConnectRequest {
            session_id: ticket.session_id.clone(),
            token: ticket.token.clone(),
            device_id: device_id.to_owned(),
            role,
        },
    )
    .await?;
    let response: RelayConnectResponse = read_frame(&mut recv).await?;
    ensure!(
        response.accepted,
        "relay rejected connection: {}",
        response.reason.as_deref().unwrap_or("unknown reason")
    );
    Ok((send, recv))
}

#[derive(Default)]
pub struct TransportEngine {
    prober: RouteProber,
    abr: AbrController,
}

impl TransportEngine {
    pub fn new(prober: RouteProber) -> Self {
        Self {
            prober,
            abr: AbrController::new(),
        }
    }

    pub async fn connect_direct(
        &self,
        addr: SocketAddr,
        signer: AuthSigner,
        skip_app_encryption: bool,
    ) -> Result<MirynQuicSession> {
        let mtu = if skip_app_encryption {
            &self.prober.mesh_mtu
        } else {
            &self.prober.direct_mtu
        };
        let (session, _) = timeout(
            self.prober.timeout,
            self.prober
                .dial_direct(addr, signer, skip_app_encryption, mtu),
        )
        .await
        .context("direct connection timed out")??;
        Ok(session)
    }

    pub async fn connect_via_relay(
        &self,
        relay_addr: SocketAddr,
        ticket: &RelayTicket,
        device_id: &str,
        role: RelayRole,
        signer: AuthSigner,
    ) -> Result<MirynQuicSession> {
        let (session, _) = timeout(
            self.prober.timeout,
            self.prober
                .dial_relay(relay_addr, ticket, device_id, role, signer),
        )
        .await
        .context("relay connection timed out")??;
        Ok(session)
    }

    pub async fn connect_best(
        &self,
        candidates: &[RouteCandidate],
        signer: AuthSigner,
    ) -> Result<ProbedRoute> {
        let mut probes = JoinSet::new();
        for (index, candidate) in candidates.iter().cloned().enumerate() {
            let prober = self.prober.clone();
            let signer = signer.clone();
            probes.spawn(async move { (index, prober.probe(candidate, signer).await) });
        }
        let mut best = None;
        let mut last_error = None;
        while let Some(probe) = probes.join_next().await {
            let (index, probe) = probe?;
            match probe {
                Ok(route) => {
                    let score = (
                        route.quality.preference_score(),
                        route.candidate.tiebreak(),
                        index,
                    );
                    if best
                        .as_ref()
                        .is_none_or(|(best_score, _)| score < *best_score)
                    {
                        best = Some((score, route));
                    }
                }
                Err(error) => last_error = Some(error),
            }
        }
        best.map(|(_, route)| route).with_context(|| {
            last_error.map_or_else(
                || "no route candidates".into(),
                |error| format!("no reachable route: {error:#}"),
            )
        })
    }

    pub fn update_link(&mut self, quality: &LinkQuality, loss_rate: f32) -> Option<ControlMessage> {
        if !quality.is_mesh_encrypted() {
            self.prober.direct_mtu.record_packet_loss(loss_rate);
        }
        self.abr.update(quality, loss_rate)
    }

    pub async fn reprobe_on_loss(
        &self,
        loss_rate: f32,
        candidates: &[RouteCandidate],
        signer: AuthSigner,
    ) -> Result<Option<ProbedRoute>> {
        if AbrController::should_migrate(loss_rate) {
            return self.connect_best(candidates, signer).await.map(Some);
        }
        Ok(None)
    }
}

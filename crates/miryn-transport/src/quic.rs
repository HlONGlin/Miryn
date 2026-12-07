use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use miryn_proto::{
    read_frame, write_frame, AudioFramePacket, AuthSigner, ControlMessage, InputEvent,
    StreamChannel, VideoFramePacket,
};
use quinn::{crypto::rustls::QuicClientConfig, Connection, Endpoint, RecvStream, SendStream};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    DigitallySignedStruct, RootCertStore, SignatureScheme,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::{
    sync::{mpsc, Mutex, OnceCell},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

use crate::mtu::MtuController;

const SERVER_NAME: &str = "miryn.local";
const STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(3);
const INPUT_PRIORITY: i32 = 100;
const CONTROL_PRIORITY: i32 = 50;
const AUDIO_PRIORITY: i32 = 10;
const QUEUE_CAPACITY: usize = 16;

pub type BiStream = (SendStream, RecvStream);

pub fn build_server_endpoint(
    bind_addr: SocketAddr,
    mtu: &MtuController,
) -> Result<(Endpoint, CertificateDer<'static>)> {
    build_server_endpoint_from_socket(UdpSocket::bind(bind_addr)?, mtu)
}

pub fn build_server_endpoint_from_socket(
    socket: UdpSocket,
    mtu: &MtuController,
) -> Result<(Endpoint, CertificateDer<'static>)> {
    build_server_endpoint_with_identity(socket, mtu, &ServerIdentity::generate()?)
}

#[derive(Serialize, Deserialize)]
pub struct ServerIdentity {
    certificate: Vec<u8>,
    private_key: Vec<u8>,
}

impl ServerIdentity {
    pub fn generate() -> Result<Self> {
        let rcgen::CertifiedKey { cert, key_pair } = rcgen::generate_simple_self_signed(vec![
            SERVER_NAME.into(),
            "localhost".into(),
            "127.0.0.1".into(),
            "::1".into(),
        ])?;
        Ok(Self {
            certificate: cert.der().to_vec(),
            private_key: key_pair.serialize_der(),
        })
    }
}

pub fn build_server_endpoint_with_identity(
    socket: UdpSocket,
    mtu: &MtuController,
    identity: &ServerIdentity,
) -> Result<(Endpoint, CertificateDer<'static>)> {
    let _ = ring_provider().install_default();
    let certificate = CertificateDer::from(identity.certificate.clone());
    let mut config = quinn::ServerConfig::with_single_cert(
        vec![certificate.clone()],
        PrivatePkcs8KeyDer::from(identity.private_key.clone()).into(),
    )?;
    config.transport_config(mtu.transport_config());
    let endpoint = Endpoint::new(
        mtu.endpoint_config()?,
        Some(config),
        socket,
        quinn::default_runtime().context("no QUIC runtime available")?,
    )?;
    Ok((endpoint, certificate))
}

/// Creates an IPv4 loopback client for working with self-signed development endpoints.
pub fn build_client_endpoint(mtu: &MtuController) -> Result<Endpoint> {
    client_endpoint(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), mtu, &[])
}

pub fn build_client_endpoint_with_roots(
    bind_addr: SocketAddr,
    mtu: &MtuController,
    certificates: &[CertificateDer<'static>],
) -> Result<Endpoint> {
    ensure!(
        !certificates.is_empty(),
        "at least one trusted QUIC certificate is required"
    );
    client_endpoint(bind_addr, mtu, certificates)
}

pub(crate) fn client_endpoint(
    bind_addr: SocketAddr,
    mtu: &MtuController,
    certificates: &[CertificateDer<'static>],
) -> Result<Endpoint> {
    ensure!(
        !certificates.is_empty() || bind_addr.ip().is_loopback(),
        "self-signed client requires a loopback bind address"
    );
    build_endpoint(bind_addr, mtu, certificates)
}

/// For peers that mutually authenticate at the application layer before opening channels.
pub fn build_application_authenticated_client(
    bind_addr: SocketAddr,
    mtu: &MtuController,
) -> Result<Endpoint> {
    build_endpoint(bind_addr, mtu, &[])
}

fn build_endpoint(
    bind_addr: SocketAddr,
    mtu: &MtuController,
    certificates: &[CertificateDer<'static>],
) -> Result<Endpoint> {
    let provider = Arc::new(ring_provider());
    let _ = (*provider).clone().install_default();
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?;
    let tls = if certificates.is_empty() {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(LoopbackVerifier(provider)))
            .with_no_client_auth()
    } else {
        let mut roots = RootCertStore::empty();
        for certificate in certificates {
            roots.add(certificate.clone())?;
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(mtu.transport_config());
    let mut endpoint = Endpoint::new(
        mtu.endpoint_config()?,
        None,
        UdpSocket::bind(bind_addr)?,
        quinn::default_runtime().context("no QUIC runtime available")?,
    )?;
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

pub(crate) async fn connect(endpoint: &Endpoint, addr: SocketAddr) -> Result<Connection> {
    Ok(endpoint.connect(addr, SERVER_NAME)?.await?)
}

#[allow(
    deprecated,
    reason = "The transport contract selects rustls's ring provider"
)]
fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Debug)]
struct LoopbackVerifier(Arc<CryptoProvider>);

impl ServerCertVerifier for LoopbackVerifier {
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

pub struct MirynQuicSession {
    connection: Connection,
    endpoint: Option<Endpoint>,
    signer: AuthSigner,
    pub skip_app_encryption: bool,
    datagram_limit: usize,
    server_relay: bool,
    control_tx: Mutex<SendStream>,
    control_rx: Mutex<mpsc::Receiver<Result<control_wire::ControlFrame>>>,
    input_tx: OnceCell<Mutex<SendStream>>,
    input_rx: Mutex<mpsc::Receiver<Result<InputEvent>>>,
    video_rx: Mutex<mpsc::Receiver<RecvStream>>,
    audio_rx: Mutex<mpsc::Receiver<RecvStream>>,
    ssh_rx: Mutex<mpsc::Receiver<BiStream>>,
    file_rx: Mutex<mpsc::Receiver<BiStream>>,
    readers: [JoinHandle<()>; 2],
}

impl MirynQuicSession {
    pub async fn open_direct(
        connection: Connection,
        signer: AuthSigner,
        skip_app_encryption: bool,
        mtu: &MtuController,
    ) -> Result<Self> {
        let control = open_channel(&connection, StreamChannel::Control, CONTROL_PRIORITY).await?;
        Self::from_control(connection, control, signer, skip_app_encryption, mtu, false)
    }

    pub async fn accept_direct(
        connection: Connection,
        signer: AuthSigner,
        skip_app_encryption: bool,
        mtu: &MtuController,
    ) -> Result<Self> {
        let (send, mut recv) = connection.accept_bi().await?;
        let id = timeout(STREAM_HEADER_TIMEOUT, read_channel(&mut recv)).await??;
        ensure!(
            id == StreamChannel::Control as u8,
            "expected direct control stream"
        );
        Self::from_control(
            connection,
            (send, recv),
            signer,
            skip_app_encryption,
            mtu,
            false,
        )
    }

    pub(crate) fn from_control(
        connection: Connection,
        (send, recv): BiStream,
        signer: AuthSigner,
        skip_app_encryption: bool,
        mtu: &MtuController,
        server_relay: bool,
    ) -> Result<Self> {
        send.set_priority(CONTROL_PRIORITY)?;
        let (control_tx, control_rx) = mpsc::channel(QUEUE_CAPACITY);
        let (input, input_rx) = mpsc::channel(QUEUE_CAPACITY);
        let (video, video_rx) = mpsc::channel(QUEUE_CAPACITY);
        let (audio, audio_rx) = mpsc::channel(QUEUE_CAPACITY);
        let (ssh, ssh_rx) = mpsc::channel(QUEUE_CAPACITY);
        let (file, file_rx) = mpsc::channel(QUEUE_CAPACITY);
        let incoming = IncomingChannels {
            input,
            video,
            audio,
            ssh,
            file,
        };
        let readers = [
            tokio::spawn(read_frames(recv, control_tx)),
            tokio::spawn(receive_channels(connection.clone(), incoming, server_relay)),
        ];
        Ok(Self {
            connection,
            endpoint: None,
            signer,
            skip_app_encryption,
            datagram_limit: mtu.payload_mtu().into(),
            server_relay,
            control_tx: Mutex::new(send),
            control_rx: Mutex::new(control_rx),
            input_tx: OnceCell::new(),
            input_rx: Mutex::new(input_rx),
            video_rx: Mutex::new(video_rx),
            audio_rx: Mutex::new(audio_rx),
            ssh_rx: Mutex::new(ssh_rx),
            file_rx: Mutex::new(file_rx),
            readers,
        })
    }

    pub(crate) fn with_endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn rebind(&self, socket: UdpSocket) -> Result<()> {
        self.endpoint
            .as_ref()
            .context("session does not own a client endpoint")?
            .rebind(socket)?;
        Ok(())
    }

    pub async fn send_control(&self, message: &ControlMessage) -> Result<()> {
        write_frame(
            &mut *self.control_tx.lock().await,
            &control_wire::ControlRef(message),
        )
        .await?;
        Ok(())
    }

    pub async fn recv_control(&self) -> Result<ControlMessage> {
        Ok(next(&self.control_rx).await??.0)
    }

    pub fn verify_video_frame(&self, frame: &VideoFramePacket) -> bool {
        if self.skip_app_encryption {
            frame.lightweight_tag.as_ref().is_some_and(|tag| {
                self.signer
                    .verify_lightweight_tag(frame.frame_id, &frame.payload, tag)
            })
        } else {
            true
        }
    }

    pub async fn send_video_frame(&self, frame: &VideoFramePacket) -> Result<()> {
        let mut packet = frame.clone();
        packet.lightweight_tag = self.skip_app_encryption.then(|| {
            self.signer
                .compute_lightweight_tag(packet.frame_id, &packet.payload)
        });
        if !packet.is_keyframe {
            let limit = self
                .connection
                .max_datagram_size()
                .unwrap_or_default()
                .min(self.datagram_limit);
            // The channel identifier occupies one additional datagram byte.
            if bincode::serialized_size(&packet)? < limit as u64 {
                let mut bytes = vec![StreamChannel::Video as u8];
                bincode::serialize_into(&mut bytes, &packet)?;
                match self.connection.send_datagram(bytes.into()) {
                    Ok(()) => return Ok(()),
                    Err(quinn::SendDatagramError::ConnectionLost(error)) => {
                        return Err(error.into())
                    }
                    Err(_) => {}
                }
            }
        }
        self.send_media(StreamChannel::Video, 0, &packet).await
    }

    pub async fn recv_video_frame(&self) -> Result<VideoFramePacket> {
        let frame = tokio::select! {
            datagram = self.connection.read_datagram() => {
                let datagram = datagram?;
                ensure!(datagram.first() == Some(&(StreamChannel::Video as u8)), "invalid video datagram channel");
                bincode::deserialize(&datagram[1..])?
            }
            stream = next(&self.video_rx) => read_frame(&mut stream?).await?,
        };
        ensure!(
            self.verify_video_frame(&frame),
            "invalid video frame authentication tag"
        );
        Ok(frame)
    }

    pub async fn send_audio_frame(&self, frame: &AudioFramePacket) -> Result<()> {
        self.send_media(StreamChannel::Audio, AUDIO_PRIORITY, frame)
            .await
    }

    pub async fn recv_audio_frame(&self) -> Result<AudioFramePacket> {
        Ok(read_frame(&mut next(&self.audio_rx).await?).await?)
    }

    async fn send_media<T: Serialize>(
        &self,
        channel: StreamChannel,
        priority: i32,
        frame: &T,
    ) -> Result<()> {
        if self.server_relay {
            let (mut send, mut recv) = open_channel(&self.connection, channel, priority).await?;
            write_frame(&mut send, frame).await?;
            send.finish()?;
            recv.read_to_end(0).await?;
        } else {
            let mut send = self.connection.open_uni().await?;
            send.set_priority(priority)?;
            send.write_all(&[channel as u8]).await?;
            write_frame(&mut send, frame).await?;
            send.finish()?;
        }
        Ok(())
    }

    pub async fn send_input(&self, event: &InputEvent) -> Result<()> {
        let send = self
            .input_tx
            .get_or_try_init(|| async {
                let (send, mut recv) =
                    open_channel(&self.connection, StreamChannel::Input, INPUT_PRIORITY).await?;
                recv.read_to_end(0).await?;
                Ok::<_, anyhow::Error>(Mutex::new(send))
            })
            .await?;
        write_frame(&mut *send.lock().await, event).await?;
        Ok(())
    }

    pub async fn recv_input(&self) -> Result<InputEvent> {
        next(&self.input_rx).await?
    }

    pub async fn open_ssh_stream(&self) -> Result<BiStream> {
        open_channel(&self.connection, StreamChannel::SshTunnel, 0).await
    }

    pub async fn accept_ssh_stream(&self) -> Result<BiStream> {
        next(&self.ssh_rx).await
    }

    pub async fn open_file_stream(&self) -> Result<BiStream> {
        open_channel(&self.connection, StreamChannel::FileTransfer, -10).await
    }

    pub async fn accept_file_stream(&self) -> Result<BiStream> {
        next(&self.file_rx).await
    }
}

impl Drop for MirynQuicSession {
    fn drop(&mut self) {
        for reader in &self.readers {
            reader.abort();
        }
        self.connection.close(0u32.into(), b"Miryn session ended");
    }
}

#[derive(Clone)]
struct IncomingChannels {
    input: mpsc::Sender<Result<InputEvent>>,
    video: mpsc::Sender<RecvStream>,
    audio: mpsc::Sender<RecvStream>,
    ssh: mpsc::Sender<BiStream>,
    file: mpsc::Sender<BiStream>,
}

async fn next<T>(receiver: &Mutex<mpsc::Receiver<T>>) -> Result<T> {
    receiver
        .lock()
        .await
        .recv()
        .await
        .context("QUIC channel closed")
}

async fn read_frames<T: DeserializeOwned>(mut recv: RecvStream, output: mpsc::Sender<Result<T>>) {
    loop {
        let frame = read_frame(&mut recv).await.map_err(anyhow::Error::from);
        let failed = frame.is_err();
        if output.send(frame).await.is_err() || failed {
            break;
        }
    }
}

async fn receive_channels(connection: Connection, channels: IncomingChannels, server_relay: bool) {
    let mut readers = JoinSet::new();
    loop {
        let (send, recv) = tokio::select! {
            stream = connection.accept_bi() => {
                let Ok((send, recv)) = stream else { break };
                (Some(send), recv)
            }
            stream = connection.accept_uni(), if !server_relay => {
                let Ok(recv) = stream else { break };
                (None, recv)
            }
            Some(_) = readers.join_next() => continue,
        };
        let channels = channels.clone();
        readers.spawn(async move {
            if let Err(error) = route_channel(send, recv, channels, server_relay).await {
                tracing::debug!(%error, "QUIC stream rejected");
            }
        });
    }
}

async fn route_channel(
    mut send: Option<SendStream>,
    mut recv: RecvStream,
    channels: IncomingChannels,
    server_relay: bool,
) -> Result<()> {
    let id = timeout(STREAM_HEADER_TIMEOUT, read_channel(&mut recv)).await??;
    match id {
        id if id == StreamChannel::Video as u8 || id == StreamChannel::Audio as u8 => {
            ensure!(
                send.is_some() == server_relay,
                "unexpected QUIC media stream direction"
            );
            if let Some(send) = send.as_mut() {
                send.finish()?;
            }
            let channel = if id == StreamChannel::Video as u8 {
                channels.video
            } else {
                channels.audio
            };
            let _ = channel.send(recv).await;
        }
        id if id == StreamChannel::Input as u8 => {
            send.context("input requires a bidirectional stream")?
                .finish()?;
            read_frames(recv, channels.input).await;
        }
        id if id == StreamChannel::SshTunnel as u8 || id == StreamChannel::FileTransfer as u8 => {
            let send = send.context("SSH and file transfer require bidirectional streams")?;
            let channel = if id == StreamChannel::SshTunnel as u8 {
                channels.ssh
            } else {
                channels.file
            };
            let _ = channel.send((send, recv)).await;
        }
        _ => bail!("unknown QUIC channel {id}"),
    }
    Ok(())
}

async fn open_channel(
    connection: &Connection,
    channel: StreamChannel,
    priority: i32,
) -> Result<BiStream> {
    let (mut send, recv) = connection.open_bi().await?;
    send.set_priority(priority)?;
    send.write_all(&[channel as u8]).await?;
    Ok((send, recv))
}

async fn read_channel(recv: &mut RecvStream) -> Result<u8> {
    let mut id = [0];
    recv.read_exact(&mut id).await?;
    Ok(id[0])
}

mod control_wire {
    use miryn_proto::{ControlMessage, LinkQuality, MeshKind, QualityMode, VddAction, VddStatus};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize)]
    pub(super) struct ControlRef<'a>(#[serde(with = "BinaryControl")] pub &'a ControlMessage);

    #[derive(Deserialize)]
    pub(super) struct ControlFrame(#[serde(with = "BinaryControl")] pub ControlMessage);

    // Preserve the protocol variant order. Use a binary enum for the JSON-tagged link quality.
    #[derive(Serialize, Deserialize)]
    #[serde(remote = "ControlMessage")]
    enum BinaryControl {
        AuthHello {
            protocol_version: u16,
            device_id: String,
            token: String,
            skip_app_encryption: bool,
        },
        AuthAck {
            accepted: bool,
            reason: Option<String>,
            negotiated_mtu: u16,
        },
        QualityModeChange(QualityMode),
        ResolutionNegotiate {
            width: u32,
            height: u32,
            fps: u32,
        },
        VddCommand(VddAction),
        VddState(VddStatus),
        PrivacyCurtain(bool),
        ClipboardSync(String),
        LinkHeartbeat {
            seq: u64,
            sent_ms: u64,
            #[serde(with = "BinaryLinkQuality")]
            link_quality: LinkQuality,
        },
        LinkHeartbeatAck {
            seq: u64,
            echo_ms: u64,
        },
        AbrHint {
            target_bitrate_kbps: u32,
            target_fps: u32,
            reason: String,
        },
        WolRequest {
            mac_address: String,
        },
        Disconnect {
            reason: String,
        },
    }

    #[derive(Serialize, Deserialize)]
    #[serde(remote = "LinkQuality")]
    enum BinaryLinkQuality {
        LanDirect { rtt_ms: u32 },
        MeshP2P { provider: MeshKind, rtt_ms: u32 },
        MeshRelay { provider: MeshKind, rtt_ms: u32 },
        ServerP2P { rtt_ms: u32 },
        ServerRelay { node: String, rtt_ms: u32 },
    }
}

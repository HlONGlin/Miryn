use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use anyhow::{bail, ensure, Context, Result};
use bincode::Options;
use miryn_proto::{write_frame, AuthSigner, PlatformKind};
use quinn::{Connection, RecvStream, SendStream};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::{io::AsyncReadExt, sync::RwLock, time::timeout};
use uuid::Uuid;

pub(crate) const AUTH_TIMEOUT: Duration = Duration::from_secs(12);
const FAILED_AUTH_BACKOFF: Duration = Duration::from_millis(350);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(45);
const BRIDGE_AUTH: [u8; 16] = *b"miryn-bridge-au1";
const BRIDGE_AUTH_V2: [u8; 16] = *b"miryn-bridge-au2";
const DIRECT_PROBE: [u8; 16] = *b"miryn-direct-pr1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirectPeerInfo {
    pub device_id: String,
    pub name: String,
    pub platform: PlatformKind,
    pub os_detail: String,
    pub has_desktop: bool,
    pub has_ssh: bool,
    pub accepts_approval: bool,
    pub has_temp_password: bool,
    pub cert_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct DirectPeerInfoV1 {
    device_id: String,
    name: String,
    platform: PlatformKind,
    os_detail: String,
    has_desktop: bool,
    has_ssh: bool,
    accepts_approval: bool,
    has_temp_password: bool,
    cert_sha256: String,
}

impl From<DirectPeerInfoV1> for DirectPeerInfo {
    fn from(v1: DirectPeerInfoV1) -> Self {
        Self {
            device_id: v1.device_id,
            name: v1.name,
            platform: v1.platform,
            os_detail: v1.os_detail,
            has_desktop: v1.has_desktop,
            has_ssh: v1.has_ssh,
            accepts_approval: v1.accepts_approval,
            has_temp_password: v1.has_temp_password,
            cert_sha256: v1.cert_sha256,
            mac_address: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct AuthChallengeV2 {
    pub nonce: [u8; 16],
    pub device_id: String,
    pub name: String,
    pub accepts_approval: bool,
}

pub(crate) enum AuthOutcome {
    Authenticated(Option<Uuid>),
    Probed,
}

pub(crate) fn valid_device_id(id: &str) -> bool {
    id.len() == 9 && id.bytes().all(|byte| byte.is_ascii_digit())
}

pub type ApprovalHandler = Arc<
    dyn Fn(IncomingConnectionRequest) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync,
>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IncomingConnectionRequest {
    /// Caller-supplied identity displayed for human review.
    pub caller_device_id: String,
    pub caller_name: String,
    pub route_label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Accepted,
    Rejected,
}

#[derive(Clone, Default)]
pub struct AuthPolicy {
    pub fixed_password: Option<String>,
    pub approval_handler: Option<ApprovalHandler>,
}

#[derive(Clone)]
pub struct HostAuthState {
    pub temp_password: String,
    pub fixed_password: Option<String>,
    pub approval_handler: Option<ApprovalHandler>,
}

impl HostAuthState {
    pub fn new(policy: AuthPolicy) -> Self {
        let mut state = Self {
            temp_password: String::new(),
            fixed_password: policy
                .fixed_password
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty()),
            approval_handler: policy.approval_handler,
        };
        state.refresh_temp_password();
        state
    }

    fn supports_temp_password(&self) -> bool {
        self.allows_temp_password() && !self.temp_password.is_empty()
    }

    fn allows_temp_password(&self) -> bool {
        self.approval_handler.is_some() || self.fixed_password.is_none()
    }

    pub fn has_temp_password(&self) -> bool {
        self.supports_temp_password()
    }

    pub fn refresh_temp_password(&mut self) -> String {
        if !self.allows_temp_password() {
            self.temp_password.clear();
            return String::new();
        }
        loop {
            let next = Self::generate_password();
            if next != self.temp_password && self.fixed_password.as_ref() != Some(&next) {
                self.temp_password.clone_from(&next);
                return next;
            }
        }
    }

    fn generate_password() -> String {
        let alphabet = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        Uuid::new_v4().as_bytes()[..6]
            .iter()
            .map(|byte| char::from(alphabet[usize::from(byte & 31)]))
            .collect()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ClientAuthMode {
    Password,
    RequestApproval {
        caller_device_id: String,
        caller_name: String,
        route_label: String,
    },
}

pub(crate) enum Credential<'a> {
    Password(&'a str),
    Approval(IncomingConnectionRequest),
}

#[derive(Serialize, Deserialize)]
struct AuthHello {
    nonce: [u8; 16],
    mode: ClientAuthMode,
    invite_id: Option<Uuid>,
}

#[derive(Serialize, Deserialize)]
struct LegacyChallenge {
    nonce: [u8; 16],
    proof: [u8; 16],
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Password([u8; 16]),
    Approved,
    WrongPassword,
    Rejected,
    PasswordRequired,
}

async fn read_payload(recv: &mut RecvStream) -> Result<Vec<u8>> {
    let len = recv.read_u32().await? as usize;
    ensure!(len <= 1024, "invalid authentication message length");
    let mut bytes = vec![0; len];
    recv.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn read_auth<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T> {
    Ok(bincode::deserialize(&read_payload(recv).await?)?)
}

pub(crate) async fn probe_peer(connection: &Connection) -> Result<DirectPeerInfo> {
    let (mut send, mut recv) = connection.open_bi().await?;
    write_frame(&mut send, &DIRECT_PROBE).await?;
    send.finish()?;
    let payload = read_payload(&mut recv).await?;
    decode_direct_peer(&payload)
}

fn decode_direct_peer(payload: &[u8]) -> Result<DirectPeerInfo> {
    let codec = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(1024)
        .reject_trailing_bytes();
    let info: DirectPeerInfo = match codec.deserialize(payload) {
        Ok(info) => info,
        Err(error) => {
            let legacy: DirectPeerInfoV1 = codec.deserialize(payload).map_err(|_| error)?;
            legacy.into()
        }
    };
    ensure!(valid_device_id(&info.device_id), "远端设备码无效");
    Ok(info)
}

fn transcript(
    connection: &Connection,
    target: &str,
    relay: Option<&str>,
    client: [u8; 16],
    host: [u8; 16],
) -> Result<Vec<u8>> {
    let mut binding = [0; 32];
    if relay.is_none() {
        connection
            .export_keying_material(&mut binding, b"miryn-host-auth", target.as_bytes())
            .map_err(|_| anyhow::anyhow!("cannot bind authentication to QUIC session"))?;
    }
    Ok(bincode::serialize(&(target, relay, binding, client, host))?)
}

pub(crate) async fn authenticate_client(
    connection: &Connection,
    target: &str,
    credential: Credential<'_>,
    relay: Option<&str>,
    invite_id: Option<Uuid>,
) -> Result<()> {
    authenticate_bridge(connection, Some(target), credential, relay, invite_id).await
}

pub(crate) async fn authenticate_client_v2(
    connection: &Connection,
    credential: Credential<'_>,
) -> Result<()> {
    authenticate_bridge(connection, None, credential, None, None).await
}

async fn authenticate_bridge(
    connection: &Connection,
    target: Option<&str>,
    credential: Credential<'_>,
    relay: Option<&str>,
    invite_id: Option<Uuid>,
) -> Result<()> {
    let marker = if target.is_some() {
        BRIDGE_AUTH
    } else {
        BRIDGE_AUTH_V2
    };
    let handshake = ClientAuthHandshake::begin(connection, marker).await?;
    finish_client_auth(handshake, connection, target, credential, relay, invite_id).await
}

pub(crate) struct ClientAuthHandshake {
    send: SendStream,
    recv: RecvStream,
    challenge: Vec<u8>,
}

impl ClientAuthHandshake {
    pub(crate) async fn start(connection: &Connection) -> Result<Self> {
        Self::begin(connection, BRIDGE_AUTH).await
    }

    async fn begin(connection: &Connection, marker: [u8; 16]) -> Result<Self> {
        timeout(AUTH_TIMEOUT, async {
            let (mut send, mut recv) = connection.open_bi().await?;
            write_frame(&mut send, &marker).await?;
            let challenge = read_payload(&mut recv).await?;
            Ok(Self {
                send,
                recv,
                challenge,
            })
        })
        .await
        .context("等待远端身份验证超时")?
    }
}

pub(crate) async fn finish_client_auth(
    handshake: ClientAuthHandshake,
    connection: &Connection,
    target: Option<&str>,
    credential: Credential<'_>,
    relay: Option<&str>,
    invite_id: Option<Uuid>,
) -> Result<()> {
    let credential = match credential {
        Credential::Password(key) => Credential::Password(key.trim()),
        approval => approval,
    };
    let ClientAuthHandshake {
        mut send,
        mut recv,
        challenge,
    } = handshake;
    if let Some(target) = target.filter(|_| challenge.len() == 32) {
        let Credential::Password(key) = credential else {
            bail!("该无人值守主机需要访问密码");
        };
        let challenge: LegacyChallenge = bincode::deserialize(&challenge)?;
        let data = transcript(connection, target, relay, BRIDGE_AUTH, challenge.nonce)?;
        let signer = AuthSigner::new(key.as_bytes());
        ensure!(
            signer.verify_lightweight_tag(1, &data, &challenge.proof),
            "远端设备访问密钥不匹配"
        );
        write_frame(&mut send, &signer.compute_lightweight_tag(2, &data)).await?;
        send.finish()?;
        ensure!(
            timeout(AUTH_TIMEOUT, read_auth::<bool>(&mut recv)).await??,
            "远端设备拒绝认证"
        );
        return Ok(());
    }
    let nonce = *Uuid::new_v4().as_bytes();
    let direct;
    let (target, host_nonce) = match target {
        Some(id) => (
            id,
            challenge
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid authentication challenge"))?,
        ),
        None => {
            direct = bincode::deserialize::<AuthChallengeV2>(&challenge)?;
            ensure!(valid_device_id(&direct.device_id), "远端设备码无效");
            ensure!(
                direct.accepts_approval || matches!(credential, Credential::Password(_)),
                "该无人值守主机需要访问密码"
            );
            (direct.device_id.as_str(), direct.nonce)
        }
    };
    let mode = match &credential {
        Credential::Password(_) => ClientAuthMode::Password,
        Credential::Approval(request) => ClientAuthMode::RequestApproval {
            caller_device_id: request.caller_device_id.clone(),
            caller_name: request.caller_name.clone(),
            route_label: request.route_label.clone(),
        },
    };
    write_frame(
        &mut send,
        &AuthHello {
            nonce,
            mode,
            invite_id,
        },
    )
    .await?;
    let proof = if let Credential::Password(key) = credential {
        let signer = AuthSigner::new(key.as_bytes());
        let data = transcript(connection, target, relay, nonce, host_nonce)?;
        write_frame(&mut send, &signer.compute_lightweight_tag(3, &data)).await?;
        Some((signer, data))
    } else {
        None
    };
    send.finish()?;
    let wait = if proof.is_some() {
        AUTH_TIMEOUT
    } else {
        APPROVAL_TIMEOUT + AUTH_TIMEOUT
    };
    match timeout(wait, read_auth::<Reply>(&mut recv))
        .await
        .context("等待远端验证结果超时")??
    {
        Reply::Password(tag)
            if proof
                .is_some_and(|(signer, data)| signer.verify_lightweight_tag(4, &data, &tag)) =>
        {
            Ok(())
        }
        Reply::Approved if matches!(credential, Credential::Approval(_)) => Ok(()),
        Reply::PasswordRequired => bail!("该无人值守主机需要访问密码"),
        Reply::Rejected => bail!("对方拒绝了连接请求"),
        _ => bail!("远端设备访问密钥不匹配"),
    }
}

pub(crate) async fn authenticate_host(
    connection: &Connection,
    target: &str,
    auth: &RwLock<HostAuthState>,
    relay: Option<&str>,
    direct: Option<&DirectPeerInfo>,
) -> Result<AuthOutcome> {
    let start = async {
        let (send, mut recv) = connection.accept_bi().await?;
        let first = read_auth::<[u8; 16]>(&mut recv).await?;
        Ok::<_, anyhow::Error>((send, recv, first))
    };
    let (mut send, mut recv, first) = timeout(AUTH_TIMEOUT, start).await??;
    if first == DIRECT_PROBE {
        let info = direct.context("direct probing requires a direct connection")?;
        write_frame(&mut send, info).await?;
        send.finish()?;
        let _ = timeout(Duration::from_secs(1), send.stopped()).await;
        return Ok(AuthOutcome::Probed);
    }
    let nonce = *Uuid::new_v4().as_bytes();
    if first == BRIDGE_AUTH_V2 {
        let info = direct.context("direct authentication requires a direct connection")?;
        write_frame(
            &mut send,
            &AuthChallengeV2 {
                nonce,
                device_id: info.device_id.clone(),
                name: info.name.clone(),
                accepts_approval: info.accepts_approval,
            },
        )
        .await?;
    } else if first == BRIDGE_AUTH {
        write_frame(&mut send, &nonce).await?;
    } else {
        timeout(
            AUTH_TIMEOUT,
            legacy_host(connection, target, auth, relay, (send, recv), first, nonce),
        )
        .await??;
        return Ok(AuthOutcome::Authenticated(None));
    }
    let hello: AuthHello = timeout(AUTH_TIMEOUT, read_auth(&mut recv)).await??;
    ensure!(
        first != BRIDGE_AUTH_V2 || hello.invite_id.is_none(),
        "unexpected EasyTier invitation"
    );
    let reply = match hello.mode {
        ClientAuthMode::Password => {
            let proof = timeout(AUTH_TIMEOUT, read_auth(&mut recv)).await??;
            let data = transcript(connection, target, relay, hello.nonce, nonce)?;
            let state = auth.read().await;
            password_reply(&state, &data, &proof)
        }
        ClientAuthMode::RequestApproval {
            caller_device_id,
            caller_name,
            route_label,
        } => {
            ensure!(
                valid_device_id(&caller_device_id)
                    && caller_name.len() <= 200
                    && route_label.len() <= 80
                    && !caller_name
                        .chars()
                        .chain(route_label.chars())
                        .any(char::is_control),
                "invalid approval request"
            );
            let handler = auth.read().await.approval_handler.clone();
            if let Some(handler) = handler {
                let request = IncomingConnectionRequest {
                    caller_device_id,
                    caller_name,
                    route_label,
                };
                let decision = tokio::select! {
                    result = timeout(APPROVAL_TIMEOUT, handler(request)) => {
                        if matches!(result, Ok(true)) { ApprovalDecision::Accepted } else { ApprovalDecision::Rejected }
                    }
                    _ = connection.closed() => bail!("caller disconnected before approval"),
                };
                match decision {
                    ApprovalDecision::Accepted => Reply::Approved,
                    ApprovalDecision::Rejected => Reply::Rejected,
                }
            } else {
                Reply::PasswordRequired
            }
        }
    };
    let accepted = matches!(reply, Reply::Password(_) | Reply::Approved);
    if matches!(reply, Reply::WrongPassword) {
        tokio::time::sleep(FAILED_AUTH_BACKOFF).await;
    }
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    if !accepted {
        let _ = timeout(Duration::from_secs(1), send.stopped()).await;
        bail!("host rejected authentication");
    }
    Ok(AuthOutcome::Authenticated(hello.invite_id))
}

fn password_reply(state: &HostAuthState, data: &[u8], proof: &[u8; 16]) -> Reply {
    let temp = state
        .supports_temp_password()
        .then_some(state.temp_password.as_str());
    let lowercase = temp.map(str::to_ascii_lowercase);
    temp.into_iter()
        .chain(lowercase.as_deref())
        .chain(state.fixed_password.as_deref().map(str::trim))
        .filter(|key| !key.is_empty())
        .map(|key| AuthSigner::new(key.as_bytes()))
        .find(|signer| signer.verify_lightweight_tag(3, data, proof))
        .map_or(Reply::WrongPassword, |signer| {
            Reply::Password(signer.compute_lightweight_tag(4, data))
        })
}

async fn legacy_host(
    connection: &Connection,
    target: &str,
    auth: &RwLock<HostAuthState>,
    relay: Option<&str>,
    (mut send, mut recv): (SendStream, RecvStream),
    first: [u8; 16],
    nonce: [u8; 16],
) -> Result<()> {
    let data = transcript(connection, target, relay, first, nonce)?;
    let signer = {
        let state = auth.read().await;
        // Legacy peers only support the configured unattended password.
        match state.fixed_password.as_deref() {
            Some(key) => AuthSigner::new(key.trim().as_bytes()),
            None => AuthSigner::new(Uuid::new_v4().as_bytes()),
        }
    };
    write_frame(
        &mut send,
        &LegacyChallenge {
            nonce,
            proof: signer.compute_lightweight_tag(1, &data),
        },
    )
    .await?;
    let proof = read_auth(&mut recv).await?;
    let accepted = signer.verify_lightweight_tag(2, &data, &proof);
    if !accepted {
        tokio::time::sleep(FAILED_AUTH_BACKOFF).await;
    }
    write_frame(&mut send, &accepted).await?;
    send.finish()?;
    if !accepted {
        let _ = timeout(Duration::from_secs(1), send.stopped()).await;
    }
    ensure!(accepted, "invalid host access key");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_replies_use_the_matching_temporary_or_fixed_key() {
        let state = HostAuthState {
            temp_password: "RQUUNL".into(),
            fixed_password: Some("  Fixed-Key  ".into()),
            approval_handler: Some(Arc::new(|_| Box::pin(async { false }))),
        };
        let transcript = b"test transcript";
        for key in ["RQUUNL", "rquunl", "Fixed-Key"] {
            let signer = AuthSigner::new(key.as_bytes());
            let proof = signer.compute_lightweight_tag(3, transcript);
            let Reply::Password(reply) = password_reply(&state, transcript, &proof) else {
                panic!("expected the configured password to match");
            };
            assert!(signer.verify_lightweight_tag(4, transcript, &reply));
        }
        let proof = AuthSigner::new(b"fixed-key").compute_lightweight_tag(3, transcript);
        assert!(matches!(
            password_reply(&state, transcript, &proof),
            Reply::WrongPassword
        ));
    }
}
    #[test]
    fn direct_probe_accepts_legacy_and_current_frames_only_at_exact_length() -> Result<()> {
        let legacy = DirectPeerInfoV1 {
            device_id: "123456789".into(),
            name: "peer".into(),
            platform: PlatformKind::Windows,
            os_detail: "Windows".into(),
            has_desktop: true,
            has_ssh: true,
            accepts_approval: true,
            has_temp_password: true,
            cert_sha256: "ab".repeat(32),
        };
        let legacy_wire = bincode::serialize(&legacy)?;
        assert!(decode_direct_peer(&legacy_wire)?.mac_address.is_none());
        let mut current = DirectPeerInfo::from(legacy);
        assert_eq!(bincode::serialize(&current)?, legacy_wire);
        current.mac_address = Some("02:11:22:33:44:55".into());
        let mut current_wire = bincode::serialize(&current)?;
        assert_eq!(decode_direct_peer(&current_wire)?.mac_address, current.mac_address);
        assert_eq!(bincode::deserialize::<DirectPeerInfoV1>(&current_wire)?.device_id, current.device_id);
        assert!(decode_direct_peer(&current_wire[..current_wire.len() - 1]).is_err());
        current_wire.push(0);
        assert!(decode_direct_peer(&current_wire).is_err());
        let mut invalid = legacy_wire;
        invalid.push(2);
        assert!(decode_direct_peer(&invalid).is_err());
        Ok(())
    }

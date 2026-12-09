use std::{
    env,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
    sync::watch,
    time::timeout,
};

pub const DEFAULT_DESKTOP_QUIC_PORT: u16 = 14435;
const ROOM_PREFIX: &str = "MRN-ROOM-";

const BINARY: &str = if cfg!(windows) {
    "easytier-core.exe"
} else {
    "easytier-core"
};

#[derive(Clone, Serialize, Deserialize)]
pub struct EphemeralMeshInvite {
    pub invite_id: String,
    pub from_device_id: String,
    pub network_name: String,
    pub network_secret: String,
    pub bootstrap_peer: String,
    pub host_virtual_ip: String,
    pub client_virtual_ip: String,
    pub target_quic_port: u16,
    pub expires_at: DateTime<Utc>,
}

impl EphemeralMeshInvite {
    pub(crate) fn remaining(&self) -> Result<Duration> {
        let remaining = (self.expires_at - Utc::now())
            .to_std()
            .context("EasyTier 邀请已过期")?;
        ensure!(!remaining.is_zero(), "EasyTier 邀请已过期");
        Ok(remaining.min(Duration::from_secs(120)))
    }
}

pub fn find_easytier_binary() -> Option<PathBuf> {
    env::var_os("MIRYN_EASYTIER_BIN")
        .map(PathBuf::from)
        .into_iter()
        .chain(
            env::current_exe()
                .ok()
                .map(|path| path.with_file_name(BINARY)),
        )
        .chain(
            env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .map(|path| path.join(BINARY)),
        )
        .chain(std::iter::once(
            PathBuf::from("/usr/local/bin").join(BINARY),
        ))
        .find_map(|path| path.is_file().then(|| path.canonicalize().ok()).flatten())
}

pub async fn bridge_binary() -> Option<PathBuf> {
    let path = find_easytier_binary()?;
    let output = timeout(
        Duration::from_secs(3),
        command(&path).arg("--help").output(),
    )
    .await
    .ok()?
    .ok()?;
    let help = String::from_utf8_lossy(&output.stdout);
    (output.status.success() && help.contains("--port-forward") && help.contains("--no-tun"))
        .then_some(path)
}

fn command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    command.kill_on_drop(true).stdin(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    command
}

/// Keeps a dedicated userspace EasyTier instance alive for a single invitation.
pub struct EphemeralEasyTierGuard {
    child: Child,
}

impl EphemeralEasyTierGuard {
    pub fn join_host(binary: &Path, invite: &EphemeralMeshInvite) -> Result<Self> {
        Self::spawn(binary, invite, false, None)
    }

    pub fn join_client(binary: &Path, invite: &EphemeralMeshInvite) -> Result<(Self, SocketAddr)> {
        let local = local_forward_addr()?;
        Ok((Self::spawn(binary, invite, true, Some(local))?, local))
    }

    fn spawn(
        binary: &Path,
        invite: &EphemeralMeshInvite,
        client: bool,
        forward: Option<SocketAddr>,
    ) -> Result<Self> {
        invite.remaining()?;
        let (host, own, peer) = checked_endpoints(invite, client)?;
        let target = SocketAddr::from((host, invite.target_quic_port));
        let child = mesh_command(
            binary,
            &invite.network_name,
            &invite.network_secret,
            own,
            &peer,
            forward.map(|local| (local, target)),
        )
        .spawn()
        .context("无法启动 EasyTier 桥接")?;
        Ok(Self { child })
    }

    pub(crate) async fn wait(&mut self) -> Result<()> {
        let status = self.child.wait().await?;
        ensure!(status.success(), "EasyTier 临时桥接进程退出 ({status})");
        Ok(())
    }

    pub(crate) async fn shutdown(&mut self) {
        let _ = self.child.kill().await;
    }
}

fn local_forward_addr() -> std::io::Result<SocketAddr> {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()
}

fn mesh_command(
    binary: &Path,
    network_name: &str,
    network_secret: &str,
    own: Ipv4Addr,
    peer: &reqwest::Url,
    forward: Option<(SocketAddr, SocketAddr)>,
) -> Command {
    let mut command = command(binary);
    command.args([
        "--no-tun",
        "--no-listener",
        "--network-name",
        network_name,
        "--network-secret",
        network_secret,
        "-i",
        &own.to_string(),
        "-p",
        peer.as_str(),
        "--rpc-portal",
        "0",
    ]);
    if cfg!(target_os = "android")
        || peer.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
        })
    {
        command.args(["--bind-device", "false"]);
    }
    if let Some((local, target)) = forward {
        command.args(["--port-forward", &format!("udp://{local}/{target}")]);
    }
    command.stdout(Stdio::null()).stderr(Stdio::null());
    command
}

#[derive(Clone)]
pub struct PublicRoomSpec {
    room_id: String,
    secret: String,
    port: u16,
    bootstrap_peer: Option<reqwest::Url>,
}

impl PublicRoomSpec {
    pub fn generate(port: u16, peer: Option<&str>) -> Result<Self> {
        let (room, secret) = Self::generate_credentials();
        Self::from_credentials(&room, &secret, port, peer)
    }

    pub fn generate_credentials() -> (String, String) {
        use rand::Rng;

        fn code(len: usize) -> String {
            let alphabet = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
            let mut rng = rand::rngs::OsRng;
            (0..len)
                .map(|_| char::from(alphabet[rng.gen_range(0..alphabet.len())]))
                .collect()
        }
        (code(6), code(8))
    }

    pub fn parse(raw: &str, peer_override: Option<&str>) -> Result<Self> {
        let text = raw.trim();
        let code = text
            .get(ROOM_PREFIX.len()..)
            .filter(|_| {
                text.get(..ROOM_PREFIX.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(ROOM_PREFIX))
            })
            .context("免服房间码格式无效")?;
        let (code, peer) = code
            .split_once('@')
            .map_or((code, None), |(code, peer)| (code, Some(peer)));
        let (code, port) = match code.split_once(':') {
            Some((code, port)) => (code, port.parse::<u16>().context("免服房间端口无效")?),
            None => (code, DEFAULT_DESKTOP_QUIC_PORT),
        };
        let (room, secret) = code.split_once('-').context("免服房间码格式无效")?;
        let peer = peer_override.or(peer);
        // Older builds omitted this retired default from their room codes.
        let peer = peer.filter(|peer| {
            !peer
                .trim()
                .eq_ignore_ascii_case("tcp://public.easytier.top:11010")
        });
        Self::from_credentials(room, secret, port, peer)
    }

    pub fn from_credentials(
        room: &str,
        secret: &str,
        port: u16,
        peer: Option<&str>,
    ) -> Result<Self> {
        ensure!(
            room.len() == 6
                && secret.len() == 8
                && room
                    .bytes()
                    .chain(secret.bytes())
                    .all(|byte| byte.is_ascii_alphanumeric()),
            "免服房间码格式无效"
        );
        ensure!(port != 0, "免服房间端口无效");
        let bootstrap_peer = peer.map(validate_pool_peer).transpose()?;
        Ok(Self {
            room_id: room.to_ascii_uppercase(),
            secret: secret.to_ascii_uppercase(),
            port,
            bootstrap_peer,
        })
    }

    pub fn share_code(&self) -> String {
        let mut code = format!("{ROOM_PREFIX}{}-{}", self.room_id, self.secret);
        if self.port != DEFAULT_DESKTOP_QUIC_PORT {
            code.push_str(&format!(":{}", self.port));
        }
        if let Some(peer) = &self.bootstrap_peer {
            code.push('@');
            code.push_str(peer.as_str());
        }
        code
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn bootstrap_peer(&self) -> &str {
        self.bootstrap_peer
            .as_ref()
            .map_or("", reqwest::Url::as_str)
    }

    pub fn with_bootstrap_peer(&self, peer: &str) -> Result<Self> {
        Self::from_credentials(&self.room_id, &self.secret, self.port, Some(peer))
    }

    fn addresses(&self) -> (Ipv4Addr, Ipv4Addr) {
        let subnet = Sha256::digest(format!(
            "miryn-room-sub:{}",
            self.room_id.to_ascii_lowercase()
        ))[0]
            % 253
            + 1;
        (
            Ipv4Addr::new(10, 198, subnet, 1),
            Ipv4Addr::new(10, 198, subnet, 2),
        )
    }

    fn network_name(&self) -> String {
        format!("miryn-r-{}", self.room_id.to_ascii_lowercase())
    }

    fn network_secret(&self) -> String {
        let digest = Sha256::digest(format!(
            "miryn-room-sec:{}:{}",
            self.room_id.to_ascii_lowercase(),
            self.secret.to_ascii_lowercase()
        ));
        hex::encode(&digest[..12])
    }
}

/// Normalize addresses before comparing pool entries or passing them to EasyTier.
pub fn validate_pool_peer(input: &str) -> Result<reqwest::Url> {
    let input = input.trim();
    let peer = reqwest::Url::parse(input).context("无效的 EasyTier 节点地址")?;
    let host = peer.host_str().unwrap_or_default();
    let scheme_ok = match peer.scheme() {
        "tcp" | "udp" | "ws" | "wss" | "quic" => {
            !host.is_empty() && peer.port_or_known_default().is_some_and(|port| port != 0)
        }
        "txt" => !host.is_empty() && host.contains('.') && peer.port().is_none(),
        _ => false,
    };
    ensure!(
        scheme_ok
            && !host.contains('*')
            && !host
                .trim_end_matches('.')
                .eq_ignore_ascii_case("public.easytier.top")
            && peer.username().is_empty()
            && peer.password().is_none()
            && peer.fragment().is_none()
            && !input.contains('@')
            && !input.chars().any(char::is_whitespace),
        "无效的 EasyTier 节点地址"
    );
    Ok(peer)
}

pub fn validate_pool_url(input: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(input.trim()).context("无效的节点池订阅地址")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "节点池订阅地址须使用 HTTP 或 HTTPS"
    );
    Ok(url)
}

fn parse_pool(body: &str) -> Vec<String> {
    serde_json::from_str(body).unwrap_or_else(|_| {
        body.lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .map(str::to_owned)
            .collect()
    })
}

async fn fetch_pool(url: &str) -> Result<Vec<String>> {
    let mut response = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?
        .get(validate_pool_url(url)?)
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= 65536, "节点池订阅内容过长");
        bytes.extend_from_slice(&chunk);
    }
    Ok(parse_pool(std::str::from_utf8(&bytes)?))
}

pub async fn resolve_easytier_pool(
    custom_peers: &[String],
    pool_url: Option<&str>,
    extra_peers: &[String],
) -> Vec<String> {
    let subscribed = match pool_url {
        Some(url) => match fetch_pool(url).await {
            Ok(peers) => peers,
            Err(error) => {
                tracing::debug!(%error, "EasyTier pool subscription unavailable");
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    let environment = env::var("MIRYN_EASYTIER_POOL").unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    custom_peers
        .iter()
        .map(String::as_str)
        .chain(subscribed.iter().map(String::as_str))
        .chain(extra_peers.iter().map(String::as_str))
        .chain(environment.split([',', '\n', ';']))
        .filter_map(|candidate| validate_pool_peer(candidate).ok())
        .map(|url| url.to_string())
        .filter(|peer| seen.insert(peer.clone()))
        .collect()
}

fn shuffled_pool(candidates: &[String], exclude: Option<&str>) -> Vec<String> {
    use rand::seq::SliceRandom;
    let mut seen = std::collections::HashSet::new();
    let exclude = exclude.and_then(|peer| validate_pool_peer(peer).ok());
    let mut peers: Vec<_> = candidates
        .iter()
        .filter_map(|peer| validate_pool_peer(peer).ok())
        .filter(|peer| Some(peer) != exclude.as_ref())
        .filter(|peer| seen.insert(peer.clone()))
        .map(|peer| peer.to_string())
        .collect();
    peers.shuffle(&mut rand::thread_rng());
    peers
}

const COMMUNITY_QTET_STATUS_API: &str = "https://info.qtet.cn/uptime/api/status-page/easytier";
const COMMUNITY_LCTN_PUBLIC_URL: &str = "https://et-public.lctn.top/";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredEasyTierNode {
    pub uri: String,
    pub label: String,
    pub protocol: String,
    pub relay_capable: bool,
    pub source: String,
    pub rtt_ms: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryReport {
    pub nodes: Vec<DiscoveredEasyTierNode>,
    pub scanned_count: usize,
    pub sources_queried: usize,
    pub sources_succeeded: usize,
}

#[derive(Clone, Debug)]
struct CandidateNode {
    uri: String,
    label: String,
    protocol: String,
    relay_capable: bool,
    source: String,
}

fn is_non_public_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "localhost"
        || lower.starts_with("127.")
        || lower.starts_with("0.0.0.")
        || lower.starts_with("192.168.")
        || lower.starts_with("10.")
        || lower.starts_with("192.0.2.")
        || lower == "123.123.123.123"
        || lower == "5.6.7.8"
        || lower.contains("example.")
}

fn extract_peer_uris(text: &str) -> Vec<String> {
    let prefixes = ["tcp://", "udp://", "wss://", "ws://", "txt://"];
    let mut found = Vec::new();
    let mut offset = 0;
    while offset < text.len() {
        let slice = &text[offset..];
        let next = prefixes
            .iter()
            .filter_map(|prefix| slice.find(prefix).map(|pos| (pos, *prefix)))
            .min_by_key(|(pos, _)| *pos);
        let Some((pos, prefix)) = next else {
            break;
        };
        let start = offset + pos;
        let tail = &text[start..];
        let end_rel = tail
            .char_indices()
            .find(|(_, ch)| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '(' | ')'
                            | '（'
                            | '）'
                            | '['
                            | ']'
                            | '"'
                            | '\''
                            | '<'
                            | '>'
                            | ','
                            | ';'
                            | '\\'
                    )
            })
            .map_or(tail.len(), |(idx, _)| idx);
        let token = tail[..end_rel].trim_end_matches(['.', '/', ')']);
        if token.len() > prefix.len() {
            found.push(token.to_owned());
        }
        offset = start + end_rel.max(prefix.len());
    }
    found
}

fn extract_monitor_note(name: &str) -> String {
    if let Some((_, rest)) = name.split_once('（') {
        if let Some((note, _)) = rest.split_once('）') {
            return note.trim().to_owned();
        }
    }
    if let Some((_, rest)) = name.split_once('(') {
        if let Some((note, _)) = rest.split_once(')') {
            return note.trim().to_owned();
        }
    }
    String::new()
}

fn parse_qtet_status_json(body: &str) -> Vec<CandidateNode> {
    #[derive(Deserialize)]
    struct StatusPage {
        #[serde(rename = "publicGroupList", default)]
        groups: Vec<StatusGroup>,
    }
    #[derive(Deserialize)]
    struct StatusGroup {
        #[serde(default)]
        name: String,
        #[serde(rename = "monitorList", default)]
        monitors: Vec<StatusMonitor>,
    }
    #[derive(Deserialize)]
    struct StatusMonitor {
        #[serde(default)]
        name: String,
    }

    let Ok(page) = serde_json::from_str::<StatusPage>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for group in page.groups {
        if group.name.contains("控制台") || group.name.contains("网站") {
            continue;
        }
        for monitor in group.monitors {
            if monitor.name.contains("[后端]")
                || monitor.name.contains("[web]")
                || monitor.name.contains(":22020")
            {
                continue;
            }
            let relay_capable = !monitor.name.contains("禁中转");
            let note = extract_monitor_note(&monitor.name);
            for raw in extract_peer_uris(&monitor.name) {
                let Ok(url) = validate_pool_peer(&raw) else {
                    continue;
                };
                if is_non_public_host(url.host_str().unwrap_or_default()) {
                    continue;
                }
                let protocol = url.scheme().to_ascii_uppercase();
                let label = if note.is_empty() {
                    url.host_str().unwrap_or_default().to_owned()
                } else {
                    note.clone()
                };
                out.push(CandidateNode {
                    uri: url.to_string(),
                    label,
                    protocol,
                    relay_capable,
                    source: "社区监控".into(),
                });
            }
        }
    }
    out
}

fn parse_plain_candidates(body: &str, source: &str, default_label: &str) -> Vec<CandidateNode> {
    let mut out = Vec::new();
    for raw in extract_peer_uris(body) {
        let Ok(url) = validate_pool_peer(&raw) else {
            continue;
        };
        if is_non_public_host(url.host_str().unwrap_or_default()) {
            continue;
        }
        let protocol = url.scheme().to_ascii_uppercase();
        out.push(CandidateNode {
            uri: url.to_string(),
            label: if default_label.is_empty() {
                url.host_str().unwrap_or_default().to_owned()
            } else {
                default_label.to_owned()
            },
            protocol,
            relay_capable: true,
            source: source.to_owned(),
        });
    }
    out
}

async fn fetch_text_limited(client: &reqwest::Client, url: &str) -> Result<String> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= 262_144, "节点源响应过大");
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn fast_reachability_ok(uri: &str) -> bool {
    let Ok(url) = validate_pool_peer(uri) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_owned();
    match url.scheme() {
        "tcp" | "ws" | "wss" => {
            let Some(port) = url.port_or_known_default() else {
                return false;
            };
            timeout(
                Duration::from_secs(2),
                tokio::net::TcpStream::connect((host.as_str(), port)),
            )
            .await
            .is_ok_and(|res| res.is_ok())
        }
        "udp" | "quic" => {
            let Some(port) = url.port_or_known_default() else {
                return false;
            };
            timeout(
                Duration::from_secs(2),
                tokio::net::lookup_host((host.as_str(), port)),
            )
            .await
            .is_ok_and(|res| res.is_ok_and(|mut addrs| addrs.next().is_some()))
        }
        "txt" => true,
        _ => false,
    }
}

/// Automatically discovers live community EasyTier public nodes from online monitors
/// (plus any configured subscription URL / extra peers) and probes them against the
/// current local network using real `easytier-core` handshakes.
pub async fn discover_and_probe_easytier_nodes(
    binary: &Path,
    pool_url: Option<&str>,
    extra_peers: &[String],
) -> Result<DiscoveryReport> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent("Miryn/1.0")
        .build()?;

    let mut sources_queried = 2usize;
    let custom_url = pool_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .and_then(|u| validate_pool_url(u).ok())
        .map(|u| u.to_string());
    if custom_url.is_some() {
        sources_queried += 1;
    }

    let (qtet_res, lctn_res, custom_res) = tokio::join!(
        fetch_text_limited(&client, COMMUNITY_QTET_STATUS_API),
        fetch_text_limited(&client, COMMUNITY_LCTN_PUBLIC_URL),
        async {
            match custom_url.as_deref() {
                Some(url) => Some(fetch_text_limited(&client, url).await),
                None => None,
            }
        }
    );

    let mut sources_succeeded = 0usize;
    let mut raw_candidates: Vec<CandidateNode> = Vec::new();

    for peer in extra_peers {
        if let Ok(url) = validate_pool_peer(peer) {
            raw_candidates.push(CandidateNode {
                uri: url.to_string(),
                label: "已配置节点".into(),
                protocol: url.scheme().to_ascii_uppercase(),
                relay_capable: true,
                source: "自建/自定义".into(),
            });
        }
    }

    if let Ok(body) = qtet_res {
        sources_succeeded += 1;
        raw_candidates.extend(parse_qtet_status_json(&body));
    }
    if let Ok(body) = lctn_res {
        sources_succeeded += 1;
        raw_candidates.extend(parse_plain_candidates(
            &body,
            "社区动态源",
            "社区动态 TXT 节点（可中转）",
        ));
    }
    if let Some(Ok(body)) = custom_res {
        sources_succeeded += 1;
        raw_candidates.extend(parse_plain_candidates(&body, "自定义订阅", "订阅节点"));
    }

    // Deduplicate while prioritizing relay-capable nodes first.
    raw_candidates.sort_by_key(|c| !c.relay_capable);
    let mut seen = std::collections::HashSet::new();
    let mut candidates: Vec<CandidateNode> = raw_candidates
        .into_iter()
        .filter(|c| seen.insert(c.uri.clone()))
        .take(16)
        .collect();

    let scanned_count = candidates.len();
    if candidates.is_empty() {
        return Ok(DiscoveryReport {
            nodes: Vec::new(),
            scanned_count: 0,
            sources_queried,
            sources_succeeded,
        });
    }

    // Stage 1: Fast concurrent reachability pre-filter (2s).
    let mut prefilter = tokio::task::JoinSet::new();
    for (idx, cand) in candidates.iter().cloned().enumerate() {
        prefilter.spawn(async move {
            let ok = fast_reachability_ok(&cand.uri).await;
            (idx, ok)
        });
    }
    let mut keep = vec![false; candidates.len()];
    while let Some(res) = prefilter.join_next().await {
        if let Ok((idx, ok)) = res {
            keep[idx] = ok;
        }
    }
    candidates = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(idx, cand)| keep[idx].then_some(cand))
        .collect();

    // Stage 2: Real easytier-core handshake verification in concurrent batches of 4.
    let mut verified = Vec::new();
    for batch in candidates.chunks(4) {
        let mut tasks = tokio::task::JoinSet::new();
        for cand in batch.iter().cloned() {
            let binary = binary.to_owned();
            tasks.spawn(async move {
                let spec = PublicRoomSpec::generate(DEFAULT_DESKTOP_QUIC_PORT, Some(&cand.uri))?;
                let started = std::time::Instant::now();
                let mut guard = PublicEasyTierRoomGuard::host_ready(&binary, &spec).await?;
                let rtt_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                guard.shutdown().await;
                Ok::<_, anyhow::Error>(DiscoveredEasyTierNode {
                    uri: cand.uri,
                    label: cand.label,
                    protocol: cand.protocol,
                    relay_capable: cand.relay_capable,
                    source: cand.source,
                    rtt_ms,
                })
            });
        }
        while let Some(res) = tasks.join_next().await {
            if let Ok(Ok(node)) = res {
                verified.push(node);
            }
        }
    }

    verified.sort_by_key(|node| (!node.relay_capable, node.rtt_ms));
    Ok(DiscoveryReport {
        nodes: verified,
        scanned_count,
        sources_queried,
        sources_succeeded,
    })
}

pub struct PublicEasyTierRoomGuard {
    child: Child,
    connections: Option<watch::Receiver<usize>>,
}

impl PublicEasyTierRoomGuard {
    pub async fn host_from_pool(
        binary: &Path,
        port: u16,
        candidates: &[String],
        exclude: Option<&str>,
    ) -> Result<(Self, PublicRoomSpec, u32)> {
        let (room_id, secret) = PublicRoomSpec::generate_credentials();
        Self::host_from_pool_with_credentials(
            binary,
            port,
            candidates,
            exclude,
            (&room_id, &secret),
        )
        .await
    }

    pub async fn host_from_pool_with_credentials(
        binary: &Path,
        port: u16,
        candidates: &[String],
        exclude: Option<&str>,
        (room_id, secret): (&str, &str),
    ) -> Result<(Self, PublicRoomSpec, u32)> {
        for batch in shuffled_pool(candidates, exclude).chunks(3) {
            let mut attempts = tokio::task::JoinSet::new();
            for peer in batch {
                let spec = PublicRoomSpec::from_credentials(room_id, secret, port, Some(peer))?;
                let binary = binary.to_owned();
                attempts.spawn(async move {
                    let start = std::time::Instant::now();
                    let guard = Self::host_ready(&binary, &spec).await?;
                    Ok::<_, anyhow::Error>((
                        guard,
                        spec,
                        start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
                    ))
                });
            }
            while let Some(result) = attempts.join_next().await {
                if let Ok(Ok(winner)) = result {
                    attempts.abort_all();
                    while let Some(other) = attempts.join_next().await {
                        if let Ok(Ok((mut guard, _, _))) = other {
                            guard.shutdown().await;
                        }
                    }
                    return Ok(winner);
                }
            }
        }
        anyhow::bail!("EasyTier 节点池没有可用的引导节点")
    }

    pub fn host(binary: &Path, spec: &PublicRoomSpec) -> Result<Self> {
        Self::spawn(binary, spec, None)
    }

    pub async fn host_ready(binary: &Path, spec: &PublicRoomSpec) -> Result<Self> {
        let failure = || {
            format!(
            "无法连接 EasyTier 引导节点 {}（节点可能不可达或已停服），请在齿轮中填入可用的公共或自建节点地址",
            spec.bootstrap_peer()
        )
        };
        let mut room = Self {
            child: Self::room_command(binary, spec, None)?
                .args(["--console-log-level", "info"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .with_context(failure)?,
            connections: None,
        };
        let (ready, mut readiness) = watch::channel(0);
        if let Some(stdout) = room.child.stdout.take() {
            tokio::spawn(drain_room_output(stdout, ready.clone()));
        }
        if let Some(stderr) = room.child.stderr.take() {
            tokio::spawn(drain_room_output(stderr, ready));
        }
        let connected = tokio::select! {
            biased;
            _ = room.child.wait() => false,
            result = timeout(Duration::from_secs(4), readiness.wait_for(|count| *count > 0)) => {
                matches!(result, Ok(Ok(_)))
            }
        };
        if connected && room.is_running() {
            room.connections = Some(readiness);
            return Ok(room);
        }
        room.shutdown().await;
        anyhow::bail!("{}", failure());
    }

    pub fn client(binary: &Path, spec: &PublicRoomSpec) -> Result<(Self, SocketAddr)> {
        let local = local_forward_addr()?;
        Ok((Self::spawn(binary, spec, Some(local))?, local))
    }

    fn spawn(binary: &Path, spec: &PublicRoomSpec, local: Option<SocketAddr>) -> Result<Self> {
        let child = Self::room_command(binary, spec, local)?
            .spawn()
            .context("无法启动 EasyTier 桥接")?;
        Ok(Self {
            child,
            connections: None,
        })
    }

    fn room_command(
        binary: &Path,
        spec: &PublicRoomSpec,
        local: Option<SocketAddr>,
    ) -> Result<Command> {
        let (host, client) = spec.addresses();
        let forward = local.map(|addr| (addr, SocketAddr::from((host, spec.port))));
        Ok(mesh_command(
            binary,
            &spec.network_name(),
            &spec.network_secret(),
            if local.is_some() { client } else { host },
            spec.bootstrap_peer
                .as_ref()
                .context("请配置 EasyTier 引导节点")?,
            forward,
        ))
    }

    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().is_ok_and(|status| status.is_none())
    }

    pub fn is_connected(&self) -> bool {
        self.connections
            .as_ref()
            .is_none_or(|count| *count.borrow() > 0)
    }

    pub(crate) async fn wait(&mut self) -> Result<()> {
        let status = self.child.wait().await?;
        ensure!(status.success(), "EasyTier 免服房间进程退出 ({status})");
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        let _ = self.child.kill().await;
    }
}

async fn drain_room_output(pipe: impl AsyncRead + Unpin, connections: watch::Sender<usize>) {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    while let Ok(1..) = reader.read_until(b'\n', &mut line).await {
        let message = String::from_utf8_lossy(&line);
        if message.contains("new peer connection added") {
            connections.send_modify(|count| *count = count.saturating_add(1));
        } else if message.contains("peer connection removed") {
            connections.send_modify(|count| *count = count.saturating_sub(1));
        } else if message.contains("new peer added") {
            connections.send_if_modified(|count| {
                if *count > 0 {
                    return false;
                }
                *count = 1;
                true
            });
        }
        line.clear();
    }
}

fn checked_endpoints(
    invite: &EphemeralMeshInvite,
    client: bool,
) -> Result<(Ipv4Addr, Ipv4Addr, reqwest::Url)> {
    let host: Ipv4Addr = invite.host_virtual_ip.parse()?;
    let remote: Ipv4Addr = invite.client_virtual_ip.parse()?;
    let subnet = host.octets()[2];
    ensure!(
        host.octets() == [10, 199, subnet, 1]
            && (1..=254).contains(&subnet)
            && remote.octets() == [10, 199, subnet, 2]
            && invite.target_quic_port != 0,
        "无效的 EasyTier 临时地址"
    );
    let peer =
        validate_pool_peer(&invite.bootstrap_peer).context("无效的 EasyTier 协调节点地址")?;
    ensure!(
        invite
            .network_name
            .strip_prefix("miryn-b-")
            .is_some_and(|name| is_hex(name, 8))
            && is_hex(&invite.network_secret, 24),
        "无效的 EasyTier 临时网格凭据"
    );
    Ok((host, if client { remote } else { host }, peer))
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn merges_subscription_and_custom_pool_entries() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/pool", listener.local_addr()?);
        let app = axum::Router::new().route("/pool", axum::routing::get(|| async {
            r#"["tcp://first.local:11010", "udp://second.local:11010", "tcp://x@y:11010", "ftp://outside:42"]"#
        }));
        let worker = tokio::spawn(async { axum::serve(listener, app).await });
        let pool = resolve_easytier_pool(
            &[
                "tcp://first.local:11010".into(),
                "tcp://bad host:11010".into(),
            ],
            Some(&url),
            &[
                "ws://third.local/path".into(),
                "tcp://first.local:11010".into(),
            ],
        )
        .await;
        worker.abort();
        let expected = [
            "tcp://first.local:11010",
            "udp://second.local:11010",
            "ws://third.local/path",
        ];
        assert_eq!(&pool[..expected.len()], &expected);
        let random = shuffled_pool(&pool[..expected.len()], Some(expected[0]));
        assert_eq!(random.len(), 2);
        assert!(expected[1..]
            .iter()
            .all(|value| random.iter().any(|peer| peer == value)));
        assert_eq!(
            parse_pool("# comment\n tcp://host:11010\n"),
            [" tcp://host:11010"]
        );
        for invalid in [
            "https://local:11010",
            "tcp://local:0",
            "tcp://local",
            "tcp://a@local:11010",
            "tcp://et.*.top:11010",
            "txt://invalid",
        ] {
            assert!(validate_pool_peer(invalid).is_err(), "{invalid}");
        }
        assert!(validate_pool_peer("txt://et.lctn.cc.cd").is_ok());

        let sample_qtet = r#"{
            "publicGroupList": [
                {
                    "name": "社区公共节点",
                    "monitorList": [
                        {"name": "tcp://et.sumnight.top:11010（夏夜：上海BGP / 可中转）"},
                        {"name": "wss://et.w0m.top（杭州阿里云 / 禁中转）"},
                        {"name": "[后端]tcp://ethd.ruixuan.online:22020（2.7.0）"}
                    ]
                },
                {
                    "name": "社区公共web控制台",
                    "monitorList": [
                        {"name": "[后端]wss://et-web.lctn.top"}
                    ]
                }
            ]
        }"#;
        let parsed = parse_qtet_status_json(sample_qtet);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].uri, "tcp://et.sumnight.top:11010");
        assert!(parsed[0].relay_capable);
        assert_eq!(parsed[1].uri, "wss://et.w0m.top/");
        assert!(!parsed[1].relay_capable);
        Ok(())
    }

    #[test]
    fn public_room_codes_round_trip_and_derive_the_same_network() -> Result<()> {
        let spec = PublicRoomSpec::parse(
            "  mrn-room-abc123-xyz789ab:14434@tcp://192.0.2.10:11010  ",
            None,
        )?;
        assert_eq!(spec.room_id(), "ABC123");
        assert_eq!(spec.port(), 14434);
        assert_eq!(
            spec.share_code(),
            "MRN-ROOM-ABC123-XYZ789AB:14434@tcp://192.0.2.10:11010"
        );
        assert_eq!(
            spec.addresses(),
            (Ipv4Addr::new(10, 198, 68, 1), Ipv4Addr::new(10, 198, 68, 2))
        );
        assert_eq!(spec.network_name(), "miryn-r-abc123");
        assert_eq!(spec.network_secret(), "fb62544972c8f9b3efc55150");
        let copied = PublicRoomSpec::parse(&spec.share_code(), None)?;
        assert_eq!(copied.network_secret(), spec.network_secret());
        assert_eq!(copied.addresses(), spec.addresses());
        let default = PublicRoomSpec::parse("MRN-ROOM-ABC123-XYZ789AB", None)?;
        assert_eq!(default.port(), DEFAULT_DESKTOP_QUIC_PORT);
        assert_eq!(default.share_code(), "MRN-ROOM-ABC123-XYZ789AB");
        assert!(default.bootstrap_peer().is_empty());
        let replacement = default.with_bootstrap_peer("tcp://198.51.100.10:11010")?;
        assert_eq!(replacement.network_secret(), default.network_secret());
        assert_eq!(replacement.addresses(), default.addresses());
        assert!(validate_pool_peer("tcp://public.easytier.top:11010").is_err());
        assert!(PublicRoomSpec::parse("MRN-ROOM-ABC123-XYZ789AB:0", None).is_err());
        assert!(
            PublicRoomSpec::parse("MRN-ROOM-ABC123-XYZ789AB@tcp://user@localhost:11010", None)
                .is_err()
        );
        assert!(PublicRoomSpec::parse("MRN-ROOM-ABC123-XYZ789A", None).is_err());
        Ok(())
    }
}

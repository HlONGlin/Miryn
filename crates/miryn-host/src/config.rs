use std::{
    collections::HashMap,
    env, fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use uuid::Uuid;

/// Granular per-capability access policy enforced by `Host` on every incoming stream.
/// All capabilities default to `true` for full backward compatibility and can be restricted
/// via `MIRYN_ALLOW_*` environment variables or `Host::set_capabilities`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostCapabilities {
    pub desktop: bool,
    pub ssh: bool,
    pub file_upload: bool,
    pub file_download: bool,
    pub audio: bool,
    pub mic: bool,
    pub tunnel: bool,
    pub clipboard: bool,
}

impl Default for HostCapabilities {
    fn default() -> Self {
        Self {
            desktop: true,
            ssh: true,
            file_upload: true,
            file_download: true,
            audio: true,
            mic: true,
            tunnel: true,
            clipboard: true,
        }
    }
}

impl HostCapabilities {
    pub fn from_env() -> Self {
        Self {
            desktop: env_bool("MIRYN_ALLOW_DESKTOP", true),
            ssh: env_bool("MIRYN_ALLOW_SSH", true),
            file_upload: env_bool("MIRYN_ALLOW_FILE_UPLOAD", true),
            file_download: env_bool("MIRYN_ALLOW_FILE_DOWNLOAD", true),
            audio: env_bool("MIRYN_ALLOW_AUDIO", true),
            mic: env_bool("MIRYN_ALLOW_MIC", true),
            tunnel: env_bool("MIRYN_ALLOW_TUNNEL", true),
            clipboard: env_bool("MIRYN_ALLOW_CLIPBOARD", true),
        }
    }
}

fn env_bool(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => false,
            "1" | "true" | "yes" | "on" => true,
            _ => default,
        },
        Err(_) => default,
    }
}

#[derive(Clone)]
pub struct HostConfig {
    pub server_url: String,
    pub api_token: Option<String>,
    pub bind: SocketAddr,
    pub device_id: String,
    pub name: String,
    pub lan_ips: Vec<String>,
    pub access_key: String,
    pub capture: CaptureConfig,
    pub recv_dir: PathBuf,
}

#[derive(Clone)]
pub struct CaptureConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub mock: bool,
    /// When enabled (opt-in; default false to match ToDesk unattended-ready flow),
    /// establishing a remote desktop session locks the controlled workstation and
    /// blocks remote input/frames until the local user unlocks the machine (or
    /// confirms in-app fallback).
    pub lock_on_connect: bool,
    /// When enabled by a `LocalSystem` console-session service host on Windows,
    /// allows capture and input injection to dynamically attach to secure
    /// desktops (`Winlogon` login screen, lock screen, UAC prompts) and dispatch
    /// Ctrl+Alt+Del via `SendSAS`. Defaults to `false`.
    pub allow_secure_desktop: bool,
    #[cfg(target_os = "linux")]
    pub display: String,
    #[cfg(target_os = "linux")]
    pub xauthority: Option<PathBuf>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            width: 3840,
            height: 2160,
            fps: 120,
            mock: false,
            lock_on_connect: false,
            allow_secure_desktop: false,
            #[cfg(target_os = "linux")]
            display: ":0".into(),
            #[cfg(target_os = "linux")]
            xauthority: None,
        }
    }
}

#[cfg(test)]
#[test]
fn capture_defaults_to_4k_at_120_fps() {
    let config = CaptureConfig::default();
    assert_eq!((config.width, config.height, config.fps), (3840, 2160, 120));
}

impl HostConfig {
    pub fn from_env() -> Result<Self> {
        let capture = CaptureConfig {
            width: number("MIRYN_CAPTURE_WIDTH", 3840, 16, 5120)?,
            height: number("MIRYN_CAPTURE_HEIGHT", 2160, 16, 2880)?,
            fps: number("MIRYN_CAPTURE_FPS", 120, 1, 120)?,
            lock_on_connect: env_bool("MIRYN_LOCK_ON_CONNECT", false),
            allow_secure_desktop: env_bool("MIRYN_ALLOW_SECURE_DESKTOP", false),
            #[cfg(target_os = "linux")]
            display: env::var("MIRYN_DISPLAY").unwrap_or_else(|_| ":0".into()),
            #[cfg(target_os = "linux")]
            xauthority: xauthority(),
            ..CaptureConfig::default()
        };
        let data_dir = env::var_os("MIRYN_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_data_dir);
        let device_id = match env::var("MIRYN_DEVICE_ID") {
            Ok(id) => checked_device_id(id.trim())?,
            Err(env::VarError::NotPresent) => load_device_id(&data_dir)?,
            Err(error) => return Err(error.into()),
        };
        let access_key = env::var("MIRYN_ACCESS_KEY").unwrap_or_default();
        Ok(Self {
            server_url: env::var("MIRYN_SERVER_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8787".into())
                .trim_end_matches('/')
                .into(),
            api_token: api_token_from_env(),
            bind: env::var("MIRYN_QUIC_BIND")
                .unwrap_or_else(|_| "0.0.0.0:14434".into())
                .parse()
                .context("invalid MIRYN_QUIC_BIND")?,
            device_id,
            name: env::var("MIRYN_DEVICE_NAME").unwrap_or_else(|_| hostname()),
            lan_ips: lan_ips()?,
            access_key,
            capture,
            recv_dir: env::var_os("MIRYN_RECV_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| env::temp_dir().join("miryn-received")),
        })
    }
}

pub fn api_token_from_env() -> Option<String> {
    env::var("MIRYN_API_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
}

pub type MeshEndpoints = HashMap<String, Vec<String>>;

pub(crate) fn mesh_endpoints_from_env() -> MeshEndpoints {
    let Ok(value) = env::var("MIRYN_MESH_ENDPOINTS") else {
        return MeshEndpoints::new();
    };
    match serde_json::from_str(&value) {
        Ok(endpoints) => endpoints,
        Err(error) => {
            tracing::warn!(%error, "invalid MIRYN_MESH_ENDPOINTS");
            MeshEndpoints::new()
        }
    }
}

pub fn with_api_token(
    request: reqwest::RequestBuilder,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    match token.filter(|token| !token.is_empty()) {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

fn number(name: &str, default: u32, min: u32, max: u32) -> Result<u32> {
    let value = env::var(name)
        .map_or(Ok(default), |value| value.parse())
        .with_context(|| format!("invalid {name}"))?;
    ensure!(
        (min..=max).contains(&value),
        "{name} must be in {min}..={max}"
    );
    Ok(value)
}

fn default_data_dir() -> PathBuf {
    let base = if cfg!(windows) {
        env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
    };
    base.unwrap_or_else(env::temp_dir).join("miryn-host")
}

fn checked_device_id(id: &str) -> Result<String> {
    ensure!(
        id.len() == 9 && id.bytes().all(|byte| byte.is_ascii_digit()),
        "device ID must contain nine digits"
    );
    Ok(id.to_owned())
}

fn load_device_id(dir: &Path) -> Result<String> {
    use std::io::Write;
    fs::create_dir_all(dir)?;
    let path = dir.join("device_id");
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            let id = (100_000_000 + Uuid::new_v4().as_u128() % 900_000_000).to_string();
            file.write_all(id.as_bytes())?;
            Ok(id)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            checked_device_id(fs::read_to_string(path)?.trim())
        }
        Err(error) => Err(error.into()),
    }
}

fn hostname() -> String {
    env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .or_else(|_| fs::read_to_string("/etc/hostname").map(|value| value.trim().to_owned()))
        .unwrap_or_else(|_| "Miryn Host".into())
}

fn lan_ips() -> Result<Vec<String>> {
    if let Ok(ips) = env::var("MIRYN_LAN_IPS") {
        return ips
            .split(',')
            .map(str::trim)
            .filter(|ip| !ip.is_empty())
            .map(|ip| {
                Ok(ip
                    .parse::<IpAddr>()
                    .with_context(|| format!("invalid LAN address {ip}"))?
                    .to_string())
            })
            .collect();
    }
    Ok(crate::lan_discovery::local_lan_ipv4s())
}

#[cfg(target_os = "linux")]
pub(crate) fn xauthority() -> Option<PathBuf> {
    env::var_os("MIRYN_XAUTHORITY")
        .or_else(|| env::var_os("XAUTHORITY"))
        .map(PathBuf::from)
        .or_else(|| {
            [
                PathBuf::from("/var/run/lightdm/root/:0"),
                PathBuf::from("/root/.Xauthority"),
            ]
            .into_iter()
            .find(|path| path.is_file())
        })
}

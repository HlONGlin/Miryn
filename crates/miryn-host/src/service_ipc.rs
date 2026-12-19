//! Shared configuration storage and local Named Pipe IPC between the
//! Windows `MirynService` (Session 0), its active-console `LocalSystem`
//! session host worker (Session 1+), and the interactive Miryn desktop GUI.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use miryn_transport::quic::ServerIdentity;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::MeshEndpoints,
    session::{RemoteInputDiagnosticsSnapshot, RemoteSessionLockStatus},
};

pub const SERVICE_VERSION: &str = "1.3.1";
pub const SERVICE_NAME: &str = "MirynService";
pub const CONTROL_PIPE_NAME: &str = r"\\.\pipe\MirynServiceControl";
const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ServiceHostConfig {
    pub device_id: String,
    pub device_name: String,
    pub server_url: String,
    pub api_token: String,
    pub access_key: String,
    pub host_enabled: bool,
    pub lock_on_connect: bool,
    pub recv_dir: Option<String>,
}

impl Default for ServiceHostConfig {
    fn default() -> Self {
        Self {
            device_id: generate_device_id(),
            device_name: default_machine_name(),
            server_url: String::new(),
            api_token: String::new(),
            access_key: String::new(),
            host_enabled: true,
            lock_on_connect: false,
            recv_dir: None,
        }
    }
}

impl ServiceHostConfig {
    pub fn validate(&self) -> Result<()> {
        let id = self.device_id.trim();
        ensure!(
            id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit()),
            "设备码必须为 9 位数字"
        );
        let url = self.server_url.trim();
        if !url.is_empty() {
            let parsed = reqwest::Url::parse(url).context("无效的节点地址")?;
            ensure!(
                matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some(),
                "节点地址必须为 HTTP 或 HTTPS"
            );
        }
        Ok(())
    }

    pub fn normalized(mut self) -> Self {
        self.device_id = self.device_id.trim().to_owned();
        self.device_name = self
            .device_name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(50)
            .collect();
        if self.device_name.is_empty() {
            self.device_name = default_machine_name();
        }
        self.server_url = self.server_url.trim().trim_end_matches('/').to_owned();
        self.access_key = self.access_key.trim().to_owned();
        self.recv_dir = self
            .recv_dir
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
        self
    }

    pub fn requires_host_restart(&self, other: &Self) -> bool {
        self.device_id != other.device_id
            || self.device_name != other.device_name
            || self.server_url != other.server_url
            || self.api_token != other.api_token
            || self.host_enabled != other.host_enabled
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceApprovalRequest {
    pub request_id: String,
    pub caller_device_id: String,
    pub caller_name: String,
    pub route_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHostStatus {
    pub service_version: String,
    pub active_console_session: u32,
    pub current_desktop: String,
    pub worker_running: bool,
    pub host_running: bool,
    pub device_id: String,
    pub quic_port: Option<u16>,
    pub cert_sha256: Option<String>,
    pub server_url: String,
    pub has_fixed_password: bool,
    pub host_enabled: bool,
    pub lock_on_connect: bool,
    pub temp_password: String,
    pub input_diagnostics: RemoteInputDiagnosticsSnapshot,
    pub remote_lock_status: RemoteSessionLockStatus,
    pub last_error: Option<String>,
}

impl Default for ServiceHostStatus {
    fn default() -> Self {
        Self {
            service_version: SERVICE_VERSION.to_owned(),
            active_console_session: 0,
            current_desktop: String::new(),
            worker_running: false,
            host_running: false,
            device_id: String::new(),
            quic_port: None,
            cert_sha256: None,
            server_url: String::new(),
            has_fixed_password: false,
            host_enabled: true,
            lock_on_connect: false,
            temp_password: String::new(),
            input_diagnostics: RemoteInputDiagnosticsSnapshot::default(),
            remote_lock_status: RemoteSessionLockStatus::idle(),
            last_error: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ServiceRequest {
    Ping,
    GetStatus,
    SyncConfig {
        config: ServiceHostConfig,
        identity_json: Option<String>,
    },
    RefreshTempPassword,
    SetMeshEndpoints {
        endpoints: MeshEndpoints,
    },
    GetInputDiagnostics {
        reset: bool,
    },
    UnlockRemoteSession,
    RejectRemoteSession,
    GetPendingApprovals,
    RespondApproval {
        request_id: String,
        accept: bool,
    },
    SetGuiAttached {
        attached: bool,
    },
    SendSas,
    Shutdown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServiceResponse {
    Pong { version: String },
    Status(ServiceHostStatus),
    TempPassword { password: String },
    InputDiagnostics(RemoteInputDiagnosticsSnapshot),
    PendingApprovals { requests: Vec<ServiceApprovalRequest> },
    Bool { value: bool },
    Ok,
    Error { message: String },
}

pub fn generate_device_id() -> String {
    (100_000_000 + Uuid::new_v4().as_u128() % 900_000_000).to_string()
}

pub fn default_machine_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Miryn Windows".into())
}

pub fn program_data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Miryn").join("service-host")
}

pub fn default_service_recv_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Miryn").join("received")
}

pub fn load_service_config(dir: &Path) -> Result<Option<ServiceHostConfig>> {
    let path = dir.join("service-config.json");
    match fs::read(&path) {
        Ok(bytes) => {
            let cfg: ServiceHostConfig =
                serde_json::from_slice(&bytes).context("无法解析系统服务主机配置")?;
            let cfg = cfg.normalized();
            cfg.validate()?;
            Ok(Some(cfg))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn ensure_service_config(dir: &Path) -> Result<ServiceHostConfig> {
    if let Some(cfg) = load_service_config(dir)? {
        return Ok(cfg);
    }
    let cfg = ServiceHostConfig::default().normalized();
    save_service_config(dir, &cfg)?;
    Ok(cfg)
}

pub fn save_service_config(dir: &Path, config: &ServiceHostConfig) -> Result<()> {
    let config = config.clone().normalized();
    config.validate()?;
    fs::create_dir_all(dir)?;
    atomic_write(
        &dir.join("service-config.json"),
        &serde_json::to_vec_pretty(&config)?,
    )
}

pub fn load_or_create_service_identity(dir: &Path) -> Result<ServerIdentity> {
    fs::create_dir_all(dir)?;
    let path = dir.join("host-identity.json");
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("无法读取服务主机证书身份"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let identity = ServerIdentity::generate()?;
            atomic_write(&path, &serde_json::to_vec(&identity)?)?;
            Ok(identity)
        }
        Err(err) => Err(err.into()),
    }
}

pub fn save_service_identity_json(dir: &Path, json: &str) -> Result<bool> {
    let parsed: ServerIdentity =
        serde_json::from_str(json).context("提供的服务主机证书身份格式无效")?;
    let normalized = serde_json::to_vec(&parsed)?;
    fs::create_dir_all(dir)?;
    let path = dir.join("host-identity.json");
    if let Ok(existing) = fs::read(&path) {
        if existing == normalized {
            return Ok(false);
        }
    }
    atomic_write(&path, &normalized)?;
    Ok(true)
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("无法写入 {}", path.display()))
}

pub fn write_json_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_IPC_FRAME_BYTES, "IPC 消息超出大小限制");
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

pub fn read_json_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    ensure!(len > 0 && len <= MAX_IPC_FRAME_BYTES, "无效的 IPC 消息长度");
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(serde_json::from_slice(&buf)?)
}

#[cfg(windows)]
pub mod windows_pipe {
    use super::*;
    use std::{
        fs::File,
        os::windows::io::{FromRawHandle, RawHandle},
        ptr::{null, null_mut},
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_PIPE_BUSY,
            ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateDirectoryW, FlushFileBuffers, PIPE_ACCESS_DUPLEX,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientProcessId, WaitNamedPipeW, PIPE_READMODE_BYTE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
        },
    };

    /// SDDL granting SYSTEM + Administrators full access and Authenticated Users
    /// read/write access to send local IPC commands.
    pub const SDDL_CONTROL_PIPE: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";
    /// SDDL restricting internal Session 0 <-> Session 1 pipes to LocalSystem only.
    pub const SDDL_SYSTEM_ONLY: &str = "D:(A;;GA;;;SY)";
    /// Protected DACL for `%ProgramData%\Miryn\service-host` (SYSTEM + Admins only).
    pub const SDDL_PROTECTED_DIR: &str = "D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)";

    struct SecurityDescriptorGuard(PSECURITY_DESCRIPTOR);

    impl Drop for SecurityDescriptorGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn build_security_attributes(sddl: &str) -> Result<(SecurityDescriptorGuard, SECURITY_ATTRIBUTES)> {
        let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            bail!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        Ok((SecurityDescriptorGuard(sd), attrs))
    }

    /// Creates `%ProgramData%\Miryn\service-host` (and parent) with a protected
    /// SYSTEM + Administrators DACL so non-admin users cannot read secrets off disk.
    pub fn ensure_protected_service_dir(dir: &Path) -> Result<()> {
        if let Some(parent) = dir.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let (_sd, attrs) = build_security_attributes(SDDL_PROTECTED_DIR)?;
        let wide: Vec<u16> = dir
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        let ok = unsafe { CreateDirectoryW(wide.as_ptr(), &attrs) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err).with_context(|| format!("无法创建受保护目录 {}", dir.display()));
            }
        }
        Ok(())
    }

    /// Persistent Windows Named Pipe listener that always keeps a listening
    /// server instance open between accepted connections, preventing transient
    /// `ERROR_FILE_NOT_FOUND` gaps during back-to-back client requests.
    pub struct NamedPipeListener {
        pipe_name: String,
        wide_name: Vec<u16>,
        sddl: String,
        require_console_or_system: bool,
        next_handle: HANDLE,
    }

    // SAFETY: Win32 pipe HANDLEs are kernel objects valid across threads.
    unsafe impl Send for NamedPipeListener {}

    impl NamedPipeListener {
        pub fn bind(
            pipe_name: impl Into<String>,
            sddl: impl Into<String>,
            require_console_or_system: bool,
        ) -> Result<Self> {
            let pipe_name = pipe_name.into();
            let wide_name: Vec<u16> = pipe_name.encode_utf16().chain([0]).collect();
            let sddl = sddl.into();
            let next_handle = create_pipe_instance(&pipe_name, &wide_name, &sddl)?;
            Ok(Self {
                pipe_name,
                wide_name,
                sddl,
                require_console_or_system,
                next_handle,
            })
        }

        pub fn accept(&mut self) -> Result<PipeConnection> {
            let handle = self.next_handle;
            let connected = unsafe { ConnectNamedPipe(handle, null_mut()) };
            if connected == 0 {
                let code = unsafe { GetLastError() };
                if code != ERROR_PIPE_CONNECTED {
                    // Replace the failed instance before returning the error.
                    unsafe {
                        CloseHandle(handle);
                    }
                    self.next_handle =
                        create_pipe_instance(&self.pipe_name, &self.wide_name, &self.sddl)?;
                    bail!("ConnectNamedPipe({}) failed with code {code}", self.pipe_name);
                }
            }
            // Immediately allocate the next listening instance BEFORE returning or
            // closing the connected handle so clients never observe a gap.
            self.next_handle =
                create_pipe_instance(&self.pipe_name, &self.wide_name, &self.sddl)?;

            let mut client_pid = 0u32;
            let mut client_session = u32::MAX;
            if unsafe { GetNamedPipeClientProcessId(handle, &mut client_pid) } != 0 {
                let _ = unsafe { ProcessIdToSessionId(client_pid, &mut client_session) };
            }
            if self.require_console_or_system {
                let active = unsafe { WTSGetActiveConsoleSessionId() };
                let allowed =
                    client_session == 0 || (active != u32::MAX && client_session == active);
                if !allowed {
                    unsafe {
                        DisconnectNamedPipe(handle);
                        CloseHandle(handle);
                    }
                    bail!(
                        "拒绝非活动控制台会话的 IPC 请求 (client_session={client_session}, active={active})"
                    );
                }
            }
            let file = unsafe { File::from_raw_handle(handle as RawHandle) };
            Ok(PipeConnection {
                file,
                client_pid,
                client_session,
            })
        }
    }

    impl Drop for NamedPipeListener {
        fn drop(&mut self) {
            if !self.next_handle.is_null() && self.next_handle != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.next_handle);
                }
                self.next_handle = INVALID_HANDLE_VALUE;
            }
        }
    }

    fn create_pipe_instance(pipe_name: &str, wide_name: &[u16], sddl: &str) -> Result<HANDLE> {
        let (_sd, attrs) = build_security_attributes(sddl)?;
        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                5000,
                &attrs,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            bail!(
                "CreateNamedPipeW({pipe_name}) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(handle)
    }

    /// Creates a listening Named Pipe instance and accepts one local client.
    pub fn accept_one_pipe_client(
        pipe_name: &str,
        sddl: &str,
        require_console_or_system: bool,
    ) -> Result<PipeConnection> {
        let mut listener = NamedPipeListener::bind(pipe_name, sddl, require_console_or_system)?;
        listener.accept()
    }

    pub struct PipeConnection {
        pub file: File,
        pub client_pid: u32,
        pub client_session: u32,
    }

    impl Drop for PipeConnection {
        fn drop(&mut self) {
            use std::os::windows::io::AsRawHandle;
            let raw = self.file.as_raw_handle();
            unsafe {
                let _ = FlushFileBuffers(raw);
                let _ = DisconnectNamedPipe(raw);
            }
        }
    }

    /// Sends one synchronous request to a local Named Pipe and returns its response.
    pub fn pipe_request(
        pipe_name: &str,
        request: &ServiceRequest,
        timeout_ms: u32,
    ) -> Result<ServiceResponse> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms.max(200)));
        let wide: Vec<u16> = pipe_name.encode_utf16().chain([0]).collect();
        let mut file = loop {
            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe_name)
            {
                Ok(file) => break file,
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(err).context("等待 Miryn 系统服务通道超时");
                    }
                    let wait = remaining.as_millis().min(500) as u32;
                    unsafe {
                        let _ = WaitNamedPipeW(wide.as_ptr(), wait);
                    }
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("无法连接本地管道 {pipe_name}"));
                }
            }
        };
        write_json_frame(&mut file, request).context("发送 Miryn 服务指令失败")?;
        match read_json_frame::<_, ServiceResponse>(&mut file) {
            Ok(resp) => Ok(resp),
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32)) =>
            {
                bail!("Miryn 系统服务通道已关闭")
            }
            Err(err) => Err(err).context("读取 Miryn 服务响应失败"),
        }
    }

    /// Convenience helper for sending a request to the main `MirynService` control pipe.
    pub fn control_request(request: &ServiceRequest) -> Result<ServiceResponse> {
        pipe_request(CONTROL_PIPE_NAME, request, 3000)
    }

    /// Checks whether the `MirynService` control pipe is reachable right now.
    pub fn is_control_pipe_available() -> bool {
        matches!(
            pipe_request(CONTROL_PIPE_NAME, &ServiceRequest::Ping, 500),
            Ok(ServiceResponse::Pong { .. })
        )
    }

    #[allow(dead_code)]
    pub fn active_console_session_id() -> u32 {
        unsafe { WTSGetActiveConsoleSessionId() }
    }

    #[allow(dead_code)]
    pub fn current_session_id() -> Option<u32> {
        let mut sid = u32::MAX;
        let pid = std::process::id();
        if unsafe { ProcessIdToSessionId(pid, &mut sid) } != 0 {
            Some(sid)
        } else {
            None
        }
    }

    #[allow(dead_code)]
    pub fn _unused_null_marker() -> *const u16 {
        null()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_config_roundtrip_and_restart_detection() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("miryn-svc-cfg-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let res = (|| -> Result<()> {
            let initial = ensure_service_config(&dir)?;
            assert_eq!(initial.device_id.len(), 9);
            assert!(initial.host_enabled);

            let mut updated = initial.clone();
            updated.access_key = "Secret123".into();
            updated.lock_on_connect = false;
            assert!(!initial.requires_host_restart(&updated));

            let mut url_changed = updated.clone();
            url_changed.server_url = "https://relay.example.com".into();
            assert!(updated.requires_host_restart(&url_changed));

            save_service_config(&dir, &url_changed)?;
            let loaded = load_service_config(&dir)?.expect("saved config");
            assert_eq!(loaded, url_changed);

            let id1 = load_or_create_service_identity(&dir)?;
            let id2 = load_or_create_service_identity(&dir)?;
            assert_eq!(serde_json::to_vec(&id1)?, serde_json::to_vec(&id2)?);
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        res
    }

    #[test]
    fn ipc_json_framing_roundtrips_requests_and_responses() -> Result<()> {
        let req = ServiceRequest::SyncConfig {
            config: ServiceHostConfig {
                device_id: "518204901".into(),
                device_name: "Office-PC".into(),
                server_url: "http://8.133.212.142:8787".into(),
                api_token: "tok".into(),
                access_key: "pass1234".into(),
                host_enabled: true,
                lock_on_connect: false,
                recv_dir: Some(r"C:\Users\demo\Downloads\Miryn".into()),
            },
            identity_json: None,
        };
        let mut buf = Vec::new();
        write_json_frame(&mut buf, &req)?;
        let decoded: ServiceRequest = read_json_frame(&mut buf.as_slice())?;
        assert!(matches!(decoded, ServiceRequest::SyncConfig { .. }));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_roundtrips_on_localhost() -> Result<()> {
        let pipe = format!(r"\\.\pipe\MirynTestPipe-{}", Uuid::new_v4());
        let server_pipe = pipe.clone();
        let server = std::thread::spawn(move || -> Result<()> {
            let mut conn = windows_pipe::accept_one_pipe_client(
                &server_pipe,
                windows_pipe::SDDL_CONTROL_PIPE,
                false,
            )?;
            let req: ServiceRequest = read_json_frame(&mut conn.file)?;
            assert!(matches!(req, ServiceRequest::Ping));
            write_json_frame(
                &mut conn.file,
                &ServiceResponse::Pong {
                    version: SERVICE_VERSION.into(),
                },
            )?;
            Ok(())
        });
        std::thread::sleep(std::time::Duration::from_millis(40));
        let resp = windows_pipe::pipe_request(&pipe, &ServiceRequest::Ping, 2000)?;
        assert!(matches!(resp, ServiceResponse::Pong { .. }));
        server.join().unwrap()?;
        Ok(())
    }
}

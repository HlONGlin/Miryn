use std::{os::windows::process::CommandExt, process::Command, time::Duration};

use anyhow::{bail, Result};
use miryn_host::{
    config::MeshEndpoints,
    service_ipc::{
        windows_pipe::{control_request, is_control_pipe_available},
        ServiceApprovalRequest, ServiceHostConfig, ServiceHostStatus, ServiceRequest,
        ServiceResponse,
    },
    session::RemoteInputDiagnosticsSnapshot,
};
use windows_sys::Win32::System::Services::*;

fn state() -> Option<u32> {
    let name: Vec<_> = "MirynService\0".encode_utf16().collect();
    unsafe {
        let manager = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return None;
        }
        let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
        CloseServiceHandle(manager);
        if service.is_null() {
            return None;
        }
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        let ok = QueryServiceStatus(service, &mut status);
        CloseServiceHandle(service);
        (ok != 0).then_some(status.dwCurrentState)
    }
}

pub fn is_service_running() -> bool {
    state() == Some(SERVICE_RUNNING)
}

pub fn description() -> String {
    match state() {
        Some(SERVICE_RUNNING) => {
            if let Some(status) = get_status_blocking() {
                if status.host_running && !status.server_url.is_empty() && status.has_fixed_password
                {
                    return "Miryn 系统服务正在运行，支持开机登录界面与锁屏下通过设备码和公网中继直接控制".into();
                }
                if status.worker_running {
                    let mut missing = Vec::new();
                    if status.server_url.is_empty() {
                        missing.push("公网中继节点");
                    }
                    if !status.has_fixed_password {
                        missing.push("固定访问密码");
                    }
                    if !missing.is_empty() {
                        return format!(
                            "Miryn 系统服务正在运行；配置{}后即可在开机登录界面通过设备码直接控制",
                            missing.join("和")
                        );
                    }
                }
            }
            "Miryn 系统服务正在运行（支持开机登录界面与 UAC 直控）".into()
        }
        Some(_) => "Miryn 系统服务已安装但未运行".into(),
        None => "未检测到 Miryn 系统服务（便携版仅在登录后支持被控；安装服务版可直控登录界面）".into(),
    }
}

pub fn get_status_blocking() -> Option<ServiceHostStatus> {
    if !is_service_running() {
        return None;
    }
    match control_request(&ServiceRequest::GetStatus) {
        Ok(ServiceResponse::Status(status)) => Some(status),
        _ => None,
    }
}

async fn send_request(request: ServiceRequest) -> Result<ServiceResponse> {
    tokio::task::spawn_blocking(move || control_request(&request)).await?
}

pub async fn is_control_ready() -> bool {
    if !is_service_running() {
        return false;
    }
    tokio::task::spawn_blocking(is_control_pipe_available)
        .await
        .unwrap_or(false)
}

pub async fn get_status() -> Option<ServiceHostStatus> {
    if !is_service_running() {
        return None;
    }
    match send_request(ServiceRequest::GetStatus).await {
        Ok(ServiceResponse::Status(status)) => Some(status),
        _ => None,
    }
}

pub async fn sync_config(
    config: ServiceHostConfig,
    identity_json: Option<String>,
) -> Result<ServiceHostStatus> {
    match send_request(ServiceRequest::SyncConfig {
        config,
        identity_json,
    })
    .await?
    {
        ServiceResponse::Status(status) => Ok(status),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("系统服务返回异常响应: {other:?}"),
    }
}

pub async fn refresh_temp_password() -> Result<String> {
    match send_request(ServiceRequest::RefreshTempPassword).await? {
        ServiceResponse::TempPassword { password } => Ok(password),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("刷新临时密码失败: {other:?}"),
    }
}

pub async fn set_mesh_endpoints(endpoints: MeshEndpoints) -> Result<()> {
    match send_request(ServiceRequest::SetMeshEndpoints { endpoints }).await? {
        ServiceResponse::Ok => Ok(()),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("同步组网端点失败: {other:?}"),
    }
}

pub async fn get_input_diagnostics(reset: bool) -> Result<RemoteInputDiagnosticsSnapshot> {
    match send_request(ServiceRequest::GetInputDiagnostics { reset }).await? {
        ServiceResponse::InputDiagnostics(diag) => Ok(diag),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("读取输入诊断失败: {other:?}"),
    }
}

pub async fn unlock_remote_session() -> Result<()> {
    match send_request(ServiceRequest::UnlockRemoteSession).await? {
        ServiceResponse::Ok => Ok(()),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("解锁远程会话失败: {other:?}"),
    }
}

pub async fn reject_remote_session() -> Result<()> {
    match send_request(ServiceRequest::RejectRemoteSession).await? {
        ServiceResponse::Ok => Ok(()),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("拒绝远程会话失败: {other:?}"),
    }
}

pub async fn get_pending_approvals() -> Result<Vec<ServiceApprovalRequest>> {
    match send_request(ServiceRequest::GetPendingApprovals).await? {
        ServiceResponse::PendingApprovals { requests } => Ok(requests),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("查询待审批连接失败: {other:?}"),
    }
}

pub async fn respond_approval(request_id: String, accept: bool) -> Result<bool> {
    match send_request(ServiceRequest::RespondApproval { request_id, accept }).await? {
        ServiceResponse::Bool { value } => Ok(value),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("响应连接审批失败: {other:?}"),
    }
}

pub async fn set_gui_attached(attached: bool) -> Result<()> {
    match send_request(ServiceRequest::SetGuiAttached { attached }).await? {
        ServiceResponse::Ok => Ok(()),
        ServiceResponse::Error { message } => bail!("{message}"),
        other => bail!("同步界面状态失败: {other:?}"),
    }
}

fn retry_delay(failures: usize, normal_exit: bool) -> Option<Duration> {
    if normal_exit {
        return None;
    }
    [3, 10, 30].get(failures).copied().map(Duration::from_secs)
}

/// Only the signed-in user's existing startup entry can start this supervisor.
/// Never launch desktop code in Session 0 or elevate the desktop process.
pub fn supervise_autostart() -> bool {
    if !std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsString::from("--autostart")])
        || state() != Some(SERVICE_RUNNING)
        || miryn_media::input::detect_elevated_service_mode()
    {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut failures = 0;
    loop {
        let started = std::time::Instant::now();
        let result = Command::new(&exe)
            .args(["--autostart", "--desktop-worker"])
            .creation_flags(0x0800_0000)
            .status();
        let Ok(exit) = result else {
            return failures != 0;
        };
        if started.elapsed() >= Duration::from_secs(300) {
            failures = 0;
        }
        let Some(wait) = retry_delay(failures, exit.success()) else {
            break;
        };
        std::thread::sleep(wait);
        if state() != Some(SERVICE_RUNNING) {
            break;
        }
        failures += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn respects_exit_and_limits_crash_restarts() {
        assert_eq!(retry_delay(0, true), None);
        assert_eq!(retry_delay(0, false), Some(Duration::from_secs(3)));
        assert_eq!(retry_delay(2, false), Some(Duration::from_secs(30)));
        assert_eq!(retry_delay(3, false), None);
    }
}

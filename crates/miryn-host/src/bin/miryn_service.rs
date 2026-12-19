#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("miryn-service is only supported on Windows");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    if let Err(err) = windows_service::entry() {
        tracing::error!(%err, "miryn-service exited with error");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod windows_service {
    use std::{
        collections::HashMap,
        ffi::OsStr,
        net::{Ipv4Addr, SocketAddr},
        os::windows::ffi::OsStrExt,
        path::{Path, PathBuf},
        ptr::{null, null_mut},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Condvar, Mutex, OnceLock,
        },
        thread,
        time::{Duration, Instant},
    };

    use anyhow::{bail, Context, Result};
    use miryn_host::{
        auth::{ApprovalHandler, AuthPolicy, IncomingConnectionRequest},
        config::{CaptureConfig, HostConfig},
        easytier_bridge::DEFAULT_DESKTOP_QUIC_PORT,
        lan_discovery::local_lan_ipv4s,
        service_ipc::{
            default_service_recv_dir, ensure_service_config, load_or_create_service_identity,
            program_data_dir, read_json_frame, save_service_config, save_service_identity_json,
            windows_pipe::{
                active_console_session_id, ensure_protected_service_dir, pipe_request,
                NamedPipeListener, SDDL_CONTROL_PIPE, SDDL_SYSTEM_ONLY,
            },
            write_json_frame, ServiceApprovalRequest, ServiceHostConfig, ServiceHostStatus,
            ServiceRequest, ServiceResponse, CONTROL_PIPE_NAME, SERVICE_NAME, SERVICE_VERSION,
        },
        session::{Host, RemoteInputDiagnosticsSnapshot, RemoteSessionLockStatus},
    };
    use miryn_media::desktop_state::{
        current_input_desktop_name, ensure_software_sas_policy, is_desktop_locked,
        is_running_as_system, send_sas_local,
    };
    use tokio::sync::oneshot;
    use uuid::Uuid;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0},
        Security::{
            DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TokenPrimary,
            TokenSessionId, TOKEN_ALL_ACCESS,
        },
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            Services::{
                RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
                SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
                SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE,
                SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_STATUS,
                SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
                SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
            },
            Threading::{
                CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken,
                TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, NORMAL_PRIORITY_CLASS,
                PROCESS_INFORMATION, STARTUPINFOW,
            },
        },
    };

    const APPROVAL_TIMEOUT: Duration = Duration::from_secs(45);
    const NO_ERROR: u32 = 0;

    fn wide_null(value: impl AsRef<OsStr>) -> Vec<u16> {
        value.as_ref().encode_wide().chain([0]).collect()
    }

    pub fn entry() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.len() == 1 && args[0] == "--self-test" {
            let cfg = ServiceHostConfig::default().normalized();
            cfg.validate()?;
            let mut buf = Vec::new();
            write_json_frame(&mut buf, &ServiceRequest::Ping)?;
            let parsed: ServiceRequest = read_json_frame(&mut buf.as_slice())?;
            if !matches!(parsed, ServiceRequest::Ping) {
                bail!("self-test IPC roundtrip mismatch");
            }
            return Ok(());
        }
        if args.first().map(String::as_str) == Some("--session-host") {
            return run_session_host(&args[1..]);
        }
        run_scm_service()
    }

    // =========================================================================
    // Session 0 Windows Service (SCM Supervisor)
    // =========================================================================

    struct ServiceSignal {
        stop: AtomicBool,
        wake_lock: Mutex<u64>,
        wake_cv: Condvar,
        status_handle: Mutex<usize>,
    }

    impl ServiceSignal {
        fn new() -> Self {
            Self {
                stop: AtomicBool::new(false),
                wake_lock: Mutex::new(0),
                wake_cv: Condvar::new(),
                status_handle: Mutex::new(0),
            }
        }

        fn notify(&self) {
            let mut guard = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = guard.wrapping_add(1);
            self.wake_cv.notify_all();
        }

        fn wait_timeout(&self, duration: Duration) {
            let guard = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.wake_cv.wait_timeout(guard, duration);
        }

        fn request_stop(&self) {
            self.stop.store(true, Ordering::SeqCst);
            self.notify();
        }

        fn is_stopping(&self) -> bool {
            self.stop.load(Ordering::SeqCst)
        }
    }

    static SERVICE_SIGNAL: OnceLock<Arc<ServiceSignal>> = OnceLock::new();

    fn set_scm_status(handle: SERVICE_STATUS_HANDLE, state: u32, exit_code: u32, wait_hint: u32) {
        if handle.is_null() {
            return;
        }
        let controls = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint,
        };
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut std::ffi::c_void,
        _context: *mut std::ffi::c_void,
    ) -> u32 {
        let Some(signal) = SERVICE_SIGNAL.get() else {
            return NO_ERROR;
        };
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                let raw = *signal.status_handle.lock().unwrap_or_else(|e| e.into_inner());
                set_scm_status(raw as SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, 0, 5000);
                signal.request_stop();
                // Unblock the blocking Control Named Pipe accept call.
                let _ = pipe_request(CONTROL_PIPE_NAME, &ServiceRequest::Ping, 300);
                NO_ERROR
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                signal.notify();
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => NO_ERROR,
        }
    }

    fn run_scm_service() -> Result<()> {
        let _ = SERVICE_SIGNAL.set(Arc::new(ServiceSignal::new()));
        let mut service_name = wide_null(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: service_name.as_mut_ptr(),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: null_mut(),
                lpServiceProc: None,
            },
        ];
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            bail!(
                "StartServiceCtrlDispatcherW failed (must be started by Windows SCM): {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let Some(signal) = SERVICE_SIGNAL.get().cloned() else {
            return;
        };
        let name = wide_null(SERVICE_NAME);
        let handle = RegisterServiceCtrlHandlerExW(
            name.as_ptr(),
            Some(service_ctrl_handler),
            null_mut(),
        );
        if handle.is_null() {
            return;
        }
        *signal.status_handle.lock().unwrap_or_else(|e| e.into_inner()) = handle as usize;
        set_scm_status(handle, SERVICE_RUNNING, 0, 0);

        let exit_code = match run_supervisor(signal.clone()) {
            Ok(()) => 0,
            Err(_) => 1,
        };
        set_scm_status(handle, SERVICE_STOPPED, exit_code, 0);
    }

    struct ActiveWorker {
        session_id: u32,
        process_handle: HANDLE,
        worker_pipe: String,
        started_at: Instant,
    }

    // SAFETY: Win32 process HANDLEs are kernel objects valid across threads in this process.
    unsafe impl Send for ActiveWorker {}

    impl ActiveWorker {
        fn is_alive(&self) -> bool {
            let mut code = 0u32;
            unsafe {
                GetExitCodeProcess(self.process_handle, &mut code) != 0 && code == STILL_ACTIVE as u32
            }
        }

        fn shutdown_and_close(self) {
            let _ = pipe_request(&self.worker_pipe, &ServiceRequest::Shutdown, 1000);
            unsafe {
                if WaitForSingleObject(self.process_handle, 2000) != WAIT_OBJECT_0 {
                    let _ = TerminateProcess(self.process_handle, 0);
                    let _ = WaitForSingleObject(self.process_handle, 1000);
                }
                CloseHandle(self.process_handle);
            }
        }
    }

    struct SupervisorState {
        config_dir: PathBuf,
        config: Mutex<ServiceHostConfig>,
        active_worker_pipe: Mutex<Option<String>>,
        last_error: Mutex<Option<String>>,
    }

    impl SupervisorState {
        fn current_worker_pipe(&self) -> Option<String> {
            self.active_worker_pipe
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn set_worker_pipe(&self, pipe: Option<String>) {
            *self
                .active_worker_pipe
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = pipe;
        }

        fn set_error(&self, err: Option<String>) {
            *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = err;
        }

        fn fallback_status(&self) -> ServiceHostStatus {
            let cfg = self.config.lock().unwrap_or_else(|e| e.into_inner()).clone();
            ServiceHostStatus {
                service_version: SERVICE_VERSION.to_owned(),
                active_console_session: active_console_session_id(),
                current_desktop: String::new(),
                worker_running: false,
                host_running: false,
                device_id: cfg.device_id,
                quic_port: None,
                cert_sha256: None,
                server_url: cfg.server_url,
                has_fixed_password: !cfg.access_key.trim().is_empty(),
                host_enabled: cfg.host_enabled,
                lock_on_connect: cfg.lock_on_connect,
                temp_password: String::new(),
                input_diagnostics: RemoteInputDiagnosticsSnapshot::default(),
                remote_lock_status: RemoteSessionLockStatus::idle(),
                last_error: self
                    .last_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            }
        }

        fn handle_control_request(&self, req: ServiceRequest) -> ServiceResponse {
            match req {
                ServiceRequest::Ping => ServiceResponse::Pong {
                    version: SERVICE_VERSION.to_owned(),
                },
                // Never allow user-space control clients to shut down the service or send raw SAS directly.
                ServiceRequest::Shutdown | ServiceRequest::SendSas => ServiceResponse::Error {
                    message: "该指令仅允许系统服务内部调用".into(),
                },
                ServiceRequest::GetStatus => {
                    if let Some(pipe) = self.current_worker_pipe() {
                        if let Ok(resp) = pipe_request(&pipe, &ServiceRequest::GetStatus, 2500) {
                            return resp;
                        }
                    }
                    ServiceResponse::Status(self.fallback_status())
                }
                ServiceRequest::SyncConfig {
                    config,
                    identity_json,
                } => {
                    let normalized = config.normalized();
                    if let Err(err) = normalized.validate() {
                        return ServiceResponse::Error {
                            message: err.to_string(),
                        };
                    }
                    if let Err(err) = save_service_config(&self.config_dir, &normalized) {
                        return ServiceResponse::Error {
                            message: err.to_string(),
                        };
                    }
                    if let Some(json) = identity_json.as_deref() {
                        if let Err(err) = save_service_identity_json(&self.config_dir, json) {
                            return ServiceResponse::Error {
                                message: err.to_string(),
                            };
                        }
                    }
                    *self.config.lock().unwrap_or_else(|e| e.into_inner()) = normalized.clone();
                    if let Some(pipe) = self.current_worker_pipe() {
                        if let Ok(resp) = pipe_request(
                            &pipe,
                            &ServiceRequest::SyncConfig {
                                config: normalized,
                                identity_json,
                            },
                            4000,
                        ) {
                            return resp;
                        }
                    }
                    ServiceResponse::Status(self.fallback_status())
                }
                forward @ (ServiceRequest::RefreshTempPassword
                | ServiceRequest::SetMeshEndpoints { .. }
                | ServiceRequest::GetInputDiagnostics { .. }
                | ServiceRequest::UnlockRemoteSession
                | ServiceRequest::RejectRemoteSession
                | ServiceRequest::GetPendingApprovals
                | ServiceRequest::RespondApproval { .. }
                | ServiceRequest::SetGuiAttached { .. }) => {
                    let Some(pipe) = self.current_worker_pipe() else {
                        return ServiceResponse::Error {
                            message: "Miryn 会话主机正在启动中，请稍候重试".into(),
                        };
                    };
                    match pipe_request(&pipe, &forward, 3000) {
                        Ok(resp) => resp,
                        Err(err) => ServiceResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
            }
        }
    }

    fn create_kill_on_close_job() -> Option<HANDLE> {
        unsafe {
            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            Some(job)
        }
    }

    fn spawn_session_host_worker(
        session_id: u32,
        worker_pipe: &str,
        sas_pipe: &str,
        config_dir: &Path,
        job: Option<HANDLE>,
    ) -> Result<HANDLE> {
        let exe = std::env::current_exe().context("无法定位 MirynService.exe 路径")?;
        let mut system_token: HANDLE = null_mut();
        let mut session_token: HANDLE = null_mut();
        unsafe {
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut system_token) == 0 {
                bail!(
                    "OpenProcessToken failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let dup_ok = DuplicateTokenEx(
                system_token,
                TOKEN_ALL_ACCESS,
                null(),
                SecurityIdentification,
                TokenPrimary,
                &mut session_token,
            );
            CloseHandle(system_token);
            if dup_ok == 0 {
                bail!(
                    "DuplicateTokenEx failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let set_ok = SetTokenInformation(
                session_token,
                TokenSessionId,
                (&session_id as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            );
            if set_ok == 0 {
                let err = std::io::Error::last_os_error();
                CloseHandle(session_token);
                bail!("SetTokenInformation(TokenSessionId={session_id}) failed: {err}");
            }

            let cmdline = format!(
                "\"{}\" --session-host --worker-pipe \"{}\" --sas-pipe \"{}\" --config-dir \"{}\"",
                exe.display(),
                worker_pipe,
                sas_pipe,
                config_dir.display()
            );
            let mut cmdline_w = wide_null(&cmdline);
            let mut desktop_w = wide_null(r"winsta0\default");
            let work_dir_w = exe.parent().map(wide_null);

            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = desktop_w.as_mut_ptr();
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

            let created = CreateProcessAsUserW(
                session_token,
                null(),
                cmdline_w.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW | NORMAL_PRIORITY_CLASS,
                null(),
                work_dir_w.as_ref().map_or(null(), |d| d.as_ptr()),
                &si,
                &mut pi,
            );
            CloseHandle(session_token);
            if created == 0 {
                bail!(
                    "CreateProcessAsUserW(session={session_id}) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            if let Some(job_handle) = job {
                let _ = AssignProcessToJobObject(job_handle, pi.hProcess);
            }
            CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        }
    }

    fn run_supervisor(signal: Arc<ServiceSignal>) -> Result<()> {
        let _ = ensure_software_sas_policy();
        let config_dir = program_data_dir();
        let _ = ensure_protected_service_dir(&config_dir);
        let initial_config = ensure_service_config(&config_dir)?;
        let _ = load_or_create_service_identity(&config_dir)?;

        let state = Arc::new(SupervisorState {
            config_dir: config_dir.clone(),
            config: Mutex::new(initial_config),
            active_worker_pipe: Mutex::new(None),
            last_error: Mutex::new(None),
        });

        let sas_pipe = format!(r"\\.\pipe\MirynServiceSas-{}", Uuid::new_v4());
        // Spawn Session 0 SAS pipe server (SYSTEM-only): calls SendSAS(FALSE) from Session 0.
        {
            let sas_pipe_name = sas_pipe.clone();
            let sig = signal.clone();
            thread::Builder::new()
                .name("miryn-svc-sas".into())
                .spawn(move || {
                    let Ok(mut listener) =
                        NamedPipeListener::bind(&sas_pipe_name, SDDL_SYSTEM_ONLY, false)
                    else {
                        return;
                    };
                    while !sig.is_stopping() {
                        match listener.accept() {
                            Ok(mut conn) => {
                                let resp = match read_json_frame::<_, ServiceRequest>(&mut conn.file)
                                {
                                    Ok(ServiceRequest::SendSas) => match send_sas_local() {
                                        Ok(()) => ServiceResponse::Ok,
                                        Err(err) => ServiceResponse::Error {
                                            message: err.to_string(),
                                        },
                                    },
                                    Ok(ServiceRequest::Ping) => ServiceResponse::Pong {
                                        version: SERVICE_VERSION.to_owned(),
                                    },
                                    Ok(_) => ServiceResponse::Error {
                                        message: "unsupported SAS pipe request".into(),
                                    },
                                    Err(err) => ServiceResponse::Error {
                                        message: err.to_string(),
                                    },
                                };
                                let _ = write_json_frame(&mut conn.file, &resp);
                            }
                            Err(_) => thread::sleep(Duration::from_millis(200)),
                        }
                    }
                })?;
        }

        // Spawn GUI control Named Pipe server (`\\.\pipe\MirynServiceControl`).
        {
            let ctrl_state = state.clone();
            let sig = signal.clone();
            thread::Builder::new()
                .name("miryn-svc-ctrl".into())
                .spawn(move || {
                    let Ok(mut listener) =
                        NamedPipeListener::bind(CONTROL_PIPE_NAME, SDDL_CONTROL_PIPE, true)
                    else {
                        return;
                    };
                    while !sig.is_stopping() {
                        match listener.accept() {
                            Ok(mut conn) => {
                                if sig.is_stopping() {
                                    break;
                                }
                                let resp = match read_json_frame::<_, ServiceRequest>(&mut conn.file)
                                {
                                    Ok(req) => ctrl_state.handle_control_request(req),
                                    Err(err) => ServiceResponse::Error {
                                        message: err.to_string(),
                                    },
                                };
                                let _ = write_json_frame(&mut conn.file, &resp);
                            }
                            Err(_) => thread::sleep(Duration::from_millis(150)),
                        }
                    }
                })?;
        }

        let job = create_kill_on_close_job();
        let mut worker: Option<ActiveWorker> = None;
        let mut consecutive_failures = 0usize;

        while !signal.is_stopping() {
            let active_session = active_console_session_id();
            if active_session == u32::MAX || active_session == 0 {
                if let Some(old) = worker.take() {
                    state.set_worker_pipe(None);
                    old.shutdown_and_close();
                }
                signal.wait_timeout(Duration::from_millis(500));
                continue;
            }

            let needs_respawn = match &worker {
                None => true,
                Some(current) if current.session_id != active_session => true,
                Some(current) if !current.is_alive() => {
                    if current.started_at.elapsed() >= Duration::from_secs(60) {
                        consecutive_failures = 0;
                    } else {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                    }
                    true
                }
                Some(_) => false,
            };

            if needs_respawn {
                if let Some(old) = worker.take() {
                    state.set_worker_pipe(None);
                    old.shutdown_and_close();
                }
                if consecutive_failures > 0 {
                    let backoff_secs = [2u64, 5, 10]
                        .get(consecutive_failures.saturating_sub(1))
                        .copied()
                        .unwrap_or(10);
                    signal.wait_timeout(Duration::from_secs(backoff_secs));
                    if signal.is_stopping() {
                        break;
                    }
                }
                let worker_pipe = format!(r"\\.\pipe\MirynServiceWorker-{}", Uuid::new_v4());
                match spawn_session_host_worker(
                    active_session,
                    &worker_pipe,
                    &sas_pipe,
                    &config_dir,
                    job,
                ) {
                    Ok(handle) => {
                        // Wait briefly for the worker pipe to become ready.
                        let ready_deadline = Instant::now() + Duration::from_secs(4);
                        let mut ready = false;
                        while Instant::now() < ready_deadline && !signal.is_stopping() {
                            if matches!(
                                pipe_request(&worker_pipe, &ServiceRequest::Ping, 250),
                                Ok(ServiceResponse::Pong { .. })
                            ) {
                                ready = true;
                                break;
                            }
                            thread::sleep(Duration::from_millis(120));
                        }
                        if ready {
                            state.set_error(None);
                            state.set_worker_pipe(Some(worker_pipe.clone()));
                        }
                        worker = Some(ActiveWorker {
                            session_id: active_session,
                            process_handle: handle,
                            worker_pipe,
                            started_at: Instant::now(),
                        });
                    }
                    Err(err) => {
                        state.set_error(Some(err.to_string()));
                        consecutive_failures = consecutive_failures.saturating_add(1);
                    }
                }
            } else if state.current_worker_pipe().is_none() {
                if let Some(current) = &worker {
                    if matches!(
                        pipe_request(&current.worker_pipe, &ServiceRequest::Ping, 250),
                        Ok(ServiceResponse::Pong { .. })
                    ) {
                        state.set_error(None);
                        state.set_worker_pipe(Some(current.worker_pipe.clone()));
                    }
                }
            }

            signal.wait_timeout(Duration::from_secs(1));
        }

        state.set_worker_pipe(None);
        if let Some(old) = worker.take() {
            old.shutdown_and_close();
        }
        let _ = pipe_request(&sas_pipe, &ServiceRequest::Ping, 200);
        if let Some(job_handle) = job {
            unsafe {
                CloseHandle(job_handle);
            }
        }
        Ok(())
    }

    // =========================================================================
    // Session 1+ LocalSystem Console Host Worker (`--session-host`)
    // =========================================================================

    struct PendingServiceApproval {
        request: ServiceApprovalRequest,
        answer: oneshot::Sender<bool>,
    }

    #[derive(Clone, Default)]
    struct ServiceApprovals {
        gui_attached: Arc<AtomicBool>,
        pending: Arc<Mutex<HashMap<String, PendingServiceApproval>>>,
    }

    impl ServiceApprovals {
        fn set_gui_attached(&self, attached: bool) {
            self.gui_attached.store(attached, Ordering::SeqCst);
            if !attached {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        }

        fn pending_list(&self) -> Vec<ServiceApprovalRequest> {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .map(|p| p.request.clone())
                .collect()
        }

        fn respond(&self, id: &str, accept: bool) -> bool {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id)
                .is_some_and(|p| p.answer.send(accept).is_ok())
        }

        fn handler(&self) -> ApprovalHandler {
            let this = self.clone();
            Arc::new(move |incoming: IncomingConnectionRequest| {
                let this = this.clone();
                Box::pin(async move {
                    if !this.gui_attached.load(Ordering::SeqCst) || is_desktop_locked() {
                        return false;
                    }
                    let id = Uuid::new_v4().to_string();
                    let req = ServiceApprovalRequest {
                        request_id: id.clone(),
                        caller_device_id: incoming.caller_device_id,
                        caller_name: incoming.caller_name,
                        route_label: incoming.route_label,
                    };
                    let (tx, rx) = oneshot::channel();
                    this.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id.clone(), PendingServiceApproval { request: req, answer: tx });
                    let decision = matches!(
                        tokio::time::timeout(APPROVAL_TIMEOUT, rx).await,
                        Ok(Ok(true))
                    );
                    this.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    decision
                })
            })
        }
    }

    struct RunningHost {
        port: u16,
        host: Host,
        task: tokio::task::JoinHandle<()>,
    }

    struct WorkerState {
        config_dir: PathBuf,
        sas_pipe: String,
        config: tokio::sync::Mutex<ServiceHostConfig>,
        running: tokio::sync::Mutex<Option<RunningHost>>,
        last_error: tokio::sync::Mutex<Option<String>>,
        approvals: ServiceApprovals,
    }

    impl WorkerState {
        fn build_host(&self, config: &ServiceHostConfig) -> Result<(Host, u16)> {
            let mut capture = CaptureConfig::default();
            capture.lock_on_connect = config.lock_on_connect;
            capture.allow_secure_desktop = true;
            if !is_running_as_system() && std::env::var_os("MIRYN_SERVICE_TEST_MOCK").is_some() {
                capture.mock = true;
            }

            let recv_dir = config
                .recv_dir
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(default_service_recv_dir);
            let host_config = HostConfig {
                server_url: config.server_url.clone(),
                api_token: (!config.api_token.is_empty()).then(|| config.api_token.clone()),
                bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_DESKTOP_QUIC_PORT)),
                device_id: config.device_id.clone(),
                name: config.device_name.clone(),
                lan_ips: local_lan_ipv4s(),
                access_key: config.access_key.clone(),
                capture,
                recv_dir,
            };
            let policy = AuthPolicy {
                fixed_password: (!config.access_key.trim().is_empty())
                    .then(|| config.access_key.trim().to_owned()),
                approval_handler: Some(self.approvals.handler()),
            };
            let identity = load_or_create_service_identity(&self.config_dir)?;
            let host = match Host::bind_with_identity(
                host_config.clone(),
                policy.clone(),
                Some(&identity),
            ) {
                Ok(host) => host,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) =>
                {
                    Host::bind_with_identity(
                        HostConfig {
                            bind: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                            ..host_config
                        },
                        policy,
                        Some(&identity),
                    )?
                }
                Err(error) => return Err(error),
            };
            let sas_pipe = self.sas_pipe.clone();
            host.set_sas_handler(Some(Arc::new(move || {
                match pipe_request(&sas_pipe, &ServiceRequest::SendSas, 1500) {
                    Ok(ServiceResponse::Ok) => Ok(()),
                    Ok(ServiceResponse::Error { message }) => {
                        tracing::warn!(%message, "Session 0 SAS call failed; trying local SendSAS");
                        send_sas_local()
                    }
                    Err(err) => {
                        tracing::warn!(%err, "Session 0 SAS pipe unavailable; trying local SendSAS");
                        send_sas_local()
                    }
                    _ => Ok(()),
                }
            })));
            let port = host.local_addr()?.port();
            Ok((host, port))
        }

        async fn start_or_reload(&self, next: ServiceHostConfig, force_restart: bool) {
            let mut cfg_guard = self.config.lock().await;
            let mut running = self.running.lock().await;
            let mut last_err = self.last_error.lock().await;

            if !force_restart && !cfg_guard.requires_host_restart(&next) {
                if let Some(active) = running.as_ref().filter(|r| !r.task.is_finished()) {
                    let fixed = (!next.access_key.trim().is_empty())
                        .then(|| next.access_key.trim().to_owned());
                    let auth = active.host.auth_state();
                    let mut auth = auth.write().await;
                    auth.fixed_password = fixed;
                    if auth.fixed_password.as_deref() == Some(&auth.temp_password) {
                        auth.refresh_temp_password();
                    }
                    drop(auth);
                    active.host.set_lock_on_connect(next.lock_on_connect);
                    let recv_dir = next
                        .recv_dir
                        .as_deref()
                        .map(PathBuf::from)
                        .unwrap_or_else(default_service_recv_dir);
                    active.host.set_recv_dir(recv_dir).await;
                    *cfg_guard = next;
                    *last_err = None;
                    return;
                }
            }

            let mut old_temp = None;
            if let Some(old) = running.take() {
                old_temp = Some(old.host.auth_state().read().await.temp_password.clone());
                old.task.abort();
                let _ = old.task.await;
            }
            *cfg_guard = next.clone();
            if !next.host_enabled {
                *last_err = None;
                return;
            }
            match self.build_host(&next) {
                Ok((host, port)) => {
                    if let Some(temp) = old_temp.filter(|t| !t.is_empty()) {
                        let auth = host.auth_state();
                        let mut auth = auth.write().await;
                        auth.temp_password = temp;
                        if auth.fixed_password.as_deref() == Some(&auth.temp_password) {
                            auth.refresh_temp_password();
                        }
                    }
                    let worker = host.clone();
                    let task = tokio::spawn(async move {
                        if let Err(err) = worker.run().await {
                            tracing::warn!(%err, "service host loop ended");
                        }
                    });
                    *running = Some(RunningHost { port, host, task });
                    *last_err = None;
                }
                Err(err) => {
                    *last_err = Some(err.to_string());
                }
            }
        }

        async fn status(&self) -> ServiceHostStatus {
            let cfg = self.config.lock().await.clone();
            let running = self.running.lock().await;
            let last_error = self.last_error.lock().await.clone();
            let desktop = current_input_desktop_name().unwrap_or_default();
            if let Some(active) = running.as_ref().filter(|r| !r.task.is_finished()) {
                let temp_password = active.host.auth_state().read().await.temp_password.clone();
                ServiceHostStatus {
                    service_version: SERVICE_VERSION.to_owned(),
                    active_console_session: active_console_session_id(),
                    current_desktop: desktop,
                    worker_running: true,
                    host_running: true,
                    device_id: cfg.device_id,
                    quic_port: Some(active.port),
                    cert_sha256: Some(active.host.certificate_sha256().to_owned()),
                    server_url: cfg.server_url,
                    has_fixed_password: !cfg.access_key.trim().is_empty(),
                    host_enabled: cfg.host_enabled,
                    lock_on_connect: cfg.lock_on_connect,
                    temp_password,
                    input_diagnostics: active.host.input_diagnostics(),
                    remote_lock_status: active.host.remote_lock_controller().status(),
                    last_error,
                }
            } else {
                ServiceHostStatus {
                    service_version: SERVICE_VERSION.to_owned(),
                    active_console_session: active_console_session_id(),
                    current_desktop: desktop,
                    worker_running: true,
                    host_running: false,
                    device_id: cfg.device_id,
                    quic_port: None,
                    cert_sha256: None,
                    server_url: cfg.server_url,
                    has_fixed_password: !cfg.access_key.trim().is_empty(),
                    host_enabled: cfg.host_enabled,
                    lock_on_connect: cfg.lock_on_connect,
                    temp_password: String::new(),
                    input_diagnostics: RemoteInputDiagnosticsSnapshot {
                        process_elevated: miryn_media::input::is_process_elevated(),
                        ..Default::default()
                    },
                    remote_lock_status: RemoteSessionLockStatus::idle(),
                    last_error,
                }
            }
        }

        async fn stop_host(&self) {
            if let Some(old) = self.running.lock().await.take() {
                old.task.abort();
                let _ = old.task.await;
            }
        }
    }

    fn parse_arg(args: &[String], flag: &str) -> Option<String> {
        args.windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| pair[1].clone())
    }

    fn run_session_host(args: &[String]) -> Result<()> {
        miryn_media::input::enable_dpi_awareness();
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .try_init();

        let worker_pipe =
            parse_arg(args, "--worker-pipe").context("missing --worker-pipe argument")?;
        let sas_pipe = parse_arg(args, "--sas-pipe").context("missing --sas-pipe argument")?;
        let config_dir = parse_arg(args, "--config-dir")
            .map(PathBuf::from)
            .unwrap_or_else(program_data_dir);

        let initial_config = ensure_service_config(&config_dir)?;
        let _ = load_or_create_service_identity(&config_dir)?;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_stack_size(4 * 1024 * 1024)
            .build()?;

        let state = Arc::new(WorkerState {
            config_dir,
            sas_pipe,
            config: tokio::sync::Mutex::new(initial_config.clone()),
            running: tokio::sync::Mutex::new(None),
            last_error: tokio::sync::Mutex::new(None),
            approvals: ServiceApprovals::default(),
        });

        rt.block_on(state.start_or_reload(initial_config, true));

        let worker_sddl = if is_running_as_system() {
            SDDL_SYSTEM_ONLY
        } else {
            SDDL_CONTROL_PIPE
        };
        let mut listener = NamedPipeListener::bind(&worker_pipe, worker_sddl, false)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        while !shutdown.load(Ordering::SeqCst) {
            let mut conn = match listener.accept() {
                Ok(conn) => conn,
                Err(_) => {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let req = match read_json_frame::<_, ServiceRequest>(&mut conn.file) {
                Ok(req) => req,
                Err(err) => {
                    let _ = write_json_frame(
                        &mut conn.file,
                        &ServiceResponse::Error {
                            message: err.to_string(),
                        },
                    );
                    continue;
                }
            };
            let resp = match req {
                ServiceRequest::Ping => ServiceResponse::Pong {
                    version: SERVICE_VERSION.to_owned(),
                },
                ServiceRequest::GetStatus => ServiceResponse::Status(rt.block_on(state.status())),
                ServiceRequest::SyncConfig {
                    config,
                    identity_json,
                } => {
                    let identity_changed = identity_json
                        .as_deref()
                        .and_then(|json| save_service_identity_json(&state.config_dir, json).ok())
                        .unwrap_or(false);
                    let normalized = config.normalized();
                    rt.block_on(state.start_or_reload(normalized, identity_changed));
                    ServiceResponse::Status(rt.block_on(state.status()))
                }
                ServiceRequest::RefreshTempPassword => rt.block_on(async {
                    let running = state.running.lock().await;
                    if let Some(active) = running.as_ref().filter(|r| !r.task.is_finished()) {
                        let password = active.host.auth_state().write().await.refresh_temp_password();
                        ServiceResponse::TempPassword { password }
                    } else {
                        ServiceResponse::Error {
                            message: "被控服务尚未启动".into(),
                        }
                    }
                }),
                ServiceRequest::SetMeshEndpoints { endpoints } => rt.block_on(async {
                    if let Some(active) = state.running.lock().await.as_ref() {
                        active.host.set_mesh_endpoints(endpoints).await;
                    }
                    ServiceResponse::Ok
                }),
                ServiceRequest::GetInputDiagnostics { reset } => rt.block_on(async {
                    let running = state.running.lock().await;
                    let diag = if let Some(active) =
                        running.as_ref().filter(|r| !r.task.is_finished())
                    {
                        if reset {
                            active.host.reset_input_diagnostics();
                        }
                        active.host.input_diagnostics()
                    } else {
                        RemoteInputDiagnosticsSnapshot {
                            process_elevated: miryn_media::input::is_process_elevated(),
                            ..Default::default()
                        }
                    };
                    ServiceResponse::InputDiagnostics(diag)
                }),
                ServiceRequest::UnlockRemoteSession => rt.block_on(async {
                    match state.running.lock().await.as_ref() {
                        Some(active) => match active.host.remote_lock_controller().unlock_local() {
                            Ok(()) => ServiceResponse::Ok,
                            Err(err) => ServiceResponse::Error {
                                message: err.to_string(),
                            },
                        },
                        None => ServiceResponse::Error {
                            message: "本机远控服务未运行".into(),
                        },
                    }
                }),
                ServiceRequest::RejectRemoteSession => rt.block_on(async {
                    match state.running.lock().await.as_ref() {
                        Some(active) => {
                            match active.host.remote_lock_controller().reject_session() {
                                Ok(()) => ServiceResponse::Ok,
                                Err(err) => ServiceResponse::Error {
                                    message: err.to_string(),
                                },
                            }
                        }
                        None => ServiceResponse::Error {
                            message: "本机远控服务未运行".into(),
                        },
                    }
                }),
                ServiceRequest::GetPendingApprovals => ServiceResponse::PendingApprovals {
                    requests: state.approvals.pending_list(),
                },
                ServiceRequest::RespondApproval { request_id, accept } => ServiceResponse::Bool {
                    value: state.approvals.respond(&request_id, accept),
                },
                ServiceRequest::SetGuiAttached { attached } => {
                    state.approvals.set_gui_attached(attached);
                    ServiceResponse::Ok
                }
                ServiceRequest::SendSas => match send_sas_local() {
                    Ok(()) => ServiceResponse::Ok,
                    Err(err) => ServiceResponse::Error {
                        message: err.to_string(),
                    },
                },
                ServiceRequest::Shutdown => {
                    shutdown.store(true, Ordering::SeqCst);
                    rt.block_on(state.stop_host());
                    ServiceResponse::Ok
                }
            };
            let _ = write_json_frame(&mut conn.file, &resp);
        }
        Ok(())
    }
}

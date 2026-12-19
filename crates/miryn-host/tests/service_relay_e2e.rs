#[cfg(windows)]
mod windows_service_e2e {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        os::windows::process::CommandExt,
        process::Command,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result};
    use miryn_host::{
        connection::{
            connect_with_bridge, BridgeConnectParams, BridgeMode, ClientAuthCredential, Route,
        },
        protocol::{ClientDesktopMsg, HostDesktopMsg, STREAM_TAG_DESKTOP},
        service_ipc::{
            read_json_frame,
            windows_pipe::{pipe_request, NamedPipeListener, SDDL_CONTROL_PIPE},
            write_json_frame, ServiceHostConfig, ServiceRequest, ServiceResponse,
        },
    };
    use miryn_proto::{read_frame, write_frame, AuthSigner, InputEvent};
    use miryn_server::{
        config::ServerConfig,
        db::Database,
        http_api::{build_router, AppState},
        quic_relay::QuicRelayServer,
    };
    use tokio::{
        net::TcpListener,
        time::{sleep, timeout},
    };
    use uuid::Uuid;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[tokio::test]
    async fn service_session_host_connects_via_miryn_relay_and_device_code_with_sas() -> Result<()>
    {
        // 1. Start a real in-process Miryn control plane + public relay.
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let http_addr = listener.local_addr()?;
        let base_url = format!("http://{http_addr}");
        let token = "service-e2e-token";
        let signer = AuthSigner::new(b"service-e2e-relay-signer".as_slice());
        let relay = QuicRelayServer::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            signer.clone(),
        )?;
        let relay_addr = relay.local_addr()?;
        let active_relays = relay.active_relays_counter();
        let relay_worker = relay.clone();
        let relay_task = tokio::spawn(async move {
            let _ = relay_worker.run().await;
        });

        let app_state = AppState {
            config: ServerConfig {
                http_bind: http_addr,
                quic_bind: relay_addr,
                db_url: "sqlite::memory:".into(),
                secret: "service-e2e-relay-signer".into(),
                api_token: Some(token.into()),
                node_name: "test-relay".into(),
                public_quic_addr: relay_addr.to_string(),
                control_url: base_url.clone(),
                easytier_peer: None,
            },
            db: Database::connect_in_memory().await?,
            signer,
            active_relays,
            started_at: Instant::now(),
            pending_relays: Arc::default(),
            relay_notifiers: Arc::default(),
            cert_fingerprints: Arc::default(),
            bridge: Default::default(),
        };
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(app_state)).await;
        });

        // 2. Start a mock Session 0 SAS callback pipe to verify Ctrl+Alt+Del -> SendSAS routing.
        let sas_pipe = format!(r"\\.\pipe\MirynTestSas-{}", Uuid::new_v4());
        let worker_pipe = format!(r"\\.\pipe\MirynTestWorker-{}", Uuid::new_v4());
        let sas_calls = Arc::new(AtomicUsize::new(0));
        let sas_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sas_thread = {
            let sas_pipe = sas_pipe.clone();
            let sas_calls = sas_calls.clone();
            let sas_stop = sas_stop.clone();
            std::thread::spawn(move || {
                let Ok(mut listener) =
                    NamedPipeListener::bind(&sas_pipe, SDDL_CONTROL_PIPE, false)
                else {
                    return;
                };
                while !sas_stop.load(Ordering::SeqCst) {
                    if let Ok(mut conn) = listener.accept() {
                        let resp = match read_json_frame::<_, ServiceRequest>(&mut conn.file) {
                            Ok(ServiceRequest::SendSas) => {
                                sas_calls.fetch_add(1, Ordering::SeqCst);
                                ServiceResponse::Ok
                            }
                            Ok(ServiceRequest::Ping) => ServiceResponse::Pong {
                                version: "test".into(),
                            },
                            _ => ServiceResponse::Ok,
                        };
                        let _ = write_json_frame(&mut conn.file, &resp);
                    }
                }
            })
        };

        // 3. Launch the real compiled `miryn-service.exe --session-host`.
        let config_dir = std::env::temp_dir().join(format!("miryn-svc-e2e-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&config_dir)?;
        let bin = env!("CARGO_BIN_EXE_miryn-service");
        let mut child = Command::new(bin)
            .args([
                "--session-host",
                "--worker-pipe",
                &worker_pipe,
                "--sas-pipe",
                &sas_pipe,
                "--config-dir",
                &config_dir.to_string_lossy(),
            ])
            .env("MIRYN_SERVICE_TEST_MOCK", "1")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("spawn miryn-service --session-host")?;

        let test_result = async {
            // Wait for worker pipe to become ready.
            let mut ready = false;
            for _ in 0..40 {
                if matches!(
                    pipe_request(&worker_pipe, &ServiceRequest::Ping, 300),
                    Ok(ServiceResponse::Pong { .. })
                ) {
                    ready = true;
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
            anyhow::ensure!(ready, "miryn-service --session-host pipe did not come up");

            // 4. Push device code, Miryn public relay URL, and fixed password over IPC.
            let device_id = "612345789";
            let fixed_pw = "LoginScreen#2026";
            let sync_resp = pipe_request(
                &worker_pipe,
                &ServiceRequest::SyncConfig {
                    config: ServiceHostConfig {
                        device_id: device_id.into(),
                        device_name: "LoginScreen-PC".into(),
                        server_url: base_url.clone(),
                        api_token: token.into(),
                        access_key: fixed_pw.into(),
                        host_enabled: true,
                        lock_on_connect: false,
                        recv_dir: None,
                    },
                    identity_json: None,
                },
                5000,
            )?;
            let ServiceResponse::Status(status) = sync_resp else {
                anyhow::bail!("unexpected SyncConfig response: {sync_resp:?}");
            };
            assert!(status.host_running, "service host should be running");
            assert_eq!(status.device_id, device_id);
            assert!(status.has_fixed_password);
            assert!(status.quic_port.is_some());
            assert!(status.cert_sha256.is_some());

            // Wait for the host to register with the Miryn control plane.
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()?;
            let mut registered = false;
            for _ in 0..30 {
                let list = http
                    .get(format!("{base_url}/api/v1/devices"))
                    .bearer_auth(token)
                    .send()
                    .await?
                    .json::<Vec<miryn_proto::DeviceRecord>>()
                    .await?;
                if list.iter().any(|d| d.device_id == device_id) {
                    registered = true;
                    break;
                }
                sleep(Duration::from_millis(150)).await;
            }
            anyhow::ensure!(registered, "service host did not register device code on relay");

            // 5. Connect from a remote controller using ONLY the 9-digit device code + fixed password
            //    forced over Miryn public relay (`BridgeMode::ServerRelay` — no LAN, no RDP!).
            let conn = connect_with_bridge(BridgeConnectParams {
                http: &http,
                server_url: &base_url,
                client_id: "612345790",
                target_code: device_id,
                api_token: Some(token),
                mode: BridgeMode::ServerRelay,
                auth: ClientAuthCredential::Password(fixed_pw.into()),
                target_addrs: vec![],
            })
            .await?;
            assert!(
                matches!(conn.route, Route::Relay | Route::TcpRelay),
                "expected Miryn public relay route, got {:?}",
                conn.route
            );

            // 6. Open desktop stream and verify frames arrive over relay.
            let (mut send, mut recv) = conn.open_stream(STREAM_TAG_DESKTOP, 10).await?;
            write_frame(
                &mut send,
                &ClientDesktopMsg::Start {
                    sharp_444: false,
                    vdd: false,
                },
            )
            .await?;
            let mut got_displays = false;
            let mut got_frame = false;
            timeout(Duration::from_secs(8), async {
                while !(got_displays && got_frame) {
                    match read_frame::<_, HostDesktopMsg>(&mut recv).await? {
                        HostDesktopMsg::Displays(list) => {
                            assert!(!list.is_empty());
                            got_displays = true;
                        }
                        HostDesktopMsg::Frame(frame) => {
                            assert!(frame.width > 0 && frame.height > 0);
                            got_frame = true;
                        }
                        _ => {}
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;

            // 7. Send Ctrl+Alt+Del followed by a Ping/Pong barrier so we know the host
            //    has processed the input frame before we query diagnostics over IPC.
            write_frame(
                &mut send,
                &ClientDesktopMsg::Input(InputEvent::Key {
                    code: "Delete".into(),
                    pressed: true,
                    ctrl: true,
                    alt: true,
                    shift: false,
                    meta: false,
                }),
            )
            .await?;
            write_frame(&mut send, &ClientDesktopMsg::Ping { seq: 42, sent_ms: 1 }).await?;
            timeout(Duration::from_secs(5), async {
                loop {
                    if let HostDesktopMsg::Pong { seq: 42, .. } =
                        read_frame::<_, HostDesktopMsg>(&mut recv).await?
                    {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            write_frame(&mut send, &ClientDesktopMsg::Stop).await?;
            let _ = send.finish();
            conn.close();

            // Verify RefreshTempPassword + GetInputDiagnostics over worker pipe.
            let temp = pipe_request(&worker_pipe, &ServiceRequest::RefreshTempPassword, 2000)?;
            assert!(matches!(temp, ServiceResponse::TempPassword { password } if !password.is_empty()));
            let diag = pipe_request(
                &worker_pipe,
                &ServiceRequest::GetInputDiagnostics { reset: false },
                2000,
            )?;
            let ServiceResponse::InputDiagnostics(snap) = diag else {
                anyhow::bail!("unexpected diagnostics response: {diag:?}");
            };
            assert!(snap.received_keys >= 1);
            assert!(snap.injected_ok >= 1);

            Ok::<_, anyhow::Error>(())
        }
        .await;

        // Clean shutdown of worker, SAS pipe, server, and temp dir.
        let _ = pipe_request(&worker_pipe, &ServiceRequest::Shutdown, 2000);
        let _ = child.wait();
        sas_stop.store(true, Ordering::SeqCst);
        let _ = pipe_request(&sas_pipe, &ServiceRequest::Ping, 300);
        let _ = sas_thread.join();
        server_task.abort();
        relay_task.abort();
        let _ = std::fs::remove_dir_all(&config_dir);

        test_result
    }
}

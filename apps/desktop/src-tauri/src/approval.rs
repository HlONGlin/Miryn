use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use miryn_host::auth::{ApprovalHandler, IncomingConnectionRequest};
use serde::Serialize;
use tauri::{AppHandle, Emitter};
#[cfg(not(target_os = "android"))]
use tauri::{Manager, UserAttentionType};
use tokio::sync::oneshot;
use uuid::Uuid;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    request_id: String,
    caller_device_id: String,
    caller_name: String,
    route_label: String,
}

struct PendingApproval {
    request: ApprovalRequest,
    answer: oneshot::Sender<bool>,
}

#[derive(Clone, Default)]
pub struct Approvals(Arc<Mutex<HashMap<String, PendingApproval>>>);

impl Approvals {
    pub fn handler(&self, app: AppHandle) -> ApprovalHandler {
        let approvals = self.clone();
        Arc::new(move |request| {
            let app = app.clone();
            let approvals = approvals.clone();
            Box::pin(async move { approvals.ask(app, request).await })
        })
    }

    pub fn pending(&self) -> Vec<ApprovalRequest> {
        self.0
            .lock()
            .unwrap()
            .values()
            .map(|pending| pending.request.clone())
            .collect()
    }

    pub fn respond(&self, id: &str, accept: bool) -> bool {
        self.0
            .lock()
            .unwrap()
            .remove(id)
            .is_some_and(|pending| pending.answer.send(accept).is_ok())
    }

    async fn ask(&self, app: AppHandle, incoming: IncomingConnectionRequest) -> bool {
        let request_id = Uuid::new_v4().to_string();
        let request = ApprovalRequest {
            request_id: request_id.clone(),
            caller_device_id: incoming.caller_device_id,
            caller_name: incoming.caller_name,
            route_label: incoming.route_label,
        };
        let (answer, wait) = oneshot::channel();
        self.0.lock().unwrap().insert(
            request_id.clone(),
            PendingApproval {
                request: request.clone(),
                answer,
            },
        );
        let _pending = PendingRequest {
            approvals: self.clone(),
            app,
            request_id,
        };
        let app = &_pending.app;
        #[cfg(not(target_os = "android"))]
        if let Some(window) = app.get_webview_window("main") {
            if !window.is_visible().unwrap_or(false) {
                let _ = window.show();
            }
            if window.is_minimized().unwrap_or(false) {
                let _ = window.unminimize();
            }
            if !window.is_focused().unwrap_or(false) {
                let _ = window.request_user_attention(Some(UserAttentionType::Critical));
            }
        }
        let _ = app.emit_to("main", "incoming-connection-request", request);
        matches!(
            tokio::time::timeout(APPROVAL_TIMEOUT, wait).await,
            Ok(Ok(true))
        )
    }
}

struct PendingRequest {
    approvals: Approvals,
    app: AppHandle,
    request_id: String,
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.approvals.0.lock().unwrap().remove(&self.request_id);
        let _ = self
            .app
            .emit_to("main", "incoming-connection-resolved", &self.request_id);
    }
}

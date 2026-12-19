use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use miryn_host::auth::{ApprovalHandler, IncomingConnectionRequest};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
#[cfg(not(target_os = "android"))]
use tauri::UserAttentionType;
use tokio::sync::oneshot;
use uuid::Uuid;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub request_id: String,
    pub caller_device_id: String,
    pub caller_name: String,
    pub route_label: String,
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

    pub(crate) fn dismiss_all(&self) {
        self.0.lock().unwrap().clear();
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
        let state = app.state::<crate::state::AppState>();
        let transition = state.lock_transition.lock().await;
        if state.is_locked().await {
            return false;
        }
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
            app: app.clone(),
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
        drop(transition);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lock_cancels_pending_approval() {
        let approvals = Approvals::default();
        let (answer, wait) = oneshot::channel();
        let request = ApprovalRequest {
            request_id: "pending".into(),
            caller_device_id: "peer".into(),
            caller_name: "test".into(),
            route_label: "test".into(),
        };
        approvals.0.lock().unwrap().insert(
            request.request_id.clone(),
            PendingApproval { request, answer },
        );
        approvals.dismiss_all();
        assert!(wait.await.is_err());
        assert!(!approvals.respond("pending", true));
        assert!(approvals.pending().is_empty());
    }
}

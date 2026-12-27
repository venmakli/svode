//! Projecting a viewer never acquires the lifetime of the host process.
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use svode_protocol::{
    RuntimeError,
    routing::{OperationRouting, operations},
};
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalAppTarget {
    pub project_path: String,
    pub space_id: Option<String>,
    pub owner_path: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppViewRefresh {
    Status,
    Reconcile,
    RetryOpening,
}

#[derive(Debug, Clone)]
pub enum Intent {
    Open,
    Refresh(AppViewRefresh),
    Control(Value),
}

pub fn browser_url<'a>(reply: &'a Value, expected: &str) -> Result<&'a str, RuntimeError> {
    if reply["runtimeType"] == "static" {
        return Err(RuntimeError::AddressDenied);
    }
    match reply["status"].as_str() {
        Some("ready") => reply["viewportUrl"].as_str(),
        Some("unavailable") => reply["browserUrl"].as_str(),
        _ => None,
    }
    .filter(|url| *url == expected)
    .ok_or(RuntimeError::AddressDenied)
}

pub fn admit_call(operation: &str, external: bool) -> Result<(), RuntimeError> {
    if operation.starts_with("app_local_view_")
        || (operation == operations::app_process_open_host.name && external)
    {
        return Err(RuntimeError::CapabilityUnavailable);
    }
    Ok(())
}

impl LocalAppTarget {
    pub fn request(&self, intent: Intent) -> (OperationRouting, Map<String, Value>) {
        let mut params = Map::from_iter([
            ("spaceId".into(), json!(self.space_id)),
            ("ownerPath".into(), json!(self.owner_path)),
        ]);
        let route = match intent {
            Intent::Open
            | Intent::Refresh(AppViewRefresh::RetryOpening | AppViewRefresh::Reconcile) => {
                params.insert(
                    "opening".into(),
                    json!(!matches!(
                        intent,
                        Intent::Refresh(AppViewRefresh::Reconcile)
                    )),
                );
                operations::app_local_view_prepare
            }
            Intent::Refresh(AppViewRefresh::Status) => operations::app_local_view_status,
            Intent::Control(action) => {
                params.insert("action".into(), action);
                operations::app_local_view_control
            }
        };

        (route, params)
    }
    pub fn static_source(&self) -> Value {
        json!({"projectPath":self.project_path,"spaceId":self.space_id,"targetPath":self.owner_path,"kind":"static_app","itemId":null})
    }
}

#[derive(Default)]
pub struct Viewer {
    retired: AtomicBool,
    pending: AtomicBool,
}
impl Viewer {
    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
    }
    pub fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
    pub fn refresh(&self, intent: AppViewRefresh) -> AppViewRefresh {
        if matches!(intent, AppViewRefresh::RetryOpening) && !self.pending.load(Ordering::SeqCst) {
            AppViewRefresh::Status
        } else {
            intent
        }
    }
    pub fn observe(&self, reply: &Value, refresh: Option<AppViewRefresh>) {
        if matches!(refresh, Some(AppViewRefresh::Status))
            && reply["reason"] == "process_not_running"
        {
            return;
        }
        self.pending.store(
            matches!(
                reply["reason"].as_str(),
                Some("missing_app_variables" | "unreadable_app_variables")
            ),
            Ordering::SeqCst,
        );
    }
}
pub fn requires_static(reply: &Value) -> bool {
    reply["status"] == "metadata" && reply["runtimeType"] == "static"
}
pub fn static_error(reply: &mut Value, evidence: &Value, scope: &str) {
    let reason = if evidence["kind"] == "static_public_root_unavailable" {
        "static_public_root_unavailable"
    } else {
        "static_entry_unavailable"
    };
    if evidence["kind"] == "path_unresolved" {
        *reply = json!({"status":"invalid","ownerDirectory":scope,
                            "diagnostics":[{"code":"path_escape","path":"runtime.publicRoot","message":"static source escapes its owner"}]});
    } else {
        reply["status"] = json!("unavailable");
        reply["reason"] = json!(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_status_poll_is_never_an_open_or_a_stop() {
        let viewer = Viewer::default();
        let target = LocalAppTarget {
            project_path: "copy".into(),
            space_id: None,
            owner_path: "web".into(),
        };
        let retry = || {
            target.request(Intent::Refresh(
                viewer.refresh(AppViewRefresh::RetryOpening),
            ))
        };
        assert_eq!(retry().0.name, "app_local_view_status");
        viewer.observe(&json!({"reason":"missing_app_variables"}), None);
        viewer.observe(
            &json!({"reason":"process_not_running"}),
            Some(AppViewRefresh::Status),
        );
        assert_eq!(retry().1["opening"], true);
        assert_eq!(
            target.request(Intent::Refresh(AppViewRefresh::Reconcile)).1["opening"],
            false
        );
        viewer.observe(&json!({"status":"ready"}), None);
        assert_eq!(retry().0.name, "app_local_view_status");
        viewer.retire();
        assert!(viewer.retired());
        assert!(admit_call("app_process_open_host", true).is_err());
    }
}

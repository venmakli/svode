//! Typed renderer boundary for machine Git authentication. The generic
//! runtime call cannot invoke the secret-bearing host methods.
use serde::Deserialize;
use serde_json::{Value, json};
use svode_runtime::Request;

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum GitCredentialRequest {
    #[serde(rename = "prepare_git_credentials")]
    Prepare { target: Target },
    #[serde(rename = "save_git_credentials")]
    Save {
        target: Target,
        plan_id: String,
        username: String,
        password: String,
    },
    #[serde(rename = "check_git_credentials")]
    Check { target: Target, plan_id: String },
}
#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum Target {
    Repository {
        space_path: String,
        remote_url: String,
    },
    RootClone {
        target_path: String,
        remote_url: String,
    },
    ChildClone {
        project_path: String,
        target_path: String,
        git_type: String,
        remote_url: String,
    },
}
impl Target {
    fn call(self, action: &str) -> (String, Value) {
        let (suffix, params) = match self {
            Self::Repository {
                space_path,
                remote_url,
            } => (
                "repository",
                json!({"spacePath":space_path,"remoteUrl":remote_url}),
            ),
            Self::RootClone {
                target_path,
                remote_url,
            } => (
                "clone",
                json!({"targetPath":target_path,"remoteUrl":remote_url}),
            ),
            Self::ChildClone {
                project_path,
                target_path,
                git_type,
                remote_url,
            } => (
                "child",
                json!({"projectPath":project_path,"targetPath":target_path,"gitType":git_type,"remoteUrl":remote_url}),
            ),
        };
        (format!("git_credential_{action}_{suffix}"), params)
    }
}
impl std::fmt::Debug for GitCredentialRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitCredentialRequest(redacted)")
    }
}
impl GitCredentialRequest {
    pub(crate) fn into_runtime(self) -> Request {
        let (operation, params) = match self {
            Self::Prepare { target } => target.call("plan"),
            Self::Save {
                target,
                plan_id,
                username,
                password,
            } => {
                let (operation, mut params) = target.call("save");
                params["planId"] = json!(plan_id);
                params["username"] = json!(username);
                params["password"] = json!(password);
                (operation, params)
            }
            Self::Check { target, plan_id } => {
                let (operation, mut params) = target.call("check");
                params["planId"] = json!(plan_id);
                (operation, params)
            }
        };
        Request::Call { operation, params }
    }
}

#[cfg(test)]
mod tests {
    use super::super::window_connection::DesktopRequest;
    use super::*;

    #[test]
    fn credential_wire_is_typed_and_logs_neither_username_nor_token() {
        let request: DesktopRequest = serde_json::from_value(json!({
            "type":"save_git_credentials",
            "target":{"kind":"repository","spacePath":"svode-remote:fixture","remoteUrl":"https://fixture.invalid/repo.git"},
            "planId":"fixture-plan",
            "username":"synthetic-user",
            "password":"synthetic-token"
        })).unwrap();
        let DesktopRequest::GitCredentials(request) = request else {
            panic!("not the typed credential route")
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("synthetic-user") && !debug.contains("synthetic-token"));
        let Request::Call { operation, params } = request.into_runtime() else {
            panic!("wrong host operation")
        };
        assert_eq!(operation, "git_credential_save_repository");
        assert_eq!(params["spacePath"], "svode-remote:fixture");
        assert_eq!(params["planId"], "fixture-plan");
    }
}

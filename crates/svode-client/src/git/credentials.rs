//! Typed renderer boundary for machine Git authentication. The generic
//! runtime call cannot invoke the secret-bearing host methods.
use serde::Deserialize;
use serde_json::{Map, Value};
use svode_protocol::routing::operations;

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GitCredentialRequest {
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
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Target {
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
    fn parameters(self) -> Map<String, Value> {
        match self {
            Self::Repository {
                space_path,
                remote_url,
            } => Map::from_iter([
                ("spacePath".into(), Value::String(space_path)),
                ("remoteUrl".into(), Value::String(remote_url)),
            ]),
            Self::RootClone {
                target_path,
                remote_url,
            } => Map::from_iter([
                ("targetPath".into(), Value::String(target_path)),
                ("remoteUrl".into(), Value::String(remote_url)),
            ]),
            Self::ChildClone {
                project_path,
                target_path,
                git_type,
                remote_url,
            } => Map::from_iter([
                ("projectPath".into(), Value::String(project_path)),
                ("targetPath".into(), Value::String(target_path)),
                ("gitType".into(), Value::String(git_type)),
                ("remoteUrl".into(), Value::String(remote_url)),
            ]),
        }
    }
}

impl std::fmt::Debug for GitCredentialRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitCredentialRequest(redacted)")
    }
}
impl GitCredentialRequest {
    pub fn into_call(self) -> (&'static str, Map<String, Value>) {
        use Target::*;
        match self {
            Self::Prepare { target } => {
                let route = match target {
                    Repository { .. } => operations::git_credential_plan_repository,
                    RootClone { .. } => operations::git_credential_plan_clone,
                    ChildClone { .. } => operations::git_credential_plan_child,
                };
                (route.name, target.parameters())
            }
            Self::Save {
                target,
                plan_id,
                username,
                password,
            } => {
                let route = match target {
                    Repository { .. } => operations::git_credential_save_repository,
                    RootClone { .. } => operations::git_credential_save_clone,
                    ChildClone { .. } => operations::git_credential_save_child,
                };
                let mut params = target.parameters();
                params.insert("planId".into(), Value::String(plan_id));
                params.insert("username".into(), Value::String(username));
                params.insert("password".into(), Value::String(password));
                (route.name, params)
            }
            Self::Check { target, plan_id } => {
                let route = match target {
                    Repository { .. } => operations::git_credential_check_repository,
                    RootClone { .. } => operations::git_credential_check_clone,
                    ChildClone { .. } => operations::git_credential_check_child,
                };
                let mut params = target.parameters();
                params.insert("planId".into(), Value::String(plan_id));
                (route.name, params)
            }
        }
    }
}

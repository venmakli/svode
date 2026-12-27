//! A degraded selection never becomes a project session. It can only
//! expose an existing root error and a separately verified repair opening.
use serde_json::Value;
use svode_protocol::{
    Capability, RuntimeError,
    routing::{TargetAddress, names},
};
use uuid::Uuid;

/// Nothing beneath an unreadable root has an issued Space identity.
pub fn exposes_root_error(
    capability: Capability,
    target: &TargetAddress,
    is_root: impl Fn(&str) -> bool,
) -> bool {
    matches!(
        capability,
        Capability::Pages
            | Capability::Collections
            | Capability::Spaces
            | Capability::Index
            | Capability::ProjectDetails
            | Capability::RoutineDefinitions
    ) && match target {
        TargetAddress::Project(project) => is_root(project),
        TargetAddress::Space { space, project } | TargetAddress::SpaceConfig { space, project } => {
            is_root(space) && project.as_deref().is_none_or(is_root)
        }
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Status,
    ConflictKinds,
    Read,
    Resolve,
}

impl Action {
    pub fn operation(self) -> &'static str {
        match self {
            Self::Resolve => names::LOCAL_CONFIG_REPAIR_RESOLVE,
            _ => names::LOCAL_CONFIG_REPAIR_READ,
        }
    }

    pub fn retired(self) -> RuntimeError {
        match self {
            Self::Resolve => RuntimeError::OperationOutcomeUnknown,
            _ => RuntimeError::AddressDenied,
        }
    }
}

/// Only the six actions in the degraded Changes sheet can be translated.
/// The adapter supplies the selected registration and the host's config name.
/// No general Git command, native path request or other file is admitted.
pub fn request(
    operation: &str,
    params: &Value,
    selected: &str,
    config: &str,
) -> Result<Value, RuntimeError> {
    use serde_json::json;
    if params["spacePath"] != selected {
        return Err(RuntimeError::AddressDenied);
    }
    let file = params["path"] == config;
    let scope = &params["scope"];
    let file_scope = scope["kind"] == "file" && scope["path"] == config;
    Ok(match operation {
        "git_status" => json!({"kind":"status"}),
        "git_conflict_kinds" => json!({"kind":"conflict_kinds"}),
        "git_conflict_file" if file => json!({"kind":"conflict_file"}),
        "git_working_tree_item" if file && file_scope => {
            json!({"kind":"working_item","generation": params["generation"]})
        }
        "git_inspection_stats" if file_scope && params["paths"] == json!([config]) => {
            json!({"kind":"inspection_stats","generation":params["generation"]})
        }
        "git_resolve_conflict_file" if file => {
            json!({"kind":"resolve","resolution":params["resolution"]})
        }
        _ => return Err(RuntimeError::AddressDenied),
    })
}

pub struct Repair {
    token: Uuid,
    epoch: u64,
    resolved: Option<Value>,
}

impl Repair {
    pub fn open(token: Uuid, epoch: u64, status: &Value) -> Result<Self, RuntimeError> {
        if status["hasConflicts"] != true {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(Self {
            token,
            epoch,
            resolved: None,
        })
    }

    pub fn owns(&self, token: Uuid) -> bool {
        self.token == token
    }

    pub fn admits(&self, epoch: u64, token: Option<Uuid>) -> bool {
        self.epoch == epoch && token.is_none_or(|token| self.owns(token))
    }

    /// The one-file readback is terminal. Showing it cannot re-acquire
    /// access to the repository or to a later conflict at this path.
    pub fn readback(&self, action: Action) -> Result<Option<Value>, RuntimeError> {
        match (&self.resolved, action) {
            (None, _) => Ok(None),
            (Some(status), Action::Status) => Ok(Some(status.clone())),
            (Some(_), Action::ConflictKinds) => Ok(Some(Value::Array(Vec::new()))),
            (Some(_), _) => Err(RuntimeError::AddressDenied),
        }
    }

    pub fn finish(&mut self, action: Action, result: &mut Value) {
        if action == Action::Resolve
            && let Value::Object(fields) = result
            && let Some(status) = fields.remove("repairStatus")
        {
            self.resolved = Some(status);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_config_and_file_scope_are_required_even_with_a_lease() {
        let config = ".svode/config.json";
        let mut input = json!({"spacePath":"/project", "path":config, "scope":{"kind":"file","path":config}, "paths":[config], "generation":"new", "resolution":{"version":"original"}});
        let route = |name, params: &Value| request(name, params, "/project", config);
        assert_eq!(
            route("git_resolve_conflict_file", &input).unwrap()["resolution"]["version"],
            "original"
        );
        assert_eq!(
            route("git_working_tree_item", &input).unwrap()["generation"],
            "new"
        );
        assert_eq!(
            route("git_inspection_stats", &input).unwrap()["generation"],
            "new"
        );
        for name in [
            "git_commit_file",
            "git_merge_abort",
            "local_config_repair_resolve",
            "native_path",
            "write_page_body",
        ] {
            assert!(route(name, &input).is_err());
        }
        input["paths"] = json!([config, "other"]);
        assert!(route("git_inspection_stats", &input).is_err());
        input["paths"] = json!([config]);
        input["scope"]["kind"] = json!("repository");
        assert!(route("git_inspection_stats", &input).is_err());
        assert!(route("git_working_tree_item", &input).is_err());
        input["path"] = json!("other");
        assert!(route("git_conflict_file", &input).is_err());
        assert!(route("git_resolve_conflict_file", &input).is_err());
        input["spacePath"] = json!("/other");
        assert!(route("git_status", &input).is_err());
    }

    #[test]
    fn exact_repair_loses_write_authority_after_resolution() {
        let token = Uuid::nil();
        let status = json!({"hasConflicts":false});
        assert!(Repair::open(token, 1, &status).is_err());
        let mut repair = Repair::open(token, 1, &json!({"hasConflicts":true})).unwrap();
        assert!(!repair.admits(2, Some(token)));
        assert!(!repair.admits(1, Some(Uuid::from_u128(1))));
        assert!(repair.admits(1, Some(token)));
        assert!(repair.readback(Action::Resolve).unwrap().is_none());
        let mut result = json!({"repairStatus": status, "result": "resolved"});
        repair.finish(Action::Resolve, &mut result);
        assert_eq!(result, json!({"result":"resolved"}));
        assert_eq!(repair.readback(Action::Status).unwrap(), Some(status));
        assert_eq!(
            repair.readback(Action::ConflictKinds).unwrap(),
            Some(json!([]))
        );
        for action in [Action::Resolve, Action::Read] {
            assert!(matches!(
                repair.readback(action),
                Err(RuntimeError::AddressDenied)
            ));
        }
        assert!(matches!(
            Action::Resolve.retired(),
            RuntimeError::OperationOutcomeUnknown
        ));
    }
}

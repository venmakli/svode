//! Desktop's opaque string keys for project and Space addresses.

use serde_json::Value;
use svode_runtime::Address;
use svode_runtime::identity::ProjectAddress;

const PREFIX: &str = "svode-remote:";

pub(crate) fn is_remote_key(value: &str) -> bool {
    value.starts_with(PREFIX)
}

pub(crate) fn project_key(address: &ProjectAddress) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::json!([address.machine_id, address.project_id])
    )
}

pub(super) fn space_key(address: &ProjectAddress, space_id: &str) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::json!([address.machine_id, address.project_id, space_id])
    )
}

pub(super) fn related_key(address: &ProjectAddress, kind: &str, id: &str) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::json!([address.machine_id, address.project_id, kind, id])
    )
}

/// A machine-qualified session reference may be kept as inert navigation
/// metadata by another copy. It is not a runtime/session operation address.
pub(super) fn navigation_session_ref(
    key: &str,
    kind: &str,
) -> Option<(ProjectAddress, uuid::Uuid)> {
    let parts: (uuid::Uuid, String, String, String) =
        serde_json::from_str(key.strip_prefix(PREFIX)?).ok()?;
    let participant = parts.2.strip_prefix(&format!("{kind}:"))?.parse().ok()?;
    if parts.1.is_empty() || parts.3.is_empty() || is_remote_key(&parts.3) {
        return None;
    }
    Some((
        ProjectAddress {
            machine_id: parts.0,
            project_id: parts.1,
        },
        participant,
    ))
}

pub(super) fn un_related_key(
    address: &ProjectAddress,
    kind: &str,
    key: &str,
) -> Result<String, svode_runtime::RuntimeError> {
    let value: Value = serde_json::from_str(
        key.strip_prefix(PREFIX)
            .ok_or(svode_runtime::RuntimeError::AddressDenied)?,
    )
    .map_err(|_| svode_runtime::RuntimeError::AddressDenied)?;
    let parts = value
        .as_array()
        .filter(|parts| parts.len() == 4)
        .ok_or(svode_runtime::RuntimeError::AddressDenied)?;
    if parts[0] != serde_json::json!(address.machine_id)
        || parts[1] != address.project_id
        || parts[2] != kind
    {
        return Err(svode_runtime::RuntimeError::AddressDenied);
    }
    parts[3]
        .as_str()
        .map(str::to_owned)
        .ok_or(svode_runtime::RuntimeError::AddressDenied)
}

pub(super) fn is_remote_address(address: &Address<'_>) -> bool {
    match address {
        Address::Project(path) => is_remote_key(path),
        Address::Space { space, project } | Address::SpaceConfig { space, project } => {
            is_remote_key(space) || project.is_some_and(is_remote_key)
        }
        Address::SpaceSet(paths) => paths.iter().any(|path| is_remote_key(path)),
        Address::ReleaseSpace(space) => space.is_some_and(is_remote_key),
        Address::AgentWorkdir(path) => path.to_str().is_some_and(is_remote_key),
        Address::DocumentPair { source, target } => is_remote_key(source) || is_remote_key(target),
        Address::Host => false,
    }
}

pub(crate) fn has_remote_path_argument(value: &Value) -> bool {
    fn contains_key(value: &Value) -> bool {
        match value {
            Value::String(value) => is_remote_key(value),
            Value::Array(values) => values.iter().any(contains_key),
            _ => false,
        }
    }

    match value {
        Value::Object(args) => args.iter().any(|(name, value)| {
            let name = name.to_ascii_lowercase();
            ((name.contains("path")
                || matches!(
                    name.as_str(),
                    "cwd" | "space" | "id" | "projectid" | "itemid" | "sessionid" | "sessionids"
                ))
                && contains_key(value))
                || has_remote_path_argument(value)
        }),
        Value::Array(values) => values.iter().any(has_remote_path_argument),
        _ => false,
    }
}

pub(crate) fn reject_native_call(command: &str, args: &Value) -> bool {
    // The first resolves addresses in the runtime registry. The second merely
    // forwards an action to an already bound window.
    !matches!(
        command,
        "runtime_request" | "send_project_window_request" | "open_project_window"
    ) && has_remote_path_argument(args)
}

#[cfg(test)]
#[test]
fn remote_paths_are_denied_for_native_disk_commands_but_not_window_forwarding() {
    let key = r#"svode-remote:["machine","project"]"#;
    assert!(reject_native_call(
        "path_exists",
        &serde_json::json!({"path": key})
    ));
    assert!(!reject_native_call(
        "open_project_window",
        &serde_json::json!({"projectId": key})
    ));
    assert!(!reject_native_call(
        "path_exists",
        &serde_json::json!({"path": "/local"})
    ));
    assert!(!reject_native_call(
        "send_project_window_request",
        &serde_json::json!({"projectId": key})
    ));
}

#[cfg(test)]
#[test]
fn context_skill_and_actor_review_keys_cannot_cross_copies_or_native_disk_boundary() {
    let one = ProjectAddress {
        machine_id: uuid::Uuid::new_v4(),
        project_id: "same".into(),
    };
    let two = ProjectAddress {
        machine_id: uuid::Uuid::new_v4(),
        project_id: "same".into(),
    };
    let skill = related_key(&one, "context-item", "same-skill");
    assert_eq!(
        un_related_key(&one, "context-item", &skill).unwrap(),
        "same-skill"
    );
    assert!(un_related_key(&two, "context-item", &skill).is_err());
    assert!(un_related_key(&one, "repository", &skill).is_err());
    assert!(reject_native_call(
        "media_create_local_source",
        &serde_json::json!({"path":skill})
    ));
    assert!(!reject_native_call(
        "runtime_request",
        &serde_json::json!({"itemId":skill,"path":"Guide.md"})
    ));
}

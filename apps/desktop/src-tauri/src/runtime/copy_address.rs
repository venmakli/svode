//! Desktop's opaque string keys for project and Space addresses.

use serde_json::Value;
use svode_runtime::Address;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use svode_runtime::identity::ProjectAddress;

const PREFIX: &str = "svode-remote:";

pub(crate) fn is_remote_key(value: &str) -> bool {
    value.starts_with(PREFIX)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn project_key(address: &ProjectAddress) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::json!([address.machine_id, address.project_id])
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn space_key(address: &ProjectAddress, space_id: &str) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::json!([address.machine_id, address.project_id, space_id])
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn related_key(address: &ProjectAddress, kind: &str, id: &str) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::json!([address.machine_id, address.project_id, kind, id])
    )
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
                || matches!(name.as_str(), "cwd" | "space" | "id" | "projectid"))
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
    !matches!(command, "runtime_request" | "send_project_window_request")
        && has_remote_path_argument(args)
}

#[cfg(test)]
#[test]
fn remote_paths_are_denied_for_native_disk_commands_but_not_window_forwarding() {
    let key = r#"svode-remote:["machine","project"]"#;
    assert!(reject_native_call(
        "path_exists",
        &serde_json::json!({"path": key})
    ));
    assert!(reject_native_call(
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

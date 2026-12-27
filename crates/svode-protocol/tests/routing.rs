use serde_json::json;
use svode_protocol::{
    Capability, Projection, RuntimeError,
    routing::{Kind, TargetAddress as A, interface_operation, operations},
};

#[test]
fn nested_targets_are_optional_but_present_owners_require_a_project() {
    let list = operations::get_app_variables;
    assert_eq!(list.address(&json!({"scope": null})).unwrap(), A::Host);
    assert_eq!(
        list.address(&json!({
            "context": {"projectPath": "context"},
            "scope": {"projectPath": "scope"}
        }))
        .unwrap(),
        A::Project("context".into())
    );
    assert_eq!(
        list.address(&json!({"scope": {"projectPath": "scope"}}))
            .unwrap(),
        A::Project("scope".into())
    );
    assert!(list.address(&json!({"context": {}})).is_err());
    let write = operations::upsert_app_variable;
    assert!(write.address(&json!({})).is_err());
    assert_eq!(
        write.address(&json!({"input": {"scope": null}})).unwrap(),
        A::Host
    );
    assert_eq!(
        write
            .address(&json!({"input": {"scope": {"projectPath": "root"}}}))
            .unwrap(),
        A::Project("root".into())
    );
    assert!(write.address(&json!({"input": {"scope": 42}})).is_err());
    assert!(
        operations::set_app_variable_binding
            .address(&json!({"input": {}}))
            .is_err()
    );
}

#[test]
fn opaque_targets_preserve_parameter_selection_and_stream_mode() {
    let agent = operations::agent_actors_get;
    for (standalone, project) in [(true, None), (false, Some("root".into()))] {
        assert_eq!(
            agent
                .address(&json!({
                    "spacePath": "child", "projectPath": "root", "standalone": standalone,
                }))
                .unwrap(),
            A::SpaceConfig {
                space: "child".into(),
                project
            }
        );
    }
    assert!(operations::terminal_subscribe.channel_stream);
    assert!(!operations::terminal_write.channel_stream);
    assert_eq!(
        operations::mcp_get_status.address(&json!({})).unwrap(),
        A::Host
    );
    assert_eq!(operations::mcp_get_status.kind, Kind::Change);
    assert_eq!(
        operations::make_relative_link.relative_fields,
        ["sourceDocPath", "targetDocPath"]
    );
}

#[test]
fn an_interface_name_grants_neither_a_projection_nor_a_capability() {
    use Capability::*;
    assert!(matches!(
        interface_operation(Projection::Agent, "read_page", |_| true),
        Err(RuntimeError::ProjectionDenied)
    ));
    assert!(matches!(
        interface_operation(Projection::Interface, "read_page", |_| false),
        Err(RuntimeError::CapabilityUnavailable)
    ));
    for capability in [ProjectCatalogue, ProjectSelection] {
        for name in ["list_host_projects", "read_host_project_snapshot"] {
            let route =
                interface_operation(Projection::Interface, name, |cap| cap == capability).unwrap();
            assert_eq!(route.capability, capability);
            assert_eq!(route.kind, Kind::Read);
        }
    }
    assert!(
        interface_operation(Projection::Interface, "select_host_project", |cap| cap
            == ProjectCatalogue)
        .is_err()
    );
}

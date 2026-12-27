use svode_protocol::{
    ActiveProjectContext, AgentHelloContext, Capability, ClientClass, ClientHello, ClientMessage,
    SUPPORTED_GENERATIONS, ServerHello, ShortTopologyContext,
};
use uuid::Uuid;

#[test]
fn catalogue_welcome_keeps_known_capabilities_and_skips_unknown_names() {
    let id = Uuid::new_v4();
    let hello: ServerHello = serde_json::from_value(serde_json::json!({
        "generation": 1,
        "machine": { "id": id, "name": "fixture" },
        "instanceId": id,
        "build": "test",
        "capabilities": ["pages", "future_capability", "project_catalogue"],
        "projection": "interface",
        "caller": {"participantId": id, "deviceId": id}
    }))
    .unwrap();
    assert_eq!(
        hello.capabilities,
        [Capability::Pages, Capability::ProjectCatalogue]
    );
}

#[test]
fn private_agent_handshake_keeps_the_frozen_target_and_redacts_diagnostics() {
    let secret = Uuid::new_v4().to_string();
    let message = ClientMessage::AgentHello {
        hello: ClientHello {
            client_class: ClientClass::AgentBridge,
            generations: SUPPORTED_GENERATIONS,
            build: "fixture".into(),
        },
        context: AgentHelloContext {
            managed_token: Some(secret.clone()),
            project_path: Some("project".into()),
            caller_cwd: Some("cwd".into()),
            short_topology: Some(ShortTopologyContext {
                session: true,
                target: Some(ActiveProjectContext {
                    project_path: "selected".into(),
                    active_space_id: Some("space".into()),
                    active_space_path: "selected/space".into(),
                }),
            }),
        },
    };
    let encoded = serde_json::to_value(message).unwrap();
    assert_eq!(
        encoded["context"],
        serde_json::json!({
            "managedToken": secret, "projectPath": "project", "callerCwd": "cwd",
            "shortTopology": {"session": true, "target": {
                "projectPath": "selected", "activeSpaceId": "space", "activeSpacePath": "selected/space"
            }}
        })
    );
    let decoded: ClientMessage = serde_json::from_value(encoded.clone()).unwrap();
    assert!(!format!("{decoded:?}").contains(&secret));
    assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
}

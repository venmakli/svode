//! Desktop effects around the shared preparation host.

pub mod commands;

use svode_agents::host::AgentSetupHost;
use svode_runtime::signals::{DeviceAgentSignal, Signal};
use tauri::{AppHandle, Manager};

use crate::runtime::RuntimeSignals;

pub(crate) fn publish_enabled_changes(app: AppHandle, host: &AgentSetupHost) {
    host.on_enabled_changed(move || {
        app.state::<RuntimeSignals>()
            .publish(&Signal::DeviceAgents(DeviceAgentSignal::EnabledChanged(())));
    });
}

/// Agent setup of live tests in `root`: the pinned adapters of every agent
/// installed from npm and every agent enabled.
#[cfg(test)]
pub(crate) async fn live_setup_with_pinned_adapters(root: &std::path::Path) -> AgentSetupHost {
    use svode_agents::adapters::adapter_pin;
    use svode_core::agent_adapters::AgentAdapterKind;

    let setup = AgentSetupHost::new(&root.join("data"), root.join("config"));
    for agent in AgentAdapterKind::ALL
        .into_iter()
        .filter(|agent| adapter_pin(*agent).is_some())
    {
        let started = std::time::Instant::now();
        setup.enable(agent).await.unwrap();
        println!("{agent:?}: adapter installed in {:?}", started.elapsed());
    }
    setup
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use svode_agents::adapters::LaunchUnavailable;
    use svode_agents::custom::CustomAgentDefinition;
    use svode_agents::registry::AdapterRuntimeRegistry;
    use svode_agents::{AgentCheck, AgentRuntime};
    use svode_core::agent_adapters::AgentAdapterKind;

    use super::*;

    /// Live acceptance of the explicit check with the user's CLIs: installs
    /// the pinned adapters into a temporary app data directory, then checks
    /// each agent through the Desktop planner (login shell environment and
    /// PATH) and shows that no adapter process is left.
    #[tokio::test]
    #[ignore = "live: downloads the pinned adapters from npm and starts the user's described agents"]
    async fn live_check_starts_initializes_and_closes_the_users_agents() {
        use std::time::Instant;

        use svode_agents::host::sessions::AgentSessionHost;

        let dir = tempfile::tempdir().unwrap();
        let setup = live_setup_with_pinned_adapters(dir.path()).await;
        let runtime = AgentRuntime::default();
        let connections = AgentSessionHost::new(
            runtime.clone(),
            setup.clone(),
            tokio::runtime::Handle::current(),
        );
        let described = AgentAdapterKind::ALL
            .into_iter()
            .filter(|agent| AdapterRuntimeRegistry.acp_entrypoint(*agent).is_some());
        for agent in described {
            let started = Instant::now();
            let check = connections.check(agent.as_str()).await;
            println!("{agent:?}: {check:?} in {:?}", started.elapsed());
            assert!(matches!(check, AgentCheck::Ready { .. }), "{check:?}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let left = std::process::Command::new("pgrep")
            .args(["-f", &dir.path().to_string_lossy()])
            .output()
            .unwrap();
        assert!(
            left.stdout.is_empty(),
            "adapter processes left: {}",
            String::from_utf8_lossy(&left.stdout)
        );
    }

    /// Live acceptance of slice 3.4 with the user's `hermes acp` as a custom
    /// agent: added, checked through the Desktop planner (login shell
    /// environment and PATH), its declaration and restriction read, its list
    /// offered to an open collection, then removed. No session is created.
    #[tokio::test]
    #[ignore = "live: starts the user's hermes acp"]
    async fn live_hermes_acp_as_a_custom_agent() {
        use std::time::Instant;

        use svode_agents::host::sessions::AgentSessionHost;

        let dir = tempfile::tempdir().unwrap();
        let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
        let draft = CustomAgentDefinition {
            name: "Hermes ACP".into(),
            command: "hermes".into(),
            args: vec!["acp".into()],
            env: BTreeMap::new(),
        };
        let runtime = AgentRuntime::default();
        let connections = AgentSessionHost::new(
            runtime.clone(),
            setup.clone(),
            tokio::runtime::Handle::current(),
        );

        let started = Instant::now();
        let draft_check = connections.check_draft(draft.clone()).await;
        println!("draft check: {draft_check:?} in {:?}", started.elapsed());
        assert!(matches!(draft_check, AgentCheck::Ready { .. }));

        let (agent, _) = setup.add_custom_agent(draft, false).unwrap();
        let id = agent.id.agent_id().as_str().to_string();
        assert_eq!(id, "custom-hermes-acp");
        let started = Instant::now();
        let check = connections.check(&id).await;
        println!("check: {check:?} in {:?}", started.elapsed());
        let AgentCheck::Ready { agent: info } = check else {
            panic!("hermes acp starts");
        };
        let facts = setup
            .custom_setup(&agent, runtime.declared(&id))
            .await
            .unwrap();
        println!(
            "setup: executable {:?}, restriction {:?}, declared {:?}",
            facts.executable_path, facts.restriction, facts.declared
        );
        assert!(facts.executable_path.is_some());
        assert_eq!(facts.declared, Some(info));

        connections.hold_catalog(connections.open_client()).unwrap();
        assert_eq!(
            connections.held_catalog_agents(),
            ["codex", "claude-code", id.as_str()]
        );
        assert!(connections.raise_catalog_agent(&id).await.unwrap());
        let listing = runtime.catalog_connections();
        let connection = listing.iter().find(|c| c.agent == id).unwrap().connection;
        let list = runtime.list_sessions(connection).await.unwrap();
        println!("session/list: {} sessions", list.sessions.len());

        setup.remove_custom_agent(&agent.id).unwrap();
        connections.forget_agent(&id);
        assert!(setup.custom_agents().is_empty());
        assert_eq!(
            connections.check(&id).await,
            AgentCheck::Unavailable {
                reason: LaunchUnavailable::NotSupported
            }
        );
        runtime.shutdown().await;
    }

    /// A `/bin/sh` ACP agent that declares a list unless `$SVODE_LIST` is
    /// `none`, as a custom agent's definition.
    #[cfg(unix)]
    fn scripted_definition(name: &str, list: &str) -> CustomAgentDefinition {
        const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) caps='{"sessionCapabilities":{"list":{}}}'; [ "$SVODE_LIST" = none ] && caps='{}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":%s,"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id" "$caps";;
  esac
done"#;
        CustomAgentDefinition {
            name: name.into(),
            command: "/bin/sh".into(),
            args: vec!["-c".into(), SCRIPT.into()],
            env: BTreeMap::from([("SVODE_LIST".into(), list.into())]),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn desktop_and_windowless_host_resolve_and_check_the_same_saved_agent() {
        use svode_agents::host::sessions::{AgentSessionHost, LaunchPlanner};

        let dir = tempfile::tempdir().unwrap();
        let desktop_setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
        let (agent, _) = desktop_setup
            .add_custom_agent(scripted_definition("Fixture", "ok"), false)
            .unwrap();
        let id = agent.id.agent_id().as_str();
        let windowless_setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
        let windowless_plan = windowless_setup.plan(id).await.unwrap();
        assert_eq!(windowless_plan.program, std::path::Path::new("/bin/sh"));
        assert_eq!(
            LaunchPlanner::plan(&desktop_setup, id).await,
            Ok(windowless_plan.clone())
        );

        let windowless = AgentRuntime::default();
        let check = windowless.check(windowless_plan).await;
        assert!(matches!(check, AgentCheck::Ready { .. }));
        windowless.shutdown().await;

        let desktop = AgentRuntime::default();
        let connections = AgentSessionHost::new(
            desktop.clone(),
            desktop_setup,
            tokio::runtime::Handle::current(),
        );
        assert_eq!(connections.check(id).await, check);
        desktop.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn what_a_custom_agent_declared_outlives_a_restart_without_starting_it() {
        use svode_agents::host::sessions::AgentSessionHost;

        let dir = tempfile::tempdir().unwrap();
        let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
        let (agent, unknown) = setup
            .add_custom_agent(scripted_definition("Plain", "none"), false)
            .unwrap();
        assert_eq!(unknown, None, "added without a check");
        let id = agent.id.agent_id().as_str().to_string();
        let runtime = AgentRuntime::default();
        let connections = AgentSessionHost::new(
            runtime.clone(),
            setup.clone(),
            tokio::runtime::Handle::current(),
        );

        // A draft check of another definition is no saved agent's.
        let AgentCheck::Ready { agent: lister } = connections
            .check_draft(scripted_definition("Plain", "ok"))
            .await
        else {
            panic!("the draft starts");
        };
        assert!(lister.capabilities.list_sessions);
        assert_eq!(runtime.declared(&id), None);
        assert!(setup.declarations().is_empty());

        // The first connection of the agent, such as a new session draft,
        // keeps what it declared.
        let client = connections.open_client();
        let draft = connections.hold_draft(client, &id, dir.path()).await;
        let AgentCheck::Ready { agent: plain } = draft.check else {
            panic!("the agent starts: {:?}", draft.check);
        };
        assert!(!plain.capabilities.list_sessions);
        assert_eq!(setup.declarations(), [(id.clone(), plain.clone())]);
        connections.release_draft(client, draft.hold.unwrap());
        runtime.shutdown().await;

        // After a restart the row and the catalogue know it before the
        // agent starts: an open collection does not start it.
        let runtime = AgentRuntime::default();
        let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
        let connections = AgentSessionHost::new(
            runtime.clone(),
            setup.clone(),
            tokio::runtime::Handle::current(),
        );
        assert_eq!(runtime.declared(&id), Some(plain.clone()));
        connections.hold_catalog(connections.open_client()).unwrap();
        assert!(!connections.held_catalog_agents().contains(&id));

        // The user's check keeps a changed declaration.
        let edited = scripted_definition("Plain", "ok");
        setup
            .update_custom_agent(agent.id.clone(), edited, false)
            .unwrap();
        runtime.restore_declared(&id, None);
        assert!(matches!(
            connections.check(&id).await,
            AgentCheck::Ready { .. }
        ));
        assert_eq!(
            setup
                .declarations()
                .into_iter()
                .map(|(_, info)| info.capabilities.list_sessions)
                .collect::<Vec<_>>(),
            [true]
        );
        runtime.shutdown().await;
    }
}

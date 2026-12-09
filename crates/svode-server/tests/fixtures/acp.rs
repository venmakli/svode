use std::path::Path;

use svode_agents::custom::CustomAgentDefinition;
use svode_agents::host::AgentSetupHost;
use svode_core::agent_adapters::AgentAdapterKind;

pub fn install(data: &Path, config: &Path, directory: &Path, release_turn: &Path) -> String {
    install_with_turn_budget(data, config, directory, release_turn, 20)
}

pub fn install_with_turn_budget(
    data: &Path,
    config: &Path,
    directory: &Path,
    release_turn: &Path,
    budget_seconds: u32,
) -> String {
    let fake = directory.join("test-acp");
    svode_testkit::write_executable(&fake, include_str!("agent.py")).unwrap();
    let setup = AgentSetupHost::new(data, config.to_owned());
    for adapter in AgentAdapterKind::ALL {
        setup.set_choice(adapter.as_str(), false).unwrap();
    }
    let mut args = vec![release_turn.to_str().unwrap().into()];
    if budget_seconds != 20 {
        args.push(budget_seconds.to_string());
    }
    setup
        .add_custom_agent(
            CustomAgentDefinition {
                name: "Process fixture".into(),
                command: fake.to_str().unwrap().into(),
                args,
                env: Default::default(),
            },
            false,
        )
        .unwrap()
        .0
        .id
        .agent_id()
        .as_str()
        .to_owned()
}

//! Catalogue fixtures used by the Desktop PTY adapter tests.

use std::path::{Path, PathBuf};

use svode_agents::catalog::SessionList;
use svode_agents::host::AgentSetupHost;
use svode_agents::writer::ExternalLiveness;
use svode_core::agent_adapters::AgentAdapterKind;

use super::terminal_evidence::AgentTerminalSurface;
use super::{AgentSessionCatalog, CatalogTerminals, chat, terminal_sessions};

pub use super::native_status::hermes::fixture::{
    execute as hermes_execute, session as hermes_session, store as hermes_store,
};

pub fn local_catalog(home: PathBuf) -> AgentSessionCatalog {
    AgentSessionCatalog::with_home(home)
}

pub fn seed_acp(catalog: &AgentSessionCatalog, agent: &str, sessions: SessionList) {
    catalog.acp_lists.apply(agent, Ok(sessions), 1);
}

pub async fn refresh_hermes(catalog: &AgentSessionCatalog) {
    for read in catalog.native_catalogs.refresh(&[AgentAdapterKind::Hermes]) {
        read.await.expect("read Hermes store");
    }
}

pub fn observe_terminals(catalog: &AgentSessionCatalog, terminals: &dyn CatalogTerminals) {
    terminal_sessions::follow_terminal_sessions(catalog, terminals);
}

pub fn chat_liveness(
    catalog: &AgentSessionCatalog,
    project_path: &Path,
    id: &str,
    terminals: Vec<AgentTerminalSurface>,
) -> ExternalLiveness {
    chat::chat_target(
        catalog,
        project_path.to_string_lossy().into_owned(),
        id,
        terminals,
        Vec::new(),
    )
    .expect("valid project")
    .expect("listed session")
    .liveness
}

pub async fn live_setup_with_pinned_adapters(root: &std::path::Path) -> AgentSetupHost {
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

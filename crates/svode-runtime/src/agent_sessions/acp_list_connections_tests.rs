use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use svode_agents::activity::ConnectionState;
use svode_agents::adapters::LaunchUnavailable;
use svode_agents::catalog::ListBounds;
use svode_agents::prompt::PromptPart;
use svode_agents::registry::AdapterRuntimeRegistry;
use svode_agents::{AcpLaunch, AgentCheck, AgentRuntime, RuntimeConfig, SettingValue};
use svode_core::agent_adapters::AgentAdapterKind;
use tokio::task::JoinHandle;

use super::*;
use svode_agents::activity::WriterState;
use svode_agents::host::session_types::{OpenIntent, SessionOpening};
use svode_agents::host::sessions::{AgentSessionHost, KeepFuture, LaunchPlanner, PlanFuture};
use svode_agents::identity::SessionKey;
use svode_agents::writer::{ExternalLiveness, UnknownLiveness, Writer};

/// A `/bin/sh` ACP agent that declares `session/list` and answers it by
/// `$SVODE_LIST`: `ok` with one session, `error`, or `hang`; with `none` it
/// declares no list.
fn scripted(agent: &str, list: &str) -> AcpLaunch {
    const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) caps='{"sessionCapabilities":{"list":{}}}'; [ "$SVODE_LIST" = none ] && caps='{}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":%s,"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id" "$caps";;
    *'"method":"session/list"'*) case "$SVODE_LIST" in
      ok) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessions":[{"sessionId":"s1","cwd":"/work","title":"first","updatedAt":"2026-10-02T10:00:00Z"}]}}\n' "$id";;
      error) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"list failed"}}\n' "$id";;
    esac;;
  esac
done"#;
    AcpLaunch {
        agent: agent.into(),
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), SCRIPT.into()],
        environment: None,
        env: BTreeMap::from([("SVODE_LIST".into(), list.into())]),
        cwd: std::env::temp_dir(),
        acp_id_is_native: false,
        lists_catalog: true,
        read_only_open: false,
        reads_during_external_turn: false,
        writer_refusal: None,
        session_per_connection: false,
        keeps_loaded_sessions: false,
        draft_session: Default::default(),
    }
}

struct ScriptedPlanner(Vec<(&'static str, Result<AcpLaunch, LaunchUnavailable>)>);

impl LaunchPlanner for ScriptedPlanner {
    fn catalog_agents(&self) -> Vec<String> {
        self.0.iter().map(|(agent, _)| agent.to_string()).collect()
    }

    fn plan<'a>(&'a self, agent: &'a str) -> PlanFuture<'a> {
        let plan = self
            .0
            .iter()
            .find(|(known, _)| *known == agent)
            .map(|(_, plan)| plan.clone())
            .unwrap_or(Err(LaunchUnavailable::NotSupported));
        Box::pin(async move { plan })
    }

    fn plan_draft(
        &self,
        _definition: svode_agents::custom::CustomAgentDefinition,
    ) -> PlanFuture<'_> {
        self.plan("draft")
    }

    fn declarations(&self) -> Vec<(String, svode_agents::AgentInfo)> {
        Vec::new()
    }

    fn keep_declared<'a>(
        &'a self,
        _launch: &'a AcpLaunch,
        _info: &'a svode_agents::AgentInfo,
    ) -> KeepFuture<'a> {
        Box::pin(async {})
    }
}

fn runtime() -> AgentRuntime {
    AgentRuntime::new(RuntimeConfig {
        request_timeout: Duration::from_secs(2),
        connection_idle: Duration::from_millis(100),
        list: ListBounds {
            timeout: Duration::from_millis(300),
            ..ListBounds::default()
        },
        ..RuntimeConfig::default()
    })
}

fn owner(
    runtime: &AgentRuntime,
    plans: Vec<(&'static str, Result<AcpLaunch, LaunchUnavailable>)>,
) -> (Arc<AgentSessionHost>, Arc<AcpListSources>) {
    (
        Arc::new(AgentSessionHost::new(
            runtime.clone(),
            ScriptedPlanner(plans),
            tokio::runtime::Handle::current(),
        )),
        Arc::new(AcpListSources::default()),
    )
}

async fn settle(tasks: Vec<JoinHandle<()>>) {
    for task in tasks {
        task.await.unwrap();
    }
}

fn open_agents(runtime: &AgentRuntime) -> Vec<String> {
    runtime
        .catalog_connections()
        .into_iter()
        .map(|connection| connection.agent)
        .collect()
}

fn status(sources: &AcpListSources, source: AgentId) -> (AgentSessionSourceStatus, usize) {
    let read = sources
        .reads()
        .into_iter()
        .find(|read| read.source == source)
        .expect("the agent's list was read");
    (read.report.status, read.sessions.len())
}

#[tokio::test]
async fn an_open_collection_starts_its_agents_and_after_it_closes_they_idle_out() {
    let runtime = runtime();
    let (connections, sources) = owner(&runtime, vec![("codex", Ok(scripted("codex", "ok")))]);

    // Without an open collection a refresh starts nothing.
    settle(sources.raise(&connections, &runtime)).await;
    assert!(open_agents(&runtime).is_empty());

    let client = connections.open_client();
    let hold = connections.hold_catalog(client).unwrap();
    settle(sources.raise(&connections, &runtime)).await;
    assert_eq!(open_agents(&runtime), ["codex"]);
    assert_eq!(
        status(&sources, AgentAdapterKind::Codex.id()),
        (AgentSessionSourceStatus::Ok, 1)
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        open_agents(&runtime),
        ["codex"],
        "an open collection keeps it"
    );

    connections.release_catalog(client, hold);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(open_agents(&runtime).is_empty());
    // Closing an idle connection is normal: the last list stays, not stale.
    assert_eq!(
        status(&sources, AgentAdapterKind::Codex.id()),
        (AgentSessionSourceStatus::Ok, 1)
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn only_a_boundary_with_an_open_collection_restarts_a_lost_connection() {
    let runtime = runtime();
    let (connections, sources) = owner(&runtime, vec![("codex", Ok(scripted("codex", "ok")))]);
    let client = connections.open_client();
    let hold = connections.hold_catalog(client).unwrap();
    settle(sources.raise(&connections, &runtime)).await;
    let lost = runtime.catalog_connections()[0].connection;
    runtime.close_connection(lost).await.unwrap();

    // A poll reads live connections only.
    settle(sources.refresh(&runtime)).await;
    assert!(open_agents(&runtime).is_empty());

    // Refresh or the window's return to the foreground with the collection open.
    settle(sources.raise(&connections, &runtime)).await;
    assert_eq!(open_agents(&runtime), ["codex"]);
    assert_ne!(runtime.catalog_connections()[0].connection, lost);

    connections.release_catalog(client, hold);
    let reopened = runtime.catalog_connections()[0].connection;
    runtime.close_connection(reopened).await.unwrap();
    settle(sources.raise(&connections, &runtime)).await;
    assert!(open_agents(&runtime).is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_failing_or_slow_list_marks_only_its_own_source_stale() {
    for failing in ["error", "hang"] {
        let runtime = runtime();
        let (connections, sources) = owner(
            &runtime,
            vec![
                ("codex", Ok(scripted("codex", failing))),
                ("claude-code", Ok(scripted("claude-code", "ok"))),
            ],
        );
        connections.hold_catalog(connections.open_client()).unwrap();
        settle(sources.raise(&connections, &runtime)).await;

        assert_eq!(
            status(&sources, AgentAdapterKind::Codex.id()),
            (AgentSessionSourceStatus::Stale, 0),
            "{failing}"
        );
        assert_eq!(
            status(&sources, AgentAdapterKind::ClaudeCode.id()),
            (AgentSessionSourceStatus::Ok, 1),
            "{failing}"
        );
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn an_unavailable_agent_is_never_started() {
    let runtime = runtime();
    let (connections, sources) = owner(
        &runtime,
        vec![
            ("codex", Err(LaunchUnavailable::Disabled)),
            ("claude-code", Err(LaunchUnavailable::AdapterNotInstalled)),
        ],
    );
    connections.hold_catalog(connections.open_client()).unwrap();
    settle(sources.raise(&connections, &runtime)).await;
    assert!(open_agents(&runtime).is_empty());
    assert!(sources.reads().is_empty());
    assert_eq!(
        connections.check("codex").await,
        AgentCheck::Unavailable {
            reason: LaunchUnavailable::Disabled
        }
    );
}

/// Live terminals of Svode: a shell tab with Claude Code under its node
/// interpreter and two tabs with Codex under the shell.
fn agent_ptys() -> Vec<crate::agent_sessions::terminal_evidence::LivePtyProcesses> {
    use crate::agent_sessions::terminal_agents::tests::{process, pty};
    vec![
        pty(
            "claude",
            "/work",
            vec![
                process(1, 0, "zsh", &["-zsh"]),
                process(2, 1, "node", &["node", "claude"]),
            ],
        ),
        pty(
            "codex-1",
            "/work",
            vec![
                process(3, 0, "zsh", &["-zsh"]),
                process(4, 1, "codex", &["codex"]),
            ],
        ),
        pty(
            "codex-2",
            "/work",
            vec![
                process(5, 0, "zsh", &["-zsh"]),
                process(6, 1, "codex", &["codex"]),
            ],
        ),
    ]
}

/// The read boundary of the terminals with these processes.
fn hold_terminals(
    sources: &Arc<AcpListSources>,
    connections: &Arc<AgentSessionHost>,
    runtime: &AgentRuntime,
    ptys: &[crate::agent_sessions::terminal_evidence::LivePtyProcesses],
) -> Vec<JoinHandle<()>> {
    use crate::agent_sessions::terminal_agents::{agent_terminals, hold_catalogs};
    hold_catalogs(sources, connections, runtime, &agent_terminals(ptys))
}

fn sorted(mut agents: Vec<String>) -> Vec<String> {
    agents.sort();
    agents
}

#[tokio::test]
async fn an_agent_running_in_a_terminal_holds_one_catalogue_connection_while_it_runs() {
    let runtime = runtime();
    let (connections, sources) = owner(
        &runtime,
        vec![
            ("codex", Ok(scripted("codex", "ok"))),
            ("claude-code", Ok(scripted("claude-code", "ok"))),
        ],
    );
    let ptys = agent_ptys();

    // No collection is open: the terminals start their agents and the
    // lists are read once the connections are open.
    settle(hold_terminals(&sources, &connections, &runtime, &ptys)).await;
    assert_eq!(sorted(open_agents(&runtime)), ["claude-code", "codex"]);
    assert_eq!(
        status(&sources, AgentAdapterKind::Codex.id()),
        (AgentSessionSourceStatus::Ok, 1)
    );
    assert_eq!(
        status(&sources, AgentAdapterKind::ClaudeCode.id()),
        (AgentSessionSourceStatus::Ok, 1)
    );

    // Two terminals of Codex keep one connection; a later boundary starts
    // nothing again, and the idle time does not close a held connection.
    tokio::time::sleep(Duration::from_millis(400)).await;
    settle(hold_terminals(&sources, &connections, &runtime, &ptys)).await;
    assert_eq!(sorted(open_agents(&runtime)), ["claude-code", "codex"]);

    // Codex exits in one terminal, then in the other.
    settle(hold_terminals(&sources, &connections, &runtime, &ptys[..2])).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(sorted(open_agents(&runtime)), ["claude-code", "codex"]);
    settle(hold_terminals(&sources, &connections, &runtime, &ptys[..1])).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(open_agents(&runtime), ["claude-code"]);
    // Closing an idle connection is normal: the last list stays, not stale.
    assert_eq!(
        status(&sources, AgentAdapterKind::Codex.id()),
        (AgentSessionSourceStatus::Ok, 1)
    );

    // An open collection keeps its connections apart from the terminals.
    let client = connections.open_client();
    let hold = connections.hold_catalog(client).unwrap();
    settle(sources.raise(&connections, &runtime)).await;
    settle(hold_terminals(&sources, &connections, &runtime, &[])).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(sorted(open_agents(&runtime)), ["claude-code", "codex"]);
    settle(hold_terminals(&sources, &connections, &runtime, &ptys[..1])).await;
    connections.release_catalog(client, hold);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(open_agents(&runtime), ["claude-code"]);

    // The last process exits.
    settle(hold_terminals(&sources, &connections, &runtime, &[])).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(open_agents(&runtime).is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_terminal_starts_no_unavailable_agent_nor_one_without_a_list_again() {
    use crate::agent_sessions::terminal_agents::tests::{process, pty};
    let runtime = runtime();
    let (connections, sources) = owner(
        &runtime,
        vec![
            ("codex", Err(LaunchUnavailable::Disabled)),
            ("claude-code", Err(LaunchUnavailable::AdapterNotInstalled)),
            ("qwen-code", Ok(scripted("qwen-code", "none"))),
        ],
    );
    let qwen = vec![pty(
        "qwen",
        "/work",
        vec![
            process(1, 0, "zsh", &["-zsh"]),
            process(2, 1, "node", &["node", "qwen"]),
        ],
    )];

    settle(hold_terminals(
        &sources,
        &connections,
        &runtime,
        &agent_ptys(),
    ))
    .await;
    assert!(open_agents(&runtime).is_empty());
    assert!(sources.reads().is_empty());

    // An agent that declared no list starts once and is no source.
    settle(hold_terminals(&sources, &connections, &runtime, &qwen)).await;
    assert!(sources.reads().is_empty());
    settle(hold_terminals(&sources, &connections, &runtime, &[])).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(open_agents(&runtime).is_empty());
    assert!(
        connections
            .hold_terminal_agents(["qwen-code".to_string()])
            .is_empty(),
        "it is not started for a terminal again"
    );
    assert!(connections.held_catalog_agents().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_poll_without_an_agent_in_a_terminal_starts_no_connection() {
    use crate::agent_sessions::terminal_agents::tests::{process, pty};
    let runtime = runtime();
    let (connections, sources) = owner(&runtime, vec![("codex", Ok(scripted("codex", "ok")))]);
    let plain = vec![pty(
        "plain",
        "/work",
        vec![
            process(1, 0, "zsh", &["-zsh"]),
            process(2, 1, "vim", &["vim"]),
            process(3, 1, "my-custom-agent", &["my-custom-agent"]),
        ],
    )];

    settle(hold_terminals(&sources, &connections, &runtime, &plain)).await;
    settle(sources.refresh(&runtime)).await;
    settle(sources.raise(&connections, &runtime)).await;
    assert!(open_agents(&runtime).is_empty());
    assert!(sources.reads().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_connection_that_fails_to_start_for_a_terminal_marks_only_its_source_stale() {
    let runtime = runtime();
    let mut broken = scripted("codex", "ok");
    broken.args = vec!["-c".into(), "exit 1".into()];
    let (connections, sources) = owner(
        &runtime,
        vec![
            ("codex", Ok(broken)),
            ("claude-code", Ok(scripted("claude-code", "ok"))),
        ],
    );

    settle(hold_terminals(
        &sources,
        &connections,
        &runtime,
        &agent_ptys(),
    ))
    .await;
    assert_eq!(
        status(&sources, AgentAdapterKind::Codex.id()),
        (AgentSessionSourceStatus::Stale, 0)
    );
    assert_eq!(
        status(&sources, AgentAdapterKind::ClaudeCode.id()),
        (AgentSessionSourceStatus::Ok, 1)
    );
    // Later boundaries of the same terminals do not start it again.
    assert!(
        connections
            .hold_terminal_agents(["codex".to_string(), "claude-code".to_string()])
            .is_empty()
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_check_starts_initializes_and_closes_unless_a_collection_keeps_the_agent() {
    let runtime = runtime();
    let (connections, sources) = owner(&runtime, vec![("codex", Ok(scripted("codex", "ok")))]);

    let AgentCheck::Ready { agent } = connections.check("codex").await else {
        panic!("the agent starts");
    };
    assert_eq!(agent.name.as_deref(), Some("scripted"));
    assert!(open_agents(&runtime).is_empty(), "closed right after");

    connections.hold_catalog(connections.open_client()).unwrap();
    settle(sources.raise(&connections, &runtime)).await;
    let open = runtime.catalog_connections()[0].connection;
    assert!(matches!(
        connections.check("codex").await,
        AgentCheck::Ready { .. }
    ));
    assert_eq!(
        runtime.connection_status(open).unwrap().state,
        ConnectionState::Ready
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_reloading_webview_releases_only_its_own_collections() {
    let runtime = runtime();
    let (connections, sources) = owner(&runtime, vec![("codex", Ok(scripted("codex", "ok")))]);
    let main = connections.open_client();
    let other = connections.open_client();
    connections.hold_catalog(main).unwrap();
    connections.hold_catalog(other).unwrap();
    settle(sources.raise(&connections, &runtime)).await;

    connections.release_client(main);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(open_agents(&runtime), ["codex"]);

    connections.release_client(other);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(open_agents(&runtime).is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_custom_agent_lists_under_its_own_id_and_one_without_a_list_starts_once() {
    let runtime = runtime();
    let (connections, sources) = owner(
        &runtime,
        vec![
            ("custom-lister", Ok(scripted("custom-lister", "ok"))),
            ("custom-plain", Ok(scripted("custom-plain", "none"))),
        ],
    );
    connections.hold_catalog(connections.open_client()).unwrap();
    settle(sources.raise(&connections, &runtime)).await;

    let lister = AgentId::parse("custom-lister").unwrap();
    assert_eq!(
        status(&sources, lister.clone()),
        (AgentSessionSourceStatus::Ok, 1)
    );
    let read = sources
        .reads()
        .into_iter()
        .find(|read| read.source == lister)
        .unwrap();
    assert_eq!(
        read.sessions[0].key,
        svode_agents::identity::SessionKey::from_acp("custom-lister", "s1", false),
        "its own namespace, never merged with a built-in agent"
    );
    // Without a declared list the agent is no source, not stale, and an
    // open collection does not start it again.
    assert!(
        sources
            .reads()
            .iter()
            .all(|read| read.source.as_str() != "custom-plain")
    );
    assert_eq!(connections.held_catalog_agents(), ["custom-lister"]);

    // A removed agent is neither read nor shown while its connection lives,
    // and is read again once added back under the same id.
    sources.forget("custom-lister");
    settle(sources.refresh(&runtime)).await;
    assert!(sources.reads().is_empty());
    sources.remember("custom-lister");
    settle(sources.refresh(&runtime)).await;
    assert_eq!(status(&sources, lister), (AgentSessionSourceStatus::Ok, 1));
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_draft_check_starts_the_command_and_reports_what_it_declares() {
    let runtime = runtime();
    let (connections, _) = owner(&runtime, vec![("draft", Ok(scripted("draft", "none")))]);
    let definition = svode_agents::custom::CustomAgentDefinition {
        name: "Draft".into(),
        command: "/bin/sh".into(),
        args: Vec::new(),
        env: BTreeMap::new(),
    };
    let AgentCheck::Ready { agent } = connections.check_draft(definition).await else {
        panic!("the draft starts");
    };
    assert!(!agent.capabilities.list_sessions);
    assert!(open_agents(&runtime).is_empty(), "closed right after");
}

#[test]
fn an_open_collection_keeps_the_agents_whose_acp_list_is_their_catalogue() {
    let dir = tempfile::tempdir().unwrap();
    let setup = svode_agents::host::AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
    assert_eq!(
        setup.catalog_agents(),
        [
            "codex",
            "claude-code",
            "cursor",
            "opencode",
            // Hermes lists its sessions from its own store (slice 8.1).
            "pi",
            "qwen-code",
            "kimi-code",
            "grok-build"
        ]
    );
}

#[tokio::test]
async fn the_desktop_planner_refuses_a_disabled_or_unknown_agent() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("agents.json"),
        r#"{"agents":{"codex":{"enabled":false}}}"#,
    )
    .unwrap();
    let setup = svode_agents::host::AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
    assert_eq!(setup.plan("codex").await, Err(LaunchUnavailable::Disabled));
    assert_eq!(
        setup.plan("future-agent").await,
        Err(LaunchUnavailable::NotSupported)
    );
}

/// Live acceptance of slice 2.8 on the user's real stores: an open
/// collection starts Codex and Claude Code with the pinned adapters and the
/// user's CLIs; the catalogue of the project in `SVODE_LIVE_PROJECT` is their
/// ACP lists alone, one session per key, with status from the native reader;
/// a new app process shows the saved lists before any connection opens; no
/// adapter process is left. Lists only: no session is created, loaded or
/// prompted.
#[tokio::test]
#[ignore = "live: downloads the pinned adapters from npm and lists the user's agents' sessions"]
async fn live_the_acp_lists_are_the_catalogue_with_native_status() {
    use std::collections::{BTreeMap, HashSet};

    use crate::agent_sessions::catalog::AgentSessionsCacheMode;
    use crate::agent_sessions::read_model::list_sessions;

    let project = std::env::var("SVODE_LIVE_PROJECT").expect("SVODE_LIVE_PROJECT");
    let cache = crate::agent_sessions::cache::cache_db_path(&PathBuf::from(&project));
    let cache_existed = cache.exists();
    let dir = tempfile::tempdir().unwrap();
    let setup =
        crate::agent_sessions::test_support::live_setup_with_pinned_adapters(dir.path()).await;
    let runtime = AgentRuntime::default();
    let connections = Arc::new(AgentSessionHost::new(
        runtime.clone(),
        setup,
        tokio::runtime::Handle::current(),
    ));
    let state = crate::agent_sessions::AgentSessionCatalog::new();
    // As the list commands do: an agent listing by folder reads these.
    let root = crate::agent_sessions::scope::normalize_project_path(&project).unwrap();
    state
        .acp_lists
        .add_folders(crate::agent_sessions::scope::project_folders(&root));

    let client = connections.open_client();
    connections.hold_catalog(client).unwrap();
    let started = std::time::Instant::now();
    settle(state.acp_lists.raise(&connections, &runtime)).await;
    println!("raise and list: {:?}", started.elapsed());

    let list = |state: &crate::agent_sessions::AgentSessionCatalog| {
        let (state, project) = (state.clone(), project.clone());
        async move {
            let started = std::time::Instant::now();
            let result = tokio::task::spawn_blocking(move || {
                list_sessions(&state, project, Vec::new(), Vec::new())
            })
            .await
            .unwrap()
            .unwrap();
            (result, started.elapsed())
        }
    };
    let (cold, cold_took) = list(&state).await;
    let (warm, warm_took) = list(&state).await;
    println!("catalogue with native status: cold {cold_took:?}, warm {warm_took:?}");

    let mut ids = HashSet::new();
    for session in &warm.sessions {
        assert!(ids.insert(&session.id), "duplicate {}", session.id);
        let native = session
            .source
            .builtin()
            .is_some_and(|agent| AdapterRuntimeRegistry.acp_id_is_native(agent));
        assert_eq!(
            !session.id.contains(":acp:"),
            native,
            "only ids with evidence join the native namespace: {}",
            session.id
        );
    }
    // The agents whose sessions the project has, `codex,claude-code` unless
    // `SVODE_LIVE_AGENTS` names others.
    let agents = std::env::var("SVODE_LIVE_AGENTS").unwrap_or("codex,claude-code".into());
    for source in agents.split(',').map(|id| {
        AgentAdapterKind::from_id(id)
            .expect("a built-in agent")
            .id()
    }) {
        let report = warm
            .sources
            .iter()
            .find(|report| report.source == source)
            .expect("the agent's ACP list was read");
        assert_eq!(report.status, AgentSessionSourceStatus::Ok);
        let mut states = BTreeMap::new();
        for session in warm
            .sessions
            .iter()
            .filter(|session| session.source == source)
        {
            *states
                .entry(format!(
                    "{:?}/{:?}",
                    session.status.state, session.status.source
                ))
                .or_insert(0usize) += 1;
        }
        println!(
            "{source:?}: listed {} in {} ms, returned {}, unresolved {}; status {states:?}",
            report.counts.candidates,
            report.duration_ms.unwrap_or_default(),
            report.counts.returned_sessions,
            report.counts.unresolved_candidates,
        );
        assert!(report.counts.returned_sessions > 0);
    }
    println!("sessions of the project: {}", warm.sessions.len());
    assert_eq!(cold.sessions.len(), warm.sessions.len());

    let restarted = crate::agent_sessions::AgentSessionCatalog::new();
    let (saved, saved_took) = list(&restarted).await;
    println!("new process before any connection: {saved_took:?}");
    assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
    assert_eq!(saved.sessions.len(), warm.sessions.len());

    connections.release_client(client);
    runtime.shutdown().await;
    if !cache_existed {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", cache.display()));
        }
        // Only an empty `.svode` this run created goes.
        let _ = std::fs::remove_dir(cache.parent().unwrap());
    }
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

/// A `/bin/sh` ACP agent that creates session `n1` and accepts prompts
/// without answering them, so the turn keeps running; with `$SVODE_AUTH`
/// set it refuses to create a session until the user signs in, as the
/// official adapters do.
fn session_agent(agent: &str, auth: bool) -> AcpLaunch {
    const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id";;
    *'"method":"session/new"'*) if [ -n "$SVODE_AUTH" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"Authentication required"}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"n1"}}\n' "$id"
      fi;;
  esac
done"#;
    let mut env = BTreeMap::new();
    if auth {
        env.insert("SVODE_AUTH".into(), "1".into());
    }
    AcpLaunch {
        agent: agent.into(),
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), SCRIPT.into()],
        environment: None,
        env,
        cwd: std::env::temp_dir(),
        acp_id_is_native: true,
        lists_catalog: false,
        read_only_open: false,
        reads_during_external_turn: false,
        writer_refusal: None,
        session_per_connection: false,
        keeps_loaded_sessions: false,
        draft_session: Default::default(),
    }
}

fn open_connections(runtime: &AgentRuntime, agent: &str) -> usize {
    runtime
        .sessions()
        .iter()
        .filter(|session| session.key.agent == agent)
        .count()
}

#[tokio::test]
async fn a_draft_starts_its_ready_agent_and_its_hold_keeps_the_connection() {
    let runtime = runtime();
    let (connections, _) = owner(
        &runtime,
        vec![
            ("codex", Ok(session_agent("codex", false))),
            ("claude-code", Ok(session_agent("claude-code", true))),
            (
                "pi",
                Err(LaunchUnavailable::AdapterNeedsUpdate {
                    installed_version: "0.0.1".into(),
                }),
            ),
        ],
    );

    let cwd = std::env::temp_dir();
    let client = connections.open_client();
    let other_client = connections.open_client();
    let draft = connections.hold_draft(client, "codex", &cwd).await;
    assert!(matches!(draft.check, AgentCheck::Ready { .. }));
    assert_eq!(draft.session, None, "no evidence, no draft session");
    let hold = draft.hold.expect("a ready agent is held");
    let unavailable = connections.hold_draft(client, "pi", &cwd).await;
    assert_eq!(unavailable.hold, None);
    assert!(matches!(
        unavailable.check,
        AgentCheck::Unavailable {
            reason: LaunchUnavailable::AdapterNeedsUpdate { .. }
        }
    ));

    // The hold keeps the connection past its idle time; a draft creates no
    // session.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let again = connections.hold_draft(other_client, "codex", &cwd).await;
    let AgentCheck::Ready { .. } = again.check else {
        panic!("still ready");
    };
    assert_eq!(open_connections(&runtime, "codex"), 0);

    connections.release_draft(client, hold);
    connections.release_client(other_client);
    tokio::time::sleep(Duration::from_millis(400)).await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn the_first_send_creates_the_session_and_lists_it_once_the_prompt_is_accepted() {
    let runtime = runtime();
    let (connections, _) = owner(
        &runtime,
        vec![
            ("codex", Ok(session_agent("codex", false))),
            ("claude-code", Ok(session_agent("claude-code", true))),
            ("pi", Err(LaunchUnavailable::NodeMissing { required: 22 })),
        ],
    );
    let project = tempfile::tempdir().unwrap();
    let device = tempfile::tempdir().unwrap();
    let host = crate::identity::RuntimeHost::open(device.path()).unwrap();
    let project_id =
        svode_core::project::registry::register(device.path(), project.path()).unwrap();
    let origin = crate::agent_sessions::begin_session_origin(&host, None, project.path().into())
        .await
        .unwrap();

    let client = connections.open_client();
    let start = connections
        .start_session_with(
            client,
            "codex",
            project.path(),
            &[],
            &[PromptPart::text("Fix the build\nnow")],
            None,
            None,
            origin,
        )
        .await
        .unwrap();
    let svode_agents::host::sessions::SessionStart::Started { session, turn_id } = start else {
        panic!("started: {start:?}");
    };
    assert_eq!(session.session_id, "n1");
    let origins = crate::agent_sessions::origins::SessionOrigins::for_host(&host);
    assert_eq!(
        origins.lookup(&session).unwrap().unwrap().project_id,
        project_id
    );
    assert!(!turn_id.is_empty());
    let listed = runtime.sessions();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, session);
    assert_eq!(listed[0].title.as_deref(), Some("Fix the build"));

    let unavailable = connections
        .start_session_with(
            client,
            "pi",
            project.path(),
            &[],
            &[PromptPart::text("hello")],
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        unavailable,
        svode_agents::host::sessions::SessionStart::Unavailable { .. }
    ));
    // Sign-in is the agent's own: it refuses the session and nothing is
    // listed.
    assert!(matches!(
        connections
            .start_session_with(
                client,
                "claude-code",
                project.path(),
                &[],
                &[PromptPart::text("hello")],
                None,
                None,
                None,
            )
            .await,
        Err(svode_agents::AgentRuntimeError::AuthRequired { .. })
    ));
    assert_eq!(runtime.sessions().len(), 1);
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_draft_creates_its_session_where_the_agent_has_evidence_and_the_first_send_uses_it() {
    let runtime = runtime();
    let draft_agent = |agent: &str| AcpLaunch {
        draft_session: svode_agents::drafts::DraftSession::Traceless,
        ..session_agent(agent, false)
    };
    let (connections, _) = owner(
        &runtime,
        vec![
            ("codex", Ok(draft_agent("codex"))),
            ("claude-code", Ok(draft_agent("claude-code"))),
            (
                "opencode",
                Ok(AcpLaunch {
                    draft_session: svode_agents::drafts::DraftSession::Traceless,
                    ..session_agent("opencode", true)
                }),
            ),
            (
                "qwen-code",
                Ok(AcpLaunch {
                    draft_session: svode_agents::drafts::DraftSession::FixedValues,
                    ..session_agent("qwen-code", false)
                }),
            ),
            ("grok-build", Ok(session_agent("grok-build", false))),
        ],
    );
    let project = tempfile::tempdir().unwrap();

    let client = connections.open_client();
    let other_client = connections.open_client();
    let draft = connections
        .hold_draft(client, "codex", project.path())
        .await;
    let hold = draft.hold.expect("a ready agent is held");
    let session = draft.session.expect("the draft created its session");
    assert!(!draft.keeps_values_until_send);
    assert!(runtime.subscribe(&session).is_ok());
    assert!(
        runtime.sessions().is_empty(),
        "a draft session is not listed"
    );

    // Another Space does not take the draft's session.
    let other = tempfile::tempdir().unwrap();
    assert_eq!(
        connections.draft_session_for(client, hold, "codex", other.path()),
        None
    );

    let host = crate::identity::RuntimeHost::open(other.path()).unwrap();
    svode_core::project::registry::register(other.path(), project.path()).unwrap();
    let origins = crate::agent_sessions::origins::SessionOrigins::for_host(&host);
    assert_eq!(origins.lookup(&session).unwrap(), None);
    let origin =
        crate::agent_sessions::begin_session_origin(&host, None, project.path().to_path_buf())
            .await
            .unwrap();
    assert!(origin.is_some());
    assert_eq!(origins.lookup(&session).unwrap(), None);

    let start = connections
        .start_session_with(
            client,
            "codex",
            project.path(),
            &[],
            &[PromptPart::text("Fix the build")],
            Some(hold),
            None,
            origin,
        )
        .await
        .unwrap();
    let svode_agents::host::sessions::SessionStart::Started {
        session: started, ..
    } = start
    else {
        panic!("started: {start:?}");
    };
    assert_eq!(
        started, session,
        "the first send goes to the draft's session"
    );
    let origin = origins
        .lookup(&session)
        .unwrap()
        .expect("bound on first send");
    assert_eq!(
        origin.project_id,
        origins.project_id(project.path()).unwrap().unwrap()
    );
    assert_eq!(origin.space_id, None);
    assert_eq!(runtime.sessions().len(), 1);
    // The draft became the session: releasing its hold keeps it.
    connections.release_draft(client, hold);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runtime.writers().writer(&session), Some(Writer::Acp));

    // A draft closed without a send closes its session.
    let closed = connections
        .hold_draft(other_client, "claude-code", project.path())
        .await;
    let unsent = closed.session.expect("the draft created its session");
    connections.release_client(other_client);
    for _ in 0..100 {
        if runtime.writers().writer(&unsent).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(runtime.writers().writer(&unsent), None);
    assert_eq!(runtime.sessions().len(), 1);

    // Qwen Code's draft keeps its values until the first send (E6).
    let fixed = connections
        .hold_draft(client, "qwen-code", project.path())
        .await;
    assert!(fixed.session.is_some() && fixed.keeps_values_until_send);
    // An agent without draft-session evidence gets none.
    let without = connections
        .hold_draft(client, "grok-build", project.path())
        .await;
    assert!(without.hold.is_some());
    assert_eq!(without.session, None);
    assert!(!without.keeps_values_until_send);

    // An agent that refuses the session until sign-in shows sign-in.
    let refused = connections
        .hold_draft(client, "opencode", project.path())
        .await;
    assert_eq!(refused.hold, None);
    assert!(matches!(refused.check, AgentCheck::AuthRequired { .. }));
    runtime.shutdown().await;
}

/// A `/bin/sh` ACP agent with session `h1` that replays one message on
/// `session/load`, declares `close` and writes each method it receives to
/// `calls`.
fn history_agent(agent: &str, read_only_open: bool, calls: &Path) -> AcpLaunch {
    const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  method=${line#*'"method":"'}; method=${method%%'"'*}
  printf '%s\n' "$method" >> "$SVODE_CALLS"
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"close":{}}},"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id";;
    *'"method":"session/load"'*) printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"h1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Earlier"}}}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
    *'"method":"session/close"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
  esac
done"#;
    AcpLaunch {
        agent: agent.into(),
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), SCRIPT.into()],
        environment: None,
        env: BTreeMap::from([("SVODE_CALLS".into(), calls.to_string_lossy().into_owned())]),
        cwd: std::env::temp_dir(),
        acp_id_is_native: true,
        lists_catalog: false,
        read_only_open,
        reads_during_external_turn: read_only_open,
        writer_refusal: None,
        session_per_connection: false,
        keeps_loaded_sessions: false,
        draft_session: Default::default(),
    }
}

fn calls(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The opening a test's `attach` flag stands for: reading, or attaching as
/// the user confirmed.
fn intent(attach: bool) -> OpenIntent {
    if attach {
        OpenIntent::Confirmed
    } else {
        OpenIntent::Read
    }
}

fn opened(key: &SessionKey) -> SessionOpening {
    SessionOpening::Opened {
        session: key.clone(),
        liveness: ExternalLiveness::Unknown,
        session_values: None,
    }
}

#[tokio::test]
async fn opening_reads_the_history_without_a_writer_where_the_agent_has_evidence() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let (connections, _) = owner(
        &runtime,
        vec![("codex", Ok(history_agent("codex", true, &log)))],
    );
    let key = SessionKey::from_acp("codex", "h1", true);

    let opening = connections
        .open_session(
            "codex",
            &key,
            dir.path(),
            ExternalLiveness::Unknown,
            false,
            OpenIntent::Read,
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(opening, opened(&key));
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.writer, WriterState::None);
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0].summary, "Earlier");
    assert_eq!(runtime.writers().writer(&key), None);
    // Opening sends no prompt; continuing needs the session attached.
    assert_eq!(
        runtime.prompt(&key, &[PromptPart::text("Next")]),
        Err(svode_agents::AgentRuntimeError::WriterRequired)
    );
    assert_eq!(calls(&log), ["initialize", "session/load", "session/close"]);
    runtime.shutdown().await;
}

#[tokio::test]
async fn continuing_a_read_session_attaches_it_with_the_chosen_values_before_any_prompt() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let (connections, _) = owner(
        &runtime,
        vec![("codex", Ok(history_agent("codex", true, &log)))],
    );
    let key = SessionKey::from_acp("codex", "h1", true);
    let open = |attach, settings: Vec<SettingValue>| {
        let connections = &connections;
        let key = &key;
        let dir = dir.path();
        async move {
            connections
                .open_session(
                    "codex",
                    key,
                    dir,
                    ExternalLiveness::Unknown,
                    false,
                    intent(attach),
                    &settings,
                    None,
                )
                .await
        }
    };
    assert_eq!(open(false, Vec::new()).await.unwrap(), opened(&key));

    // The session declares no such value: it is closed again, unprompted.
    let chosen = SettingValue {
        setting: "model".into(),
        value: "haiku".into(),
    };
    assert_eq!(
        open(true, vec![chosen]).await,
        Err(svode_agents::AgentRuntimeError::SettingRefused {
            setting: "model".into(),
            value: "haiku".into(),
            reason: svode_agents::SettingRefusal::NotDeclared,
        })
    );
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(
        calls(&log),
        [
            "initialize",
            "session/load",
            "session/close",
            "session/load",
            "session/close"
        ]
    );

    // Without a plan it attaches as before.
    assert_eq!(open(true, Vec::new()).await.unwrap(), opened(&key));
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    runtime.shutdown().await;
}

/// A Codex history agent whose sessions load on the model of its
/// `config.toml`, declaring another one.
fn settings_agent(calls: &Path) -> AcpLaunch {
    const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  method=${line#*'"method":"'}; method=${method%%'"'*}
  printf '%s\n' "$method" >> "$SVODE_CALLS"
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"close":{}}},"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id";;
    *'"method":"session/load"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"gpt-6-astra","options":[{"value":"gpt-6-astra","name":"6 Astra"},{"value":"gpt-6-luna","name":"6 Luna"}]},{"id":"reasoning_effort","name":"Reasoning effort","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}\n' "$id";;
    *'"method":"session/set_config_option"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[]}}\n' "$id";;
    *'"method":"session/close"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
  esac
done"#;
    AcpLaunch {
        args: vec!["-c".into(), SCRIPT.into()],
        ..history_agent("codex", true, calls)
    }
}

#[tokio::test]
async fn a_read_session_carries_the_values_its_last_turn_gives_attaching_it() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let (connections, _) = owner(&runtime, vec![("codex", Ok(settings_agent(&log)))]);
    let key = SessionKey::from_acp("codex", "h1", true);
    let luna = svode_agents::native_settings::NativeSessionSettings {
        model: Some("gpt-6-luna".into()),
        effort: Some("low".into()),
    };
    let open = |attach, native| {
        connections.open_session(
            "codex",
            &key,
            dir.path(),
            ExternalLiveness::Unknown,
            false,
            intent(attach),
            &[],
            native,
        )
    };

    let SessionOpening::Opened { session_values, .. } = open(false, Some(&luna)).await.unwrap()
    else {
        panic!("the session is read");
    };
    assert_eq!(
        session_values,
        Some(svode_agents::native_settings::SessionValues {
            values: vec![
                SettingValue {
                    setting: "model".into(),
                    value: "gpt-6-luna".into(),
                },
                SettingValue {
                    setting: "reasoning_effort".into(),
                    value: "low".into(),
                },
            ],
            unavailable_model: None,
        })
    );
    // Without the session's own settings, and once the runtime drives it,
    // there are none.
    assert_eq!(open(false, None).await.unwrap(), opened(&key));
    assert_eq!(open(true, Some(&luna)).await.unwrap(), opened(&key));
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    assert!(!calls(&log).contains(&"session/set_config_option".to_string()));
    runtime.shutdown().await;
}

#[tokio::test]
async fn while_another_process_writes_a_session_the_history_is_a_snapshot_read_again_on_request() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let (connections, _) = owner(
        &runtime,
        vec![("claude", Ok(history_agent("claude", true, &log)))],
    );
    let key = SessionKey::from_acp("claude", "h1", true);
    let busy = SessionOpening::Opened {
        session: key.clone(),
        liveness: ExternalLiveness::ExternalActive,
        session_values: None,
    };

    // An agent with read-only evidence reads the history without a writer.
    assert_eq!(
        connections
            .open_session(
                "claude",
                &key,
                dir.path(),
                ExternalLiveness::ExternalActive,
                false,
                OpenIntent::Read,
                &[],
                None
            )
            .await
            .unwrap(),
        busy
    );
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.writer, WriterState::None);
    assert_eq!(snapshot.items[0].summary, "Earlier");
    assert_eq!(runtime.writers().writer(&key), None);

    // Continuing it is refused before the agent hears of it.
    assert_eq!(
        connections
            .open_session(
                "claude",
                &key,
                dir.path(),
                ExternalLiveness::ExternalActive,
                false,
                OpenIntent::Confirmed,
                &[],
                None
            )
            .await
            .unwrap(),
        SessionOpening::ExternalActive
    );
    assert_eq!(calls(&log), ["initialize", "session/load", "session/close"]);

    // Refresh replays the history anew, still without a writer or a prompt.
    assert_eq!(
        connections
            .open_session(
                "claude",
                &key,
                dir.path(),
                ExternalLiveness::ExternalActive,
                false,
                OpenIntent::Read,
                &[],
                None
            )
            .await
            .unwrap(),
        busy
    );
    assert_eq!(
        calls(&log),
        [
            "initialize",
            "session/load",
            "session/close",
            "session/load",
            "session/close"
        ]
    );
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.writer,
        WriterState::None
    );
    assert_eq!(runtime.writers().writer(&key), None);
    runtime.shutdown().await;
}

#[tokio::test]
async fn without_read_only_evidence_attaching_needs_a_confirmation_of_each_attempt() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let (connections, _) = owner(
        &runtime,
        vec![("hermes", Ok(history_agent("hermes", false, &log)))],
    );
    let key = SessionKey::from_acp("hermes", "h1", true);

    assert_eq!(
        connections
            .open_session(
                "hermes",
                &key,
                dir.path(),
                ExternalLiveness::Unknown,
                false,
                OpenIntent::Read,
                &[],
                None
            )
            .await
            .unwrap(),
        SessionOpening::ConfirmationRequired { turn_open: false }
    );
    assert_eq!(
        connections
            .open_session(
                "hermes",
                &key,
                dir.path(),
                ExternalLiveness::ExternalActive,
                false,
                OpenIntent::Confirmed,
                &[],
                None
            )
            .await
            .unwrap(),
        SessionOpening::ExternalActive
    );
    assert!(runtime.subscribe(&key).is_err());
    assert_eq!(calls(&log), ["initialize"], "nothing reached the session");

    // "Load history" confirms this attempt: the session is attached.
    assert_eq!(
        connections
            .open_session(
                "hermes",
                &key,
                dir.path(),
                ExternalLiveness::Unknown,
                false,
                OpenIntent::Confirmed,
                &[],
                None
            )
            .await
            .unwrap(),
        opened(&key)
    );
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.writer, WriterState::Acp);
    assert_eq!(snapshot.items[0].summary, "Earlier");
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));

    // Released for the terminal, the session needs a new confirmation.
    connections.release_session(&key).await.unwrap();
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(
        connections
            .open_session(
                "hermes",
                &key,
                dir.path(),
                ExternalLiveness::Unknown,
                false,
                OpenIntent::Read,
                &[],
                None
            )
            .await
            .unwrap(),
        SessionOpening::ConfirmationRequired { turn_open: false }
    );
    assert!(!calls(&log).iter().any(|method| method == "session/prompt"));
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_send_attaches_with_unknown_liveness_unless_a_turn_is_open() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let (connections, _) = owner(
        &runtime,
        vec![("hermes", Ok(history_agent("hermes", true, &log)))],
    );
    let key = SessionKey::from_acp("hermes", "h1", true);
    let open = |liveness, turn_open, intent| {
        connections.open_session(
            "hermes",
            &key,
            dir.path(),
            liveness,
            turn_open,
            intent,
            &[],
            None,
        )
    };

    // Another process may run the open turn: the send waits for the
    // user's confirmation and reaches nothing.
    assert_eq!(
        open(ExternalLiveness::Unknown, true, OpenIntent::Send)
            .await
            .unwrap(),
        SessionOpening::ConfirmationRequired { turn_open: true }
    );
    assert!(runtime.subscribe(&key).is_err());
    // Evidence of another writer refuses the send as before.
    assert_eq!(
        open(ExternalLiveness::ExternalActive, false, OpenIntent::Send)
            .await
            .unwrap(),
        SessionOpening::ExternalActive
    );
    assert!(
        !calls(&log).iter().any(|method| method == "session/load"),
        "nothing reached the session"
    );

    // Without an open turn the send itself attaches the session.
    assert_eq!(
        open(ExternalLiveness::Unknown, false, OpenIntent::Send)
            .await
            .unwrap(),
        opened(&key)
    );
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    assert_eq!(
        runtime.subscribe(&key).unwrap().snapshot.writer,
        WriterState::Acp
    );

    // A confirmed attempt attaches it while a turn is open.
    connections.release_session(&key).await.unwrap();
    assert_eq!(
        open(ExternalLiveness::Unknown, true, OpenIntent::Confirmed)
            .await
            .unwrap(),
        opened(&key)
    );
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    assert!(!calls(&log).iter().any(|method| method == "session/prompt"));
    runtime.shutdown().await;
}

#[tokio::test]
async fn while_another_process_may_run_a_turn_only_an_agent_with_evidence_loads_the_session() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let qwen_log = dir.path().join("qwen-calls");
    let (connections, _) = owner(
        &runtime,
        vec![
            (
                "grok-build",
                Ok(AcpLaunch {
                    reads_during_external_turn: false,
                    ..history_agent("grok-build", true, &log)
                }),
            ),
            ("qwen-code", Ok(history_agent("qwen-code", true, &qwen_log))),
        ],
    );
    let key = SessionKey::from_acp("grok-build", "h1", true);
    let open = |liveness, turn_open, attach| {
        connections.open_session(
            "grok-build",
            &key,
            dir.path(),
            liveness,
            turn_open,
            intent(attach),
            &[],
            None,
        )
    };

    // Another process runs it: refused without a snapshot.
    let busy = SessionKey::from_acp("grok-build", "h2", true);
    assert_eq!(
        connections
            .open_session(
                "grok-build",
                &busy,
                dir.path(),
                ExternalLiveness::ExternalActive,
                true,
                OpenIntent::Read,
                &[],
                None,
            )
            .await
            .unwrap(),
        SessionOpening::ExternalActive
    );
    assert!(runtime.subscribe(&busy).is_err());
    assert_eq!(calls(&log), ["initialize"], "nothing reached the session");

    // Without an open turn the history is read as before.
    assert_eq!(
        open(ExternalLiveness::Unknown, false, false).await.unwrap(),
        opened(&key)
    );
    assert_eq!(calls(&log), ["initialize", "session/load", "session/close"]);

    // Refresh while another process runs it loads nothing; the snapshot
    // read before stays.
    assert_eq!(
        open(ExternalLiveness::ExternalActive, true, false)
            .await
            .unwrap(),
        SessionOpening::ExternalActive
    );
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.writer, WriterState::None);
    assert_eq!(snapshot.items[0].summary, "Earlier");

    // A turn open with nothing known of who runs it: "Load history".
    assert_eq!(
        open(ExternalLiveness::Unknown, true, false).await.unwrap(),
        SessionOpening::ConfirmationRequired { turn_open: true }
    );
    assert_eq!(calls(&log), ["initialize", "session/load", "session/close"]);

    // The confirmed attempt attaches the session with the writer.
    assert_eq!(
        open(ExternalLiveness::Unknown, true, true).await.unwrap(),
        opened(&key)
    );
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    assert_eq!(
        calls(&log),
        [
            "initialize",
            "session/load",
            "session/close",
            "session/load"
        ]
    );

    // An agent with the evidence reads such a session right away.
    let qwen = SessionKey::from_acp("qwen-code", "h1", true);
    assert_eq!(
        connections
            .open_session(
                "qwen-code",
                &qwen,
                dir.path(),
                ExternalLiveness::Unknown,
                true,
                OpenIntent::Read,
                &[],
                None,
            )
            .await
            .unwrap(),
        opened(&qwen)
    );
    assert_eq!(runtime.writers().writer(&qwen), None);
    assert_eq!(
        calls(&qwen_log),
        ["initialize", "session/load", "session/close"]
    );
    runtime.shutdown().await;
}

/// A `/bin/sh` ACP agent with session `h1` that replays one message on
/// `session/load`, declares no `close` and writes the process id and each
/// method it receives to `calls`.
fn memory_agent(agent: &str, keeps_loaded_sessions: bool, calls: &Path) -> AcpLaunch {
    const SCRIPT: &str = r#"while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  method=${line#*'"method":"'}; method=${method%%'"'*}
  printf '%s %s\n' "$$" "$method" >> "$SVODE_CALLS"
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id";;
    *'"method":"session/load"'*) printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"h1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Earlier"}}}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
  esac
done"#;
    AcpLaunch {
        keeps_loaded_sessions,
        session_per_connection: false,
        reads_during_external_turn: false,
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), SCRIPT.into()],
        ..history_agent(agent, true, calls)
    }
}

/// The process ids of the agent's `session/load` calls, in order.
fn loading_processes(path: &Path) -> Vec<String> {
    calls(path)
        .iter()
        .filter_map(|call| call.strip_suffix(" session/load"))
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn an_agent_that_keeps_its_loaded_sessions_loads_one_again_only_in_another_process() {
    let runtime = AgentRuntime::new(RuntimeConfig {
        connection_idle: Duration::from_secs(30),
        ..RuntimeConfig::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let shared_log = dir.path().join("shared-calls");
    let (connections, _) = owner(
        &runtime,
        vec![
            ("hermes", Ok(memory_agent("hermes", true, &log))),
            ("opencode", Ok(memory_agent("opencode", false, &shared_log))),
        ],
    );
    let key = SessionKey::from_acp("hermes", "h1", true);
    let open = |attach| {
        connections.open_session(
            "hermes",
            &key,
            dir.path(),
            ExternalLiveness::Unknown,
            false,
            intent(attach),
            &[],
            None,
        )
    };

    // Reading, refreshing and attaching the session each load it in a
    // process that has not loaded it yet (DF-177 R3).
    assert_eq!(open(false).await.unwrap(), opened(&key));
    assert_eq!(open(false).await.unwrap(), opened(&key));
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(open(true).await.unwrap(), opened(&key));
    assert_eq!(runtime.writers().writer(&key), Some(Writer::Acp));
    assert_eq!(loading_processes(&log).len(), 3);

    // The chat follows the session the runtime drives without a load.
    assert_eq!(open(false).await.unwrap(), opened(&key));
    assert_eq!(open(true).await.unwrap(), opened(&key));
    assert_eq!(loading_processes(&log).len(), 3);

    // Released for the terminal, it is attached again in another process.
    connections.release_session(&key).await.unwrap();
    assert_eq!(runtime.writers().writer(&key), None);
    assert_eq!(open(true).await.unwrap(), opened(&key));
    let snapshot = runtime.subscribe(&key).unwrap().snapshot;
    assert_eq!(snapshot.writer, WriterState::Acp);
    assert_eq!(snapshot.items[0].summary, "Earlier");
    let loads = loading_processes(&log);
    assert_eq!(loads.len(), 4);
    assert_eq!(
        loads.iter().collect::<std::collections::HashSet<_>>().len(),
        4,
        "a process loaded the session twice: {loads:?}"
    );
    assert!(
        !calls(&log)
            .iter()
            .any(|call| call.ends_with("session/prompt"))
    );

    // An agent without that evidence reads it again in the same process.
    let shared = SessionKey::from_acp("opencode", "h1", true);
    for _ in 0..2 {
        assert_eq!(
            connections
                .open_session(
                    "opencode",
                    &shared,
                    dir.path(),
                    ExternalLiveness::Unknown,
                    false,
                    OpenIntent::Read,
                    &[],
                    None,
                )
                .await
                .unwrap(),
            opened(&shared)
        );
    }
    let loads = loading_processes(&shared_log);
    assert_eq!(loads.len(), 2);
    assert_eq!(loads[0], loads[1]);
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_session_a_managed_terminal_drives_is_left_to_it() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let (connections, _) = owner(
        &runtime,
        vec![
            ("codex", Ok(history_agent("codex", true, &log))),
            ("pi", Err(LaunchUnavailable::NodeMissing { required: 22 })),
        ],
    );
    let key = SessionKey::from_acp("codex", "h1", true);
    let _terminal = runtime
        .writers()
        .claim(
            &key,
            Writer::Pty,
            ExternalLiveness::Unknown,
            UnknownLiveness::NotConfirmed,
        )
        .unwrap();

    assert_eq!(
        connections
            .open_session(
                "codex",
                &key,
                dir.path(),
                ExternalLiveness::Unknown,
                false,
                OpenIntent::Confirmed,
                &[],
                None
            )
            .await
            .unwrap(),
        SessionOpening::TerminalActive
    );
    assert!(calls(&log).is_empty(), "the agent was not started");
    assert!(matches!(
        connections
            .open_session(
                "pi",
                &SessionKey::from_acp("pi", "p1", true),
                dir.path(),
                ExternalLiveness::Unknown,
                false,
                OpenIntent::Read,
                &[],
                None,
            )
            .await
            .unwrap(),
        SessionOpening::Unavailable {
            reason: LaunchUnavailable::NodeMissing { .. }
        }
    ));
}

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

// The prepared canonical producer uses the actual common RuntimeHost,
// native LocalOwner claim, Lifecycle Work and AgentSessionHost. This
// placement supplies only the existing turn effects and no transport.
mod canonical_managed {
    use super::*;
    use crate::RuntimeError;
    use crate::agent_sessions::operations_host::{
        AcceptedCanonicalTurn, AcceptedManagedStart, AgentHost, prompt_canonical_managed,
        start_provisional_managed,
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use crate::agent_sessions::operations_host::{
        AcceptedExclusiveManagedStart, AcceptedExclusiveTurn, prompt_canonical_managed_exclusive,
        start_provisional_managed_exclusive,
    };
    use crate::agent_sessions::{AgentSessionCatalog, CatalogTerminals, catalog::AgentSession};
    use crate::error::AppError;
    use crate::identity::{ProjectAddress, RuntimeHost};
    use crate::lifecycle::{
        BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction, RuntimeMode,
        Supervisor, Work, WorkLease,
    };
    use crate::local::{LocalOwner, ProjectLease};
    use crate::stream::Stream;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use crate::{
        local::{AcceptedAgent, AcceptedNativeCandidate, test_unique_verified_candidate},
        project_runtime::ProjectRuntime,
        terminal::TerminalManager,
    };
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use svode_agents::activity::TurnPhase;
    use svode_agents::host::{AgentSetupHost, sessions::AgentClientId};
    use svode_agents::prompt::PromptAdmission;
    use svode_agents::turns::{TurnBoundary, TurnFuture, TurnHold, TurnMark, TurnObserver};
    use svode_core::git::version_context::VersionWork;

    struct Host {
        identity: Arc<RuntimeHost>,
        sessions: Arc<AgentSessionHost>,
        client: AgentClientId,
        prepared: AtomicUsize,
        catalog: AgentSessionCatalog,
    }

    impl AgentHost for Host {
        fn identity_host(&self) -> &RuntimeHost {
            &self.identity
        }
        fn sessions(&self) -> &Arc<AgentSessionHost> {
            &self.sessions
        }
        fn setup(&self) -> &AgentSetupHost {
            unreachable!()
        }
        fn session_catalog(&self) -> AgentSessionCatalog {
            self.catalog.clone()
        }
        fn catalog_terminals(&self) -> Option<Arc<dyn CatalogTerminals>> {
            None
        }
        fn agent_client(&self) -> AgentClientId {
            self.client
        }
        fn activity_stream(&self) -> Option<Stream> {
            unreachable!()
        }
        async fn claim_turn(
            &self,
            _: &Path,
            _: Option<&Path>,
            _: &str,
            _: Option<&SessionKey>,
        ) -> Result<Option<TurnHold>, AppError> {
            panic!("prepared canonical prompt must consume the existing Work, never admit another")
        }
        async fn prepare_turn(&self, _: &Path, _: Option<TurnMark>) -> Result<(), AppError> {
            self.prepared.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn repair_catalog_scope(&self, _: &Path) {
            unreachable!()
        }
        fn observe_session_rows(&self, _: &[AgentSession]) {
            unreachable!()
        }
        async fn begin_terminal_resume(&self, _: &Path, _: &str, _: &str) -> Result<(), AppError> {
            unreachable!()
        }
        fn terminal_resume_command_delivered(&self, _: &str) {
            unreachable!()
        }
        fn end_terminal_resume(&self, _: &str) {
            unreachable!()
        }
        async fn session_project(
            &self,
            _: &Path,
            _: Option<&Path>,
        ) -> Result<Option<PathBuf>, AppError> {
            unreachable!()
        }
        async fn authorize_session(&self, _: &SessionKey, _: Option<&str>) -> Result<(), AppError> {
            unreachable!()
        }
    }

    #[derive(Default)]
    struct Observer {
        started: Mutex<Vec<TurnBoundary>>,
        ended: Mutex<Vec<(TurnBoundary, Option<TurnHold>)>>,
        promoted_at_begin: Mutex<Option<(Lifecycle, u64)>>,
        publication_lifecycle: Mutex<Option<Lifecycle>>,
        publications_at_begin: Mutex<Vec<(TurnBoundary, Vec<AcceptedExclusiveTurn>)>>,
    }

    impl TurnObserver for Observer {
        fn began(&self, turn: &TurnBoundary, _: Option<VersionWork>) -> TurnFuture {
            if let Some((lifecycle, id)) = self.promoted_at_begin.lock().unwrap().as_ref() {
                let status = lifecycle.status();
                assert_eq!(status.work.len(), 1);
                assert_eq!(status.work[0].id, *id);
                assert!(matches!(&status.work[0].work,
                    Work::AgentTurn { session: Some(session), .. } if session == &turn.session));
            }
            if let Some(lifecycle) = self.publication_lifecycle.lock().unwrap().as_ref() {
                self.publications_at_begin
                    .lock()
                    .unwrap()
                    .push((turn.clone(), lifecycle.accepted_exclusive_turns()));
            }
            self.started.lock().unwrap().push(turn.clone());
            Box::pin(async {})
        }
        fn ended(&self, _: &TurnBoundary) {
            panic!("ordinary end observer must receive the Work hold")
        }
        fn ended_holding(&self, turn: &TurnBoundary, hold: Option<TurnHold>) {
            self.ended.lock().unwrap().push((turn.clone(), hold));
        }
    }

    struct Custody<'a> {
        host: &'a Host,
        lifecycle: &'a Lifecycle,
        accepted: Mutex<Vec<(SessionKey, String)>>,
    }

    impl PromptAdmission for Custody<'_> {
        fn claim(&self, session: &SessionKey, turn: &str) -> Result<(), AgentRuntimeError> {
            assert!(self.host.prepared.load(Ordering::SeqCst) > 0);
            assert!(self.lifecycle.accepted_exclusive_turns().is_empty());
            self.accepted
                .lock()
                .unwrap()
                .push((session.clone(), turn.to_owned()));
            Ok(())
        }
    }

    struct ChangingPlanner {
        launch: AcpLaunch,
        changed: Arc<AtomicBool>,
    }

    impl LaunchPlanner for ChangingPlanner {
        fn catalog_agents(&self) -> Vec<String> {
            vec![self.launch.agent.clone()]
        }
        fn plan<'a>(&'a self, agent: &'a str) -> PlanFuture<'a> {
            Box::pin(async move {
                if self.launch.agent != agent {
                    return Err(LaunchUnavailable::NotSupported);
                }
                let mut launch = self.launch.clone();
                if self.changed.load(Ordering::SeqCst) {
                    launch
                        .env
                        .insert("SVODE_FIXTURE_CHANGED".into(), "true".into());
                }
                Ok(launch)
            })
        }
        fn plan_draft(&self, _: svode_agents::custom::CustomAgentDefinition) -> PlanFuture<'_> {
            self.plan("draft")
        }
        fn declarations(&self) -> Vec<(String, svode_agents::AgentInfo)> {
            Vec::new()
        }
        fn keep_declared<'a>(
            &'a self,
            _: &'a AcpLaunch,
            _: &'a svode_agents::AgentInfo,
        ) -> KeepFuture<'a> {
            Box::pin(async {})
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        cwd: PathBuf,
        log: PathBuf,
        gate: PathBuf,
        host: Host,
        owner: LocalOwner,
        claim: ProjectLease,
        lifecycle: Lifecycle,
        address: ProjectAddress,
        key: SessionKey,
        observer: Arc<Observer>,
        launch_changed: Arc<AtomicBool>,
    }

    fn write_config(path: &Path, config: &str) {
        std::fs::create_dir_all(path.join(".svode")).unwrap();
        std::fs::write(path.join(".svode/config.json"), config).unwrap();
    }

    const PROJECT: &str = r#"{"name":"Root","spaces":[{"id":"child","path":"Space"}]}"#;

    impl Fixture {
        fn new() -> Self {
            Self::new_with_launch(|_, _| {})
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn new_native(change_root: bool) -> Self {
            Self::new_native_mode(change_root, false, false)
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn new_native_continued(change_root: bool) -> Self {
            Self::new_native_mode(change_root, true, false)
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn new_native_mode(change_root: bool, list: bool, deferred: bool) -> Self {
            Self::new_native_mode_with_peer(change_root, list, deferred, false)
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn new_native_mode_with_peer(
            change_root: bool,
            list: bool,
            deferred: bool,
            peers: bool,
        ) -> Self {
            Self::new_with_launch(|launch, temp| {
                let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/exclusive_first_host.c");
                let program = temp.join("peer");
                let replacement = temp.join("replacement");
                #[cfg(target_os = "macos")]
                let compiler = "/usr/bin/clang";
                #[cfg(target_os = "linux")]
                let compiler = "/usr/bin/cc";
                for (executable, define) in
                    [(&program, None), (&replacement, Some("-DROOT_REPLACEMENT"))]
                {
                    let mut command = std::process::Command::new(compiler);
                    command.arg("-O2");
                    if let Some(define) = define {
                        command.arg(define);
                    }
                    assert!(
                        command
                            .arg(&source)
                            .arg("-o")
                            .arg(executable)
                            .status()
                            .unwrap()
                            .success()
                    );
                    #[cfg(target_os = "macos")]
                    assert!(
                        std::process::Command::new("/usr/bin/codesign")
                            .args([
                                "--force",
                                "--sign",
                                "-",
                                "--timestamp=none",
                                "--identifier",
                                "app.svode.qa.exclusive-first"
                            ])
                            .arg(executable)
                            .status()
                            .unwrap()
                            .success()
                    );
                }
                let change = temp.join("change-root");
                if change_root {
                    std::fs::write(&change, b"change").unwrap();
                }
                launch.program = program;
                if peers {
                    launch.env.insert(
                        "SVODE_FIXTURE_AGENT_SOCKET".to_owned(),
                        temp.join("cfg/.rt/as").to_str().unwrap().to_owned(),
                    );
                    launch.env.insert(
                        "SVODE_FIXTURE_PEER_END".to_owned(),
                        temp.join("peer-end").to_str().unwrap().to_owned(),
                    );
                }
                if deferred {
                    launch.draft_session = svode_agents::drafts::DraftSession::Unsupported;
                }
                launch.lists_catalog = list;
                launch.args = [temp.join("calls"), temp.join("reply"), change, replacement]
                    .into_iter()
                    .map(|path| path.to_str().unwrap().to_owned())
                    .collect();
            })
        }

        fn new_with_launch(configure: impl FnOnce(&mut AcpLaunch, &Path)) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("project");
            write_config(&root, PROJECT);
            let root = root.canonicalize().unwrap();
            let cwd = root.join("Space");
            write_config(&cwd, r#"{"name":"Child"}"#);
            write_config(&root.join("Other"), r#"{"name":"Other"}"#);

            let identity = Arc::new(RuntimeHost::open(&temp.path().join("cfg")).unwrap());
            let project =
                svode_core::project::registry::register(identity.config_dir(), &root).unwrap();
            let address = identity.local_project_address(project);
            let owner = LocalOwner::elect_for_test(&identity).unwrap();
            let claim = owner.claim_project(&root).unwrap();
            let lifecycle = Lifecycle::new(
                identity.identity().instance_id,
                Guarantees {
                    mode: RuntimeMode::OnDemand,
                    supervisor: Supervisor::Foreground,
                    last_logout: LoginSurvival::Unknown,
                    boot_start: BootStart::NotStarted,
                    condition: HostCondition::ForegroundProcess,
                    action: OwnerAction::ConnectExplicitly,
                },
            );
            let runtime = AgentRuntime::default();
            let observer = Arc::new(Observer::default());
            *observer.publication_lifecycle.lock().unwrap() = Some(lifecycle.clone());
            runtime.observe_turns(observer.clone());
            let log = temp.path().join("calls");
            let gate = temp.path().join("reply");
            let mut launch = history_agent("codex", true, &log);
            // Actual subprocess, paused after exactly one provider delivery
            // per prompt so the live producer can be observed while running.
            const SCRIPT: &str = r#"n=0
while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  method=${line#*'"method":"'}; method=${method%%'"'*}
  printf '%s\n' "$method" >> "$SVODE_CALLS"
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"close":{},"delete":{}}},"agentInfo":{"name":"scripted","version":"1.0.0"}}}\n' "$id";;
    *'"method":"session/load"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
    *'"method":"session/new"'*) new=$(grep -c '^session/new$' "$SVODE_CALLS")
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"new%s"}}\n' "$id" "$new";;
    *'"method":"session/prompt"'*) n=$((n + 1)); while [ ! -f "$SVODE_GATE.$n" ]; do sleep 0.01; done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
    *'"method":"session/close"'*|*'"method":"session/delete"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
  esac
done"#;
            launch.args = vec!["-c".into(), SCRIPT.into()];
            launch
                .env
                .insert("SVODE_GATE".into(), gate.to_string_lossy().into_owned());
            launch.cwd = cwd.clone();
            launch.draft_session = svode_agents::drafts::DraftSession::Deleted;
            configure(&mut launch, temp.path());
            let launch_changed = Arc::new(AtomicBool::new(false));
            let sessions = Arc::new(AgentSessionHost::new(
                runtime,
                ChangingPlanner {
                    launch,
                    changed: launch_changed.clone(),
                },
                tokio::runtime::Handle::current(),
            ));
            let client = sessions.open_client();
            let catalog =
                AgentSessionCatalog::with_home(temp.path().join("home")).for_host(&identity);
            Self {
                _temp: temp,
                root,
                cwd,
                log,
                gate,
                host: Host {
                    identity,
                    sessions,
                    client,
                    prepared: AtomicUsize::new(0),
                    catalog,
                },
                owner,
                claim,
                lifecycle,
                address,
                key: SessionKey::from_acp("codex", "h1", true),
                observer,
                launch_changed,
            }
        }

        fn runtime(&self) -> &AgentRuntime {
            self.host.sessions.runtime()
        }

        async fn open(&self, intent: OpenIntent) {
            assert_eq!(
                self.host
                    .sessions
                    .open_session(
                        "codex",
                        &self.key,
                        &self.cwd,
                        ExternalLiveness::Unknown,
                        false,
                        intent,
                        &[],
                        None
                    )
                    .await
                    .unwrap(),
                opened(&self.key)
            );
        }

        fn work(&self, session: Option<SessionKey>, cwd: &Path) -> WorkLease {
            self.lifecycle
                .admit_in_project(
                    Work::AgentTurn {
                        agent: "codex".into(),
                        session,
                        cwd: cwd.to_owned(),
                    },
                    Some(self.address.clone()),
                )
                .unwrap()
        }

        async fn prompt(
            &self,
            work: WorkLease,
            claim: ProjectLease,
            custody: Option<&dyn PromptAdmission>,
        ) -> Result<AcceptedCanonicalTurn, RuntimeError> {
            prompt_canonical_managed(
                &self.host,
                &self.lifecycle,
                &self.owner,
                work,
                claim,
                &[PromptPart::text("Continue")],
                Some(TurnMark::AgentCommits),
                custody,
            )
            .await
        }

        fn validate(&self, witness: &AcceptedCanonicalTurn) -> Result<(), RuntimeError> {
            witness.validate(
                &self.host.identity,
                &self.lifecycle,
                &self.owner,
                &self.claim,
                self.runtime(),
            )
        }

        fn prompt_count(&self) -> usize {
            calls(&self.log)
                .iter()
                .filter(|call| *call == "session/prompt")
                .count()
        }

        fn reply(&self, n: usize) {
            std::fs::write(format!("{}.{n}", self.gate.display()), b"reply").unwrap();
        }

        async fn until(&self, condition: impl Fn() -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !condition() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        async fn terminal(&self, witness: &AcceptedCanonicalTurn, n: usize) {
            self.reply(n);
            self.until(|| {
                self.runtime().watch(witness.session()).is_ok_and(|sub| {
                    sub.snapshot.turn.phase == TurnPhase::None
                        && sub.snapshot.turn.turn_id.as_deref() == Some(witness.turn_id())
                }) && self.observer.ended.lock().unwrap().len() == n
            })
            .await;
        }
    }

    impl Fixture {
        async fn start(
            &self,
            work: WorkLease,
            claim: ProjectLease,
            draft: Option<u64>,
            custody: Option<Arc<dyn PromptAdmission>>,
        ) -> Result<AcceptedManagedStart, RuntimeError> {
            start_provisional_managed(
                &self.host,
                self.host.identity.clone(),
                &self.lifecycle,
                &self.owner,
                work,
                claim,
                &[],
                &[PromptPart::text("First")],
                draft,
                Some(TurnMark::AgentCommits),
                custody,
            )
            .await
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        async fn start_exclusive(
            &self,
            work: WorkLease,
            claim: ProjectLease,
            draft: Option<u64>,
            custody: Option<Arc<dyn PromptAdmission>>,
        ) -> Result<AcceptedExclusiveManagedStart, RuntimeError> {
            start_provisional_managed_exclusive(
                &self.host,
                self.host.identity.clone(),
                &self.lifecycle,
                &self.owner,
                work,
                claim,
                &[],
                &[PromptPart::text("First exclusive")],
                draft,
                Some(TurnMark::AgentCommits),
                custody,
            )
            .await
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        async fn list_session(&self, key: &SessionKey) {
            std::fs::write(
                format!("{}.catalog", self.gate.display()),
                serde_json::json!({"sessions":[{"sessionId":key.session_id,
                    "cwd":self.cwd,"title":"Existing canonical session",
                    "updatedAt":chrono::Utc::now().to_rfc3339()}]})
                .to_string(),
            )
            .unwrap();
            let _catalog = self.host.sessions.hold_catalog(self.host.client).unwrap();
            assert!(
                self.host
                    .sessions
                    .raise_catalog_agent("codex")
                    .await
                    .unwrap()
            );
            settle(self.host.catalog.acp_lists.refresh(self.runtime())).await;
            assert!(
                self.host
                    .catalog
                    .acp_lists
                    .reads()
                    .iter()
                    .any(|read| read.sessions.iter().any(|session| session.key == *key))
            );
            // The same production read model admits only scoped complete
            // catalogue rows, including a real parseable activity time.
            let agent = svode_core::agent_adapters::AgentId::parse(&key.agent).unwrap();
            let id = crate::agent_sessions::catalog_session_id(&agent, key);
            let (target, _) = self
                .host
                .catalog
                .read_chat_target(
                    self.root.to_string_lossy().into_owned(),
                    id,
                    OpenIntent::Send,
                    &self.host.sessions,
                    None,
                    Some(key),
                )
                .await
                .unwrap()
                .expect("actual complete listed source");
            assert_eq!(&target.key, key);
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        async fn continue_exclusive(
            &self,
            work: WorkLease,
            claim: ProjectLease,
            settings: &[svode_agents::SettingValue],
            custody: Option<&dyn PromptAdmission>,
        ) -> Result<AcceptedExclusiveManagedStart, RuntimeError> {
            prompt_canonical_managed_exclusive(
                &self.host,
                &self.lifecycle,
                &self.owner,
                work,
                claim,
                OpenIntent::Send,
                settings,
                &[PromptPart::text("Continue exclusive")],
                Some(TurnMark::AgentCommits),
                custody,
            )
            .await
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        async fn assert_publication_at_begin(
            &self,
            accepted: &AcceptedExclusiveTurn,
            count: usize,
        ) {
            self.until(|| self.observer.publications_at_begin.lock().unwrap().len() == count)
                .await;
            let observations = self.observer.publications_at_begin.lock().unwrap();
            let (boundary, publications) = &observations[count - 1];
            assert_eq!(boundary.turn_id, accepted.canonical().turn_id());
            assert_eq!(&boundary.session, accepted.canonical().session());
            assert_eq!(publications.len(), 1, "before provider task sends");
            let observed = &publications[0];
            assert!(accepted.same_publication(observed));
            assert_eq!(
                observed.canonical().work_id(),
                accepted.canonical().work_id()
            );
            assert_eq!(
                observed.native_root().is_some(),
                accepted.native_root().is_some()
            );
            assert!(self.lifecycle.matches_exclusive_publication(observed));
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        async fn finish_exclusive(&self, accepted: &AcceptedExclusiveTurn, count: usize) {
            self.reply(1);
            self.until(|| {
                self.runtime()
                    .watch(accepted.canonical().session())
                    .is_ok_and(|sub| {
                        sub.snapshot.turn.phase == TurnPhase::None
                            && sub.snapshot.turn.turn_id.as_deref()
                                == Some(accepted.canonical().turn_id())
                    })
                    && self.observer.ended.lock().unwrap().len() == count
            })
            .await;
            std::fs::remove_file(format!("{}.1", self.gate.display())).unwrap();
            assert!(self.validate_exclusive(accepted).is_err());
            assert!(self.lifecycle.matches_exclusive_publication(accepted));
            // The ordinary observer owns any extra Git/task-end hold until
            // it completes; do not manufacture cessation by dropping it.
            let hold = self.observer.ended.lock().unwrap()[count - 1].1.take();
            assert!(hold.is_some());
            drop(hold);
            self.until(|| self.lifecycle.accepted_exclusive_turns().is_empty())
                .await;
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        async fn exclusive_draft(&self, client: AgentClientId) -> (u64, SessionKey) {
            let draft = self
                .host
                .sessions
                .hold_draft_exclusive_prepared(client, "codex", &self.cwd)
                .await;
            (draft.hold.unwrap(), draft.session.unwrap())
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn validate_exclusive(&self, witness: &AcceptedExclusiveTurn) -> Result<(), RuntimeError> {
            witness
                .validate_native_root(
                    &self.host.identity,
                    &self.lifecycle,
                    &self.owner,
                    &self.claim,
                    self.runtime(),
                )
                .map(|_| ())
        }

        async fn draft(&self, client: AgentClientId) -> (u64, SessionKey) {
            let draft = self
                .host
                .sessions
                .hold_draft(client, "codex", &self.cwd)
                .await;
            (draft.hold.unwrap(), draft.session.unwrap())
        }
    }

    fn started(result: Result<AcceptedManagedStart, RuntimeError>) -> AcceptedCanonicalTurn {
        let Ok(AcceptedManagedStart::Started(turn)) = result else {
            panic!("actual first prompt was not started")
        };
        *turn
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn started_exclusive(
        result: Result<AcceptedExclusiveManagedStart, RuntimeError>,
    ) -> AcceptedExclusiveTurn {
        let Ok(AcceptedExclusiveManagedStart::Started(turn)) = result else {
            panic!("actual exclusive first prompt was not started")
        };
        *turn
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_retires_only_idle_first_and_continued_generations() {
        let fixture = Fixture::new_native_continued(false);
        let first = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                    None,
                )
                .await,
        );
        let key = first.canonical().session().clone();
        fixture.assert_publication_at_begin(&first, 1).await;
        fixture.until(|| fixture.prompt_count() == 1).await;
        assert!(fixture.validate_exclusive(&first).is_ok());
        assert!(
            fixture
                .continue_exclusive(
                    fixture.work(Some(key.clone()), &fixture.cwd),
                    fixture.claim.clone(),
                    &[],
                    None,
                )
                .await
                .is_err()
        );
        assert!(
            !calls(&fixture.log)
                .iter()
                .any(|call| call == "session/close")
        );
        fixture.finish_exclusive(&first, 1).await;
        fixture.list_session(&key).await;
        let stale = fixture
            .runtime()
            .observe_idle_exclusive_writer(&key)
            .unwrap()
            .unwrap();
        let wrong = fixture.work(Some(key.clone()), &fixture.root.join("Other"));
        assert!(matches!(
            fixture
                .continue_exclusive(wrong, fixture.claim.clone(), &[], None)
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        assert!(
            !calls(&fixture.log)
                .iter()
                .any(|call| call == "session/close")
        );
        let mut previous = first;
        for count in [2, 3] {
            let work = fixture.work(Some(key.clone()), &fixture.cwd);
            let id = fixture
                .host
                .identity
                .observe_accepted_agent_work(
                    &fixture.lifecycle,
                    &fixture.owner,
                    &work,
                    &fixture.claim,
                )
                .unwrap()
                .work_id();
            let custody = Custody {
                host: &fixture.host,
                lifecycle: &fixture.lifecycle,
                accepted: Mutex::default(),
            };
            let selected = started_exclusive(
                fixture
                    .continue_exclusive(
                        work,
                        fixture.claim.clone(),
                        &[svode_agents::SettingValue {
                            setting: "model".into(),
                            value: "next".into(),
                        }],
                        Some(&custody),
                    )
                    .await,
            );
            assert_eq!(selected.canonical().session(), &key);
            assert_eq!(selected.canonical().work_id(), id);
            assert_eq!(selected.canonical().work().space_id(), Some("child"));
            assert_eq!(fixture.lifecycle.status().work.len(), 1);
            assert_eq!(fixture.lifecycle.status().work[0].id, id);
            assert!(fixture.validate_exclusive(&selected).is_ok());
            assert!(fixture.validate_exclusive(&previous).is_err());
            assert_eq!(
                custody.accepted.lock().unwrap().as_slice(),
                &[(key.clone(), selected.canonical().turn_id().to_owned())]
            );
            fixture.assert_publication_at_begin(&selected, count).await;
            fixture.until(|| fixture.prompt_count() == count).await;
            let snapshot = fixture.runtime().watch(&key).unwrap().snapshot;
            assert_eq!(
                snapshot.history.source,
                svode_agents::activity::HistorySource::Replay
            );
            assert!(snapshot.history.available);
            assert!(
                snapshot
                    .items
                    .iter()
                    .any(|item| item.summary.contains("Earlier history"))
            );
            assert_eq!(snapshot.settings[0].current_value, "next");
            // A stale observation cannot close a later writer, nor turn
            // the canonical key into a new/draft session.
            assert!(
                fixture
                    .runtime()
                    .retire_idle_exclusive_writer(&stale)
                    .await
                    .is_err()
            );
            assert!(fixture.validate_exclusive(&selected).is_ok());
            let methods = calls(&fixture.log);
            assert_eq!(
                methods.iter().filter(|call| *call == "session/new").count(),
                1
            );
            assert_eq!(
                methods
                    .iter()
                    .filter(|call| *call == "session/load")
                    .count(),
                count - 1
            );
            assert_eq!(
                methods
                    .iter()
                    .filter(|call| *call == "session/close")
                    .count(),
                count - 1
            );
            assert_eq!(
                methods
                    .iter()
                    .filter(|call| *call == "session/set_config_option")
                    .count(),
                count - 1
            );
            fixture.finish_exclusive(&selected, count).await;
            previous = selected;
        }
        let loaded = calls(Path::new(&format!("{}.loaded", fixture.gate.display())));
        assert_eq!(loaded, vec![key.session_id.clone(), key.session_id.clone()]);
        let pids = calls(Path::new(&format!("{}.load-pids", fixture.gate.display())));
        assert_eq!(pids.len(), 2);
        assert_ne!(pids[0], pids[1]);
        assert!(!key.session_id.starts_with(&format!("new{}-", pids[0])));
        assert!(!key.session_id.starts_with(&format!("new{}-", pids[1])));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_fresh_existing_source_keeps_accepted_work_when_root_unknown()
     {
        let fixture = Fixture::new_native_continued(true);
        fixture.list_session(&fixture.key).await;
        let work = fixture.work(Some(fixture.key.clone()), &fixture.cwd);
        let id = fixture
            .host
            .identity
            .observe_accepted_agent_work(&fixture.lifecycle, &fixture.owner, &work, &fixture.claim)
            .unwrap()
            .work_id();
        let accepted = started_exclusive(
            fixture
                .continue_exclusive(work, fixture.claim.clone(), &[], None)
                .await,
        );
        assert_eq!(accepted.canonical().work_id(), id);
        assert_eq!(accepted.canonical().session(), &fixture.key);
        assert!(accepted.native_root().is_none());
        fixture.assert_publication_at_begin(&accepted, 1).await;
        assert!(fixture.validate(accepted.canonical()).is_ok());
        fixture.until(|| fixture.prompt_count() == 1).await;
        let methods = calls(&fixture.log);
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/load")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "fixture/root-changed")
                .count(),
            1
        );
        assert!(
            !methods
                .iter()
                .any(|call| call == "session/new" || call == "session/close")
        );
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        fixture.finish_exclusive(&accepted, 1).await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_refuses_ordinary_pty_and_competing_old_generation() {
        let fixture = Fixture::new_native_continued(false);
        fixture.list_session(&fixture.key).await;
        let pty = fixture
            .runtime()
            .writers()
            .claim(
                &fixture.key,
                Writer::Pty,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            )
            .unwrap();
        assert!(
            fixture
                .continue_exclusive(
                    fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                    fixture.claim.clone(),
                    &[],
                    None,
                )
                .await
                .is_err()
        );
        drop(pty);
        fixture.open(OpenIntent::Send).await;
        let before = calls(&fixture.log);
        assert!(
            fixture
                .continue_exclusive(
                    fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                    fixture.claim.clone(),
                    &[],
                    None,
                )
                .await
                .is_err()
        );
        assert_eq!(before, calls(&fixture.log));
        fixture
            .runtime()
            .release_session(&fixture.key)
            .await
            .unwrap();
        let first = started_exclusive(
            fixture
                .continue_exclusive(
                    fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                    fixture.claim.clone(),
                    &[],
                    None,
                )
                .await,
        );
        fixture.until(|| fixture.prompt_count() == 1).await;
        fixture.finish_exclusive(&first, 1).await;
        // Both observe the same old idle writer before their initial
        // awaited catalogue reads. Only one can retire it and send.
        let (left, right) = tokio::join!(
            fixture.continue_exclusive(
                fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                &[],
                None,
            ),
            fixture.continue_exclusive(
                fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                &[],
                None,
            ),
        );
        let winner = match (left, right) {
            (Ok(AcceptedExclusiveManagedStart::Started(winner)), Err(_))
            | (Err(_), Ok(AcceptedExclusiveManagedStart::Started(winner))) => winner,
            _ => panic!("exactly one continuation accepted"),
        };
        fixture.until(|| fixture.prompt_count() == 2).await;
        assert!(fixture.validate_exclusive(&winner).is_ok());
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        let methods = calls(&fixture.log);
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/close")
                .count(),
            2
        );
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/load")
                .count(),
            3
        );
        assert!(!methods.iter().any(|call| call == "session/new"));
        fixture.finish_exclusive(&winner, 2).await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_refuses_physical_retarget_during_actual_load() {
        let fixture = Fixture::new_native_continued(false);
        fixture.list_session(&fixture.key).await;
        let wait = PathBuf::from(format!("{}.load-wait", fixture.gate.display()));
        let loaded = PathBuf::from(format!("{}.loaded", fixture.gate.display()));
        std::fs::write(&wait, b"wait").unwrap();
        let (result, _) = tokio::join!(
            fixture.continue_exclusive(
                fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                &[],
                None,
            ),
            async {
                fixture.until(|| loaded.exists()).await;
                std::fs::rename(&fixture.cwd, fixture.root.join("Old")).unwrap();
                write_config(&fixture.cwd, r#"{"name":"Replacement"}"#);
                std::fs::remove_file(wait).unwrap();
            },
        );
        assert!(matches!(result, Err(RuntimeError::AddressDenied)));
        let methods = calls(&fixture.log);
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/load")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/close")
                .count(),
            1
        );
        assert_eq!(fixture.prompt_count(), 0);
        assert!(fixture.runtime().writers().writer(&fixture.key).is_none());
        assert!(fixture.lifecycle.status().work.is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_refuses_changed_launch_after_actual_load() {
        let fixture = Fixture::new_native_continued(false);
        fixture.list_session(&fixture.key).await;
        let wait = PathBuf::from(format!("{}.load-wait", fixture.gate.display()));
        let loaded = PathBuf::from(format!("{}.loaded", fixture.gate.display()));
        std::fs::write(&wait, b"wait").unwrap();
        let (result, _) = tokio::join!(
            fixture.continue_exclusive(
                fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                &[],
                None,
            ),
            async {
                fixture.until(|| loaded.exists()).await;
                fixture.launch_changed.store(true, Ordering::SeqCst);
                std::fs::remove_file(wait).unwrap();
            },
        );
        assert!(result.is_err());
        let methods = calls(&fixture.log);
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/load")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/close")
                .count(),
            1
        );
        assert_eq!(fixture.prompt_count(), 0);
        assert!(fixture.runtime().writers().writer(&fixture.key).is_none());
        assert!(fixture.lifecycle.status().work.is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_resume_only_reopens_exact_original_work() {
        let fixture = Fixture::new_native_continued(false);
        std::fs::write(format!("{}.resume-mode", fixture.gate.display()), b"resume").unwrap();
        fixture.list_session(&fixture.key).await;
        let work = fixture.work(Some(fixture.key.clone()), &fixture.cwd);
        let id = fixture
            .host
            .identity
            .observe_accepted_agent_work(&fixture.lifecycle, &fixture.owner, &work, &fixture.claim)
            .unwrap()
            .work_id();
        let accepted = started_exclusive(
            fixture
                .continue_exclusive(
                    work,
                    fixture.claim.clone(),
                    &[svode_agents::SettingValue {
                        setting: "model".into(),
                        value: "next".into(),
                    }],
                    None,
                )
                .await,
        );
        assert_eq!(accepted.canonical().work_id(), id);
        assert_eq!(accepted.canonical().session(), &fixture.key);
        assert!(fixture.validate_exclusive(&accepted).is_ok());
        fixture.until(|| fixture.prompt_count() == 1).await;
        let snapshot = fixture.runtime().watch(&fixture.key).unwrap().snapshot;
        assert_eq!(
            snapshot.history.source,
            svode_agents::activity::HistorySource::None
        );
        assert!(!snapshot.history.available);
        assert!(
            !snapshot
                .items
                .iter()
                .any(|item| item.summary.contains("Earlier history"))
        );
        assert_eq!(snapshot.settings[0].current_value, "next");
        let methods = calls(&fixture.log);
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/resume")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/set_config_option")
                .count(),
            1
        );
        assert!(
            !methods
                .iter()
                .any(|call| call == "session/new" || call == "session/load")
        );
        fixture.finish_exclusive(&accepted, 1).await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_refuses_replaced_old_physical_source_even_at_same_path() {
        let fixture = Fixture::new_native_continued(false);
        let old = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                    None,
                )
                .await,
        );
        let key = old.canonical().session().clone();
        fixture.until(|| fixture.prompt_count() == 1).await;
        fixture.finish_exclusive(&old, 1).await;
        fixture.list_session(&key).await;
        // The old exact idle writer has the same canonical key and path
        // spelling, but that path now addresses another physical Space.
        std::fs::rename(&fixture.cwd, fixture.root.join("RetiredSpace")).unwrap();
        write_config(&fixture.cwd, r#"{"name":"Replacement"}"#);
        let work = fixture.work(Some(key.clone()), &fixture.cwd);
        let current = fixture
            .host
            .identity
            .observe_accepted_agent_work(&fixture.lifecycle, &fixture.owner, &work, &fixture.claim)
            .unwrap();
        let idle = fixture
            .runtime()
            .observe_idle_exclusive_writer(&key)
            .unwrap()
            .unwrap();
        assert!(!idle.matches_source(&current.exclusive_source()));
        assert!(current.matches_workdir(idle.workdir()));
        let before = calls(&fixture.log);
        assert!(matches!(
            fixture
                .continue_exclusive(work, fixture.claim.clone(), &[], None)
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        assert_eq!(before, calls(&fixture.log));
        assert_eq!(fixture.runtime().writers().writer(&key), Some(Writer::Acp));
        assert!(fixture.lifecycle.status().work.is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_refuses_unstamped_idle_low_level_writer() {
        let fixture = Fixture::new_native_continued(false);
        // The actual low-level first selection may be used for its own
        // isolated owner, but does not record a managed host source.
        let accepted = Arc::new(Mutex::new(None::<svode_agents::SessionTurnWitness>));
        let delivered = accepted.clone();
        let result = fixture
            .host
            .sessions
            .start_session_exclusive_observed(
                fixture.host.client,
                "codex",
                &fixture.cwd,
                &[],
                &[PromptPart::text("Low level")],
                None,
                None,
                None,
                None,
                None,
                Arc::new(move |turn| {
                    *delivered.lock().unwrap() = Some(turn);
                }),
            )
            .await
            .unwrap();
        let svode_agents::host::sessions::SessionStart::Started {
            session: key,
            turn_id,
        } = result
        else {
            panic!("fixture first turn not accepted");
        };
        assert!(accepted.lock().unwrap().is_some());
        fixture.until(|| fixture.prompt_count() == 1).await;
        fixture.reply(1);
        fixture
            .until(|| {
                fixture.runtime().watch(&key).is_ok_and(|sub| {
                    sub.snapshot.turn.phase == TurnPhase::None
                        && sub.snapshot.turn.turn_id.as_deref() == Some(turn_id.as_str())
                })
            })
            .await;
        fixture.list_session(&key).await;
        let work = fixture.work(Some(key.clone()), &fixture.cwd);
        let witness = fixture
            .host
            .identity
            .observe_accepted_agent_work(&fixture.lifecycle, &fixture.owner, &work, &fixture.claim)
            .unwrap();
        assert!(
            !fixture
                .runtime()
                .observe_idle_exclusive_writer(&key)
                .unwrap()
                .unwrap()
                .matches_source(&witness.exclusive_source())
        );
        let before = calls(&fixture.log);
        assert!(matches!(
            fixture
                .continue_exclusive(work, fixture.claim.clone(), &[], None)
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        assert_eq!(before, calls(&fixture.log));
        assert_eq!(fixture.runtime().writers().writer(&key), Some(Writer::Acp));
        assert!(fixture.lifecycle.status().work.is_empty());
        // Ordinary low-level exact cleanup remains available.
        fixture.runtime().release_session(&key).await.unwrap();
        assert!(fixture.runtime().writers().writer(&key).is_none());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn continued_exclusive_native_rechecks_external_liveness_after_actual_load() {
        use std::io::Write;
        let fixture = Fixture::new_native_continued(false);
        let key = SessionKey::from_acp("codex", "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b", true);
        let rollout = fixture.host.catalog.home_dir().join(format!(
            ".codex/sessions/2026/12/08/rollout-2026-12-08T10-00-00-{}.jsonl",
            key.session_id,
        ));
        std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
        let before = (chrono::Utc::now() - chrono::Duration::seconds(10)).to_rfc3339();
        let records = [
            serde_json::json!({"type":"session_meta", "timestamp":before, "payload":{
                "id":key.session_id, "cwd":fixture.cwd, "originator":"codex",
            }}),
            serde_json::json!({"type":"event_msg", "timestamp":before,
                "payload":{"type":"task_complete","turn_id":"old"}}),
        ];
        std::fs::write(&rollout, format!("{}\n{}\n", records[0], records[1])).unwrap();
        fixture.list_session(&key).await;
        let wait = PathBuf::from(format!("{}.load-wait", fixture.gate.display()));
        let loaded = PathBuf::from(format!("{}.loaded", fixture.gate.display()));
        std::fs::write(&wait, b"wait").unwrap();
        let (result, _) = tokio::join!(
            fixture.continue_exclusive(
                fixture.work(Some(key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                &[],
                None,
            ),
            async {
                fixture.until(|| loaded.exists()).await;
                let mut log = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&rollout)
                    .unwrap();
                writeln!(
                    log,
                    "{}",
                    serde_json::json!({"type":"event_msg",
                    "timestamp":chrono::Utc::now().to_rfc3339(),
                    "payload":{"type":"task_started","turn_id":"external"}})
                )
                .unwrap();
                drop(log);
                std::fs::remove_file(wait).unwrap();
            },
        );
        assert!(matches!(result, Err(RuntimeError::AddressDenied)));
        let methods = calls(&fixture.log);
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/load")
                .count(),
            1
        );
        assert_eq!(
            methods
                .iter()
                .filter(|call| *call == "session/close")
                .count(),
            1
        );
        assert_eq!(fixture.prompt_count(), 0);
        assert!(fixture.runtime().writers().writer(&key).is_none());
        assert!(fixture.lifecycle.status().work.is_empty());
        let (target, _) = fixture
            .host
            .catalog
            .read_chat_target(
                fixture.root.to_string_lossy().into_owned(),
                format!("codex:{}", key.session_id),
                OpenIntent::Send,
                &fixture.host.sessions,
                None,
                Some(&key),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(target.turn_open);
        assert_eq!(target.liveness, ExternalLiveness::ExternalActive);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn provisional_exclusive_native_promotes_exact_original_work_and_root_for_fresh_and_draft()
     {
        struct FirstCustody {
            lifecycle: Lifecycle,
            id: u64,
            accepted: Mutex<Vec<(SessionKey, String)>>,
        }
        impl PromptAdmission for FirstCustody {
            fn claim(&self, session: &SessionKey, turn: &str) -> Result<(), AgentRuntimeError> {
                let status = self.lifecycle.status();
                assert!(self.lifecycle.accepted_exclusive_turns().is_empty());
                assert_eq!(status.work.len(), 1);
                assert_eq!(status.work[0].id, self.id);
                assert!(matches!(
                    status.work[0].work,
                    Work::AgentTurn { session: None, .. }
                ));
                self.accepted
                    .lock()
                    .unwrap()
                    .push((session.clone(), turn.to_string()));
                Ok(())
            }
        }

        for mode in [0, 1, 2] {
            let fixture = Fixture::new_native_mode(false, false, mode == 2);
            let draft = if mode == 1 {
                let (hold, key) = fixture.exclusive_draft(fixture.host.client).await;
                Some((hold, Some(key)))
            } else if mode == 2 {
                let draft = fixture
                    .host
                    .sessions
                    .hold_draft_exclusive_prepared(fixture.host.client, "codex", &fixture.cwd)
                    .await;
                assert!(
                    draft.session.is_none(),
                    "deferred actual root, no session yet"
                );
                assert!(fixture.lifecycle.accepted_exclusive_turns().is_empty());
                assert!(!calls(&fixture.log).iter().any(|call| call == "session/new"));
                Some((draft.hold.unwrap(), None))
            } else {
                None
            };
            let work = fixture.work(None, &fixture.cwd);
            let provisional = fixture
                .host
                .identity
                .observe_accepted_agent_work(
                    &fixture.lifecycle,
                    &fixture.owner,
                    &work,
                    &fixture.claim,
                )
                .unwrap();
            let id = provisional.work_id();
            *fixture.observer.promoted_at_begin.lock().unwrap() =
                Some((fixture.lifecycle.clone(), id));
            let custody = Arc::new(FirstCustody {
                lifecycle: fixture.lifecycle.clone(),
                id,
                accepted: Mutex::default(),
            });
            assert_eq!(fixture.prompt_count(), 0);
            let accepted = started_exclusive(
                fixture
                    .start_exclusive(
                        work,
                        fixture.claim.clone(),
                        draft.as_ref().map(|(hold, _)| *hold),
                        Some(custody.clone()),
                    )
                    .await,
            );
            let canonical = accepted.canonical();
            fixture.assert_publication_at_begin(&accepted, 1).await;
            assert_eq!(canonical.work_id(), id);
            assert_eq!(canonical.work().space_id(), Some("child"));
            assert_eq!(fixture.lifecycle.status().work[0].id, id);
            assert_eq!(fixture.lifecycle.status().work.len(), 1);
            assert!(matches!(fixture.lifecycle.status().work[0].work,
                Work::AgentTurn { session: Some(ref key), .. } if key == canonical.session()));
            assert_eq!(
                custody.accepted.lock().unwrap().as_slice(),
                &[(canonical.session().clone(), canonical.turn_id().to_owned())]
            );
            let root = accepted
                .native_root()
                .expect("same live actual native root");
            let checked = accepted
                .validate_native_root(
                    &fixture.host.identity,
                    &fixture.lifecycle,
                    &fixture.owner,
                    &fixture.claim,
                    fixture.runtime(),
                )
                .unwrap();
            assert!(std::ptr::eq(root, checked));
            assert!(
                fixture
                    .runtime()
                    .is_current_exclusive_session_connection_root(root)
            );
            assert!(fixture.validate(canonical).is_ok());
            assert!(
                fixture
                    .host
                    .identity
                    .validate_accepted_agent_work(
                        &fixture.lifecycle,
                        &fixture.owner,
                        &fixture.claim,
                        &provisional
                    )
                    .is_err()
            );
            assert!(
                fixture
                    .runtime()
                    .observe_canonical_session_writer(canonical.session())
                    .is_none()
            );
            let origin =
                crate::agent_sessions::origins::SessionOrigins::for_host(&fixture.host.identity)
                    .lookup(canonical.session())
                    .unwrap()
                    .unwrap();
            assert_eq!(origin.project_id, fixture.address.project_id);
            assert_eq!(origin.space_id.as_deref(), Some("child"));
            fixture.until(|| fixture.prompt_count() == 1).await;
            assert_eq!(
                calls(&fixture.log)
                    .iter()
                    .filter(|call| *call == "session/new")
                    .count(),
                1
            );
            assert_eq!(
                fixture.observer.started.lock().unwrap()[0].turn_id,
                canonical.turn_id()
            );
            if let Some((hold, key)) = draft {
                if let Some(key) = key {
                    assert_eq!(canonical.session(), &key);
                }
                assert!(
                    fixture
                        .start_exclusive(
                            fixture.work(None, &fixture.cwd),
                            fixture.claim.clone(),
                            Some(hold),
                            None
                        )
                        .await
                        .is_err()
                );
                fixture
                    .host
                    .sessions
                    .release_draft(fixture.host.client, hold);
            }

            // Foreign runtime, host, lifecycle and physical claim cannot
            // use this otherwise still live native sample.
            let foreign = Fixture::new();
            let foreign_runtime = AgentRuntime::default();
            assert!(
                accepted
                    .validate_native_root(
                        &fixture.host.identity,
                        &fixture.lifecycle,
                        &fixture.owner,
                        &fixture.claim,
                        &foreign_runtime
                    )
                    .is_err()
            );
            assert!(
                accepted
                    .validate_native_root(
                        &foreign.host.identity,
                        &foreign.lifecycle,
                        &foreign.owner,
                        &foreign.claim,
                        fixture.runtime()
                    )
                    .is_err()
            );
            assert!(
                accepted
                    .validate_native_root(
                        &fixture.host.identity,
                        &fixture.lifecycle,
                        &fixture.owner,
                        &foreign.claim,
                        fixture.runtime()
                    )
                    .is_err()
            );

            // Native currentness alone cannot replace the same physical
            // source/Work. Retargeting the actual registered Space denies.
            write_config(
                &fixture.root,
                r#"{"name":"Root","spaces":[{"id":"child","path":"Other"}]}"#,
            );
            assert!(
                fixture
                    .runtime()
                    .is_current_exclusive_session_connection_root(root)
            );
            assert!(fixture.validate_exclusive(&accepted).is_err());
            write_config(&fixture.root, PROJECT);
            fixture.terminal(canonical, 1).await;
            assert!(fixture.validate_exclusive(&accepted).is_err());
            assert!(
                !fixture
                    .runtime()
                    .is_current_exclusive_session_connection_root(root)
            );
            assert_eq!(fixture.lifecycle.status().work[0].id, id);
            assert!(fixture.observer.ended.lock().unwrap()[0].1.is_some());
            fixture.observer.ended.lock().unwrap()[0].1.take();
            assert!(
                fixture.lifecycle.status().work.is_empty(),
                "proof retains no Work"
            );
            assert!(
                fixture
                    .runtime()
                    .prompt(canonical.session(), &[PromptPart::text("replay")])
                    .is_err()
            );
            assert_eq!(fixture.prompt_count(), 1);
            fixture.runtime().shutdown().await;
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn provisional_exclusive_native_changed_root_preserves_accepted_turn_and_original_hold() {
        let fixture = Fixture::new_native(true);
        let work = fixture.work(None, &fixture.cwd);
        let provisional = fixture
            .host
            .identity
            .observe_accepted_agent_work(&fixture.lifecycle, &fixture.owner, &work, &fixture.claim)
            .unwrap();
        let id = provisional.work_id();
        *fixture.observer.promoted_at_begin.lock().unwrap() = Some((fixture.lifecycle.clone(), id));
        // Actual connection root execs another native image on session/new,
        // after initialize and before admission. It still answers the
        // original request and receives the one ordinary provider turn.
        let accepted = started_exclusive(
            fixture
                .start_exclusive(work, fixture.claim.clone(), None, None)
                .await,
        );
        let canonical = accepted.canonical();
        assert_eq!(canonical.work_id(), id);
        assert!(accepted.native_root().is_none());
        fixture.assert_publication_at_begin(&accepted, 1).await;
        assert!(fixture.validate_exclusive(&accepted).is_err());
        assert!(
            fixture.validate(canonical).is_ok(),
            "lack of native proof is not failed work"
        );
        fixture.until(|| fixture.prompt_count() == 1).await;
        let wire = calls(&fixture.log);
        assert_eq!(
            wire.iter()
                .filter(|call| *call == "fixture/root-changed")
                .count(),
            1
        );
        assert_eq!(wire.iter().filter(|call| *call == "initialize").count(), 1);
        assert_eq!(wire.iter().filter(|call| *call == "session/new").count(), 1);
        assert_eq!(fixture.lifecycle.status().work[0].id, id);
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        assert!(matches!(fixture.lifecycle.status().work[0].work,
            Work::AgentTurn { session: Some(ref key), .. } if key == canonical.session()));
        fixture.terminal(canonical, 1).await;
        assert!(accepted.native_root().is_none());
        assert!(fixture.validate_exclusive(&accepted).is_err());
        assert!(fixture.validate(canonical).is_err());
        assert_eq!(fixture.lifecycle.status().work[0].id, id);
        assert!(fixture.observer.ended.lock().unwrap()[0].1.is_some());
        fixture.observer.ended.lock().unwrap()[0].1.take();
        assert!(fixture.lifecycle.status().work.is_empty());
        assert_eq!(fixture.prompt_count(), 1);
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn accept_native_peer(
        listener: &mut crate::local::AgentListener,
    ) -> crate::local::AcceptedAgent {
        tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("actual native fixture connected")
            .unwrap()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn bind_native_peers(fixture: &Fixture) -> crate::local::AgentListener {
        crate::local::AgentListener::bind_prepared(
            fixture.host.identity.clone(),
            &fixture.owner,
            &fixture.lifecycle,
        )
        .await
        .unwrap()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn matches_native_peer(
        fixture: &Fixture,
        peer: &crate::local::AcceptedAgent,
        turn: &AcceptedExclusiveTurn,
    ) -> bool {
        peer.matches_current_ordinary_peer(
            turn,
            &fixture.lifecycle,
            &fixture.owner,
            &fixture.claim,
            fixture.runtime(),
        )
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn native_union<'a>(
        fixture: &Fixture,
        projects: &ProjectRuntime,
        terminals: &TerminalManager,
        peer: &'a AcceptedAgent,
    ) -> Option<AcceptedNativeCandidate<'a>> {
        peer.unique_current_native_candidate(
            &fixture.host.identity,
            &fixture.lifecycle,
            &fixture.owner,
            projects,
            fixture.runtime(),
            terminals,
        )
        .await
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn actual_native_ordinary_peer_snapshot_and_two_exclusive_work() {
        let fixture = Fixture::new_native_mode_with_peer(false, false, false, true);
        let projects = ProjectRuntime::default();
        let preparation = projects
            .preparation_claim(&fixture.root, fixture.claim.clone())
            .unwrap();
        let terminals = TerminalManager::new(fixture.runtime().writers());
        let mut listener = bind_native_peers(&fixture).await;
        let (hold, key) = fixture.exclusive_draft(fixture.host.client).await;
        // A real root's native child already connected while the selected
        // draft is initialized, before any Work publication.
        let early = accept_native_peer(&mut listener).await;
        assert!(early.ordinary_publications().unwrap().is_empty());
        let first = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None,
                )
                .await,
        );
        assert_eq!(first.canonical().session(), &key);
        let first_peer = accept_native_peer(&mut listener).await;
        let instance = fixture.host.identity.identity().instance_id;
        // One stdio-like peer process, two separate native accepts. Its
        // early stream cannot be refreshed; its distinct later stream
        // can observe the newly published Work.
        assert!(early.native_peer(instance).is_some());
        assert!(early.native_peer(instance) == first_peer.native_peer(instance));
        let first_cut = first_peer.ordinary_publications().unwrap();
        assert_eq!(first_cut.len(), 1);
        assert!(first_cut[0].same_publication(&first));
        assert!(matches_native_peer(&fixture, &first_peer, &first_cut[0]));
        assert!(
            native_union(&fixture, &projects, &terminals, &early)
                .await
                .is_none()
        );
        assert!(
            matches!(native_union(&fixture, &projects, &terminals, &first_peer).await,
            Some(AcceptedNativeCandidate::Ordinary(w)) if std::ptr::eq(w, &first_cut[0]))
        );
        assert!(early.ordinary_publications().unwrap().is_empty());
        assert!(!matches_native_peer(&fixture, &early, &first));

        let (second_hold, second_key) = fixture.exclusive_draft(fixture.host.client).await;
        assert_ne!(second_key, key);
        let second_early = accept_native_peer(&mut listener).await;
        assert_eq!(second_early.ordinary_publications().unwrap().len(), 1);
        assert!(!matches_native_peer(&fixture, &second_early, &first));
        let second = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(second_hold),
                    None,
                )
                .await,
        );
        assert_eq!(second.canonical().session(), &second_key);
        assert_ne!(second.canonical().work_id(), first.canonical().work_id());
        let second_peer = accept_native_peer(&mut listener).await;
        assert!(second_early.native_peer(instance).is_some());
        assert!(second_early.native_peer(instance) == second_peer.native_peer(instance));
        assert!(first_peer.native_peer(instance) != second_peer.native_peer(instance));
        let cut = second_peer.ordinary_publications().unwrap();
        assert_eq!(cut.len(), 2);
        assert!(cut.iter().any(|turn| turn.same_publication(&first)));
        assert!(cut.iter().any(|turn| turn.same_publication(&second)));
        assert!(matches_native_peer(&fixture, &second_peer, &second));
        assert!(!matches_native_peer(&fixture, &second_peer, &first));
        assert!(matches_native_peer(&fixture, &first_peer, &first));
        assert!(!matches_native_peer(&fixture, &first_peer, &second));
        assert!(!matches_native_peer(&fixture, &second_early, &second));
        assert_eq!(first_peer.ordinary_publications().unwrap().len(), 1);
        assert!(
            native_union(&fixture, &projects, &terminals, &second_early)
                .await
                .is_none()
        );
        let selected = native_union(&fixture, &projects, &terminals, &second_peer).await;
        assert!(
            matches!(selected, Some(AcceptedNativeCandidate::Ordinary(w)) if w.same_publication(&second))
        );
        // Pure arbitration over two actual, independently verified positive
        // observations; no claim that the two distinct peers overlap.
        let first_selected = native_union(&fixture, &projects, &terminals, &first_peer)
            .await
            .unwrap();
        let second_selected = selected.unwrap();
        assert!(test_unique_verified_candidate(&[]).is_none());
        assert!(test_unique_verified_candidate(&[first_selected, second_selected]).is_none());
        assert!(test_unique_verified_candidate(&[second_selected, first_selected]).is_none());
        assert!(
            matches!(test_unique_verified_candidate(&[second_selected]), Some(AcceptedNativeCandidate::Ordinary(w)) if w.same_publication(&second))
        );

        // Actual same-account external caller isn't either producer,
        // even with both accepted publications visible at accept.
        let _foreign =
            tokio::net::UnixStream::connect(fixture.host.identity.config_dir().join(".rt/as"))
                .await
                .unwrap();
        let foreign = accept_native_peer(&mut listener).await;
        assert_eq!(foreign.ordinary_publications().unwrap().len(), 2);
        assert!(!matches_native_peer(&fixture, &foreign, &first));
        assert!(!matches_native_peer(&fixture, &foreign, &second));
        assert!(
            native_union(&fixture, &projects, &terminals, &foreign)
                .await
                .is_none()
        );

        // Actual Work stays live, but without the placement's retained
        // claim the union cannot substitute its Work hold or acquire one.
        drop(preparation);
        assert!(matches_native_peer(&fixture, &first_peer, &first));
        assert!(
            native_union(&fixture, &projects, &terminals, &first_peer)
                .await
                .is_none()
        );
        let _preparation = projects
            .preparation_claim(&fixture.root, fixture.claim.clone())
            .unwrap();
        assert!(
            native_union(&fixture, &projects, &terminals, &first_peer)
                .await
                .is_some()
        );

        let other_lifecycle = Lifecycle::new(
            fixture.host.identity.identity().instance_id,
            fixture.lifecycle.status().guarantees,
        );
        assert!(!first_peer.matches_current_ordinary_peer(
            &first,
            &other_lifecycle,
            &fixture.owner,
            &fixture.claim,
            fixture.runtime(),
        ));
        let other_claim = fixture
            .owner
            .claim_project(&fixture.root.join("Other"))
            .unwrap();
        assert!(!first_peer.matches_current_ordinary_peer(
            &first,
            &fixture.lifecycle,
            &fixture.owner,
            &other_claim,
            fixture.runtime(),
        ));
        assert_eq!(fixture.lifecycle.status().work.len(), 2);
        assert_eq!(fixture.prompt_count(), 2);

        // End both actual turns while their original Work holds remain
        // with the ordinary Git/end observer. No peer revives a terminal
        // turn, and the frozen accept snapshots cannot remint anything.
        fixture.reply(1);
        fixture
            .until(|| fixture.observer.ended.lock().unwrap().len() == 2)
            .await;
        assert!(fixture.lifecycle.matches_exclusive_publication(&first));
        assert!(fixture.lifecycle.matches_exclusive_publication(&second));
        assert!(
            fixture
                .observer
                .ended
                .lock()
                .unwrap()
                .iter()
                .all(|(_, hold)| hold.is_some())
        );
        assert!(!matches_native_peer(&fixture, &first_peer, &first));
        assert!(!matches_native_peer(&fixture, &second_peer, &second));
        assert!(
            native_union(&fixture, &projects, &terminals, &first_peer)
                .await
                .is_none()
        );
        assert!(
            native_union(&fixture, &projects, &terminals, &second_peer)
                .await
                .is_none()
        );
        for (_, hold) in fixture.observer.ended.lock().unwrap().iter_mut() {
            hold.take();
        }
        fixture
            .until(|| fixture.lifecycle.status().work.is_empty())
            .await;
        assert_eq!(second_peer.ordinary_publications().unwrap().len(), 2);
        assert!(!matches_native_peer(&fixture, &second_peer, &second));
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler, private socket, PTY and own-account process observation"]
    #[tokio::test]
    async fn actual_native_union_concurrent_ordinary_and_direct_pty() {
        use crate::terminal::{NativeFixture, in_clean_fixture_shell_for};
        let module = module_path!().split_once("::").unwrap().1;
        if !in_clean_fixture_shell_for(
            "actual_native_union_concurrent_ordinary_and_direct_pty",
            &format!("{module}::actual_native_union_concurrent_ordinary_and_direct_pty"),
            false,
        ) {
            return;
        }
        let fixture = Fixture::new_native_mode_with_peer(false, false, false, true);
        let projects = ProjectRuntime::default();
        let _preparation = projects
            .preparation_claim(&fixture.root, fixture.claim.clone())
            .unwrap();
        let terminal = NativeFixture::for_accepting_owner(
            fixture.host.identity.clone(),
            fixture.owner.clone(),
            fixture.lifecycle.clone(),
            &fixture.root,
            &fixture.cwd,
            fixture.runtime().writers(),
        );
        let terminals = terminal.manager();
        let mut listener = bind_native_peers(&fixture).await;
        let session = terminal.start_prepared_direct(&projects, "mixed-union");
        let terminal_first = accept_native_peer(&mut listener).await;
        assert!(terminal_first.ordinary_publications().unwrap().is_empty());
        assert!(terminal_first.routine_publications().unwrap().is_empty());
        let terminal_cut = terminal_first.terminal_publications().unwrap();
        assert_eq!(terminal_cut.len(), 1);
        assert!(
            matches!(native_union(&fixture, &projects, terminals, &terminal_first).await,
            Some(AcceptedNativeCandidate::Terminal(w)) if std::ptr::eq(w, &terminal_cut[0]))
        );

        // The actual second family reaches acceptance on the same
        // host/owner/Lifecycle, with the first Work still live.
        let (hold, _) = fixture.exclusive_draft(fixture.host.client).await;
        let ordinary_early = accept_native_peer(&mut listener).await;
        assert!(ordinary_early.ordinary_publications().unwrap().is_empty());
        assert_eq!(ordinary_early.terminal_publications().unwrap().len(), 1);
        let ordinary = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None,
                )
                .await,
        );
        let ordinary_late = accept_native_peer(&mut listener).await;
        assert_eq!(ordinary_late.ordinary_publications().unwrap().len(), 1);
        assert_eq!(ordinary_late.terminal_publications().unwrap().len(), 1);
        assert!(ordinary_late.routine_publications().unwrap().is_empty());
        assert!(
            native_union(&fixture, &projects, terminals, &ordinary_early)
                .await
                .is_none()
        );
        let ordinary_selected = native_union(&fixture, &projects, terminals, &ordinary_late)
            .await
            .unwrap();
        assert!(
            matches!(ordinary_selected, AcceptedNativeCandidate::Ordinary(w) if w.same_publication(&ordinary))
        );

        // Same actual direct native peer, a new accept seeing both
        // families, while its original frozen request stays unchanged.
        terminal.permit_late_peer("mixed-union");
        let terminal_late = accept_native_peer(&mut listener).await;
        let instance = fixture.host.identity.identity().instance_id;
        assert!(terminal_first.native_peer(instance).is_some());
        assert!(terminal_first.native_peer(instance) == terminal_late.native_peer(instance));
        assert_eq!(terminal_late.ordinary_publications().unwrap().len(), 1);
        assert_eq!(terminal_late.terminal_publications().unwrap().len(), 1);
        assert!(terminal_first.ordinary_publications().unwrap().is_empty());
        let terminal_selected = native_union(&fixture, &projects, terminals, &terminal_late)
            .await
            .unwrap();
        assert!(
            matches!(terminal_selected, AcceptedNativeCandidate::Terminal(w) if w.same_publication(&terminal_cut[0]))
        );
        assert_eq!(fixture.lifecycle.status().work.len(), 2);
        // Pure mixed-family ambiguous-result arbitration using the two
        // actual positive observations, not a simulated native overlap.
        assert!(test_unique_verified_candidate(&[ordinary_selected, terminal_selected]).is_none());
        assert!(test_unique_verified_candidate(&[terminal_selected, ordinary_selected]).is_none());

        let _foreign_socket =
            tokio::net::UnixStream::connect(fixture.host.identity.config_dir().join(".rt/as"))
                .await
                .unwrap();
        let foreign = accept_native_peer(&mut listener).await;
        assert_eq!(foreign.ordinary_publications().unwrap().len(), 1);
        assert_eq!(foreign.terminal_publications().unwrap().len(), 1);
        assert!(
            native_union(&fixture, &projects, terminals, &foreign)
                .await
                .is_none()
        );

        terminal.finish_prepared_direct("mixed-union", &session);
        assert!(
            native_union(&fixture, &projects, terminals, &terminal_first)
                .await
                .is_none()
        );
        assert!(
            native_union(&fixture, &projects, terminals, &terminal_late)
                .await
                .is_none()
        );
        assert!(
            matches!(native_union(&fixture, &projects, terminals, &ordinary_late).await,
            Some(AcceptedNativeCandidate::Ordinary(w)) if w.same_publication(&ordinary))
        );
        fixture.finish_exclusive(&ordinary, 1).await;
        assert!(
            native_union(&fixture, &projects, terminals, &ordinary_late)
                .await
                .is_none()
        );
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn actual_native_ordinary_peer_loses_physical_and_peer_generation() {
        let fixture = Fixture::new_native_mode_with_peer(false, false, false, true);
        let projects = ProjectRuntime::default();
        let _preparation = projects
            .preparation_claim(&fixture.root, fixture.claim.clone())
            .unwrap();
        let terminals = TerminalManager::new(fixture.runtime().writers());
        let mut listener = bind_native_peers(&fixture).await;
        let (hold, _) = fixture.exclusive_draft(fixture.host.client).await;
        let _early = accept_native_peer(&mut listener).await;
        let turn = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None,
                )
                .await,
        );
        let peer = accept_native_peer(&mut listener).await;
        assert!(matches_native_peer(&fixture, &peer, &turn));
        assert!(
            native_union(&fixture, &projects, &terminals, &peer)
                .await
                .is_some()
        );

        // A registered Space that now names another physical directory
        // cannot be used as the old accepted work source.
        write_config(
            &fixture.root,
            r#"{"name":"Root","spaces":[{"id":"child","path":"Other"}]}"#,
        );
        assert!(!matches_native_peer(&fixture, &peer, &turn));
        assert!(
            native_union(&fixture, &projects, &terminals, &peer)
                .await
                .is_none()
        );
        write_config(&fixture.root, PROJECT);
        assert!(matches_native_peer(&fixture, &peer, &turn));
        assert!(
            native_union(&fixture, &projects, &terminals, &peer)
                .await
                .is_some()
        );
        std::fs::write(fixture._temp.path().join("peer-end"), b"end child").unwrap();
        fixture
            .until(|| {
                peer.native_peer(fixture.host.identity.identity().instance_id)
                    .is_none()
            })
            .await;
        assert!(!matches_native_peer(&fixture, &peer, &turn));
        assert!(
            native_union(&fixture, &projects, &terminals, &peer)
                .await
                .is_none()
        );
        // Only the actual peer left. Ordinary producer and original hold
        // are still live, with the same accepted publication.
        assert!(fixture.validate_exclusive(&turn).is_ok());
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        fixture.finish_exclusive(&turn, 1).await;
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn actual_native_ordinary_peer_unknown_root_keeps_only_ordinary_turn() {
        let fixture = Fixture::new_native_mode_with_peer(true, false, false, true);
        let projects = ProjectRuntime::default();
        let _preparation = projects
            .preparation_claim(&fixture.root, fixture.claim.clone())
            .unwrap();
        let terminals = TerminalManager::new(fixture.runtime().writers());
        let mut listener = bind_native_peers(&fixture).await;
        let (hold, _) = fixture.exclusive_draft(fixture.host.client).await;
        let _early = accept_native_peer(&mut listener).await;
        let turn = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None,
                )
                .await,
        );
        let peer = accept_native_peer(&mut listener).await;
        let cut = peer.ordinary_publications().unwrap();
        assert_eq!(cut.len(), 1);
        assert!(cut[0].same_publication(&turn));
        assert!(cut[0].native_root().is_none());
        assert!(
            peer.native_peer(fixture.host.identity.identity().instance_id)
                .is_some()
        );
        assert!(!matches_native_peer(&fixture, &peer, &turn));
        assert!(
            native_union(&fixture, &projects, &terminals, &peer)
                .await
                .is_none()
        );
        assert!(fixture.validate(turn.canonical()).is_ok());
        assert!(fixture.lifecycle.matches_exclusive_publication(&turn));
        fixture.finish_exclusive(&turn, 1).await;
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn actual_native_ordinary_peer_does_not_survive_root_replacement() {
        let fixture = Fixture::new_native_mode_with_peer(false, false, false, true);
        let projects = ProjectRuntime::default();
        let _preparation = projects
            .preparation_claim(&fixture.root, fixture.claim.clone())
            .unwrap();
        let terminals = TerminalManager::new(fixture.runtime().writers());
        let mut listener = bind_native_peers(&fixture).await;
        let (hold, _) = fixture.exclusive_draft(fixture.host.client).await;
        let _early = accept_native_peer(&mut listener).await;
        let turn = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None,
                )
                .await,
        );
        let peer = accept_native_peer(&mut listener).await;
        assert!(matches_native_peer(&fixture, &peer, &turn));
        assert!(
            native_union(&fixture, &projects, &terminals, &peer)
                .await
                .is_some()
        );
        std::fs::write(
            format!("{}.change-during-prompt", fixture.gate.display()),
            b"exec",
        )
        .unwrap();
        fixture
            .until(|| {
                calls(&fixture.log)
                    .iter()
                    .any(|call| call == "fixture/root-changed")
            })
            .await;
        // The child has the same connecting process and the same parent
        // PID; changed loaded root is not the initialized generation.
        assert!(
            peer.native_peer(fixture.host.identity.identity().instance_id)
                .is_some()
        );
        assert!(!matches_native_peer(&fixture, &peer, &turn));
        assert!(
            native_union(&fixture, &projects, &terminals, &peer)
                .await
                .is_none()
        );
        assert!(fixture.validate(turn.canonical()).is_ok());
        assert!(fixture.lifecycle.matches_exclusive_publication(&turn));
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        fixture.finish_exclusive(&turn, 1).await;
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn provisional_exclusive_native_publication_rechecks_root_changed_during_prompt() {
        let fixture = Fixture::new_native(false);
        assert!(fixture.lifecycle.accepted_exclusive_turns().is_empty());
        let accepted = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                    None,
                )
                .await,
        );
        fixture.assert_publication_at_begin(&accepted, 1).await;
        fixture.until(|| fixture.prompt_count() == 1).await;
        let publication = fixture.lifecycle.accepted_exclusive_turns().pop().unwrap();
        let original_root = publication.native_root().unwrap();
        assert!(fixture.validate_exclusive(&publication).is_ok());
        std::fs::write(
            format!("{}.change-during-prompt", fixture.gate.display()),
            b"exec",
        )
        .unwrap();
        fixture
            .until(|| {
                calls(&fixture.log)
                    .iter()
                    .any(|call| call == "fixture/root-changed")
            })
            .await;
        assert!(
            !fixture
                .runtime()
                .is_current_exclusive_session_connection_root(original_root)
        );
        assert!(fixture.validate_exclusive(&publication).is_err());
        assert!(
            fixture.validate(publication.canonical()).is_ok(),
            "ordinary prompt still active"
        );
        assert!(
            fixture
                .lifecycle
                .matches_exclusive_publication(&publication)
        );
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        assert!(fixture.lifecycle.accepted_exclusive_turns()[0].same_publication(&publication));
        assert!(
            fixture
                .runtime()
                .prompt(
                    publication.canonical().session(),
                    &[PromptPart::text("replay")]
                )
                .is_err()
        );
        assert_eq!(fixture.prompt_count(), 1);
        fixture.finish_exclusive(&publication, 1).await;
        assert!(fixture.validate_exclusive(&publication).is_err());
        assert!(fixture.lifecycle.status().work.is_empty());
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn provisional_exclusive_native_refuses_foreign_shared_and_retargeted_selection_without_retry()
     {
        struct Retarget(PathBuf);
        impl PromptAdmission for Retarget {
            fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
                write_config(
                    &self.0,
                    r#"{"name":"Root","spaces":[{"id":"child","path":"Other"}]}"#,
                );
                Ok(())
            }
        }
        let fixture = Fixture::new_native(false);
        // The shared original Work/source owner also refuses a canonical
        // (rather than provisional) Work and a foreign physical claim.
        let wrong = Fixture::new();
        assert!(matches!(
            fixture
                .start_exclusive(
                    fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                    None,
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        assert!(matches!(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    wrong.claim.clone(),
                    None,
                    None,
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        assert!(matches!(
            start_provisional_managed_exclusive(
                &fixture.host,
                wrong.host.identity.clone(),
                &fixture.lifecycle,
                &fixture.owner,
                fixture.work(None, &fixture.cwd),
                fixture.claim.clone(),
                &[],
                &[PromptPart::text("foreign host")],
                None,
                None,
                None,
            )
            .await,
            Err(RuntimeError::AddressDenied)
        ));
        let unavailable = fixture
            .lifecycle
            .admit_in_project(
                Work::AgentTurn {
                    agent: "pi".into(),
                    session: None,
                    cwd: fixture.cwd.clone(),
                },
                Some(fixture.address.clone()),
            )
            .unwrap();
        assert!(matches!(
            fixture
                .start_exclusive(unavailable, fixture.claim.clone(), None, None)
                .await,
            Ok(AcceptedExclusiveManagedStart::Unavailable {
                reason: LaunchUnavailable::NotSupported
            })
        ));
        assert!(fixture.lifecycle.status().work.is_empty());
        assert!(fixture.lifecycle.accepted_exclusive_turns().is_empty());
        assert!(calls(&fixture.log).is_empty());
        let foreign = fixture.host.sessions.open_client();
        let (foreign_hold, _) = fixture.exclusive_draft(foreign).await;
        assert!(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(foreign_hold),
                    None
                )
                .await
                .is_err()
        );
        fixture.host.sessions.release_draft(foreign, foreign_hold);

        let (shared_hold, shared_key) = fixture.draft(fixture.host.client).await;
        assert!(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(shared_hold),
                    None
                )
                .await
                .is_err()
        );
        assert_eq!(
            fixture.host.sessions.draft_session_for(
                fixture.host.client,
                shared_hold,
                "codex",
                &fixture.cwd
            ),
            Some(shared_key)
        );
        fixture
            .host
            .sessions
            .release_draft(fixture.host.client, shared_hold);

        let (hold, key) = fixture.exclusive_draft(fixture.host.client).await;
        assert!(
            fixture
                .start(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None
                )
                .await
                .is_err()
        );
        assert_eq!(
            fixture.host.sessions.draft_session_for(
                fixture.host.client,
                hold,
                "codex",
                &fixture.cwd
            ),
            Some(key.clone())
        );
        assert!(matches!(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    Some(Arc::new(Retarget(fixture.root.clone())))
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        fixture
            .until(|| fixture.runtime().writers().writer(&key).is_none())
            .await;
        assert!(fixture.lifecycle.status().work.is_empty());
        assert!(fixture.lifecycle.accepted_exclusive_turns().is_empty());
        assert_eq!(fixture.prompt_count(), 0);
        assert!(fixture.observer.started.lock().unwrap().is_empty());

        // Restoration is not a second attempt on the spent original
        // exclusive acquisition. Even another accepted Work cannot revive it.
        write_config(&fixture.root, PROJECT);
        assert!(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None
                )
                .await
                .is_err()
        );
        assert!(
            fixture
                .start(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None
                )
                .await
                .is_err()
        );
        assert!(fixture.lifecycle.status().work.is_empty());
        assert!(fixture.lifecycle.accepted_exclusive_turns().is_empty());
        assert_eq!(fixture.prompt_count(), 0);
        fixture
            .host
            .sessions
            .release_draft(fixture.host.client, hold);
        fixture.runtime().shutdown().await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[ignore = "requires native Unix compiler and own-account process observation (macOS signing where applicable)"]
    #[tokio::test]
    async fn provisional_exclusive_native_stop_invalidates_root_not_the_retained_work() {
        let fixture = Fixture::new_native(false);
        let accepted = started_exclusive(
            fixture
                .start_exclusive(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                    None,
                )
                .await,
        );
        let canonical = accepted.canonical();
        let root = accepted.native_root().unwrap();
        assert!(fixture.validate_exclusive(&accepted).is_ok());
        fixture.until(|| fixture.prompt_count() == 1).await;
        let current = fixture.lifecycle.status();
        assert_eq!(current.work[0].id, canonical.work_id());
        assert!(
            fixture
                .lifecycle
                .stop_for_update(Some(&current.confirmation))
        );
        assert!(fixture.validate_exclusive(&accepted).is_err());
        assert!(
            fixture
                .runtime()
                .is_current_exclusive_session_connection_root(root)
        );
        assert_eq!(fixture.lifecycle.status().work[0].id, canonical.work_id());
        fixture.terminal(canonical, 1).await;
        assert!(fixture.validate_exclusive(&accepted).is_err());
        assert_eq!(fixture.lifecycle.status().work[0].id, canonical.work_id());
        fixture.observer.ended.lock().unwrap()[0].1.take();
        assert!(fixture.lifecycle.status().work.is_empty());
        fixture.runtime().shutdown().await;
    }

    #[tokio::test]
    async fn provisional_managed_native_promotes_same_work_before_first_prompt_fresh_and_draft() {
        for use_draft in [false, true] {
            let fixture = Fixture::new();
            let draft = if use_draft {
                Some(fixture.draft(fixture.host.client).await)
            } else {
                None
            };
            let work = fixture.work(None, &fixture.cwd);
            let provisional = fixture
                .host
                .identity
                .observe_accepted_agent_work(
                    &fixture.lifecycle,
                    &fixture.owner,
                    &work,
                    &fixture.claim,
                )
                .unwrap();
            assert!(matches!(
                provisional.work(),
                Work::AgentTurn { session: None, .. }
            ));
            let id = provisional.work_id();
            let before = fixture.lifecycle.status();
            *fixture.observer.promoted_at_begin.lock().unwrap() =
                Some((fixture.lifecycle.clone(), id));
            if let Some((_, key)) = &draft {
                assert!(
                    fixture
                        .runtime()
                        .observe_canonical_session_writer(key)
                        .is_none()
                );
            }
            assert_eq!(fixture.prompt_count(), 0);
            let first = started(
                fixture
                    .start(
                        work,
                        fixture.claim.clone(),
                        draft.as_ref().map(|(hold, _)| *hold),
                        None,
                    )
                    .await,
            );
            fixture.until(|| fixture.prompt_count() == 1).await;
            assert!(fixture.lifecycle.accepted_exclusive_turns().is_empty());
            assert!(
                fixture.observer.publications_at_begin.lock().unwrap()[0]
                    .1
                    .is_empty()
            );
            if let Some((hold, key)) = draft {
                assert_eq!(first.session(), &key);
                fixture
                    .host
                    .sessions
                    .release_draft(fixture.host.client, hold);
            }
            assert_eq!(first.work_id(), id);
            assert_eq!(first.work().space_id(), Some("child"));
            let origin =
                crate::agent_sessions::origins::SessionOrigins::for_host(&fixture.host.identity)
                    .lookup(first.session())
                    .unwrap()
                    .unwrap();
            assert_eq!(origin.project_id, fixture.address.project_id);
            assert_eq!(origin.space_id.as_deref(), Some("child"));
            assert!(fixture.validate(&first).is_ok());
            assert!(
                fixture
                    .host
                    .identity
                    .validate_accepted_agent_work(
                        &fixture.lifecycle,
                        &fixture.owner,
                        &fixture.claim,
                        &provisional
                    )
                    .is_err()
            );
            let current = fixture.lifecycle.status();
            assert_eq!(current.work[0].id, id);
            assert_ne!(current.confirmation, before.confirmation);
            assert!(
                !fixture
                    .lifecycle
                    .stop_for_update(Some(&before.confirmation))
            );
            assert_eq!(
                calls(&fixture.log)
                    .iter()
                    .filter(|call| *call == "session/new")
                    .count(),
                1
            );

            // Terminal revokes the producer even when the existing Git
            // observer keeps the same original Work through settlement.
            fixture.terminal(&first, 1).await;
            assert!(fixture.validate(&first).is_err());
            assert_eq!(fixture.lifecycle.status().work[0].id, id);
            fixture.observer.ended.lock().unwrap()[0].1.take();
            assert!(fixture.lifecycle.status().work.is_empty());
            fixture.runtime().shutdown().await;
        }
    }

    #[tokio::test]
    async fn provisional_managed_native_refuses_foreign_draft_and_retarget_during_custody() {
        struct Retarget(PathBuf);
        impl PromptAdmission for Retarget {
            fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
                write_config(
                    &self.0,
                    r#"{"name":"Root","spaces":[{"id":"child","path":"Other"}]}"#,
                );
                Ok(())
            }
        }
        let fixture = Fixture::new();
        let foreign = fixture.host.sessions.open_client();
        let (foreign_hold, _) = fixture.draft(foreign).await;
        assert!(
            fixture
                .start(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(foreign_hold),
                    None,
                )
                .await
                .is_err()
        );
        fixture.host.sessions.release_draft(foreign, foreign_hold);
        let (hold, key) = fixture.draft(fixture.host.client).await;
        assert!(matches!(
            fixture
                .start(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    Some(Arc::new(Retarget(fixture.root.clone()))),
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        assert!(fixture.lifecycle.status().work.is_empty());
        assert_eq!(fixture.prompt_count(), 0);
        assert!(fixture.observer.started.lock().unwrap().is_empty());
        assert!(
            fixture
                .runtime()
                .observe_canonical_session_writer(&key)
                .is_none()
        );

        // The established pre-existing draft was not consumed on refusal.
        // Explicitly retry with a new accepted Work only after restoring its
        // exact source; the refused Work cannot be revived.
        write_config(&fixture.root, PROJECT);
        let first = started(
            fixture
                .start(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    Some(hold),
                    None,
                )
                .await,
        );
        assert_eq!(first.session(), &key);
        fixture.until(|| fixture.prompt_count() == 1).await;
        fixture.terminal(&first, 1).await;
        fixture.observer.ended.lock().unwrap()[0].1.take();
        fixture
            .host
            .sessions
            .release_draft(fixture.host.client, hold);
        fixture.runtime().shutdown().await;
        assert!(fixture.lifecycle.status().work.is_empty());
    }

    #[tokio::test]
    async fn provisional_managed_native_refuses_stop_and_routine_protection_without_dispatch() {
        use svode_core::routines::boot_witness::RoutineBootScope;
        use svode_core::routines::model::{
            RoutineExecutionOwner, RoutineOwnerDescriptor, RoutineOwnerKind,
        };
        struct StopDuringCustody(Lifecycle);
        impl PromptAdmission for StopDuringCustody {
            fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
                let confirmation = self.0.status().confirmation;
                assert!(self.0.stop_for_update(Some(&confirmation)));
                Ok(())
            }
        }
        let fixture = Fixture::new();
        let work = fixture.work(None, &fixture.cwd);
        let observed = fixture
            .host
            .identity
            .observe_accepted_agent_work(&fixture.lifecycle, &fixture.owner, &work, &fixture.claim)
            .unwrap();
        let scope = RoutineBootScope {
            project_id: fixture.address.project_id.clone(),
            owner: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Space,
                space_id: "child".into(),
                owner_path: ".".into(),
            },
            runtime: RoutineExecutionOwner {
                machine_id: fixture.address.machine_id,
                instance_id: fixture.host.identity.identity().instance_id,
            },
            routine_id: "routine".into(),
            routine_run_id: "run".into(),
            launch_id: "launch".into(),
        };
        let scope_id = uuid::Uuid::new_v4();
        let protected = fixture
            .lifecycle
            .protect_routine_work(
                &work,
                observed.project(),
                observed.work(),
                &fixture.claim,
                &fixture.root,
                &scope,
                scope_id,
            )
            .unwrap();
        assert!(matches!(
            fixture.start(work, fixture.claim.clone(), None, None).await,
            Err(RuntimeError::AddressDenied)
        ));
        // No ordinary first send or release can consume the Routine's
        // separately protected Work or bypass Stop/Update.
        assert!(protected.matches(&fixture.claim, &scope, scope_id));
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        assert!(
            !fixture
                .lifecycle
                .stop_for_update(Some(&fixture.lifecycle.status().confirmation))
        );
        assert_eq!(fixture.prompt_count(), 0);
        fixture.runtime().shutdown().await;

        let fixture = Fixture::new();
        assert!(matches!(
            fixture
                .start(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                    Some(Arc::new(StopDuringCustody(fixture.lifecycle.clone()))),
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        assert!(fixture.lifecycle.status().stopping);
        assert!(fixture.lifecycle.status().work.is_empty());
        assert!(fixture.observer.started.lock().unwrap().is_empty());
        fixture.runtime().shutdown().await;
        assert_eq!(fixture.prompt_count(), 0);
    }

    #[tokio::test]
    async fn canonical_managed_native_claimed_continuation_revokes_exact_turn_even_with_git_hold() {
        let fixture = Fixture::new();
        let custody = Custody {
            host: &fixture.host,
            lifecycle: &fixture.lifecycle,
            accepted: Mutex::default(),
        };
        fixture.open(OpenIntent::Confirmed).await;
        assert_eq!(fixture.prompt_count(), 0);
        let first = fixture
            .prompt(
                fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                Some(&custody),
            )
            .await
            .unwrap();
        fixture.until(|| fixture.prompt_count() == 1).await;
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        assert_eq!(fixture.lifecycle.status().work[0].id, first.work_id());
        assert_eq!(first.work().space_id(), Some("child"));
        assert_eq!(
            custody.accepted.lock().unwrap().as_slice(),
            &[(fixture.key.clone(), first.turn_id().to_owned())]
        );
        let started = fixture.observer.started.lock().unwrap().clone();
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].turn_id, first.turn_id());
        assert_eq!(started[0].mark, Some(TurnMark::AgentCommits));
        assert!(fixture.validate(&first).is_ok());
        let foreign_runtime = AgentRuntime::default();
        assert!(
            first
                .validate(
                    &fixture.host.identity,
                    &fixture.lifecycle,
                    &fixture.owner,
                    &fixture.claim,
                    &foreign_runtime
                )
                .is_err()
        );
        // Exact physical source changes while the provider still runs.
        write_config(
            &fixture.root,
            r#"{"name":"Root","spaces":[{"id":"child","path":"Other"}]}"#,
        );
        assert!(fixture.validate(&first).is_err());
        fixture.terminal(&first, 1).await;
        // Existing Git observer retains the same original Work. Terminal
        // projection revokes immediately, not only after that hold drops.
        assert!(fixture.observer.ended.lock().unwrap()[0].1.is_some());
        assert_eq!(fixture.lifecycle.status().work.len(), 1);
        write_config(&fixture.root, PROJECT);
        assert!(fixture.validate(&first).is_err());
        fixture.observer.ended.lock().unwrap()[0].1.take();
        assert!(fixture.lifecycle.status().work.is_empty());

        let second = fixture
            .prompt(
                fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                None,
            )
            .await
            .unwrap();
        fixture.until(|| fixture.prompt_count() == 2).await;
        assert_ne!(first.turn_id(), second.turn_id());
        assert_ne!(first.work_id(), second.work_id());
        assert!(fixture.validate(&second).is_ok());
        assert!(fixture.validate(&first).is_err());
        // Actual Lifecycle Stop/Update invalidates current producer before
        // projection termination, without adding or ending work by itself.
        let confirmation = fixture.lifecycle.status().confirmation;
        assert!(fixture.lifecycle.stop_for_update(Some(&confirmation)));
        assert!(fixture.validate(&second).is_err());
        fixture.terminal(&second, 2).await;
        fixture.observer.ended.lock().unwrap()[1].1.take();
        assert!(fixture.lifecycle.status().work.is_empty());
        fixture.runtime().shutdown().await;
        assert_eq!(fixture.prompt_count(), 2);
    }

    #[tokio::test]
    async fn canonical_managed_native_refuses_readonly_provisional_wrong_and_retired_sources() {
        let fixture = Fixture::new();
        let refused = |result: Result<AcceptedCanonicalTurn, RuntimeError>| {
            assert!(result.is_err());
        };
        fixture.open(OpenIntent::Read).await;
        refused(
            fixture
                .prompt(
                    fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                )
                .await,
        );
        assert_eq!(fixture.prompt_count(), 0);
        fixture.open(OpenIntent::Confirmed).await;
        refused(
            fixture
                .prompt(
                    fixture.work(None, &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                )
                .await,
        );
        refused(
            fixture
                .prompt(
                    fixture.work(
                        Some(SessionKey::from_acp("codex", "not-open", true)),
                        &fixture.cwd,
                    ),
                    fixture.claim.clone(),
                    None,
                )
                .await,
        );
        refused(
            fixture
                .prompt(
                    fixture.work(Some(fixture.key.clone()), &fixture.root.join("Other")),
                    fixture.claim.clone(),
                    None,
                )
                .await,
        );
        let foreign_claim = fixture
            .owner
            .claim_project(&fixture.root.join("Other"))
            .unwrap();
        refused(
            fixture
                .prompt(
                    fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                    foreign_claim,
                    None,
                )
                .await,
        );
        assert_eq!(fixture.prompt_count(), 0);
        assert_eq!(fixture.host.prepared.load(Ordering::SeqCst), 0);
        assert!(fixture.lifecycle.status().work.is_empty());
        fixture
            .runtime()
            .release_session(&fixture.key)
            .await
            .unwrap();
        refused(
            fixture
                .prompt(
                    fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                    fixture.claim.clone(),
                    None,
                )
                .await,
        );
        assert_eq!(fixture.prompt_count(), 0);
        assert!(fixture.lifecycle.status().work.is_empty());
        fixture.runtime().shutdown().await;
    }
    #[tokio::test]
    async fn canonical_managed_native_stop_during_custody_cannot_start_a_provider_task() {
        struct StopDuringCustody<'a>(&'a Lifecycle);
        impl PromptAdmission for StopDuringCustody<'_> {
            fn claim(&self, _: &SessionKey, _: &str) -> Result<(), AgentRuntimeError> {
                let confirmation = self.0.status().confirmation;
                assert!(self.0.stop_for_update(Some(&confirmation)));
                Ok(())
            }
        }
        let fixture = Fixture::new();
        fixture.open(OpenIntent::Confirmed).await;
        let result = fixture
            .prompt(
                fixture.work(Some(fixture.key.clone()), &fixture.cwd),
                fixture.claim.clone(),
                Some(&StopDuringCustody(&fixture.lifecycle)),
            )
            .await;
        assert!(matches!(result, Err(RuntimeError::AddressDenied)));
        assert!(fixture.lifecycle.status().stopping);
        assert!(fixture.lifecycle.status().work.is_empty());
        assert!(fixture.observer.started.lock().unwrap().is_empty());
        assert_eq!(
            fixture
                .runtime()
                .watch(&fixture.key)
                .unwrap()
                .snapshot
                .turn
                .phase,
            TurnPhase::None
        );
        fixture.runtime().shutdown().await;
        assert_eq!(fixture.prompt_count(), 0);
    }
}

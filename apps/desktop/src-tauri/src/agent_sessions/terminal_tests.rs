use std::fs;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use svode_agents::catalog::{ListedSession, SessionList};
use svode_agents::identity::SessionKey;
use svode_agents::writer::{
    ExternalLiveness, UnknownLiveness, Writer, WriterClaim, WriterRegistry,
};
use svode_core::agent_adapters::AgentAdapterKind;
use svode_runtime::agent_sessions::catalog::{AgentSession, AgentSessionsListResult};
use svode_runtime::agent_sessions::terminal_evidence::{
    AgentTerminalSurface, CurrentPtySession, LivePtyProcesses, PtyProcess,
};
use svode_runtime::agent_sessions::test_support::{
    chat_liveness, local_catalog, observe_terminals, seed_acp,
};
use svode_runtime::agent_sessions::{AgentSessionCatalog, CatalogTerminals, native_writer_key};

use crate::AppError;
use svode_runtime::terminal::TerminalManager;

struct CodexInventory<'a> {
    terminals: &'a TerminalManager,
    cwd: &'a Path,
    started: DateTime<Utc>,
}

impl CatalogTerminals for CodexInventory<'_> {
    fn list_agent_surfaces(&self) -> Result<Vec<AgentTerminalSurface>, AppError> {
        self.terminals.list_agent_surfaces()
    }

    fn live_pty_processes(&self) -> Result<Vec<LivePtyProcesses>, AppError> {
        Ok(vec![LivePtyProcesses {
            pty_id: "pty-a".to_owned(),
            cwd: self.cwd.to_string_lossy().into_owned(),
            processes: vec![PtyProcess {
                pid: 1,
                depth: 1,
                start_time: self.started.timestamp() as u64,
                name: "codex".to_owned(),
                command_names: Vec::new(),
            }],
        }])
    }

    fn follow_current_sessions(&self, current: &[CurrentPtySession]) -> Result<(), AppError> {
        self.terminals.follow_current_sessions(current)
    }
}

const T1: &str = "00000000-0000-4000-8000-000000000001";
const T2: &str = "00000000-0000-4000-8000-000000000002";

fn write(path: &Path, data: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, data).expect("write fixture");
}

fn write_record(records: &Path, file_pid: u32, record: serde_json::Value) {
    write(
        &records.join(format!("{file_pid}.json")),
        &record.to_string(),
    );
}

fn record(pid: u32, session_id: &str, started_at: DateTime<Utc>) -> serde_json::Value {
    serde_json::json!({
        "pid": pid,
        "sessionId": session_id,
        "cwd": "/tmp/project",
        "startedAt": started_at.timestamp_millis(),
        "procStart": "Sun Oct 18 05:34:13 2026",
        "kind": "interactive",
        "status": "idle",
    })
}

fn project_with_claude_sessions(
    home: &Path,
    project: &Path,
    state: &AgentSessionCatalog,
    ids: &[&str],
) {
    write(
        &project.join(".svode/config.json"),
        &serde_json::json!({ "name": "Project", "spaces": [] }).to_string(),
    );
    write(
        &home.join(".claude").join("projects/p/s1.jsonl"),
        &(serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": "Prepare report\n\n<!-- svode-launch:launch-1 -->"
            },
            "timestamp": "2026-10-18T10:00:00Z"
        })
        .to_string()
            + "\n"
            + &serde_json::json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "done" }],
                    "stop_reason": "end_turn"
                },
                "timestamp": "2026-10-18T10:01:00Z"
            })
            .to_string()),
    );
    let list = SessionList {
        sessions: ids
            .iter()
            .map(|id| ListedSession {
                key: SessionKey::from_acp("claude-code", id, true),
                cwd: project.to_path_buf(),
                title: Some(format!("Session {id}")),
                updated_at: Some("2026-10-18T10:00:00Z".to_string()),
            })
            .collect(),
        ..Default::default()
    };
    seed_acp(state, "claude-code", list);
}

fn list(
    state: &AgentSessionCatalog,
    project: &Path,
    terminals: &TerminalManager,
) -> AgentSessionsListResult {
    observe_terminals(state, terminals);
    state
        .list_for_reentry(
            project.to_string_lossy().into_owned(),
            terminals.list_agent_surfaces().unwrap(),
        )
        .expect("list sessions")
}

fn by_id<'a>(result: &'a AgentSessionsListResult, id: &str) -> &'a AgentSession {
    result
        .sessions
        .iter()
        .find(|session| session.id == id)
        .unwrap_or_else(|| panic!("no session {id}"))
}

fn pty_of(session: &AgentSession) -> Option<&str> {
    session
        .runtime
        .as_ref()
        .filter(|runtime| runtime.live)
        .and_then(|runtime| runtime.pty_id.as_deref())
}

fn liveness(
    state: &AgentSessionCatalog,
    project: &Path,
    terminals: &TerminalManager,
    id: &str,
) -> ExternalLiveness {
    chat_liveness(state, project, id, terminals.list_agent_surfaces().unwrap())
}

fn claude_key(id: &str) -> SessionKey {
    native_writer_key(&AgentAdapterKind::ClaudeCode.id(), id)
}

fn acp_claim(writers: &WriterRegistry, id: &str) -> WriterClaim {
    writers
        .claim(
            &claude_key(id),
            Writer::Acp,
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
        )
        .expect("the chat writes the session")
}

#[test]
fn a_live_terminal_follows_the_claude_code_session_its_process_runs() {
    let temp = tempfile::tempdir().expect("temp dir");
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    let state = local_catalog(home.clone());
    project_with_claude_sessions(&home, &project, &state, &["s1", "s2", "s3"]);
    let writers = WriterRegistry::default();
    let terminals = TerminalManager::new(writers.clone());
    terminals.insert_shell_for_test("pty-a", &project);
    let shell = terminals.live_pty_processes().unwrap()[0].processes[0].pid;
    let records = home.join(".claude").join("sessions");

    // No record yet: the plain terminal stays without a session.
    let listed = list(&state, &project, &terminals);
    assert!(
        listed
            .sessions
            .iter()
            .all(|session| pty_of(session).is_none())
    );

    // A reused pid tells nothing.
    write_record(
        &records,
        shell,
        record(shell, "s1", Utc::now() - Duration::hours(1)),
    );
    let listed = list(&state, &project, &terminals);
    assert!(
        listed
            .sessions
            .iter()
            .all(|session| pty_of(session).is_none())
    );

    write_record(&records, shell, record(shell, "s1", Utc::now()));
    let listed = list(&state, &project, &terminals);
    assert_eq!(pty_of(by_id(&listed, "claude-code:s1")), Some("pty-a"));
    assert_eq!(writers.writer(&claude_key("s1")), Some(Writer::Pty));

    // `/clear` inside the process: the record names the new session.
    write_record(&records, shell, record(shell, "s2", Utc::now()));
    let listed = list(&state, &project, &terminals);
    assert_eq!(pty_of(by_id(&listed, "claude-code:s2")), Some("pty-a"));
    assert_eq!(pty_of(by_id(&listed, "claude-code:s1")), None);
    assert_eq!(writers.writer(&claude_key("s1")), None);
    assert_eq!(writers.writer(&claude_key("s2")), Some(Writer::Pty));
    assert_eq!(
        liveness(&state, &project, &terminals, "claude-code:s1"),
        ExternalLiveness::Unknown,
        "the previous session is no longer held by this PTY"
    );

    // An unreadable record keeps the link.
    write(&records.join(format!("{shell}.json")), "{");
    let listed = list(&state, &project, &terminals);
    assert_eq!(pty_of(by_id(&listed, "claude-code:s2")), Some("pty-a"));

    // `/resume` of a session the chat writes: the terminal goes to it,
    // the key stays with the chat, and a new continuation from the chat
    // is refused while the PTY lives.
    let chat = acp_claim(&writers, "s3");
    write_record(&records, shell, record(shell, "s3", Utc::now()));
    let listed = list(&state, &project, &terminals);
    assert_eq!(pty_of(by_id(&listed, "claude-code:s3")), Some("pty-a"));
    assert_eq!(writers.writer(&claude_key("s3")), Some(Writer::Acp));
    assert_eq!(writers.writer(&claude_key("s2")), None);
    drop(chat);
    assert_eq!(
        liveness(&state, &project, &terminals, "claude-code:s3"),
        ExternalLiveness::ExternalActive
    );

    terminals.kill("pty-a").unwrap();
    let listed = list(&state, &project, &terminals);
    let closed = by_id(&listed, "claude-code:s3");
    assert_eq!(pty_of(closed), None);
    assert_eq!(
        closed.status.state,
        svode_agents::status::SessionState::Idle {
            stop_reason: Some(svode_agents::status::StopReason::Interrupted)
        },
        "the outcome goes to the session current at the exit"
    );
    assert_ne!(
        by_id(&listed, "claude-code:s2").status.state,
        closed.status.state
    );
}

fn at(time: DateTime<Utc>) -> String {
    time.to_rfc3339()
}

/// A Codex rollout: its `session_meta` at `started`, then an event per
/// `(type, time)`.
fn rollout(
    root: &Path,
    id: &str,
    originator: &str,
    cwd: &Path,
    started: DateTime<Utc>,
    events: &[(&str, DateTime<Utc>)],
) {
    let mut lines = vec![
        serde_json::json!({
            "timestamp": at(started),
            "type": "session_meta",
            "payload": {
                "id": id,
                "timestamp": at(started),
                "cwd": cwd.to_string_lossy(),
                "originator": originator,
                "source": "vscode",
            },
        })
        .to_string(),
    ];
    lines.extend(events.iter().map(|(kind, time)| {
        serde_json::json!({
            "timestamp": at(*time),
            "type": "event_msg",
            "payload": { "type": kind },
        })
        .to_string()
    }));
    write(
        &root.join(format!(
            "sessions/2026/10/18/rollout-2026-10-18T10-00-00-{id}.jsonl"
        )),
        &(lines.join("\n") + "\n"),
    );
}

/// A finished turn from `start` to `start + 1 min`.
fn turn(start: DateTime<Utc>) -> [(&'static str, DateTime<Utc>); 2] {
    [
        ("task_started", start),
        ("task_complete", start + Duration::minutes(1)),
    ]
}

#[test]
fn a_live_codex_terminal_follows_its_thread_approximately() {
    let temp = tempfile::tempdir().expect("temp dir");
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    let state = local_catalog(home.clone());
    write(
        &project.join(".svode/config.json"),
        &serde_json::json!({ "name": "Project", "spaces": [] }).to_string(),
    );
    let root = home.join(".codex");
    let process_started = Utc::now() - Duration::hours(1);
    let first = process_started + Duration::minutes(1);
    rollout(&root, T1, "codex-tui", &project, first, &turn(first));
    let cleared = first + Duration::minutes(10);
    rollout(
        &root,
        T2,
        "codex-tui",
        &project,
        cleared,
        &[("task_started", cleared)],
    );
    let list = SessionList {
        sessions: [T1, T2]
            .iter()
            .map(|id| ListedSession {
                key: SessionKey::from_acp("codex", id, true),
                cwd: project.clone(),
                title: Some(format!("Thread {id}")),
                updated_at: Some(at(cleared)),
            })
            .collect(),
        ..Default::default()
    };
    seed_acp(&state, "codex", list);
    let writers = WriterRegistry::default();
    let terminals = TerminalManager::new(writers.clone());
    terminals.insert_shell_for_test("pty-a", &project);
    terminals
        .register_existing_agent_session(
            "pty-a".to_string(),
            format!("codex:{T1}"),
            None,
            AgentAdapterKind::Codex.id(),
            T1.to_string(),
            None,
            None,
        )
        .expect("register the terminal");
    let codex_key = |id: &str| native_writer_key(&AgentAdapterKind::Codex.id(), id);
    let read = |terminals: &TerminalManager| {
        state
            .list_for_reentry(
                project.to_string_lossy().into_owned(),
                terminals.list_agent_surfaces().unwrap(),
            )
            .expect("list sessions")
    };

    let before = read(&terminals);
    let session = by_id(&before, &format!("codex:{T1}"));
    assert_eq!(pty_of(session), Some("pty-a"));
    assert!(!session.runtime.as_ref().unwrap().approximate_binding);

    let fixtures = CodexInventory {
        terminals: &terminals,
        cwd: &project,
        started: process_started,
    };
    observe_terminals(&state, &fixtures);

    let after = read(&terminals);
    let previous = by_id(&after, &format!("codex:{T1}"));
    let now = by_id(&after, &format!("codex:{T2}"));
    assert_eq!(pty_of(previous), None);
    assert_eq!(pty_of(now), Some("pty-a"));
    let runtime = now.runtime.as_ref().unwrap();
    assert!(runtime.approximate_binding);
    assert_eq!(
        serde_json::to_value(runtime).unwrap()["approximateBinding"],
        serde_json::json!(true)
    );
    assert_eq!(writers.writer(&codex_key(T1)), None);
    assert_eq!(writers.writer(&codex_key(T2)), Some(Writer::Pty));

    // The next boundary finds no other thread: the terminal stays.
    observe_terminals(&state, &fixtures);
    assert_eq!(
        terminals.list_agent_surfaces().unwrap()[0].source_session_id,
        T2
    );
    terminals.kill("pty-a").unwrap();
}

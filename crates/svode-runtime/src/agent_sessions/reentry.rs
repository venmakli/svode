use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use super::reentry_types::{
    AgentSessionReentryError, AgentSessionReentryErrorCode, AgentSessionReentryMode,
    AgentSessionReentryResult,
};
use crate::agent_sessions::catalog::{
    AgentSession, AgentSessionResumeCommand, AgentSessionScopeKind,
};
use crate::agent_sessions::terminal_evidence::AgentTerminalSurface;
use crate::agent_sessions::{
    AgentSessionCatalog, external_liveness, native_writer_key, resolve_safe_cwd,
};
use crate::error::AppError;
use crate::terminal::{AgentTerminalSpawn, quote_agent_shell_command};
use svode_agents::writer::{UnknownLiveness, Writer, WriterClaim, WriterRefusal, WriterRegistry};
use svode_core::agent_adapters::{AgentId, resolve_space_executable};
use svode_core::system_path;

pub(crate) enum ReentryDecision {
    Complete(AgentSessionReentryResult),
    Spawn {
        spawn: AgentTerminalSpawn,
        claim: WriterClaim,
        baseline_activity: String,
    },
}

impl From<AgentSessionReentryResult> for ReentryDecision {
    fn from(result: AgentSessionReentryResult) -> Self {
        Self::Complete(result)
    }
}

pub(crate) fn select_reentry<ResolveCli>(
    state: &AgentSessionCatalog,
    project_path: String,
    session_id: String,
    terminal_surfaces: Vec<AgentTerminalSurface>,
    writers: &WriterRegistry,
    resolve_cli: ResolveCli,
) -> Result<ReentryDecision, AppError>
where
    ResolveCli: FnMut(&AgentSession, &Path) -> Option<String>,
{
    let list = match state.list_for_reentry(project_path, terminal_surfaces) {
        Ok(list) => list,
        Err(AppError::PathNotAccessible(path)) => {
            return Ok(error_result(
                session_id,
                AgentSessionReentryErrorCode::CwdNotAccessible,
                format!("Project path is not accessible: {path}"),
                None,
                Some(path),
            )
            .into());
        }
        Err(error) => return Err(error),
    };
    let project = PathBuf::from(&list.project_path);
    let Some(session) = list
        .sessions
        .iter()
        .find(|session| session.is_addressed_by(&session_id))
    else {
        return Ok(error_result(
            session_id.clone(),
            AgentSessionReentryErrorCode::ResumeUnavailable,
            format!("Agent session is not scoped to current project: {session_id}"),
            None,
            None,
        )
        .into());
    };

    select_scoped_session(session, &project, writers, resolve_cli)
}

pub(crate) fn terminal_unavailable_result(
    session_id: String,
    message: impl Into<String>,
) -> AgentSessionReentryResult {
    error_result(
        session_id,
        AgentSessionReentryErrorCode::TerminalUnavailable,
        message,
        None,
        None,
    )
}

pub(crate) fn resolve_agent_cli_binary(
    source: &AgentId,
    scope_dir: &Path,
    home_dir: &Path,
    search_path: Option<&OsStr>,
) -> Option<String> {
    let path = resolve_space_executable(source.builtin()?, scope_dir, home_dir, search_path)?;
    let canonical = fs::canonicalize(&path).unwrap_or(path);
    Some(system_path::user_facing_path(&canonical))
}

fn select_scoped_session<ResolveCli>(
    session: &AgentSession,
    project: &Path,
    writers: &WriterRegistry,
    mut resolve_cli: ResolveCli,
) -> Result<ReentryDecision, AppError>
where
    ResolveCli: FnMut(&AgentSession, &Path) -> Option<String>,
{
    if let Some(pty_id) = live_managed_pty_id(session) {
        return Ok(AgentSessionReentryResult {
            mode: AgentSessionReentryMode::FocusedManagedPty,
            session_id: session.id.clone(),
            pty_id: Some(pty_id),
            command: None,
            cwd: None,
            error: None,
        }
        .into());
    }

    // The record's command continues the session where its agent does: the
    // tip of a Hermes chain in its profile (`07` N6).
    let resume = session
        .resume_command
        .as_ref()
        .filter(|_| session.capabilities.can_resume && !session.resume_id().trim().is_empty());
    let Some((resume_program, resume_args)) =
        resume.map(|command| (command.program.as_str(), command.args.as_slice()))
    else {
        return Ok(error_result(
            session.id.clone(),
            AgentSessionReentryErrorCode::ResumeUnavailable,
            "Agent session cannot be resumed by its source CLI",
            None,
            None,
        )
        .into());
    };

    let cwd = match resolve_safe_cwd(session, project) {
        Ok(cwd) => cwd,
        Err(raw_cwd) => {
            let command = resume_command(resume_program, resume_args, raw_cwd.clone());
            return Ok(error_result(
                session.id.clone(),
                AgentSessionReentryErrorCode::CwdNotAccessible,
                "Agent session cwd is not accessible",
                Some(command),
                raw_cwd,
            )
            .into());
        }
    };
    let scope_dir = scope_config_dir(session, project);
    let Some(program) = resolve_cli(session, &scope_dir) else {
        let command = resume_command(resume_program, resume_args, Some(cwd.clone()));
        return Ok(error_result(
            session.id.clone(),
            AgentSessionReentryErrorCode::CliNotFound,
            format!("{resume_program} CLI binary was not found"),
            Some(command),
            Some(cwd),
        )
        .into());
    };
    let command = resume_command(&program, resume_args, Some(cwd.clone()));
    // Terminal resume under unknown liveness keeps today's behaviour: it is
    // the native CLI the user would start by hand, with its own guards.
    let claim = match writers.claim(
        &native_writer_key(&session.source, session.resume_id()),
        Writer::Pty,
        external_liveness(session),
        UnknownLiveness::NotConfirmed,
    ) {
        Ok(claim) => claim,
        Err(refusal) => {
            let (code, message) = writer_refusal(refusal);
            return Ok(
                error_result(session.id.clone(), code, message, Some(command), Some(cwd)).into(),
            );
        }
    };

    let spawn = AgentTerminalSpawn {
        agent_session_id: session.id.clone(),
        title: Some(session.title.clone()),
        source: session.source.clone(),
        source_session_id: session.source_session_id.clone(),
        resume_session_id: session.resume_id().to_string(),
        command: command.clone(),
        cwd: cwd.clone(),
        mcp_project_path: Some(system_path::user_facing_path(project)),
    };
    Ok(ReentryDecision::Spawn {
        spawn,
        claim,
        baseline_activity: session.last_activity_at.clone(),
    })
}

pub(crate) fn spawn_result(
    spawn: &AgentTerminalSpawn,
    result: Result<String, AppError>,
) -> AgentSessionReentryResult {
    let session_id = spawn.agent_session_id.clone();
    let cwd = spawn.cwd.clone();
    let command = spawn.command.clone();
    match result {
        Ok(pty_id) => AgentSessionReentryResult {
            mode: AgentSessionReentryMode::SpawnedResumePty,
            session_id,
            pty_id: Some(pty_id),
            command: Some(command),
            cwd: Some(cwd),
            error: None,
        },
        Err(AppError::PathNotAccessible(path)) => error_result(
            session_id,
            AgentSessionReentryErrorCode::CwdNotAccessible,
            format!("Agent session cwd is not accessible: {path}"),
            Some(command),
            Some(path),
        ),
        Err(error) => error_result(
            session_id,
            AgentSessionReentryErrorCode::TerminalUnavailable,
            format!("Failed to open managed terminal: {error}"),
            Some(command),
            Some(cwd),
        ),
    }
}

#[cfg(test)]
fn reenter_session<ResolveCli, SpawnShell>(
    state: &AgentSessionCatalog,
    project_path: String,
    session_id: String,
    surfaces: Vec<AgentTerminalSurface>,
    writers: &WriterRegistry,
    resolve_cli: ResolveCli,
    mut spawn_shell: SpawnShell,
) -> Result<AgentSessionReentryResult, AppError>
where
    ResolveCli: FnMut(&AgentSession, &Path) -> Option<String>,
    SpawnShell: FnMut(AgentTerminalSpawn, WriterClaim) -> Result<String, AppError>,
{
    Ok(
        match select_reentry(
            state,
            project_path,
            session_id,
            surfaces,
            writers,
            resolve_cli,
        )? {
            ReentryDecision::Complete(result) => result,
            ReentryDecision::Spawn { spawn, claim, .. } => {
                let result = spawn_shell(spawn.clone(), claim);
                spawn_result(&spawn, result)
            }
        },
    )
}

/// Why the session cannot take a terminal writer; the resume command stays
/// as the manual fallback.
fn writer_refusal(refusal: WriterRefusal) -> (AgentSessionReentryErrorCode, &'static str) {
    match refusal {
        WriterRefusal::WriterActive {
            writer: Writer::Acp,
        } => (
            AgentSessionReentryErrorCode::WriterActive,
            "Agent session is being continued in Svode; open it there",
        ),
        WriterRefusal::WriterActive {
            writer: Writer::Pty,
        } => (
            AgentSessionReentryErrorCode::WriterActive,
            "Agent session already runs in a managed terminal",
        ),
        WriterRefusal::ExternalActive => (
            AgentSessionReentryErrorCode::ExternalActive,
            "Agent session is running in another process; continue it there or resume it yourself once it stops",
        ),
        WriterRefusal::ConfirmationRequired => (
            AgentSessionReentryErrorCode::Unknown,
            "Agent session needs confirmation before it continues",
        ),
    }
}

fn live_managed_pty_id(session: &AgentSession) -> Option<String> {
    session
        .runtime
        .as_ref()
        .filter(|runtime| runtime.live)
        .and_then(|runtime| runtime.pty_id.clone())
}

fn resume_command(
    program: &str,
    args: &[String],
    cwd: Option<String>,
) -> AgentSessionResumeCommand {
    AgentSessionResumeCommand {
        display: quote_agent_shell_command(program, args),
        program: program.to_string(),
        args: args.to_vec(),
        cwd,
    }
}

fn error_result(
    session_id: String,
    code: AgentSessionReentryErrorCode,
    message: impl Into<String>,
    command: Option<AgentSessionResumeCommand>,
    cwd: Option<String>,
) -> AgentSessionReentryResult {
    AgentSessionReentryResult {
        mode: AgentSessionReentryMode::Error,
        session_id,
        pty_id: None,
        command,
        cwd,
        error: Some(AgentSessionReentryError {
            code,
            message: message.into(),
        }),
    }
}

fn scope_config_dir(session: &AgentSession, project: &Path) -> PathBuf {
    if matches!(session.scope_kind, AgentSessionScopeKind::Space)
        && let Some(space_path) = &session.space_path
    {
        return PathBuf::from(space_path);
    }
    project.to_path_buf()
}

/// The existing late native registration rule is advisory until the host
/// verifies its current catalogue, pending descriptor and physical scope.
/// It does not establish an accepted managed caller/VersionWork.
pub(crate) fn match_pending_session<'a>(
    pending: &crate::terminal::PanelTerminal,
    listed: bool,
    project: &Path,
    sessions: &'a [AgentSession],
) -> Option<&'a AgentSession> {
    let opened = chrono::DateTime::parse_from_rfc3339(&pending.created_at).ok()?;
    let same = |a: &str, b: &str| {
        Path::new(a)
            .canonicalize()
            .ok()
            .zip(Path::new(b).canonicalize().ok())
            .is_some_and(|(a, b)| a == b)
    };
    sessions
        .iter()
        .filter(|session| {
            if session.source.as_str() == "unknown"
                || session.runtime.as_ref().is_some_and(|rt| {
                    rt.acp_session.is_some()
                        || rt
                            .pty_id
                            .as_ref()
                            .is_some_and(|id| id != &pending.session.pty_id)
                })
            {
                return false;
            }
            let scope_matches = match session
                .resume_command
                .as_ref()
                .and_then(|cmd| cmd.cwd.as_deref())
                .or(session.cwd.as_deref())
            {
                Some(cwd) => same(cwd, &pending.session.cwd),
                None => match &pending.space_id {
                    Some(id) => session.space_id.as_ref() == Some(id),
                    None => session
                        .project_path
                        .as_deref()
                        .is_some_and(|path| same(path, &system_path::user_facing_path(project))),
                },
            };
            let activity = if listed {
                session
                    .started_at
                    .as_deref()
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            } else {
                None
            }
            .or_else(|| chrono::DateTime::parse_from_rfc3339(&session.last_activity_at).ok());
            scope_matches
                && activity
                    .is_some_and(|activity| activity >= opened - chrono::Duration::seconds(5))
        })
        .max_by_key(|session| chrono::DateTime::parse_from_rfc3339(&session.last_activity_at).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_sessions::test_support::{
        hermes_session as session, hermes_store as store, local_catalog, refresh_hermes, seed_acp,
    };

    use svode_core::agent_adapters::AgentAdapterKind;

    // An empty search PATH keeps the developer's own CLIs out of the tests.
    fn no_search_path() -> Option<&'static OsStr> {
        Some(OsStr::new(""))
    }

    fn write_executable(path: &Path) {
        write(path, "");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
    }

    fn write(path: &Path, data: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, data).expect("write fixture");
    }

    /// The session as Codex lists it over ACP.
    fn listed(state: &AgentSessionCatalog, source_session_id: &str, cwd: &Path) {
        let list = svode_agents::catalog::SessionList {
            sessions: vec![svode_agents::catalog::ListedSession {
                key: svode_agents::identity::SessionKey::from_acp("codex", source_session_id, true),
                cwd: cwd.to_path_buf(),
                title: Some(source_session_id.to_string()),
                updated_at: Some("2023-11-14T22:13:20Z".to_string()),
            }],
            ..Default::default()
        };
        seed_acp(state, "codex", list);
    }

    fn write_root_config(project: &Path, spaces: Vec<serde_json::Value>) {
        write(
            &project.join(".svode/config.json"),
            &serde_json::json!({
                "name": "Project",
                "spaces": spaces,
            })
            .to_string(),
        );
    }

    fn canonical_display(path: &Path) -> String {
        system_path::user_facing_path(&fs::canonicalize(path).expect("canonical path"))
    }

    fn live_surface(pty_id: &str, source_session_id: &str) -> AgentTerminalSurface {
        AgentTerminalSurface {
            pty_id: pty_id.to_string(),
            agent_session_id: format!("codex:{source_session_id}"),
            mcp_project_path: None,
            title: Some(format!("Session {source_session_id}")),
            source: AgentAdapterKind::Codex.id(),
            source_session_id: source_session_id.to_string(),
            live: true,
            initial_agent_argv: vec![
                "codex".to_string(),
                "resume".to_string(),
                source_session_id.to_string(),
            ],
            initial_agent_cwd: Some("/tmp/project".to_string()),
            shell_cwd: "/tmp/project".to_string(),
            created_at: "2026-07-04T10:00:00Z".to_string(),
            last_output_at: None,
            last_input_at: None,
            finished_at: None,
            exit_code: None,
            failure_reason: None,
            status_evidence: None,
            approximate_binding: false,
        }
    }

    #[test]
    fn agent_sessions_reentry_focuses_existing_live_managed_pty() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");

        let state = local_catalog(home);
        listed(&state, "live", &project);
        let result = reenter_session(
            &state,
            project.to_string_lossy().into_owned(),
            "codex:live".to_string(),
            vec![live_surface("pty-live", "live")],
            &WriterRegistry::default(),
            |_, _| panic!("cli resolution should not run for focused PTY"),
            |_, _| panic!("spawn should not run for focused PTY"),
        )
        .expect("reenter");

        assert_eq!(result.mode, AgentSessionReentryMode::FocusedManagedPty);
        assert_eq!(result.pty_id.as_deref(), Some("pty-live"));
    }

    #[test]
    fn agent_sessions_reentry_spawns_done_session_resume_shell() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        let bin = project.join("bin/codex");
        fs::create_dir_all(&project).expect("project");
        write_executable(&bin);
        write(
            &project.join(".svode/local.json"),
            &serde_json::json!({
                "agent": {
                    "cliPaths": {
                        "codex": bin.to_string_lossy()
                    }
                }
            })
            .to_string(),
        );

        let state = local_catalog(home.clone());
        listed(&state, "done", &project);
        // No liveness evidence: terminal resume runs without a confirmation.
        let writers = WriterRegistry::default();
        let result = reenter_session(
            &state,
            project.to_string_lossy().into_owned(),
            "codex:done".to_string(),
            Vec::new(),
            &writers,
            move |session, scope_dir| {
                resolve_agent_cli_binary(&session.source, scope_dir, &home, no_search_path())
            },
            |spawn, claim| {
                assert_eq!(claim.writer(), Writer::Pty);
                assert_eq!(spawn.agent_session_id, "codex:done");
                assert_eq!(spawn.command.program, canonical_display(&bin));
                assert_eq!(spawn.command.args, vec!["resume", "done"]);
                assert_eq!(spawn.cwd, canonical_display(&project));
                Ok("pty-spawned".to_string())
            },
        )
        .expect("reenter");

        assert_eq!(result.mode, AgentSessionReentryMode::SpawnedResumePty);
        assert_eq!(result.pty_id.as_deref(), Some("pty-spawned"));
        assert_eq!(
            result.command.as_ref().expect("command").program,
            canonical_display(&bin)
        );
    }

    const ELSEWHERE: &str = "0199a1b2-0000-7000-8000-000000000001";

    fn write_active_codex_rollout(home: &Path, source_session_id: &str) {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        write(
            &home.join(".codex/sessions/2026/07/04").join(format!(
                "rollout-2026-07-04T10-00-00-{source_session_id}.jsonl"
            )),
            &serde_json::json!({
                "type": "event_msg",
                "payload": { "type": "task_started" },
                "timestamp": now
            })
            .to_string(),
        );
    }

    #[test]
    fn agent_sessions_reentry_leaves_a_session_running_elsewhere_to_manual_resume() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");
        write_active_codex_rollout(&home, ELSEWHERE);

        let state = local_catalog(home);
        listed(&state, ELSEWHERE, &project);
        let writers = WriterRegistry::default();
        let result = reenter_session(
            &state,
            project.to_string_lossy().into_owned(),
            format!("codex:{ELSEWHERE}"),
            Vec::new(),
            &writers,
            |_, _| Some("codex".to_string()),
            |_, _| panic!("spawn should not run while another process writes"),
        )
        .expect("reenter");

        assert_eq!(result.mode, AgentSessionReentryMode::Error);
        assert_eq!(
            result.error.as_ref().expect("error").code,
            AgentSessionReentryErrorCode::ExternalActive
        );
        assert_eq!(
            result.command.as_ref().expect("manual fallback").args,
            vec!["resume", ELSEWHERE]
        );
        assert_eq!(
            writers.writer(&native_writer_key(&AgentAdapterKind::Codex.id(), ELSEWHERE)),
            None
        );
    }

    #[test]
    fn agent_sessions_reentry_does_not_start_a_terminal_for_a_session_svode_continues() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");

        let state = local_catalog(home);
        listed(&state, "in-svode", &project);
        let writers = WriterRegistry::default();
        let _acp = writers
            .claim(
                &native_writer_key(&AgentAdapterKind::Codex.id(), "in-svode"),
                Writer::Acp,
                svode_agents::writer::ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            )
            .expect("acp writer");
        let result = reenter_session(
            &state,
            project.to_string_lossy().into_owned(),
            "codex:in-svode".to_string(),
            Vec::new(),
            &writers,
            |_, _| Some("codex".to_string()),
            |_, _| panic!("spawn should not run while ACP writes"),
        )
        .expect("reenter");

        assert_eq!(
            result.error.as_ref().expect("error").code,
            AgentSessionReentryErrorCode::WriterActive
        );
        assert!(result.command.is_some());
    }

    #[test]
    fn agent_sessions_reentry_returns_cwd_not_accessible_for_missing_scope_cwd() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");
        write_root_config(
            &project,
            vec![serde_json::json!({
                "id": "missing-space",
                "path": "missing",
                "repo": "https://example.com/missing.git",
            })],
        );

        let state = local_catalog(home);
        listed(&state, "missing", &project.join("missing/sub"));
        let result = reenter_session(
            &state,
            project.to_string_lossy().into_owned(),
            "codex:missing".to_string(),
            Vec::new(),
            &WriterRegistry::default(),
            |_, _| panic!("cli resolution should not run without cwd"),
            |_, _| panic!("spawn should not run without cwd"),
        )
        .expect("reenter");

        assert_eq!(result.mode, AgentSessionReentryMode::Error);
        assert_eq!(
            result.error.as_ref().expect("error").code,
            AgentSessionReentryErrorCode::CwdNotAccessible
        );
        assert_eq!(
            result.command.as_ref().expect("command").args,
            vec!["resume", "missing"]
        );
    }

    #[test]
    fn agent_sessions_reentry_returns_cli_not_found_before_spawn() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");

        let state = local_catalog(home);
        listed(&state, "no-cli", &project);
        let result = reenter_session(
            &state,
            project.to_string_lossy().into_owned(),
            "codex:no-cli".to_string(),
            Vec::new(),
            &WriterRegistry::default(),
            |_, _| None,
            |_, _| panic!("spawn should not run without cli"),
        )
        .expect("reenter");

        assert_eq!(result.mode, AgentSessionReentryMode::Error);
        assert_eq!(
            result.error.as_ref().expect("error").code,
            AgentSessionReentryErrorCode::CliNotFound
        );
        assert_eq!(result.command.as_ref().expect("command").program, "codex");
    }

    #[test]
    fn agent_sessions_reentry_resolves_common_codex_path_from_discovery_home() {
        let temp = tempfile::tempdir().expect("temp dir");
        let project = temp.path().join("project");
        let home = temp.path().join("home");
        let codex = home.join(".local/bin/codex");
        fs::create_dir_all(&project).expect("project");
        write_executable(&codex);

        let resolved = resolve_agent_cli_binary(
            &AgentAdapterKind::Codex.id(),
            &project,
            &home,
            no_search_path(),
        )
        .expect("codex path");

        assert_eq!(resolved, canonical_display(&codex));
    }

    #[test]
    fn agent_sessions_reentry_supports_claude_code_custom_path_keys() {
        let temp = tempfile::tempdir().expect("temp dir");
        let project = temp.path().join("project");
        let claude = project.join("bin/claude");
        fs::create_dir_all(&project).expect("project");
        write_executable(&claude);
        write(
            &project.join(".svode/local.json"),
            &serde_json::json!({
                "agent": {
                    "cliPaths": {
                        "claude-code": claude.to_string_lossy()
                    }
                }
            })
            .to_string(),
        );

        let resolved = resolve_agent_cli_binary(
            &AgentAdapterKind::ClaudeCode.id(),
            &project,
            temp.path(),
            no_search_path(),
        )
        .expect("claude path");

        assert_eq!(resolved, canonical_display(&claude));
    }

    #[test]
    fn a_hermes_conversation_continues_at_its_tip_in_its_profile() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");
        let cwd = project.to_string_lossy();
        store(
            &home.join(".hermes/profiles/work/state.db"),
            &[
                session("r", "cli", Some(&cwd), "end_reason = 'compression'"),
                session(
                    "t",
                    "cli",
                    Some(&cwd),
                    "parent_session_id = 'r', started_at = 1800000200",
                ),
            ]
            .concat(),
        );
        store(&home.join(".hermes/state.db"), "");
        let state = local_catalog(home);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("catalogue test runtime")
            .block_on(refresh_hermes(&state));

        let writers = WriterRegistry::default();
        let tip = native_writer_key(&AgentAdapterKind::Hermes.id(), "t");
        // A key saved with the tip's id addresses the conversation.
        let result = reenter_session(
            &state,
            project.to_string_lossy().into_owned(),
            "hermes:t".to_string(),
            Vec::new(),
            &writers,
            |_, _| Some("/bin/hermes".to_string()),
            |spawn, _claim| {
                assert_eq!(spawn.agent_session_id, "hermes:r");
                assert_eq!(spawn.source_session_id, "r");
                assert_eq!(spawn.command.program, "/bin/hermes");
                assert_eq!(spawn.command.args, ["-p", "work", "--resume", "t"]);
                assert_eq!(writers.writer(&tip), Some(Writer::Pty));
                Ok("pty-hermes".to_string())
            },
        )
        .expect("reenter");
        assert_eq!(result.mode, AgentSessionReentryMode::SpawnedResumePty);
        assert_eq!(result.session_id, "hermes:r");
    }
}

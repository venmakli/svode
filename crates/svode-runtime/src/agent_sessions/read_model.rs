use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use svode_agents::catalog::{ListedSession, RuntimeSession};
use svode_agents::identity::{IdentityNamespace, SessionKey};
use svode_agents::status::SessionState;
use svode_core::agent_adapters::AgentId;

use super::AgentSessionCatalog;
use super::cache::{CatalogSourceKey, SavedList, SavedSession};
use super::live_status::{map_listed, map_runtime_session, overlay_runtime};
use super::native_catalog::{CatalogEntry, NativeListing};
use super::native_status::{NativeReads, parse_timestamp_str};
use super::origins::{CatalogOwner, SessionOrigins};
use super::scope::{ScopeIndex, load_child_spaces, normalize_project_path, resolve_scope};
use super::types::catalog_session_id;
use crate::agent_sessions::catalog::{
    AgentSession, AgentSessionDiagnosticSeverity, AgentSessionScope, AgentSessionSourceReport,
    AgentSessionSourceStatus, AgentSessionsCacheMode, AgentSessionsCacheReport,
    AgentSessionsHotStatusResult, AgentSessionsListResult, AgentSessionsListStatus,
    AgentSessionsSummary,
};
use crate::agent_sessions::terminal_evidence::AgentTerminalSurface;
use crate::error::AppError;

/// One catalogue source of an agent as the project's list builds it (Stage
/// 10 `07` N2): its ACP list or a native store, read by this process or,
/// until it is, the list saved before the app started.
struct AgentCatalog {
    key: CatalogSourceKey,
    sessions: Vec<CatalogEntry>,
    report: AgentSessionSourceReport,
    read_at: Option<DateTime<Utc>>,
    snapshot: bool,
    origin_eligible: bool,
}

/// A listed session of the project with its scope and last activity.
struct ScopedSession {
    listed: ListedSession,
    listing: Option<NativeListing>,
    scope: AgentSessionScope,
    last_activity_at: DateTime<Utc>,
}

/// Scope of a project read. Only evidence from this catalogue's authenticated
/// local provider stores is joined to durable origins.
struct CatalogScope<'a> {
    index: ScopeIndex,
    home: &'a Path,
    origins: Option<&'a SessionOrigins>,
    project_id: Option<String>,
}

struct ScopedIdentity {
    scope: AgentSessionScope,
    bound_keys: Vec<SessionKey>,
}

impl<'a> CatalogScope<'a> {
    fn new(state: &'a AgentSessionCatalog, project: &Path) -> Result<Self, AppError> {
        let origins = state.origins.as_ref();
        let project_id = origins
            .map(|origins| origins.project_id(project))
            .transpose()?
            .flatten();
        Ok(Self {
            index: ScopeIndex::new(project, load_child_spaces(project)?)?,
            home: &state.home_dir,
            origins,
            project_id,
        })
    }

    /// A recorded origin takes precedence over any provider working folder.
    /// A record outside this Project or an invalid binding must stay hidden.
    fn resolve<'b>(
        &self,
        key: &SessionKey,
        aliases: &[String],
        folders: impl IntoIterator<Item = &'b Path>,
        origin_eligible: bool,
    ) -> Result<Option<ScopedIdentity>, ()> {
        let mut bound_keys = Vec::new();
        let mut origin = None;
        if let Some(origins) = self.origins {
            let keys = std::iter::once(key.clone()).chain(aliases.iter().map(|id| SessionKey {
                session_id: id.clone(),
                ..key.clone()
            }));
            for key in keys {
                let Some(matched) = origins.lookup(&key).map_err(|_| ())? else {
                    continue;
                };
                if !origin_eligible
                    || self.project_id.as_deref() != Some(&matched.project_id)
                    || origin.as_ref().is_some_and(|origin| origin != &matched)
                {
                    return Err(());
                }
                bound_keys.push(key);
                origin = Some(matched);
            }
        }
        let scope = match origin {
            Some(origin) => Some(
                self.index
                    .resolve_origin(origin.space_id.as_deref())
                    .ok_or(())?,
            ),
            None => folders
                .into_iter()
                .find_map(|cwd| resolve_scope(&self.index, cwd, self.home)),
        };
        Ok(scope.map(|scope| ScopedIdentity { scope, bound_keys }))
    }
}

pub(crate) fn list_sessions(
    state: &AgentSessionCatalog,
    project_path: String,
    terminal_surfaces: Vec<AgentTerminalSurface>,
    runtime_sessions: Vec<RuntimeSession>,
) -> Result<AgentSessionsListResult, AppError> {
    list(
        state,
        project_path,
        terminal_surfaces,
        runtime_sessions,
        true,
    )
}

/// The list of a project no window works with, such as an expanded project
/// of Home: the same merge over the lists this process already holds and the
/// lists saved in the project, which it does not write.
pub(crate) fn list_saved_sessions(
    state: &AgentSessionCatalog,
    project_path: String,
    terminal_surfaces: Vec<AgentTerminalSurface>,
    runtime_sessions: Vec<RuntimeSession>,
) -> Result<AgentSessionsListResult, AppError> {
    list(
        state,
        project_path,
        terminal_surfaces,
        runtime_sessions,
        false,
    )
}

fn list(
    state: &AgentSessionCatalog,
    project_path: String,
    terminal_surfaces: Vec<AgentTerminalSurface>,
    runtime_sessions: Vec<RuntimeSession>,
    save_lists: bool,
) -> Result<AgentSessionsListResult, AppError> {
    let project = normalize_project_path(&project_path)?;
    let scope = CatalogScope::new(state, &project)?;
    let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);

    let catalogs = catalogs(state, &project);
    let saved_outcomes = state.terminal_outcomes.of_project(&project);
    let snapshot_shown = catalogs.iter().any(|catalog| catalog.snapshot);
    let mut sessions = Vec::new();
    let mut seen_bound = HashSet::new();
    let mut reports = Vec::new();
    let mut summary = AgentSessionsSummary::default();
    for catalog in catalogs {
        let source = catalog.key.agent.clone();
        let mut report = catalog.report;
        let scoped = scoped_sessions(
            &scope,
            catalog.sessions,
            &mut report,
            &mut seen_bound,
            catalog.origin_eligible,
        );
        let mut native = read_native(state, &source, &scoped);
        if let Some(problem) = &native.problem {
            report_native_problem(&mut report, problem);
        }
        // A custom agent's id is of this device and the agent may be removed:
        // its list is read again once its connection opens, never saved
        // into the project.
        if let Some(read_at) = catalog
            .read_at
            .filter(|_| save_lists && !catalog.snapshot && !source.is_custom())
        {
            let saved = scoped
                .iter()
                .map(|session| SavedSession {
                    listed: session.listed.clone(),
                    native: native
                        .sessions
                        .get(&session.listed.key.session_id)
                        .map(|native| native.read.clone()),
                    listing: session.listing.clone(),
                })
                .collect();
            state.snapshots.save(
                &project,
                &catalog.key,
                SavedList {
                    read_at,
                    sessions: saved,
                    owner: state.origins.as_ref().map(|origins| origins.owner),
                },
            );
        }
        for session in scoped {
            let read = native.sessions.remove(&session.listed.key.session_id);
            sessions.push(map_listed(
                source.clone(),
                session.listed,
                session.listing,
                read,
                session.scope,
                session.last_activity_at,
                &terminal_surfaces,
                &saved_outcomes,
            ));
            report.counts.returned_sessions += 1;
        }
        summary.unresolved_candidates += report.counts.unresolved_candidates;
        summary.incomplete_candidates += report.counts.incomplete_candidates;
        reports.push(report);
    }

    for (source, count) in apply_runtime_sessions(&mut sessions, &runtime_sessions, &scope, None) {
        let report = match reports.iter().position(|report| report.source == source) {
            Some(index) => &mut reports[index],
            None => {
                reports.push(AgentSessionSourceReport::new(source));
                reports.last_mut().expect("the source report was added")
            }
        };
        report_unresolved_origin(report, count);
        summary.unresolved_candidates += count;
    }
    sessions.sort_by(compare_sessions);
    summary.returned_sessions = sessions.len();

    Ok(AgentSessionsListResult {
        owner: None,
        status: list_status(&reports),
        generated_at,
        project_path: project.to_string_lossy().into_owned(),
        sessions,
        sources: reports,
        summary,
        cache: AgentSessionsCacheReport {
            mode: if snapshot_shown {
                AgentSessionsCacheMode::StaleSnapshot
            } else {
                AgentSessionsCacheMode::Current
            },
        },
        agent_terminals_without_session: Vec::new(),
        pending_terminals: Vec::new(),
        terminal_instance_id: None,
    })
}

pub(crate) fn hot_status(
    state: &AgentSessionCatalog,
    project_path: String,
    session_ids: Vec<String>,
    terminal_surfaces: Vec<AgentTerminalSurface>,
    runtime_sessions: Vec<RuntimeSession>,
) -> Result<AgentSessionsHotStatusResult, AppError> {
    let project = normalize_project_path(&project_path)?;
    let scope = CatalogScope::new(state, &project)?;
    let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let requested = session_ids.into_iter().collect::<HashSet<_>>();
    let mut sessions = Vec::new();
    let mut seen_bound = HashSet::new();
    let mut checked_sessions = 0usize;
    let mut updated_sessions = 0usize;
    let saved_outcomes = state.terminal_outcomes.of_project(&project);

    for catalog in catalogs(state, &project) {
        let source = catalog.key.agent.clone();
        let listed = catalog
            .sessions
            .into_iter()
            .filter(|entry| entry_ids(&source, entry).any(|id| requested.contains(&id)))
            .collect::<Vec<_>>();
        checked_sessions += listed.len();
        let mut report = catalog.report;
        let scoped = scoped_sessions(
            &scope,
            listed,
            &mut report,
            &mut seen_bound,
            catalog.origin_eligible,
        );
        let mut native = read_native(state, &source, &scoped);
        updated_sessions += native.reparsed;
        for session in scoped {
            let read = native.sessions.remove(&session.listed.key.session_id);
            sessions.push(map_listed(
                source.clone(),
                session.listed,
                session.listing,
                read,
                session.scope,
                session.last_activity_at,
                &terminal_surfaces,
                &saved_outcomes,
            ));
        }
    }
    apply_runtime_sessions(&mut sessions, &runtime_sessions, &scope, Some(&requested));
    let skipped_sessions = requested.len().saturating_sub(sessions.len());

    sessions.sort_by(compare_sessions);

    Ok(AgentSessionsHotStatusResult {
        owner: None,
        generated_at,
        project_path: project.to_string_lossy().into_owned(),
        sessions,
        checked_sessions,
        updated_sessions,
        skipped_sessions,
    })
}

/// Every catalogue source of the project: its last good read of this
/// process, else the list saved for the project before the app started.
/// The sources of one agent cover disjoint origins (Stage 10 `07` N2), so
/// their sessions never share a key.
fn catalogs(state: &AgentSessionCatalog, project: &Path) -> Vec<AgentCatalog> {
    let owner = state.origins.as_ref().map(|origins| origins.owner);
    let mut saved = state.snapshots.lists(project, |lists| {
        for (key, list) in lists.iter().filter(|(_, list)| list.owner == owner) {
            for session in &list.sessions {
                if let Some(read) = &session.native {
                    state.native_status.seed(
                        &key.agent,
                        &session.listed.key.session_id,
                        read.clone(),
                    );
                }
            }
        }
    });
    let acp = state
        .acp_lists
        .reads()
        .into_iter()
        .map(|read| AgentCatalog {
            key: CatalogSourceKey::acp(read.source),
            sessions: read
                .sessions
                .into_iter()
                .map(CatalogEntry::listed)
                .collect(),
            report: read.report,
            read_at: read.read_at,
            snapshot: false,
            origin_eligible: true,
        });
    let native = state
        .native_catalogs
        .reads()
        .into_iter()
        .map(|read| AgentCatalog {
            key: CatalogSourceKey {
                agent: read.source,
                store: Some(read.store),
            },
            sessions: read.sessions,
            report: read.report,
            read_at: read.read_at,
            snapshot: false,
            origin_eligible: true,
        });
    let mut catalogs = Vec::new();
    for mut catalog in acp.chain(native) {
        let saved_list = saved.remove(&catalog.key);
        if catalog.read_at.is_none()
            && let Some(list) = saved_list
        {
            show_saved(&mut catalog, list, owner);
        }
        catalogs.push(catalog);
    }
    for (key, list) in saved {
        let mut catalog = AgentCatalog {
            report: AgentSessionSourceReport::new(key.agent.clone()),
            key,
            sessions: Vec::new(),
            read_at: None,
            snapshot: false,
            origin_eligible: true,
        };
        show_saved(&mut catalog, list, owner);
        catalogs.push(catalog);
    }
    catalogs.sort_by(|left, right| left.key.cmp(&right.key));
    catalogs
}

fn show_saved(catalog: &mut AgentCatalog, list: SavedList, owner: Option<CatalogOwner>) {
    if !list.accessible_by(owner) {
        report_unresolved_origin(&mut catalog.report, list.sessions.len());
        return;
    }
    catalog.origin_eligible = list.owner == owner;
    catalog.sessions = list
        .sessions
        .into_iter()
        .map(|session| CatalogEntry {
            listed: session.listed,
            listing: session.listing,
        })
        .collect();
    catalog.read_at = Some(list.read_at);
    catalog.snapshot = true;
    catalog.report.read_at = Some(list.read_at.to_rfc3339_opts(SecondsFormat::Secs, true));
    catalog.report.counts.records_read = catalog.sessions.len();
    catalog.report.counts.candidates = catalog.sessions.len();
    let (code, message) = match catalog.key.store {
        None => (
            "acp-list-snapshot",
            "Showing the session list saved before the app started; it updates once the agent's connection opens",
        ),
        Some(_) => (
            "native-catalog-snapshot",
            "Showing the session list saved before the app started; it updates once the agent's store is read",
        ),
    };
    catalog
        .report
        .push_diagnostic(AgentSessionDiagnosticSeverity::Info, code, message);
}

/// The catalogue ids that address an entry: its own and those of the other
/// links of its conversation (Stage 10 `07` N2).
fn entry_ids<'a>(
    source: &'a AgentId,
    entry: &'a CatalogEntry,
) -> impl Iterator<Item = String> + 'a {
    std::iter::once(catalog_session_id(source, &entry.listed.key)).chain(
        entry
            .listing
            .iter()
            .flat_map(|listing| listing.aliases.iter())
            .map(move |alias| {
                catalog_session_id(
                    source,
                    &SessionKey {
                        session_id: alias.clone(),
                        ..entry.listed.key.clone()
                    },
                )
            }),
    )
}

/// The listed sessions that belong to the project and have a last activity.
/// A session of a multi-root workspace takes the first of its folders the
/// project holds (Stage 10 `07` N2).
fn scoped_sessions(
    catalog_scope: &CatalogScope<'_>,
    listed: Vec<CatalogEntry>,
    report: &mut AgentSessionSourceReport,
    seen_bound: &mut HashSet<SessionKey>,
    origin_eligible: bool,
) -> Vec<ScopedSession> {
    listed
        .into_iter()
        .filter_map(|CatalogEntry { listed, listing }| {
            let aliases = listing
                .as_ref()
                .map_or(&[][..], |listing| listing.aliases.as_slice());
            let folders = listing.iter().flat_map(|listing| listing.folders.iter());
            let identity = match catalog_scope.resolve(
                &listed.key,
                aliases,
                std::iter::once(&listed.cwd)
                    .chain(folders)
                    .map(|cwd| cwd.as_path()),
                origin_eligible,
            ) {
                Ok(Some(identity)) => identity,
                Ok(None) => {
                    report.counts.unresolved_candidates += 1;
                    return None;
                }
                Err(()) => {
                    report_unresolved_origin(report, 1);
                    return None;
                }
            };
            let Some(last_activity_at) = listed.updated_at.as_deref().and_then(parse_timestamp_str)
            else {
                report.counts.incomplete_candidates += 1;
                return None;
            };
            if identity
                .bound_keys
                .iter()
                .any(|key| seen_bound.contains(key))
            {
                return None;
            }
            seen_bound.extend(identity.bound_keys);
            Some(ScopedSession {
                listed,
                listing,
                scope: identity.scope,
                last_activity_at,
            })
        })
        .collect()
}

/// Native status of the sessions whose id is the agent's native id; the
/// store of an agent the user disabled is not read (Stage 10 `07` N1).
fn read_native(
    state: &AgentSessionCatalog,
    source: &AgentId,
    sessions: &[ScopedSession],
) -> NativeReads {
    let ids = sessions
        .iter()
        .filter(|session| session.listed.key.namespace == IdentityNamespace::Native)
        .map(|session| session.listed.key.session_id.as_str())
        .collect::<Vec<_>>();
    if ids.is_empty() || !state.native_catalogs.reads_store(source) {
        return NativeReads::default();
    }
    state.native_status.read(source, &ids)
}

/// The agent's native status source could not be read (Stage 10 `07` N5):
/// the source's diagnostic, named by the agent, and its sessions without a
/// native status; the agent's list and the other agents stay as they are.
fn report_native_problem(report: &mut AgentSessionSourceReport, problem: &str) {
    let agent = report
        .source
        .builtin()
        .map_or(report.source.as_str(), |agent| agent.display_name())
        .to_string();
    report.status = AgentSessionSourceStatus::Stale;
    report.push_diagnostic(
        AgentSessionDiagnosticSeverity::Warning,
        "native-status-unavailable",
        format!("The session status of {agent} cannot be read: {problem}"),
    );
}

fn report_unresolved_origin(report: &mut AgentSessionSourceReport, count: usize) {
    report.counts.unresolved_candidates += count;
    let code = "session-origin-unresolved";
    if !report.diagnostics.iter().any(|item| item.code == code) {
        report.push_diagnostic(
            AgentSessionDiagnosticSeverity::Info,
            code,
            "Some session origins could not be matched to this project",
        );
    }
}

/// Sessions the runtime drives: laid over their listed record, or their own
/// record of the project until their agent lists them.
fn apply_runtime_sessions(
    sessions: &mut Vec<AgentSession>,
    runtime_sessions: &[RuntimeSession],
    catalog_scope: &CatalogScope<'_>,
    requested: Option<&HashSet<String>>,
) -> HashMap<AgentId, usize> {
    let mut unresolved = HashMap::new();
    for runtime in runtime_sessions {
        let Ok(source) = AgentId::parse(&runtime.key.agent) else {
            continue;
        };
        let id = catalog_session_id(&source, &runtime.key);
        if let Some(listed) = sessions
            .iter_mut()
            .find(|session| session.is_addressed_by(&id))
        {
            overlay_runtime(listed, runtime);
            continue;
        }
        if requested.is_some_and(|ids| !ids.contains(&id)) {
            continue;
        }
        match catalog_scope.resolve(&runtime.key, &[], [runtime.cwd.as_path()], true) {
            Ok(Some(identity)) => {
                sessions.push(map_runtime_session(source, runtime, identity.scope))
            }
            Ok(None) => {}
            Err(()) => *unresolved.entry(source).or_insert(0) += 1,
        }
    }
    unresolved
}

/// Waiting sessions first, then working ones, then by last activity.
fn compare_sessions(a: &AgentSession, b: &AgentSession) -> std::cmp::Ordering {
    fn work_priority(session: &AgentSession) -> u8 {
        match session.status.state {
            SessionState::RequiresAction { .. } => 2,
            SessionState::Running => 1,
            SessionState::Idle { .. } | SessionState::Unknown => 0,
        }
    }
    work_priority(b)
        .cmp(&work_priority(a))
        .then_with(|| b.last_activity_at.cmp(&a.last_activity_at))
        .then_with(|| a.id.cmp(&b.id))
}

fn list_status(reports: &[AgentSessionSourceReport]) -> AgentSessionsListStatus {
    if reports
        .iter()
        .any(|report| report.status == AgentSessionSourceStatus::Stale)
    {
        AgentSessionsListStatus::Partial
    } else {
        AgentSessionsListStatus::Ok
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use std::fs;

    use super::*;
    use crate::agent_sessions::AgentSessionCatalog;
    use crate::agent_sessions::catalog::{
        AgentSessionScopeConfidence, AgentSessionScopeKind, AgentSessionScopeStatus,
    };
    use crate::agent_sessions::live_status::SOURCE_LOG_ACTIVE_STALE_AFTER_SECS;
    use crate::agent_sessions::terminal_evidence::{
        AgentTerminalStatusEvidence, AgentTerminalSurface,
    };
    use crate::agent_sessions::types::{catalog_session_key, terminal_resume_argv};
    use svode_agents::catalog::SessionList;
    use svode_agents::identity::SessionKey;
    use svode_agents::status::{
        InteractionKind, SessionStatus, StatusConfidence, StatusSource, StopReason,
    };
    use svode_agents::writer::ExternalLiveness;
    use svode_core::agent_adapters::AgentAdapterKind;

    use crate::agent_sessions::native_status::process::ProcessRecord;
    use crate::agent_sessions::native_status::{
        NativeLogRead, NativeStatusEvidence, NativeStatusSource, SourceReads,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    const PERMISSION: SessionState = SessionState::RequiresAction {
        request: InteractionKind::Permission,
    };
    const QUESTION: SessionState = SessionState::RequiresAction {
        request: InteractionKind::Question,
    };
    const LISTED_AT: Option<&str> = Some("2026-09-30T10:00:00Z");

    fn idle(stop_reason: Option<StopReason>) -> SessionState {
        SessionState::Idle { stop_reason }
    }

    /// A native Codex id: the rollout file name carries it.
    fn codex_id(n: u32) -> String {
        format!("0199a1b2-0000-7000-8000-{n:012}")
    }

    fn write(path: &Path, data: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, data).expect("write fixture");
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

    fn space_ref(id: &str, path: &str, repo: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "path": path,
            "repo": repo,
        })
    }

    fn rollout_path(home: &Path, id: &str) -> PathBuf {
        home.join(".codex/sessions/2026/07/04")
            .join(format!("rollout-2026-07-04T10-00-00-{id}.jsonl"))
    }

    fn write_rollout(home: &Path, id: &str, rows: Vec<serde_json::Value>) {
        write(
            &rollout_path(home, id),
            &rows
                .into_iter()
                .map(|row| row.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    fn append_rollout_row(home: &Path, id: &str, row: serde_json::Value) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(rollout_path(home, id))
            .expect("open rollout for append");
        use std::io::Write;
        write!(file, "\n{row}").expect("append rollout row");
    }

    fn task_started(timestamp: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "event_msg",
            "payload": { "type": "task_started" },
            "timestamp": timestamp
        })
    }

    fn task_complete(timestamp: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "event_msg",
            "payload": { "type": "task_complete" },
            "timestamp": timestamp
        })
    }

    fn recent_source_log_timestamp() -> String {
        timestamp_offset(chrono::Duration::minutes(-1))
    }

    fn stale_source_log_timestamp() -> String {
        timestamp_offset(chrono::Duration::seconds(
            -(SOURCE_LOG_ACTIVE_STALE_AFTER_SECS + 60),
        ))
    }

    fn timestamp_offset(offset: chrono::Duration) -> String {
        (Utc::now() + offset).to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    /// The agent's last good ACP list, as a read of its connection leaves it.
    fn acp_list(
        state: &AgentSessionCatalog,
        agent: &str,
        native: bool,
        sessions: Vec<(&str, &Path, Option<&str>)>,
    ) {
        let list = SessionList {
            sessions: sessions
                .into_iter()
                .map(|(id, cwd, updated_at)| ListedSession {
                    key: SessionKey::from_acp(agent, id, native),
                    cwd: cwd.to_path_buf(),
                    title: Some(format!("ACP {id}")),
                    updated_at: updated_at.map(str::to_string),
                })
                .collect(),
            ..Default::default()
        };
        state.acp_lists.apply(agent, Ok(list), 3);
    }

    /// One Codex session listed in the project with its rollout.
    fn listed_codex(
        state: &AgentSessionCatalog,
        home: &Path,
        project: &Path,
        id: &str,
        rows: Vec<serde_json::Value>,
    ) {
        write_rollout(home, id, rows);
        acp_list(state, "codex", true, vec![(id, project, LISTED_AT)]);
    }

    fn project_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");
        write_root_config(&project, Vec::new());
        (temp, home, project)
    }

    fn list(state: &AgentSessionCatalog, project: &Path) -> AgentSessionsListResult {
        list_with(state, project, Vec::new())
    }

    fn list_with(
        state: &AgentSessionCatalog,
        project: &Path,
        surfaces: Vec<AgentTerminalSurface>,
    ) -> AgentSessionsListResult {
        list_sessions(
            state,
            project.to_string_lossy().into_owned(),
            surfaces,
            Vec::new(),
        )
        .expect("list sessions")
    }

    fn hot(state: &AgentSessionCatalog, project: &Path, id: &str) -> AgentSessionsHotStatusResult {
        hot_status(
            state,
            project.to_string_lossy().into_owned(),
            vec![id.to_string()],
            Vec::new(),
            Vec::new(),
        )
        .expect("hot status")
    }

    #[test]
    fn session_origin_catalogue_survives_restart_moved_cwd_and_cache_rebuild() {
        use crate::agent_sessions::{begin_session_origin, bind_session_origin, block_on_io};
        use crate::identity::RuntimeHost;
        use svode_core::project::registry;
        use svode_core::runtime::session_origin::{SessionOrigin, SessionOriginStore};

        let (tmp, home, first) = project_dirs();
        let second = tmp.path().join("other-project");
        let original_space = first.join("original");
        let current_space = second.join("moved");
        let unrelated = tmp.path().join("unrelated");
        fs::create_dir_all(&unrelated).unwrap();
        for path in [&original_space, &current_space] {
            write(&path.join(".svode/config.json"), r#"{"name":"Space"}"#);
        }
        write_root_config(&first, vec![space_ref("original-id", "original", None)]);
        write_root_config(&second, vec![space_ref("moved-id", "moved", None)]);

        let config = tmp.path().join("config");
        let host = RuntimeHost::open(&config).unwrap();
        registry::register(&config, &first).unwrap();
        let second_id = registry::register(&config, &second).unwrap();

        let state = AgentSessionCatalog::with_home(home.clone()).for_host(&host);
        let key = SessionKey::from_acp("codex", "started", true);
        let other_owner_store =
            SessionOriginStore::new(&config, host.identity().machine.id, uuid::Uuid::new_v4());
        other_owner_store
            .begin(SessionOrigin {
                project_id: second_id,
                space_id: Some("moved-id".into()),
            })
            .unwrap()
            .bind(&key.origin_storage_key())
            .unwrap();

        let origin = block_on_io(begin_session_origin(
            &host,
            Some(first.clone()),
            original_space.clone(),
        ))
        .unwrap();
        assert!(origin.is_some());
        assert!(list(&state, &first).sessions.is_empty());

        block_on_io(bind_session_origin(origin, &key)).unwrap();
        assert!(
            list(&state, &first).sessions.is_empty(),
            "a binding alone is not provider evidence"
        );
        acp_list(
            &state,
            "codex",
            true,
            vec![
                ("started", &current_space, LISTED_AT),
                ("legacy-native", &original_space, LISTED_AT),
                ("unmatched", &unrelated, LISTED_AT),
            ],
        );
        let ids = "codex:started";
        let result = list_sessions(
            &state,
            first.to_string_lossy().into_owned(),
            Vec::new(),
            vec![runtime_session("codex", "started", true, &current_space)],
        )
        .unwrap();
        assert_eq!(result.sessions.len(), 2);
        assert_eq!(by_id(&result, ids).space_id.as_deref(), Some("original-id"));
        assert!(
            by_id(&result, ids)
                .runtime
                .as_ref()
                .unwrap()
                .acp_session
                .is_some()
        );
        assert_eq!(
            by_id(&result, "codex:legacy-native").space_id.as_deref(),
            Some("original-id")
        );
        assert_eq!(result.summary.unresolved_candidates, 1);

        acp_list(
            &state,
            "codex",
            true,
            vec![
                ("started", &current_space, LISTED_AT),
                ("external", &current_space, LISTED_AT),
            ],
        );
        let result = list(&state, &second);
        assert_eq!(result.sessions.len(), 1);
        assert_eq!(
            by_id(&result, "codex:external").space_id.as_deref(),
            Some("moved-id")
        );
        assert_eq!(result.summary.unresolved_candidates, 1);
        assert!(
            result
                .sources
                .iter()
                .flat_map(|source| &source.diagnostics)
                .any(|diagnostic| diagnostic.code == "session-origin-unresolved")
        );

        drop(state);
        let restarted = RuntimeHost::open(&config).unwrap();
        assert_ne!(
            host.identity().instance_id,
            restarted.identity().instance_id
        );
        let state = AgentSessionCatalog::with_home(home).for_host(&restarted);
        let saved = list_saved_sessions(
            &state,
            first.to_string_lossy().into_owned(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert_eq!(by_id(&saved, ids).space_id.as_deref(), Some("original-id"));

        acp_list(
            &state,
            "codex",
            true,
            vec![("started", &current_space, LISTED_AT)],
        );
        let rebuilt = list(&state, &first);
        assert_eq!(rebuilt.cache.mode, AgentSessionsCacheMode::Current);
        assert_eq!(rebuilt.sessions.len(), 1);
        assert_eq!(
            by_id(&rebuilt, ids).space_id.as_deref(),
            Some("original-id")
        );
        let updated = hot(&state, &first, ids);
        assert_eq!(updated.sessions[0].space_id.as_deref(), Some("original-id"));
    }

    #[test]
    fn session_origin_rejects_provider_snapshots_copied_from_another_installation() {
        use crate::agent_sessions::{begin_session_origin, bind_session_origin, block_on_io};
        use crate::identity::RuntimeHost;
        use svode_core::project::registry;

        let (temp, home, project) = project_dirs();
        let copied = temp.path().join("copied");
        write_root_config(&copied, Vec::new());

        let owner_config = temp.path().join("owner-config");
        let host = RuntimeHost::open(&owner_config).unwrap();
        registry::register(&owner_config, &project).unwrap();
        let key = SessionKey::from_acp("codex", "private-session", true);
        let origin = block_on_io(begin_session_origin(&host, None, project.clone())).unwrap();
        block_on_io(bind_session_origin(origin, &key)).unwrap();
        let state = AgentSessionCatalog::with_home(home.clone()).for_host(&host);
        acp_list(
            &state,
            "codex",
            true,
            vec![("private-session", &copied, LISTED_AT)],
        );
        assert_eq!(list(&state, &project).sessions.len(), 1);
        let source = super::super::cache::cache_db_path(&project);
        let destination = super::super::cache::cache_db_path(&copied);
        block_on_io(async move {
            let pool = super::super::cache::open_writable_cache_pool(&source)
                .await
                .unwrap();
            // Include committed snapshot rows that are still in the WAL.
            sqlx::query("VACUUM INTO ?1")
                .bind(destination.to_str().unwrap())
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        });

        let other_config = temp.path().join("other-config");
        let other_host = RuntimeHost::open(&other_config).unwrap();
        registry::register(&other_config, &copied).unwrap();
        assert_ne!(
            host.embedded_connection().identity(),
            other_host.embedded_connection().identity()
        );
        let foreign = AgentSessionCatalog::with_home(home).for_host(&other_host);
        let result = list(&foreign, &copied);
        assert!(result.sessions.is_empty());
        assert_eq!(result.summary.unresolved_candidates, 1);
        assert!(
            result
                .sources
                .iter()
                .flat_map(|source| &source.diagnostics)
                .any(|diagnostic| diagnostic.code == "session-origin-unresolved")
        );
    }

    #[test]
    fn session_origin_keeps_untagged_legacy_rows_without_using_them_for_managed_sessions() {
        use crate::agent_sessions::{begin_session_origin, bind_session_origin, block_on_io};
        use crate::identity::RuntimeHost;
        use svode_core::project::registry;

        let (temp, home, project) = project_dirs();
        let config = temp.path().join("device");
        let host = RuntimeHost::open(&config).unwrap();
        registry::register(&config, &project).unwrap();

        let legacy = AgentSessionCatalog::with_home(home.clone());
        acp_list(
            &legacy,
            "codex",
            true,
            vec![
                ("legacy", &project, LISTED_AT),
                ("managed", &project, LISTED_AT),
            ],
        );
        assert_eq!(list(&legacy, &project).sessions.len(), 2);
        let key = SessionKey::from_acp("codex", "managed", true);
        let origin = block_on_io(begin_session_origin(&host, None, project.clone())).unwrap();
        block_on_io(bind_session_origin(origin, &key)).unwrap();

        let state = AgentSessionCatalog::with_home(home.clone()).for_host(&host);
        let result = list(&state, &project);
        assert_eq!(result.sessions.len(), 1);
        assert_eq!(result.sessions[0].id, "codex:legacy");
        assert_eq!(result.summary.unresolved_candidates, 1);

        let resumed = AgentSessionCatalog::with_home(home).for_host(&host);
        assert_eq!(list(&resumed, &project).summary.unresolved_candidates, 1);
        acp_list(
            &resumed,
            "codex",
            true,
            vec![("managed", &project, LISTED_AT)],
        );
        assert_eq!(list(&resumed, &project).sessions[0].id, "codex:managed");
    }

    fn by_id<'a>(result: &'a AgentSessionsListResult, id: &str) -> &'a AgentSession {
        result
            .sessions
            .iter()
            .find(|session| session.id == id)
            .unwrap_or_else(|| panic!("no session {id}"))
    }

    fn surface(
        pty_id: &str,
        source: AgentId,
        source_session_id: &str,
        evidence: Option<AgentTerminalStatusEvidence>,
    ) -> AgentTerminalSurface {
        AgentTerminalSurface {
            pty_id: pty_id.to_string(),
            agent_session_id: format!("{}:{source_session_id}", source.as_str()),
            mcp_project_path: None,
            title: Some(format!("Session {source_session_id}")),
            initial_agent_argv: terminal_resume_argv(&source, source_session_id, None)
                .unwrap_or_default(),
            source,
            source_session_id: source_session_id.to_string(),
            live: true,
            initial_agent_cwd: Some("/tmp/project".to_string()),
            shell_cwd: "/tmp/project".to_string(),
            created_at: "2026-07-04T10:00:00Z".to_string(),
            last_output_at: Some("2026-07-04T10:01:00Z".to_string()),
            last_input_at: None,
            finished_at: None,
            exit_code: None,
            failure_reason: None,
            status_evidence: evidence,
            approximate_binding: false,
        }
    }

    /// Terminal evidence as the managed PTY records it: exact for a process
    /// exit, approximate for a request recognized in the terminal text.
    fn evidence(state: SessionState, reason: &str) -> AgentTerminalStatusEvidence {
        AgentTerminalStatusEvidence {
            state,
            confidence: if state.in_turn() {
                StatusConfidence::Approximate
            } else {
                StatusConfidence::Exact
            },
            reason: reason.to_string(),
            observed_at: "2026-07-04T10:01:00Z".to_string(),
        }
    }

    /// Condition 1 of `02`: a Codex terminal launch meets its listed session
    /// by the launch marker the reader takes from the first user turn.
    #[test]
    fn a_listed_session_of_an_earlier_terminal_launch_keeps_its_launch_marker() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(1);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![serde_json::json!({
                "type": "response_item",
                "payload": {
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Review backlog\n<!-- svode-launch:launch-one -->"}]
                },
                "timestamp": "2026-08-07T10:00:01Z"
            })],
        );
        let result = list(&state, &project);

        assert_eq!(result.sessions.len(), 1);
        let session = &result.sessions[0];
        assert_eq!(session.id, format!("codex:{id}"));
        assert_eq!(session.launch_id.as_deref(), Some("launch-one"));
    }

    #[test]
    fn listed_sessions_resolve_to_the_project_and_its_spaces() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        let child = project.join("dev");
        let nested = child.join("feature");
        let sibling = project.join("develop");
        let unrelated = temp.path().join("other");
        for dir in [&child, &sibling, &unrelated] {
            fs::create_dir_all(dir).expect("dir");
        }
        write_root_config(&project, vec![space_ref("dev-space", "dev", None)]);
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![
                ("root", &project, LISTED_AT),
                ("child-exact", &child, LISTED_AT),
                ("child-prefix", &nested, LISTED_AT),
                ("sibling", &sibling, LISTED_AT),
                ("outside", &unrelated, LISTED_AT),
            ],
        );

        let result = list(&state, &project);

        assert_eq!(result.sessions.len(), 4);
        assert_eq!(result.summary.unresolved_candidates, 1);
        let root = by_id(&result, "codex:root");
        assert_eq!(root.scope_kind, AgentSessionScopeKind::Project);
        assert_eq!(root.scope_confidence, AgentSessionScopeConfidence::Exact);
        let child = by_id(&result, "codex:child-exact");
        assert_eq!(child.scope_kind, AgentSessionScopeKind::Space);
        assert_eq!(child.scope_status, AgentSessionScopeStatus::Ready);
        assert_eq!(child.space_id.as_deref(), Some("dev-space"));
        assert_eq!(child.scope_confidence, AgentSessionScopeConfidence::Exact);
        let nested = by_id(&result, "codex:child-prefix");
        assert_eq!(nested.space_id.as_deref(), Some("dev-space"));
        assert_eq!(
            nested.scope_confidence,
            AgentSessionScopeConfidence::CwdPrefix
        );
        let sibling = by_id(&result, "codex:sibling");
        assert_eq!(sibling.scope_kind, AgentSessionScopeKind::Project);
        assert_eq!(sibling.space_id, None);
    }

    #[test]
    fn listed_sessions_keep_the_status_of_missing_and_broken_spaces() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).expect("project");
        write_root_config(
            &project,
            vec![
                space_ref(
                    "missing-space",
                    "missing",
                    Some("https://example.com/missing.git"),
                ),
                space_ref("broken-space", "broken", None),
            ],
        );
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![
                ("missing", &project.join("missing/sub"), LISTED_AT),
                ("broken", &project.join("broken/sub"), LISTED_AT),
            ],
        );

        let result = list(&state, &project);

        let missing = by_id(&result, "codex:missing");
        assert_eq!(missing.space_id.as_deref(), Some("missing-space"));
        assert_eq!(missing.scope_status, AgentSessionScopeStatus::Missing);
        let broken = by_id(&result, "codex:broken");
        assert_eq!(broken.space_id.as_deref(), Some("broken-space"));
        assert_eq!(broken.scope_status, AgentSessionScopeStatus::Broken);
    }

    /// The reader makes no catalogue record: a session the agent does not
    /// list stays out even with a log on disk, and native history files
    /// make no records at all.
    #[test]
    fn a_native_log_alone_makes_no_session() {
        let (_temp, home, project) = project_dirs();
        write_rollout(
            &home,
            &codex_id(7),
            vec![
                serde_json::json!({
                    "type": "session_meta",
                    "payload": {"id": codex_id(7), "cwd": project.to_string_lossy()},
                    "timestamp": "2026-07-04T10:00:00Z"
                }),
                task_complete("2026-07-04T10:01:00Z"),
            ],
        );
        write(
            &home.join(".codex/history.jsonl"),
            &serde_json::json!({"session_id": codex_id(8), "ts": 1_700_000_000, "text": "x"})
                .to_string(),
        );
        write(
            &home.join(".claude/history.jsonl"),
            &serde_json::json!({"sessionId": "c-history", "project": project.to_string_lossy(), "timestamp": 1_700_000_000, "display": "x"})
                .to_string(),
        );

        let state = AgentSessionCatalog::with_home(home);
        let result = list(&state, &project);

        assert!(result.sessions.is_empty());
        assert!(result.sources.is_empty());
        assert_eq!(result.status, AgentSessionsListStatus::Ok);
    }

    #[test]
    fn a_listed_native_session_gets_its_status_from_the_native_log_and_its_resume_command() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(2);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![
                task_started("2026-07-04T10:00:00Z"),
                task_complete("2026-07-04T10:01:00Z"),
            ],
        );

        let result = list(&state, &project);

        let session = by_id(&result, &format!("codex:{id}"));
        assert_eq!(session.title, format!("ACP {id}"));
        assert_eq!(
            session.last_activity_at, "2026-07-04T10:01:00Z",
            "the last turn of the log stands for the later listed time"
        );
        assert_eq!(session.status.state, idle(Some(StopReason::EndTurn)));
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
        assert_eq!(session.status.confidence, StatusConfidence::Approximate);
        assert!(session.capabilities.can_resume);
        assert_eq!(
            session
                .resume_command
                .as_ref()
                .map(|command| command.display.as_str()),
            Some(format!("codex resume {id}").as_str())
        );
        assert_eq!(result.cache.mode, AgentSessionsCacheMode::Current);
    }

    #[test]
    fn a_listed_session_without_a_log_is_unknown() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(&state, "codex", true, vec![("no-log", &project, LISTED_AT)]);

        let result = list(&state, &project);

        let session = by_id(&result, "codex:no-log");
        assert_eq!(session.status, SessionStatus::unknown());
        assert_eq!(session.status_reason.as_deref(), Some("no status evidence"));
    }

    /// Condition 3 of `02`: after the app starts, the catalogue shows the
    /// list saved before, with the saved status, until the agent's
    /// connection opens; the native reader keeps updating that status.
    #[test]
    fn the_last_good_list_is_shown_after_a_restart_until_the_agent_lists_again() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(3);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&recent_source_log_timestamp())],
        );
        let first = list(&state, &project);
        assert_eq!(first.sessions[0].status.state, SessionState::Running);

        let restarted = AgentSessionCatalog::with_home(home.clone());
        let saved = list(&restarted, &project);
        assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert_eq!(saved.status, AgentSessionsListStatus::Ok);
        let session = by_id(&saved, &format!("codex:{id}"));
        assert_eq!(session.title, format!("ACP {id}"));
        assert_eq!(session.status.state, SessionState::Running);
        assert_eq!(
            saved.sources[0].diagnostics[0].code, "acp-list-snapshot",
            "the source says its list is the saved one"
        );
        assert!(
            session.last_activity_at > "2026-09-30T10:00:00Z".to_string(),
            "the log's later work moves the last activity past the listed time"
        );
        let unchanged = hot(&restarted, &project, &format!("codex:{id}"));
        assert_eq!(
            unchanged.updated_sessions, 0,
            "the saved read stands while the log is unchanged"
        );

        append_rollout_row(&home, &id, task_complete(&recent_source_log_timestamp()));
        let updated = list(&restarted, &project);
        assert_eq!(
            updated.sessions[0].status.state,
            idle(Some(StopReason::EndTurn))
        );

        acp_list(
            &restarted,
            "codex",
            true,
            vec![(&id, &project, LISTED_AT), ("new-one", &project, LISTED_AT)],
        );
        let listed = list(&restarted, &project);
        assert_eq!(listed.cache.mode, AgentSessionsCacheMode::Current);
        assert_eq!(listed.sessions.len(), 2);
        assert!(listed.sources[0].diagnostics.is_empty());
    }

    #[test]
    fn a_saved_list_stands_in_for_an_agent_whose_first_read_failed() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        acp_list(&state, "codex", true, vec![("saved", &project, LISTED_AT)]);
        list(&state, &project);

        let restarted = AgentSessionCatalog::with_home(home);
        restarted
            .acp_lists
            .apply("codex", Err(svode_agents::AgentRuntimeError::Timeout), 0);
        let result = list(&restarted, &project);

        assert_eq!(result.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert_eq!(result.status, AgentSessionsListStatus::Partial);
        assert_eq!(result.sources[0].status, AgentSessionSourceStatus::Stale);
        assert!(result.sessions.iter().any(|s| s.id == "codex:saved"));
    }

    /// Every file under the directory with its contents.
    fn files_of(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            for entry in fs::read_dir(&current).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let contents = fs::read(&path).expect("read file");
                    files.push((path, contents));
                }
            }
        }
        files.sort();
        files
    }

    fn list_saved(state: &AgentSessionCatalog, project: &Path) -> AgentSessionsListResult {
        list_saved_sessions(
            state,
            project.to_string_lossy().into_owned(),
            Vec::new(),
            Vec::new(),
        )
        .expect("list saved sessions")
    }

    /// Stage 10 `09`, invariant 6: a project no window works with shows the
    /// lists this process holds and the ones saved in the project, and its
    /// read writes nothing into the project.
    #[test]
    fn a_saved_read_shows_held_and_saved_lists_and_writes_nothing() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        acp_list(&state, "codex", true, vec![("held", &project, LISTED_AT)]);
        let before = files_of(&project);

        let held = list_saved(&state, &project);

        assert!(held.sessions.iter().any(|s| s.id == "codex:held"));
        assert_eq!(
            files_of(&project),
            before,
            "the read writes no saved list into the project"
        );

        list(&state, &project);
        let restarted = AgentSessionCatalog::with_home(home);
        let saved = list_saved(&restarted, &project);

        assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert!(saved.sessions.iter().any(|s| s.id == "codex:held"));
    }

    /// The scanners' catalogue cache of earlier versions holds sessions
    /// built from native history files; it is dropped, not shown.
    #[test]
    fn the_scanner_cache_of_an_earlier_version_is_dropped() {
        let (_temp, home, project) = project_dirs();
        let db = super::super::cache::cache_db_path(&project);
        crate::agent_sessions::block_on_io(async {
            let pool = sqlx::SqlitePool::connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            sqlx::query("CREATE TABLE source_cache (source TEXT PRIMARY KEY NOT NULL, fingerprint TEXT NOT NULL, candidates_json TEXT NOT NULL, report_json TEXT NOT NULL, updated_at TEXT NOT NULL)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO source_cache VALUES ('codex', 'f', '[]', '{}', 'now')")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        });

        let state = AgentSessionCatalog::with_home(home);
        assert!(list(&state, &project).sessions.is_empty());
        acp_list(&state, "codex", true, vec![("s1", &project, LISTED_AT)]);
        list(&state, &project);

        let tables: Vec<String> = crate::agent_sessions::block_on_io(async {
            let pool = sqlx::SqlitePool::connect_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(&db),
            )
            .await
            .unwrap();
            let tables = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(&pool)
                .await
                .unwrap();
            pool.close().await;
            tables
        });
        assert_eq!(tables, ["acp_list_snapshot"]);
    }

    #[test]
    fn corrupt_agent_sessions_cache_is_quarantined_and_rebuilt_in_place() {
        let (_temp, home, project) = project_dirs();
        fs::write(project.join(".svode/agent-sessions.db"), "not sqlite")
            .expect("corrupt cache fixture");

        let state = AgentSessionCatalog::with_home(home.clone());
        acp_list(
            &state,
            "codex",
            true,
            vec![("recovered", &project, LISTED_AT)],
        );
        let result = list(&state, &project);
        assert_eq!(result.sessions[0].source_session_id, "recovered");
        assert!(
            fs::read_dir(project.join(".svode"))
                .unwrap()
                .flatten()
                .any(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .contains("agent-sessions.db.corrupt-"))
        );

        let restarted = AgentSessionCatalog::with_home(home);
        assert!(
            list(&restarted, &project)
                .sessions
                .iter()
                .any(|s| s.id == "codex:recovered")
        );
    }

    #[test]
    fn hot_status_reads_only_a_changed_log_again() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(4);
        let session_id = format!("codex:{id}");
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&recent_source_log_timestamp())],
        );
        assert_eq!(
            list(&state, &project).sessions[0].status.state,
            SessionState::Running
        );

        let unchanged = hot(&state, &project, &session_id);
        assert_eq!(unchanged.checked_sessions, 1);
        assert_eq!(unchanged.updated_sessions, 0);

        append_rollout_row(
            &home,
            &id,
            serde_json::json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call",
                    "name": "apply_patch",
                    "call_id": "call-edit-approval",
                    "input": "*** Begin Patch\n*** End Patch"
                },
                "timestamp": recent_source_log_timestamp()
            }),
        );
        let changed = hot(&state, &project, &session_id);
        assert_eq!(changed.updated_sessions, 1);
        assert_eq!(changed.sessions[0].status.state, PERMISSION);

        append_rollout_row(&home, &id, task_complete(&recent_source_log_timestamp()));
        let done = hot(&state, &project, &session_id);
        assert_eq!(
            done.sessions[0].status.state,
            idle(Some(StopReason::EndTurn))
        );
        assert_eq!(
            done.sessions[0].status.source,
            StatusSource::NativeStatusReader
        );

        let missing = hot(&state, &project, "codex:not-listed");
        assert_eq!(missing.checked_sessions, 0);
        assert_eq!(missing.skipped_sessions, 1);
    }

    /// DF-226 R1: a Codex turn the API failed is an error in the list, the
    /// hot status and the saved list, and its text reaches none of them.
    #[test]
    fn a_failed_codex_turn_is_an_error_in_every_read_without_its_text() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(12);
        let session_id = format!("codex:{id}");
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&recent_source_log_timestamp())],
        );
        assert_eq!(
            list(&state, &project).sessions[0].status.state,
            SessionState::Running
        );

        append_rollout_row(
            &home,
            &id,
            serde_json::json!({
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "last_agent_message": null,
                    "error": {"message": "SECRET_API_ERROR", "codex_error_info": "other"}
                },
                "timestamp": recent_source_log_timestamp()
            }),
        );
        let failed = idle(Some(StopReason::Error));
        let hot_read = hot(&state, &project, &session_id);
        assert_eq!(hot_read.sessions[0].status.state, failed);
        let listed = list(&state, &project);
        let session = by_id(&listed, &session_id);
        assert_eq!(session.status.state, failed);
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
        let saved = list_saved(&AgentSessionCatalog::with_home(home), &project);
        assert_eq!(by_id(&saved, &session_id).status.state, failed);

        for dto in [
            serde_json::to_string(&hot_read),
            serde_json::to_string(&listed),
            serde_json::to_string(&saved),
        ] {
            assert!(!dto.expect("serialize dto").contains("SECRET"));
        }
        for (path, contents) in files_of(&project) {
            assert!(
                !contents.windows(6).any(|window| window == b"SECRET"),
                "{}",
                path.display()
            );
        }
    }

    /// A turn before the agent moves its listed time with service records,
    /// as on a load to read the session, and one session worked on between.
    const TURN_AT: &str = "2026-09-30T09:00:00Z";
    const BETWEEN_AT: &str = "2026-09-30T09:30:00Z";
    const VIEWED_AT: &str = "2026-09-30T10:00:00Z";
    const LATER_TURN_AT: &str = "2026-09-30T11:00:00Z";

    fn rows(rows: &[serde_json::Value]) -> String {
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>()
    }

    fn claude_transcript(home: &Path, id: &str) -> PathBuf {
        home.join(".claude/projects/-tmp-project")
            .join(format!("{id}.jsonl"))
    }

    fn claude_turn(prompt_at: &str, done_at: &str) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "hi"}, "timestamp": prompt_at}),
            serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}, "timestamp": done_at}),
        ]
    }

    fn order(result: &AgentSessionsListResult) -> Vec<&str> {
        result
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect()
    }

    /// DF-173 acceptance 1: the service records Claude Code writes when the
    /// session is read (`cost-state`, `mode`) move its listed time, not its
    /// last activity; a turn outside Svode does.
    #[test]
    fn a_claude_code_session_keeps_the_time_of_its_last_turn_after_it_is_viewed() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let mut viewed = claude_turn("2026-09-30T08:59:00Z", TURN_AT);
        viewed.extend([
            serde_json::json!({"type": "system", "subtype": "turn_duration", "timestamp": TURN_AT}),
            serde_json::json!({"type": "cost-state", "sessionId": "c-viewed", "totalCostUSD": 0.1, "timestamp": VIEWED_AT}),
            serde_json::json!({"type": "mode", "mode": "default", "sessionId": "c-viewed", "timestamp": VIEWED_AT}),
        ]);
        write(&claude_transcript(&home, "c-viewed"), &rows(&viewed));
        write(
            &claude_transcript(&home, "c-between"),
            &rows(&claude_turn("2026-09-30T09:29:00Z", BETWEEN_AT)),
        );
        acp_list(
            &state,
            "claude-code",
            true,
            vec![
                ("c-viewed", &project, Some(VIEWED_AT)),
                ("c-between", &project, Some(BETWEEN_AT)),
            ],
        );

        let result = list(&state, &project);
        assert_eq!(
            by_id(&result, "claude-code:c-viewed").last_activity_at,
            TURN_AT
        );
        assert_eq!(
            order(&result),
            ["claude-code:c-between", "claude-code:c-viewed"]
        );
        assert_eq!(
            hot(&state, &project, "claude-code:c-viewed").sessions[0].last_activity_at,
            TURN_AT,
            "hot status gives the time of the list"
        );
        let restarted = AgentSessionCatalog::with_home(home.clone());
        let saved = list(&restarted, &project);
        assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert_eq!(
            by_id(&saved, "claude-code:c-viewed").last_activity_at,
            TURN_AT,
            "the saved list keeps the time after a restart"
        );

        viewed.extend(claude_turn("2026-09-30T10:59:00Z", LATER_TURN_AT));
        write(&claude_transcript(&home, "c-viewed"), &rows(&viewed));
        let worked = list(&state, &project);
        assert_eq!(
            by_id(&worked, "claude-code:c-viewed").last_activity_at,
            LATER_TURN_AT
        );
        assert_eq!(
            order(&worked),
            ["claude-code:c-viewed", "claude-code:c-between"]
        );
    }

    /// DF-169 acceptance 1: the service records Claude Code writes after a
    /// turn leave the session ended at the time of its last turn, and an
    /// interrupted turn ends cancelled, alike in the list and hot status.
    #[test]
    fn claude_code_service_records_do_not_start_a_turn() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let mut served = claude_turn("2026-09-30T08:59:00Z", TURN_AT);
        served.extend([
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "<task-notification>\n<status>killed</status>\n</task-notification>"}, "origin": {"kind": "task-notification"}, "promptSource": "system", "queueTranscriptOnly": true, "timestamp": VIEWED_AT}),
            serde_json::json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "<local-command-caveat>Caveat</local-command-caveat>"}, "timestamp": VIEWED_AT}),
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "<command-name>/model</command-name>"}, "timestamp": VIEWED_AT}),
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "<local-command-stdout>Set model</local-command-stdout>"}, "timestamp": VIEWED_AT}),
            serde_json::json!({"type": "user", "isCompactSummary": true, "isVisibleInTranscriptOnly": true, "message": {"role": "user", "content": "This session is being continued"}, "timestamp": VIEWED_AT}),
        ]);
        write(&claude_transcript(&home, "c-served"), &rows(&served));
        let interrupted = [
            serde_json::json!({"type": "user", "message": {"role": "user", "content": "hi"}, "origin": {"kind": "human"}, "promptSource": "typed", "timestamp": "2026-09-30T08:59:00Z"}),
            serde_json::json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]}, "timestamp": TURN_AT}),
        ];
        write(
            &claude_transcript(&home, "c-interrupted"),
            &rows(&interrupted),
        );
        acp_list(
            &state,
            "claude-code",
            true,
            vec![
                ("c-served", &project, Some(VIEWED_AT)),
                ("c-interrupted", &project, Some(VIEWED_AT)),
            ],
        );

        let result = list(&state, &project);
        for (id, stop_reason) in [
            ("claude-code:c-served", StopReason::EndTurn),
            ("claude-code:c-interrupted", StopReason::Cancelled),
        ] {
            let listed = by_id(&result, id);
            assert_eq!(listed.status.state, idle(Some(stop_reason)), "{id}");
            assert_eq!(listed.last_activity_at, TURN_AT, "{id}");
            assert!(!listed.native_external_writer, "{id}");
            let hot = hot(&state, &project, id);
            assert_eq!(hot.sessions[0].status, listed.status, "{id}");
            assert_eq!(hot.sessions[0].last_activity_at, TURN_AT, "{id}");
        }
    }

    /// DF-173 acceptance 2: Codex applies its thread settings and writes a
    /// turn context when the session is read; neither is its last activity.
    #[test]
    fn a_codex_session_keeps_the_time_of_its_last_turn_after_it_is_viewed() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let (viewed, between) = (codex_id(40), codex_id(41));
        let settings = |timestamp: &str| {
            [
                serde_json::json!({"type": "event_msg", "payload": {"type": "thread_settings_applied"}, "timestamp": timestamp}),
                serde_json::json!({"type": "turn_context", "payload": {"cwd": "/tmp/project", "approval_policy": "on-request"}, "timestamp": timestamp}),
            ]
        };
        let mut rows = vec![task_started("2026-09-30T08:59:00Z"), task_complete(TURN_AT)];
        rows.extend(settings(VIEWED_AT));
        write_rollout(&home, &viewed, rows);
        write_rollout(
            &home,
            &between,
            vec![
                task_started("2026-09-30T09:29:00Z"),
                task_complete(BETWEEN_AT),
            ],
        );
        acp_list(
            &state,
            "codex",
            true,
            vec![
                (&viewed, &project, Some(VIEWED_AT)),
                (&between, &project, Some(BETWEEN_AT)),
            ],
        );
        let (viewed_id, between_id) = (format!("codex:{viewed}"), format!("codex:{between}"));

        let result = list(&state, &project);
        assert_eq!(by_id(&result, &viewed_id).last_activity_at, TURN_AT);
        assert_eq!(order(&result), [between_id.as_str(), viewed_id.as_str()]);
        assert_eq!(
            hot(&state, &project, &viewed_id).sessions[0].last_activity_at,
            TURN_AT
        );

        append_rollout_row(&home, &viewed, task_started("2026-09-30T10:59:00Z"));
        for row in settings("2026-09-30T10:59:30Z") {
            append_rollout_row(&home, &viewed, row);
        }
        append_rollout_row(&home, &viewed, task_complete(LATER_TURN_AT));
        let worked = list(&state, &project);
        assert_eq!(by_id(&worked, &viewed_id).last_activity_at, LATER_TURN_AT);
        assert_eq!(order(&worked), [viewed_id.as_str(), between_id.as_str()]);
    }

    /// DF-173 acceptance 3: without a conversation record of the log the
    /// listed time stands; a list older than the log takes the log's time.
    #[test]
    fn the_listed_time_stands_without_a_conversation_record_of_the_log() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let (service_only, older_list) = (codex_id(42), codex_id(43));
        write_rollout(
            &home,
            &service_only,
            vec![
                serde_json::json!({"type": "session_meta", "payload": {"id": service_only, "cwd": project.to_string_lossy()}, "timestamp": TURN_AT}),
                serde_json::json!({"type": "event_msg", "payload": {"type": "thread_settings_applied"}, "timestamp": TURN_AT}),
            ],
        );
        write_rollout(
            &home,
            &older_list,
            vec![
                task_started("2026-09-30T10:59:00Z"),
                task_complete(LATER_TURN_AT),
            ],
        );
        acp_list(
            &state,
            "codex",
            true,
            vec![
                (&service_only, &project, Some(VIEWED_AT)),
                ("no-log", &project, Some(VIEWED_AT)),
                (&older_list, &project, Some(VIEWED_AT)),
            ],
        );

        let result = list(&state, &project);
        assert_eq!(
            by_id(&result, &format!("codex:{service_only}")).last_activity_at,
            VIEWED_AT,
            "a log tail without a conversation record"
        );
        assert_eq!(
            by_id(&result, "codex:no-log").last_activity_at,
            VIEWED_AT,
            "a session without a log"
        );
        assert_eq!(
            by_id(&result, &format!("codex:{older_list}")).last_activity_at,
            LATER_TURN_AT,
            "a list older than the log"
        );

        state.native_status.set_source(
            AgentAdapterKind::Codex.id(),
            Arc::new(StoreSource(Err("rollouts cannot be read".to_string()))),
        );
        let unavailable = list(&state, &project);
        assert_eq!(
            by_id(&unavailable, &format!("codex:{older_list}")).last_activity_at,
            VIEWED_AT,
            "a reader that cannot be read"
        );
    }

    #[test]
    fn agent_sessions_open_managed_shell_without_evidence_is_unknown() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![("live-shell", &project, LISTED_AT)],
        );

        let result = list_with(
            &state,
            &project,
            vec![surface(
                "pty-live",
                AgentAdapterKind::Codex.id(),
                "live-shell",
                None,
            )],
        );

        let session = &result.sessions[0];
        assert_eq!(session.status.state, SessionState::Unknown);
        assert_eq!(session.status.source, StatusSource::None);
        assert!(session.runtime.as_ref().expect("runtime").live);
    }

    #[test]
    fn agent_sessions_terminal_waiting_evidence_overlays_active_status() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![("needs-approval", &project, LISTED_AT)],
        );

        let result = list_with(
            &state,
            &project,
            vec![surface(
                "pty-approval",
                AgentAdapterKind::Codex.id(),
                "needs-approval",
                Some(evidence(PERMISSION, "approval prompt")),
            )],
        );

        let session = &result.sessions[0];
        assert_eq!(session.status.state, PERMISSION);
        assert_eq!(session.status.source, StatusSource::ManagedPty);
        assert_eq!(session.status.confidence, StatusConfidence::Approximate);
        assert_eq!(
            session.waiting_since.as_deref(),
            Some("2026-07-04T10:01:00Z")
        );
    }

    fn waiting_status(call: serde_json::Value) -> (AgentSession, String) {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(5);
        let waiting_ts = recent_source_log_timestamp();
        let mut call = call;
        call["timestamp"] = serde_json::Value::from(waiting_ts.clone());
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&recent_source_log_timestamp()), call],
        );
        (list(&state, &project).sessions.remove(0), waiting_ts)
    }

    #[test]
    fn agent_sessions_codex_tail_requests_set_native_waiting_status() {
        for (call, state) in [
            (
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "exec_command",
                        "call_id": "call-approval",
                        "arguments": "{\"cmd\":\"date\",\"sandbox_permissions\":\"require_escalated\"}"
                    }
                }),
                PERMISSION,
            ),
            (
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "name": "apply_patch",
                        "call_id": "call-edit-approval",
                        "input": "*** Begin Patch\n*** Update File: file.txt\n@@\n-old\n+new\n*** End Patch",
                        "status": "completed"
                    }
                }),
                PERMISSION,
            ),
            (
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "request_user_input",
                        "call_id": "call-question",
                        "arguments": "{\"questions\":[]}"
                    }
                }),
                QUESTION,
            ),
            (
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "status": "completed",
                        "call_id": "call-esc",
                        "name": "exec",
                        "input": "const r = await tools.exec_command({cmd: \"touch /tmp/outside.txt\", sandbox_permissions: \"require_escalated\"});\ntext(r.output);"
                    }
                }),
                PERMISSION,
            ),
        ] {
            let (session, waiting_ts) = waiting_status(call);
            assert_eq!(session.status.state, state);
            assert_eq!(session.status.source, StatusSource::NativeStatusReader);
            assert_eq!(session.waiting_since.as_deref(), Some(waiting_ts.as_str()));
        }
    }

    #[test]
    fn agent_sessions_stale_source_log_active_is_unknown() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(6);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&stale_source_log_timestamp())],
        );

        let result = list(&state, &project);

        let session = &result.sessions[0];
        assert_eq!(session.status.state, SessionState::Unknown);
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
        assert!(
            session
                .status_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("stale native evidence of a turn ignored"))
        );
    }

    #[test]
    fn agent_sessions_source_log_done_overrides_terminal_waiting_evidence() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(9);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![
                task_started("2026-07-04T10:01:00Z"),
                task_complete("2026-07-04T10:02:00Z"),
            ],
        );

        let result = list_with(
            &state,
            &project,
            vec![surface(
                "pty-answered",
                AgentAdapterKind::Codex.id(),
                &id,
                Some(evidence(PERMISSION, "stale approval prompt")),
            )],
        );

        let session = &result.sessions[0];
        assert_eq!(session.status.state, idle(Some(StopReason::EndTurn)));
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
        assert_eq!(
            session.runtime.as_ref().expect("runtime").pty_id.as_deref(),
            Some("pty-answered")
        );
    }

    #[test]
    fn agent_sessions_terminal_exit_overrides_the_source_log_turn_it_ended() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(10);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&timestamp_offset(chrono::Duration::minutes(
                -2,
            )))],
        );
        let mut exited = evidence(idle(None), "initial agent command exited successfully");
        exited.observed_at = recent_source_log_timestamp();

        let result = list_with(
            &state,
            &project,
            vec![surface(
                "pty-exited",
                AgentAdapterKind::Codex.id(),
                &id,
                Some(exited),
            )],
        );

        let session = &result.sessions[0];
        assert_eq!(session.status.state, idle(None));
        assert_eq!(session.status.source, StatusSource::ManagedPty);
        assert_eq!(session.status.confidence, StatusConfidence::Exact);
    }

    #[test]
    fn agent_sessions_terminal_completion_exit_code_overlays_failed_status() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![("exit-failed", &project, LISTED_AT)],
        );
        let mut failed_surface = surface(
            "pty-exit",
            AgentAdapterKind::Codex.id(),
            "exit-failed",
            None,
        );
        failed_surface.finished_at = Some("2026-07-04T10:02:00Z".to_string());
        failed_surface.exit_code = Some(2);
        failed_surface.failure_reason = Some("initial command failed".to_string());

        let result = list_with(&state, &project, vec![failed_surface]);

        let session = &result.sessions[0];
        assert_eq!(session.status.state, idle(Some(StopReason::Error)));
        assert_eq!(session.status.source, StatusSource::ManagedPty);
        assert_eq!(
            session.status_reason.as_deref(),
            Some("initial command failed")
        );
    }

    #[test]
    fn agent_sessions_terminal_stopped_and_failed_evidence_is_explicit() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![
                ("failed", &project, LISTED_AT),
                ("stopped", &project, LISTED_AT),
            ],
        );

        let result = list_with(
            &state,
            &project,
            vec![
                surface(
                    "pty-failed",
                    AgentAdapterKind::Codex.id(),
                    "failed",
                    Some(evidence(idle(Some(StopReason::Error)), "agent failed")),
                ),
                surface(
                    "pty-stopped",
                    AgentAdapterKind::Codex.id(),
                    "stopped",
                    Some(evidence(
                        idle(Some(StopReason::Interrupted)),
                        "agent stopped",
                    )),
                ),
            ],
        );

        assert_eq!(
            by_id(&result, "codex:failed").status.state,
            idle(Some(StopReason::Error))
        );
        assert_eq!(
            by_id(&result, "codex:stopped").status.state,
            idle(Some(StopReason::Interrupted))
        );
    }

    fn list_one_session_with_evidence(
        session_id: &str,
        evidences: Vec<AgentTerminalStatusEvidence>,
    ) -> AgentSession {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![(session_id, &project, LISTED_AT)],
        );
        let surfaces = evidences
            .into_iter()
            .enumerate()
            .map(|(index, evidence)| {
                surface(
                    &format!("pty-{index}"),
                    AgentAdapterKind::Codex.id(),
                    session_id,
                    Some(evidence),
                )
            })
            .collect();
        list_with(&state, &project, surfaces).sessions.remove(0)
    }

    #[test]
    fn agent_sessions_exact_terminal_evidence_outranks_approximate() {
        let session = list_one_session_with_evidence(
            "exact-wins",
            vec![
                evidence(QUESTION, "input prompt"),
                evidence(idle(Some(StopReason::Error)), "failed"),
            ],
        );

        assert_eq!(session.status.state, idle(Some(StopReason::Error)));
        assert_eq!(session.status.confidence, StatusConfidence::Exact);
        assert_eq!(session.waiting_since, None);
    }

    #[test]
    fn agent_sessions_conflicting_terminal_evidence_becomes_unknown() {
        let session = list_one_session_with_evidence(
            "conflict",
            vec![
                evidence(idle(None), "exited"),
                evidence(idle(Some(StopReason::Error)), "failed"),
            ],
        );

        assert_eq!(session.status.state, SessionState::Unknown);
        assert_eq!(session.status.source, StatusSource::ManagedPty);
        assert_eq!(
            session.status_reason.as_deref(),
            Some("conflicting status evidence")
        );
    }

    /// A session terminal of Svode outside Routines, closed by the user
    /// (DF-169 R2).
    fn closed_surface(
        pty_id: &str,
        source: AgentId,
        source_session_id: &str,
        closed_at: &str,
    ) -> AgentTerminalSurface {
        let reason = "managed terminal stopped by user";
        let mut closed = surface(
            pty_id,
            source,
            source_session_id,
            Some(AgentTerminalStatusEvidence {
                state: idle(Some(StopReason::Interrupted)),
                confidence: StatusConfidence::Exact,
                reason: reason.to_string(),
                observed_at: closed_at.to_string(),
            }),
        );
        closed.live = false;
        closed.finished_at = Some(closed_at.to_string());
        closed.failure_reason = Some(reason.to_string());
        closed
    }

    fn claude_prompt(at: &str) -> serde_json::Value {
        serde_json::json!({"type": "user", "message": {"role": "user", "content": "run sleep 60"}, "timestamp": at})
    }

    /// DF-169 acceptance 2: the Svode terminal of a session outside Routines
    /// closed mid-turn interrupts it exactly, alike in the list and hot
    /// status, and the open turn of its log tells of no other writer.
    #[test]
    fn a_session_terminal_closed_mid_turn_interrupts_the_session_exactly() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let prompt_at = timestamp_offset(chrono::Duration::minutes(-2));
        let closed_at = recent_source_log_timestamp();
        write(
            &claude_transcript(&home, "c-closed"),
            &rows(&[claude_prompt(&prompt_at)]),
        );
        acp_list(
            &state,
            "claude-code",
            true,
            vec![("c-closed", &project, LISTED_AT)],
        );
        let id = codex_id(40);
        listed_codex(&state, &home, &project, &id, vec![task_started(&prompt_at)]);
        let surfaces = vec![
            closed_surface(
                "pty-claude",
                AgentAdapterKind::ClaudeCode.id(),
                "c-closed",
                &closed_at,
            ),
            closed_surface("pty-codex", AgentAdapterKind::Codex.id(), &id, &closed_at),
        ];

        let result = list_with(&state, &project, surfaces.clone());
        for session_id in ["claude-code:c-closed".to_string(), format!("codex:{id}")] {
            let session = by_id(&result, &session_id);
            assert_eq!(
                session.status,
                SessionStatus {
                    state: idle(Some(StopReason::Interrupted)),
                    source: StatusSource::ManagedPty,
                    confidence: StatusConfidence::Exact,
                },
                "{session_id}"
            );
            let runtime = session.runtime.as_ref().expect("runtime");
            assert!(!runtime.live, "{session_id}");
            assert_eq!(runtime.pty_id, None, "{session_id}");
            let hot = hot_status(
                &state,
                project.to_string_lossy().into_owned(),
                vec![session_id.clone()],
                surfaces.clone(),
                Vec::new(),
            )
            .expect("hot status");
            assert_eq!(hot.sessions[0].status, session.status, "{session_id}");
            let target = crate::agent_sessions::chat::chat_target(
                &state,
                project.to_string_lossy().into_owned(),
                &session_id,
                surfaces.clone(),
                Vec::new(),
            )
            .expect("chat target")
            .expect("listed session");
            assert_eq!(target.liveness, ExternalLiveness::Unknown, "{session_id}");
            assert!(!target.turn_open, "{session_id}");
        }
    }

    /// DF-169 acceptance 4: a turn begun after the outcome of a closed Svode
    /// terminal supersedes it, of a Routine launch alike; a log record of
    /// the same second does not.
    #[test]
    fn a_later_turn_supersedes_the_outcome_of_a_closed_session_terminal() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let closed_at = timestamp_offset(chrono::Duration::minutes(-2));
        let later_at = recent_source_log_timestamp();
        let continued = codex_id(41);
        let same_second = codex_id(42);
        let routine = codex_id(43);
        write_rollout(&home, &continued, vec![task_started(&later_at)]);
        write_rollout(&home, &same_second, vec![task_started(&closed_at)]);
        write_rollout(&home, &routine, vec![task_started(&later_at)]);
        acp_list(
            &state,
            "codex",
            true,
            vec![
                (&continued, &project, LISTED_AT),
                (&same_second, &project, LISTED_AT),
                (&routine, &project, LISTED_AT),
            ],
        );
        write(
            &claude_transcript(&home, "c-continued"),
            &rows(&[claude_prompt(&later_at)]),
        );
        acp_list(
            &state,
            "claude-code",
            true,
            vec![("c-continued", &project, LISTED_AT)],
        );
        let routine_surface = closed_surface(
            "pty-routine",
            AgentAdapterKind::Codex.id(),
            &routine,
            &closed_at,
        );
        let surfaces = vec![
            closed_surface(
                "pty-continued",
                AgentAdapterKind::Codex.id(),
                &continued,
                &closed_at,
            ),
            closed_surface(
                "pty-same-second",
                AgentAdapterKind::Codex.id(),
                &same_second,
                &closed_at,
            ),
            routine_surface,
            closed_surface(
                "pty-claude",
                AgentAdapterKind::ClaudeCode.id(),
                "c-continued",
                &closed_at,
            ),
        ];

        let result = list_with(&state, &project, surfaces.clone());
        for session_id in [
            format!("codex:{continued}"),
            format!("codex:{routine}"),
            "claude-code:c-continued".to_string(),
        ] {
            let session = by_id(&result, &session_id);
            assert_eq!(session.status.state, SessionState::Running, "{session_id}");
            assert_eq!(
                session.status.source,
                StatusSource::NativeStatusReader,
                "{session_id}"
            );
            let target = crate::agent_sessions::chat::chat_target(
                &state,
                project.to_string_lossy().into_owned(),
                &session_id,
                surfaces.clone(),
                Vec::new(),
            )
            .expect("chat target")
            .expect("listed session");
            assert_eq!(
                target.liveness,
                ExternalLiveness::ExternalActive,
                "{session_id}"
            );
        }
        let held = by_id(&result, &format!("codex:{same_second}"));
        assert_eq!(held.status.state, idle(Some(StopReason::Interrupted)));
        assert_eq!(held.status.confidence, StatusConfidence::Exact);
    }

    /// DF-164 acceptance 1: a Svode terminal closed after its turn ended
    /// leaves the outcome of that turn, earlier or in the same second, alike
    /// in the list and hot status; an exit code still gives its own outcome.
    #[test]
    fn a_session_terminal_closed_after_an_ended_turn_leaves_its_outcome() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let prompt_at = timestamp_offset(chrono::Duration::minutes(-3));
        let done_at = timestamp_offset(chrono::Duration::minutes(-2));
        let closed_at = recent_source_log_timestamp();
        let earlier = codex_id(44);
        let same_second = codex_id(45);
        let failed = codex_id(46);
        write_rollout(
            &home,
            &earlier,
            vec![task_started(&prompt_at), task_complete(&done_at)],
        );
        write_rollout(
            &home,
            &same_second,
            vec![task_started(&prompt_at), task_complete(&closed_at)],
        );
        write_rollout(
            &home,
            &failed,
            vec![task_started(&prompt_at), task_complete(&done_at)],
        );
        acp_list(
            &state,
            "codex",
            true,
            vec![
                (&earlier, &project, LISTED_AT),
                (&same_second, &project, LISTED_AT),
                (&failed, &project, LISTED_AT),
            ],
        );
        write(
            &claude_transcript(&home, "c-answered"),
            &rows(&claude_turn(&prompt_at, &done_at)),
        );
        acp_list(
            &state,
            "claude-code",
            true,
            vec![("c-answered", &project, LISTED_AT)],
        );
        let mut failed_surface = surface("pty-failed", AgentAdapterKind::Codex.id(), &failed, None);
        failed_surface.live = false;
        failed_surface.finished_at = Some(closed_at.clone());
        failed_surface.exit_code = Some(137);
        let surfaces = vec![
            closed_surface(
                "pty-earlier",
                AgentAdapterKind::Codex.id(),
                &earlier,
                &closed_at,
            ),
            closed_surface(
                "pty-same-second",
                AgentAdapterKind::Codex.id(),
                &same_second,
                &closed_at,
            ),
            failed_surface,
            closed_surface(
                "pty-claude",
                AgentAdapterKind::ClaudeCode.id(),
                "c-answered",
                &closed_at,
            ),
        ];

        let result = list_with(&state, &project, surfaces.clone());
        let failed_id = format!("codex:{failed}");
        for session_id in [
            format!("codex:{earlier}"),
            format!("codex:{same_second}"),
            "claude-code:c-answered".to_string(),
            failed_id.clone(),
        ] {
            let session = by_id(&result, &session_id);
            let expected = if session_id == failed_id {
                SessionStatus {
                    state: idle(Some(StopReason::Error)),
                    source: StatusSource::ManagedPty,
                    confidence: StatusConfidence::Exact,
                }
            } else {
                SessionStatus {
                    state: idle(Some(StopReason::EndTurn)),
                    source: StatusSource::NativeStatusReader,
                    confidence: StatusConfidence::Approximate,
                }
            };
            assert_eq!(session.status, expected, "{session_id}");
            assert!(
                !session.runtime.as_ref().expect("runtime").live,
                "{session_id}"
            );
            let hot = hot_status(
                &state,
                project.to_string_lossy().into_owned(),
                vec![session_id.clone()],
                surfaces.clone(),
                Vec::new(),
            )
            .expect("hot status");
            assert_eq!(hot.sessions[0].status, session.status, "{session_id}");
            assert_eq!(
                hot.sessions[0].status_reason, session.status_reason,
                "{session_id}"
            );
            let target = crate::agent_sessions::chat::chat_target(
                &state,
                project.to_string_lossy().into_owned(),
                &session_id,
                surfaces.clone(),
                Vec::new(),
            )
            .expect("chat target")
            .expect("listed session");
            assert_eq!(target.liveness, ExternalLiveness::Unknown, "{session_id}");
            assert!(!target.turn_open, "{session_id}");
        }
    }

    #[test]
    fn a_live_session_terminal_is_its_runtime_before_a_closed_one() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            true,
            vec![("reopened", &project, LISTED_AT)],
        );
        let mut closed = closed_surface(
            "pty-closed",
            AgentAdapterKind::Codex.id(),
            "reopened",
            "2026-07-04T10:05:00Z",
        );
        closed.last_output_at = Some("2026-07-04T10:05:00Z".to_string());
        let live = surface("pty-live", AgentAdapterKind::Codex.id(), "reopened", None);

        let result = list_with(&state, &project, vec![closed, live]);

        let session = &result.sessions[0];
        let runtime = session.runtime.as_ref().expect("runtime");
        assert!(runtime.live);
        assert_eq!(runtime.pty_id.as_deref(), Some("pty-live"));
        assert_eq!(session.status.state, idle(Some(StopReason::Interrupted)));
    }

    /// A Codex session of the project with a turn its log tells open.
    fn listed_open_codex_turn(state: &AgentSessionCatalog, home: &Path, project: &Path, id: &str) {
        listed_codex(
            state,
            home,
            project,
            id,
            vec![task_started(&timestamp_offset(chrono::Duration::minutes(
                -2,
            )))],
        );
    }

    fn closed_terminal(
        project: &Path,
        pty_id: &str,
        source: AgentId,
        source_session_id: &str,
    ) -> AgentTerminalSurface {
        let mut terminal = surface(pty_id, source, source_session_id, None);
        let observed_at = recent_source_log_timestamp();
        let state = idle(Some(StopReason::Interrupted));
        let reason = "managed terminal closed before terminal outcome was observed";
        terminal.live = false;
        terminal.finished_at = Some(observed_at.clone());
        terminal.failure_reason = Some(reason.to_owned());
        terminal.status_evidence = Some(AgentTerminalStatusEvidence {
            state,
            confidence: StatusConfidence::Exact,
            reason: reason.to_owned(),
            observed_at: observed_at.clone(),
        });
        crate::agent_sessions::block_on_io(crate::agent_sessions::save_terminal_outcome(
            project,
            &crate::agent_sessions::SavedTerminalOutcome {
                agent_session_id: terminal.agent_session_id.clone(),
                source: terminal.source.clone(),
                source_session_id: terminal.source_session_id.clone(),
                launch_id: None,
                state,
                exit_code: None,
                reason: reason.to_owned(),
                observed_at,
            },
        ));
        terminal
    }

    /// DF-164 acceptance 2: after a restart, without terminal surfaces, the
    /// saved outcomes give the sessions the status and source they had, in
    /// the saved list, the list and its refresh, hot status and the chat
    /// target, and the open turn of a log no longer tells of another writer.
    #[test]
    fn saved_terminal_outcomes_give_the_same_status_after_a_restart() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let prompt_at = timestamp_offset(chrono::Duration::minutes(-2));
        write(
            &claude_transcript(&home, "c-closed"),
            &rows(&[claude_prompt(&prompt_at)]),
        );
        acp_list(
            &state,
            "claude-code",
            true,
            vec![("c-closed", &project, LISTED_AT)],
        );
        let interrupted = codex_id(44);
        let failed = codex_id(45);
        write_rollout(&home, &interrupted, vec![task_started(&prompt_at)]);
        write_rollout(&home, &failed, vec![task_started(&prompt_at)]);
        acp_list(
            &state,
            "codex",
            true,
            vec![
                (&interrupted, &project, LISTED_AT),
                (&failed, &project, LISTED_AT),
            ],
        );
        let mut surfaces = vec![
            closed_terminal(
                &project,
                "pty-claude",
                AgentAdapterKind::ClaudeCode.id(),
                "c-closed",
            ),
            closed_terminal(
                &project,
                "pty-codex",
                AgentAdapterKind::Codex.id(),
                &interrupted,
            ),
        ];
        // A Routine launch whose agent was killed with SIGKILL.
        let failed_at = recent_source_log_timestamp();
        let reason = "initial agent command exited with code 137";
        crate::agent_sessions::block_on_io(crate::agent_sessions::save_terminal_outcome(
            &project,
            &crate::agent_sessions::terminal_outcomes::SavedTerminalOutcome {
                agent_session_id: format!("codex:{failed}"),
                source: AgentAdapterKind::Codex.id(),
                source_session_id: failed.clone(),
                launch_id: Some("launch-failed".to_string()),
                state: idle(Some(StopReason::Error)),
                exit_code: Some(137),
                reason: reason.to_string(),
                observed_at: failed_at.clone(),
            },
        ));
        let mut routine = surface(
            "pty-routine",
            AgentAdapterKind::Codex.id(),
            &failed,
            Some(AgentTerminalStatusEvidence {
                state: idle(Some(StopReason::Error)),
                confidence: StatusConfidence::Exact,
                reason: reason.to_string(),
                observed_at: failed_at.clone(),
            }),
        );
        routine.live = false;
        routine.finished_at = Some(failed_at);
        routine.exit_code = Some(137);
        surfaces.push(routine);

        let before = list_with(&state, &project, surfaces);
        let restarted = AgentSessionCatalog::with_home(home);
        let saved = list_saved(&restarted, &project);
        let listed = list(&restarted, &project);
        let refreshed = list(&restarted, &project);

        let expected = [
            ("claude-code:c-closed".to_string(), StopReason::Interrupted),
            (format!("codex:{interrupted}"), StopReason::Interrupted),
            (format!("codex:{failed}"), StopReason::Error),
        ];
        for (id, stop_reason) in expected {
            let was = by_id(&before, &id);
            assert_eq!(
                was.status,
                SessionStatus {
                    state: idle(Some(stop_reason)),
                    source: StatusSource::ManagedPty,
                    confidence: StatusConfidence::Exact,
                },
                "{id}"
            );
            for result in [&saved, &listed, &refreshed] {
                let now = by_id(result, &id);
                assert_eq!(now.status, was.status, "{id}");
                assert_eq!(now.status_reason, was.status_reason, "{id}");
            }
            assert_eq!(
                hot(&restarted, &project, &id).sessions[0].status,
                was.status
            );
            let target = crate::agent_sessions::chat::chat_target(
                &restarted,
                project.to_string_lossy().into_owned(),
                &id,
                Vec::new(),
                Vec::new(),
            )
            .expect("chat target")
            .expect("listed session");
            assert_eq!(target.liveness, ExternalLiveness::Unknown, "{id}");
            assert!(!target.turn_open, "{id}");
        }
    }

    /// DF-164 R1 over saved outcomes: a saved interruption after a turn the
    /// log or an earlier saved outcome tells ended gives that turn's outcome.
    #[test]
    fn a_saved_interruption_after_an_ended_turn_gives_the_outcome_of_that_turn() {
        let (_temp, home, project) = project_dirs();
        let ended = codex_id(48);
        let exited = codex_id(49);
        let state = AgentSessionCatalog::with_home(home.clone());
        let turn_at = timestamp_offset(chrono::Duration::minutes(-3));
        let done_at = timestamp_offset(chrono::Duration::minutes(-2));
        write_rollout(
            &home,
            &ended,
            vec![task_started(&turn_at), task_complete(&done_at)],
        );
        write_rollout(&home, &exited, vec![task_started(&turn_at)]);
        acp_list(
            &state,
            "codex",
            true,
            vec![
                (&ended, &project, LISTED_AT),
                (&exited, &project, LISTED_AT),
            ],
        );
        // An outcome of the app's earlier run: the agent command ended.
        crate::agent_sessions::block_on_io(crate::agent_sessions::save_terminal_outcome(
            &project,
            &crate::agent_sessions::terminal_outcomes::SavedTerminalOutcome {
                agent_session_id: format!("codex:{exited}"),
                source: AgentAdapterKind::Codex.id(),
                source_session_id: exited.clone(),
                launch_id: None,
                state: idle(None),
                exit_code: Some(0),
                reason: "initial agent command exited successfully".to_string(),
                observed_at: done_at.clone(),
            },
        ));
        assert_eq!(
            by_id(&list(&state, &project), &format!("codex:{exited}")).status,
            SessionStatus {
                state: idle(None),
                source: StatusSource::ManagedPty,
                confidence: StatusConfidence::Exact,
            }
        );
        let surfaces = [("pty-ended", &ended), ("pty-exited", &exited)]
            .into_iter()
            .map(|(pty, id)| closed_terminal(&project, pty, AgentAdapterKind::Codex.id(), id))
            .collect();

        let running = list_with(&state, &project, surfaces);
        let ended_id = format!("codex:{ended}");
        let session = by_id(&running, &ended_id);
        assert_eq!(session.status.state, idle(Some(StopReason::EndTurn)));
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
        let session = by_id(&running, &format!("codex:{exited}"));
        assert_eq!(session.status.state, idle(None));
        assert_eq!(session.status.source, StatusSource::ManagedPty);

        let restarted = AgentSessionCatalog::with_home(home);
        let session = by_id(&list(&restarted, &project), &ended_id).clone();
        assert_eq!(session.status.state, idle(Some(StopReason::EndTurn)));
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
        assert_eq!(
            hot(&restarted, &project, &ended_id).sessions[0].status,
            session.status
        );
    }

    /// DF-164 R4: an unreadable store and a failed write leave the status
    /// as without saved outcomes.
    #[test]
    fn an_unreadable_or_unwritable_outcome_store_leaves_the_status_as_without_it() {
        let (_temp, home, project) = project_dirs();
        let unreadable = codex_id(46);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_open_codex_turn(&state, &home, &project, &unreadable);
        closed_terminal(
            &project,
            "pty-unreadable",
            AgentAdapterKind::Codex.id(),
            &unreadable,
        );
        fs::write(super::super::cache::cache_db_path(&project), "not sqlite").unwrap();

        let restarted = AgentSessionCatalog::with_home(home.clone());
        listed_open_codex_turn(&restarted, &home, &project, &unreadable);
        let session_id = format!("codex:{unreadable}");
        let session = by_id(&list(&restarted, &project), &session_id).clone();
        assert_eq!(session.status.state, SessionState::Running);
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
        assert_eq!(
            hot(&restarted, &project, &session_id).sessions[0].status,
            session.status
        );

        let (_temp, home, project) = project_dirs();
        let unwritable = codex_id(47);
        fs::create_dir_all(super::super::cache::cache_db_path(&project)).unwrap();
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_open_codex_turn(&state, &home, &project, &unwritable);
        let terminal = closed_terminal(
            &project,
            "pty-unwritable",
            AgentAdapterKind::Codex.id(),
            &unwritable,
        );
        let session_id = format!("codex:{unwritable}");

        let running = list_with(&state, &project, vec![terminal]);
        assert_eq!(
            by_id(&running, &session_id).status.state,
            idle(Some(StopReason::Interrupted))
        );
        let restarted = AgentSessionCatalog::with_home(home.clone());
        listed_open_codex_turn(&restarted, &home, &project, &unwritable);
        let session = by_id(&list(&restarted, &project), &session_id).clone();
        assert_eq!(session.status.state, SessionState::Running);
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
    }

    /// C8: neither the list nor the saved snapshot carries transcript or
    /// tool payload.
    #[test]
    fn the_list_and_its_snapshot_exclude_tool_input() {
        let (_temp, home, project) = project_dirs();
        let id = codex_id(11);
        let state = AgentSessionCatalog::with_home(home.clone());
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![
                serde_json::json!({
                    "type": "response_item",
                    "payload": {"role": "user", "content": [{"type": "input_text", "text": "SECRET_PROMPT"}]},
                    "timestamp": "2026-07-04T10:00:00Z"
                }),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "exec_command",
                        "call_id": "c1",
                        "arguments": "{\"cmd\":\"echo SECRET_TOOL_INPUT\"}"
                    },
                    "timestamp": "2026-07-04T10:01:00Z"
                }),
            ],
        );

        let result = list(&state, &project);
        let serialized = serde_json::to_string(&result).expect("serialize dto");
        assert_eq!(result.sessions.len(), 1);
        assert!(!serialized.contains("SECRET"));

        let db = super::super::cache::cache_db_path(&project);
        let saved: Vec<String> = crate::agent_sessions::block_on_io(async {
            let pool = sqlx::SqlitePool::connect_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(&db),
            )
            .await
            .unwrap();
            let rows = sqlx::query_scalar("SELECT list_json FROM acp_list_snapshot")
                .fetch_all(&pool)
                .await
                .unwrap();
            pool.close().await;
            rows
        });
        assert_eq!(saved.len(), 1);
        assert!(!saved[0].contains("SECRET"));
    }

    /// An agent the code does not name (a custom or test agent, or a new
    /// built-in one) reaches the Sessions catalogue under its own id from its
    /// list alone: no consumer keeps a list of agents.
    #[test]
    fn an_agent_with_a_list_is_a_sessions_source_under_its_own_id() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "test-agent",
            false,
            vec![("t1", &project, LISTED_AT)],
        );

        let result = list(&state, &project);

        let session = by_id(&result, "test-agent:acp:t1");
        assert_eq!(session.source.as_str(), "test-agent");
        assert!(session.resume_command.is_none());
        assert!(
            result
                .sources
                .iter()
                .any(|report| report.source.as_str() == "test-agent")
        );
    }

    #[test]
    fn acp_listed_sessions_are_scoped_to_their_space_in_their_own_namespace() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        let child = project.join("dev");
        fs::create_dir_all(&child).expect("child");
        write_root_config(&project, vec![space_ref("dev-space", "dev", None)]);
        let same_id = codex_id(12);
        write_rollout(&home, &same_id, vec![task_complete("2026-07-04T10:00:00Z")]);
        let elsewhere = temp.path().join("elsewhere");

        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "codex",
            false,
            vec![
                (same_id.as_str(), &project, LISTED_AT),
                ("in-child", &child, LISTED_AT),
                ("unrelated", &elsewhere, LISTED_AT),
                ("no-time", &project, None),
            ],
        );
        let result = list(&state, &project);

        let mut ids: Vec<_> = result.sessions.iter().map(|s| s.id.as_str()).collect();
        ids.sort();
        let same_key = format!("codex:acp:{same_id}");
        assert_eq!(ids, [same_key.as_str(), "codex:acp:in-child"]);
        let same = by_id(&result, &same_key);
        assert_eq!(
            same.status,
            SessionStatus::unknown(),
            "an ACP id without equality evidence never reads a native log"
        );
        let child_session = by_id(&result, "codex:acp:in-child");
        assert_eq!(child_session.space_id.as_deref(), Some("dev-space"));
        assert_eq!(child_session.title, "ACP in-child");
        assert_eq!(
            child_session.title_source,
            crate::agent_sessions::catalog::AgentSessionTitleSource::CliTitle
        );
        assert_eq!(child_session.last_activity_at, "2026-09-30T10:00:00Z");
        assert!(child_session.resume_command.is_none());
        assert!(!child_session.capabilities.can_resume);

        let report = &result.sources[0];
        assert_eq!(report.source, AgentAdapterKind::Codex.id());
        assert_eq!(report.counts.returned_sessions, 2);
        assert_eq!(report.counts.unresolved_candidates, 1);
        assert_eq!(report.counts.incomplete_candidates, 1);
        assert_eq!(result.status, AgentSessionsListStatus::Ok);
    }

    #[test]
    fn a_managed_terminal_never_attaches_to_a_session_in_the_acp_namespace() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(&state, "codex", false, vec![("s1", &project, LISTED_AT)]);
        let result = list_with(
            &state,
            &project,
            vec![surface("pty-1", AgentAdapterKind::Codex.id(), "s1", None)],
        );

        let listed = by_id(&result, "codex:acp:s1");
        assert!(
            listed
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.pty_id.clone())
                .is_none()
        );
    }

    #[test]
    fn a_stale_acp_source_keeps_its_last_sessions_and_leaves_the_others_untouched() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        acp_list(
            &state,
            "claude-code",
            true,
            vec![("c1", &project, LISTED_AT)],
        );
        acp_list(&state, "codex", true, vec![("x1", &project, LISTED_AT)]);
        state.acp_lists.apply(
            "claude-code",
            Err(svode_agents::AgentRuntimeError::Timeout),
            0,
        );

        let result = list(&state, &project);

        assert_eq!(result.status, AgentSessionsListStatus::Partial);
        assert!(result.sessions.iter().any(|s| s.id == "claude-code:c1"));
        assert!(result.sessions.iter().any(|s| s.id == "codex:x1"));
        let status_of = |agent: AgentAdapterKind| {
            result
                .sources
                .iter()
                .find(|report| report.source == agent.id())
                .unwrap()
                .status
        };
        assert_eq!(
            status_of(AgentAdapterKind::ClaudeCode),
            AgentSessionSourceStatus::Stale
        );
        assert_eq!(
            status_of(AgentAdapterKind::Codex),
            AgentSessionSourceStatus::Ok
        );
    }

    fn runtime_session(agent: &str, id: &str, native: bool, cwd: &Path) -> RuntimeSession {
        RuntimeSession {
            key: SessionKey::from_acp(agent, id, native),
            cwd: cwd.to_path_buf(),
            title: Some("Fix the login bug".into()),
            status: SessionStatus::runtime(SessionState::Running),
            started_at: std::time::SystemTime::now(),
            last_turn_at: None,
        }
    }

    fn system_time(at: &str) -> std::time::SystemTime {
        chrono::DateTime::parse_from_rfc3339(at)
            .expect("rfc3339")
            .into()
    }

    fn list_with_runtime(
        state: &AgentSessionCatalog,
        project: &Path,
        runtime: Vec<RuntimeSession>,
    ) -> AgentSessionsListResult {
        list_sessions(
            state,
            project.to_string_lossy().into_owned(),
            Vec::new(),
            runtime,
        )
        .expect("list sessions")
    }

    #[test]
    fn pending_fork_is_independently_addressable_without_a_live_stream_or_terminal_resume() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        let mut branch = runtime_session("codex", "branch", true, &project);
        branch.status = SessionStatus::unknown();
        branch.title = None;
        branch.last_turn_at = None;
        let runtime = vec![
            runtime_session("codex", "source", true, &project),
            branch.clone(),
        ];
        let list = list_with_runtime(&state, &project, runtime.clone());
        let row = by_id(&list, "codex:branch");
        assert!(row.capabilities.can_open_in_chat);
        assert!(!row.capabilities.can_resume);
        assert!(
            row.runtime
                .as_ref()
                .and_then(|runtime| runtime.acp_session.as_ref())
                .is_none()
        );
        let target = crate::agent_sessions::chat::chat_target(
            &state,
            project.to_string_lossy().into_owned(),
            &row.id,
            Vec::new(),
            runtime,
        )
        .unwrap()
        .unwrap();
        assert_eq!(target.key, branch.key);
        assert_eq!(target.cwd, project.canonicalize().unwrap());
    }

    #[test]
    fn a_runtime_session_is_listed_in_its_space_before_its_agent_lists_it() {
        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        let child = project.join("dev");
        fs::create_dir_all(&child).expect("child");
        write_root_config(&project, vec![space_ref("dev-space", "dev", None)]);
        let state = AgentSessionCatalog::with_home(home);
        let elsewhere = temp.path().join("elsewhere");

        let result = list_with_runtime(
            &state,
            &project,
            vec![
                runtime_session("codex", "n1", true, &child),
                runtime_session("custom-local", "c1", false, &project),
                runtime_session("codex", "other", true, &elsewhere),
            ],
        );

        let mut ids: Vec<_> = result.sessions.iter().map(|s| s.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["codex:n1", "custom-local:acp:c1"]);
        let created = by_id(&result, "codex:n1");
        assert_eq!(created.space_id.as_deref(), Some("dev-space"));
        assert_eq!(created.title, "Fix the login bug");
        assert_eq!(
            created.status,
            SessionStatus::runtime(SessionState::Running)
        );
        assert_eq!(
            created
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.acp_session.clone()),
            Some(SessionKey::from_acp("codex", "n1", true))
        );
        assert!(created.resume_command.is_some());
        let custom = by_id(&result, "custom-local:acp:c1");
        assert!(custom.resume_command.is_none());
        assert!(!custom.capabilities.can_resume);
        // Both open in the chat under the key the runtime drives them by.
        assert!(created.capabilities.can_open_in_chat && custom.capabilities.can_open_in_chat);
        assert_eq!(
            catalog_session_key(created),
            Some(SessionKey::from_acp("codex", "n1", true))
        );
        assert_eq!(
            catalog_session_key(custom),
            Some(SessionKey::from_acp("custom-local", "c1", false))
        );
        // The runtime record never reaches the saved list of the project.
        assert!(
            state
                .snapshots
                .lists(&project, |_| ())
                .values()
                .all(|list| list.sessions.is_empty())
        );
    }

    #[test]
    fn a_listed_session_the_runtime_drives_stays_one_record_with_the_runtime_status() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        let id = codex_id(21);
        acp_list(
            &state,
            "codex",
            true,
            vec![(id.as_str(), &project, LISTED_AT)],
        );

        let result = list_with_runtime(
            &state,
            &project,
            vec![runtime_session("codex", &id, true, &project)],
        );

        let key = format!("codex:{id}");
        assert_eq!(
            result
                .sessions
                .iter()
                .filter(|session| session.id == key)
                .count(),
            1
        );
        let session = by_id(&result, &key);
        assert_eq!(session.title, format!("ACP {id}"), "the listed title stays");
        assert_eq!(
            session.status,
            SessionStatus::runtime(SessionState::Running)
        );
        assert!(session.resume_command.is_some());
        assert_eq!(
            session
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.acp_session.clone()),
            Some(SessionKey::from_acp("codex", &id, true))
        );

        let hot = hot_status(
            &state,
            project.to_string_lossy().into_owned(),
            vec![key.clone()],
            Vec::new(),
            vec![runtime_session("codex", &id, true, &project)],
        )
        .expect("hot status");
        assert_eq!(hot.sessions.len(), 1);
        assert_eq!(hot.sessions[0].status.state, SessionState::Running);
    }

    #[test]
    fn a_listed_session_the_runtime_drives_moves_its_time_only_with_its_turns() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        let id = codex_id(23);
        acp_list(
            &state,
            "codex",
            true,
            vec![(id.as_str(), &project, LISTED_AT)],
        );
        let key = format!("codex:{id}");
        let times = |last_turn_at: Option<&str>| {
            let runtime = RuntimeSession {
                last_turn_at: last_turn_at.map(system_time),
                ..runtime_session("codex", &id, true, &project)
            };
            let listed = list_with_runtime(&state, &project, vec![runtime.clone()]);
            let hot = hot_status(
                &state,
                project.to_string_lossy().into_owned(),
                vec![key.clone()],
                Vec::new(),
                vec![runtime],
            )
            .expect("hot status");
            (
                by_id(&listed, &key).last_activity_at.clone(),
                hot.sessions[0].last_activity_at.clone(),
            )
        };
        let both = |at: &str| (at.to_string(), at.to_string());

        assert_eq!(
            times(None),
            both(LISTED_AT.unwrap()),
            "opening without a turn keeps the listed time"
        );
        assert_eq!(
            times(Some("2026-10-16T09:00:00Z")),
            both("2026-10-16T09:00:00Z"),
            "a turn of the runtime moves it"
        );
        assert_eq!(
            times(Some("2026-09-29T10:00:00Z")),
            both(LISTED_AT.unwrap()),
            "an older turn does not move it back"
        );
    }

    #[test]
    fn a_runtime_record_without_its_listed_one_takes_the_time_of_its_turns() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        let time = |last_turn_at: Option<&str>| {
            let runtime = RuntimeSession {
                started_at: system_time("2026-10-16T08:00:00Z"),
                last_turn_at: last_turn_at.map(system_time),
                ..runtime_session("custom-local", "c1", false, &project)
            };
            let result = list_with_runtime(&state, &project, vec![runtime]);
            by_id(&result, "custom-local:acp:c1")
                .last_activity_at
                .clone()
        };

        assert_eq!(time(Some("2026-10-16T09:00:00Z")), "2026-10-16T09:00:00Z");
        assert_eq!(
            time(None),
            "2026-10-16T08:00:00Z",
            "one opened without a turn yet has its opening"
        );
    }

    #[test]
    fn a_listed_session_opens_in_the_chat_under_its_key_in_its_directory() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        let id = codex_id(22);
        acp_list(
            &state,
            "codex",
            true,
            vec![(id.as_str(), &project, LISTED_AT)],
        );

        let target = crate::agent_sessions::chat::chat_target(
            &state,
            project.to_string_lossy().into_owned(),
            &format!("codex:{id}"),
            Vec::new(),
            Vec::new(),
        )
        .expect("chat target")
        .expect("a listed session opens in the chat");
        assert_eq!(target.agent, "codex");
        assert_eq!(target.key, SessionKey::from_acp("codex", &id, true));
        assert_eq!(
            target.cwd,
            PathBuf::from(svode_core::system_path::user_facing_path(
                &fs::canonicalize(&project).unwrap()
            )),
            "the canonical folder as the user sees it, without the verbatim prefix of Windows"
        );
        // Nothing tells whether another process writes to it.
        assert_eq!(
            target.liveness,
            svode_agents::writer::ExternalLiveness::Unknown
        );

        assert_eq!(
            crate::agent_sessions::chat::chat_target(
                &state,
                project.to_string_lossy().into_owned(),
                "codex:unknown",
                Vec::new(),
                Vec::new(),
            )
            .expect("chat target"),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn qwen_windows_chat_uses_listed_spelling_in_the_checked_space_after_restart() {
        use crate::agent_sessions::chat::chat_target;
        use crate::agent_sessions::scope::project_folders;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let project = temp.path().join("Project Пример");
        let child = project.join("Child Space");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(&outside).unwrap();
        write_root_config(
            &project,
            vec![
                space_ref("child", "Child Space", None),
                space_ref("missing", "missing", None),
            ],
        );
        let project = project.canonicalize().unwrap();
        let child = child.canonicalize().unwrap();
        let ordinary_root = PathBuf::from(svode_core::system_path::user_facing_path(&project));
        let ordinary_child = PathBuf::from(svode_core::system_path::user_facing_path(&child));
        let project_str = ordinary_root.to_string_lossy().into_owned();
        assert_eq!(project_folders(&project), [project.clone(), child.clone()]);
        let state = AgentSessionCatalog::with_home(home.clone());
        let records = vec![
            ("normal-root", ordinary_root.as_path(), LISTED_AT),
            ("legacy-root", project.as_path(), LISTED_AT),
            ("normal-child", ordinary_child.as_path(), LISTED_AT),
            ("legacy-child", child.as_path(), LISTED_AT),
            ("unrelated", outside.as_path(), LISTED_AT),
        ];
        acp_list(&state, "qwen-code", true, records.clone());
        let assert_targets = |state: &AgentSessionCatalog| {
            let listed = list(state, &project);
            assert_eq!(listed.sessions.len(), 4);
            assert_eq!(
                listed.summary.unresolved_candidates,
                if listed.cache.mode == AgentSessionsCacheMode::Current {
                    1
                } else {
                    0
                }
            );
            for (id, checked, spelling, space) in [
                ("normal-root", &project, &ordinary_root, None),
                ("legacy-root", &project, &project, None),
                ("normal-child", &child, &ordinary_child, Some("child")),
                ("legacy-child", &child, &child, Some("child")),
            ] {
                let catalogue_id = format!("qwen-code:{id}");
                let shown = by_id(&listed, &catalogue_id);
                assert_eq!(shown.space_id.as_deref(), space);
                assert_eq!(shown.acp_cwd.as_deref(), Some(spelling.as_path()));
                let target = chat_target(
                    state,
                    project_str.clone(),
                    &catalogue_id,
                    Vec::new(),
                    Vec::new(),
                )
                .unwrap()
                .unwrap();
                assert_eq!(target.key, SessionKey::from_acp("qwen-code", id, true));
                assert_eq!(&target.cwd, checked);
                assert_eq!(target.qwen_cwd.as_deref(), Some(spelling.as_path()));
            }
            assert!(
                chat_target(
                    state,
                    project_str.clone(),
                    "qwen-code:unrelated",
                    Vec::new(),
                    Vec::new()
                )
                .unwrap()
                .is_none()
            );
        };

        assert_targets(&state);
        state.acp_lists.apply(
            "qwen-code",
            Err(svode_agents::AgentRuntimeError::Timeout),
            0,
        );
        let stale = list(&state, &project);
        assert!(
            stale
                .sources
                .iter()
                .any(|source| source.source == AgentAdapterKind::QwenCode.id()
                    && source.status == AgentSessionSourceStatus::Stale)
        );
        assert_targets(&state);
        drop(state);

        let restarted = AgentSessionCatalog::with_home(home);
        assert_eq!(
            list(&restarted, &project).cache.mode,
            AgentSessionsCacheMode::StaleSnapshot
        );
        assert_targets(&restarted);
        acp_list(&restarted, "qwen-code", true, records);
        assert_targets(&restarted);
    }

    /// A native status source of an agent of `07`, as slices 8.1–8.5 add
    /// them: its reads, or the problem of its store.
    struct StoreSource(Result<HashMap<String, NativeLogRead>, String>);

    impl NativeStatusSource for StoreSource {
        fn read(&self, ids: &[&str]) -> Result<SourceReads, String> {
            let reads = self.0.clone()?;
            Ok(SourceReads {
                sessions: reads
                    .into_iter()
                    .filter(|(id, _)| ids.contains(&id.as_str()))
                    .collect(),
                reparsed: 0,
            })
        }
    }

    fn store_read(
        state: SessionState,
        observed_at: DateTime<Utc>,
        process: Option<ProcessRecord>,
    ) -> NativeLogRead {
        NativeLogRead {
            file: None,
            companions: Vec::new(),
            status: Some(NativeStatusEvidence {
                state,
                reason: "store evidence".to_string(),
                observed_at: Some(observed_at),
                waiting_since: None,
            }),
            launch_id: None,
            process,
        }
    }

    fn hermes_with(
        state: &AgentSessionCatalog,
        project: &Path,
        reads: Result<Vec<(&str, NativeLogRead)>, String>,
    ) {
        let hermes = AgentAdapterKind::Hermes.id();
        let ids = match &reads {
            Ok(reads) => reads.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            Err(_) => vec!["h1"],
        };
        acp_list(
            state,
            hermes.as_str(),
            true,
            ids.iter().map(|id| (*id, project, LISTED_AT)).collect(),
        );
        state.native_status.set_source(
            hermes,
            Arc::new(StoreSource(reads.map(|reads| {
                reads
                    .into_iter()
                    .map(|(id, read)| (id.to_string(), read))
                    .collect()
            }))),
        );
    }

    fn chat_liveness(state: &AgentSessionCatalog, project: &Path, id: &str) -> ExternalLiveness {
        chat_target_of(state, project, id).liveness
    }

    fn chat_target_of(
        state: &AgentSessionCatalog,
        project: &Path,
        id: &str,
    ) -> crate::agent_sessions::chat::ChatTarget {
        crate::agent_sessions::chat::chat_target(
            state,
            project.to_string_lossy().into_owned(),
            id,
            Vec::new(),
            Vec::new(),
        )
        .expect("chat target")
        .expect("listed session")
    }

    fn live_child() -> std::process::Child {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("ping");
            command.args(["-n", "60", "127.0.0.1"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = std::process::Command::new("sleep");
            command.arg("60");
            command
        };
        command
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn a child process")
    }

    fn holder(pid: u32) -> Option<ProcessRecord> {
        Some(ProcessRecord {
            pid,
            host: None,
            started_by: Utc::now() + chrono::Duration::seconds(1),
        })
    }

    #[test]
    fn an_open_turn_of_an_agent_of_07_follows_the_process_that_holds_it() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        let mut child = live_child();
        let mut exited = live_child();
        let exited_pid = exited.id();
        exited.kill().expect("kill");
        exited.wait().expect("reap");
        let recent = Utc::now() - chrono::Duration::minutes(1);
        let stale = Utc::now() - chrono::Duration::seconds(SOURCE_LOG_ACTIVE_STALE_AFTER_SECS + 60);
        hermes_with(
            &state,
            &project,
            Ok(vec![
                ("alive", store_read(PERMISSION, recent, holder(child.id()))),
                ("dead", store_read(PERMISSION, recent, holder(exited_pid))),
                ("unsignalled", store_read(PERMISSION, recent, None)),
                (
                    "unsignalled-stale",
                    store_read(SessionState::Running, stale, None),
                ),
                (
                    "closed",
                    store_read(idle(Some(StopReason::EndTurn)), recent, holder(exited_pid)),
                ),
            ]),
        );

        let result = list(&state, &project);
        let alive_liveness = chat_liveness(&state, &project, "hermes:alive");
        child.kill().ok();
        child.wait().ok();

        let status = |id: &str| by_id(&result, id).status;
        assert_eq!(status("hermes:alive").state, PERMISSION);
        assert_eq!(
            status("hermes:alive").source,
            StatusSource::NativeStatusReader
        );
        assert_eq!(
            status("hermes:alive").confidence,
            StatusConfidence::Approximate
        );
        assert_eq!(
            status("hermes:dead").state,
            idle(Some(StopReason::Interrupted))
        );
        assert_eq!(status("hermes:unsignalled").state, SessionState::Running);
        assert_eq!(
            status("hermes:unsignalled-stale").state,
            SessionState::Unknown
        );
        assert_eq!(
            status("hermes:closed").state,
            idle(Some(StopReason::EndTurn))
        );

        assert_eq!(alive_liveness, ExternalLiveness::ExternalActive);
        for id in [
            "hermes:dead",
            "hermes:unsignalled",
            "hermes:unsignalled-stale",
            "hermes:closed",
        ] {
            let target = chat_target_of(&state, &project, id);
            assert_eq!(target.liveness, ExternalLiveness::Unknown, "{id}");
            // Only a turn still open may be run by another process (DF-177).
            assert_eq!(target.turn_open, id == "hermes:unsignalled", "{id}");
        }
    }

    #[test]
    fn a_native_running_codex_turn_stays_another_writer() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let id = codex_id(31);
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&recent_source_log_timestamp())],
        );

        assert_eq!(
            chat_liveness(&state, &project, &format!("codex:{id}")),
            ExternalLiveness::ExternalActive
        );
    }

    #[test]
    fn an_unreadable_native_store_is_a_diagnostic_of_its_agent_alone() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let id = codex_id(32);
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&recent_source_log_timestamp())],
        );
        hermes_with(
            &state,
            &project,
            Err("state.db cannot be opened".to_string()),
        );

        let result = list(&state, &project);

        assert_eq!(result.status, AgentSessionsListStatus::Partial);
        let hermes = result
            .sources
            .iter()
            .find(|report| report.source == AgentAdapterKind::Hermes.id())
            .expect("hermes report");
        assert_eq!(hermes.status, AgentSessionSourceStatus::Stale);
        let diagnostic = &hermes.diagnostics[0];
        assert_eq!(diagnostic.code, "native-status-unavailable");
        assert!(
            diagnostic.message.contains("Hermes"),
            "{}",
            diagnostic.message
        );
        assert!(diagnostic.message.contains("state.db cannot be opened"));
        assert_eq!(by_id(&result, "hermes:h1").status, SessionStatus::unknown());

        let codex = result
            .sources
            .iter()
            .find(|report| report.source == AgentAdapterKind::Codex.id())
            .expect("codex report");
        assert_eq!(codex.status, AgentSessionSourceStatus::Ok);
        assert!(codex.diagnostics.is_empty());
        assert_eq!(
            by_id(&result, &format!("codex:{id}")).status.state,
            SessionState::Running
        );
    }

    #[test]
    fn an_unknown_status_value_is_an_unknown_session_without_a_diagnostic() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        hermes_with(
            &state,
            &project,
            Ok(vec![(
                "h1",
                store_read(SessionState::Unknown, Utc::now(), None),
            )]),
        );

        let result = list(&state, &project);

        assert_eq!(result.status, AgentSessionsListStatus::Ok);
        assert!(
            result
                .sources
                .iter()
                .all(|report| report.diagnostics.is_empty())
        );
        let session = by_id(&result, "hermes:h1");
        assert_eq!(session.status.state, SessionState::Unknown);
        assert_eq!(session.status.source, StatusSource::NativeStatusReader);
    }

    /// The Hermes store of the device in `home`, read by the catalogue as
    /// the list triggers read it.
    fn hermes_store(state: &AgentSessionCatalog, home: &Path, sql: &str) {
        crate::agent_sessions::native_status::hermes::fixture::store(
            &home.join(".hermes/state.db"),
            sql,
        );
        read_hermes_store(state);
    }

    fn read_hermes_store(state: &AgentSessionCatalog) {
        let reads = state.native_catalogs.refresh(&[AgentAdapterKind::Hermes]);
        crate::agent_sessions::block_on_io(async {
            for read in reads {
                read.await.expect("native catalogue read");
            }
        });
    }

    fn hermes_session(id: &str, source: &str, cwd: &Path, extra: &str) -> String {
        crate::agent_sessions::native_status::hermes::fixture::session(
            id,
            source,
            Some(&cwd.to_string_lossy()),
            extra,
        )
    }

    fn hermes_answer(id: &str) -> String {
        format!(
            "INSERT INTO messages (session_id, role, content, timestamp, finish_reason) \
             VALUES ('{id}', 'assistant', 'not read', 1800000000, 'stop');"
        )
    }

    /// An ACP conversation compressed from `r` into `t`, an external CLI
    /// session in the project and one outside it.
    fn hermes_conversations(project: &Path, elsewhere: &Path) -> String {
        [
            hermes_session("r", "acp", project, "end_reason = 'compression'"),
            hermes_session(
                "t",
                "acp",
                project,
                "parent_session_id = 'r', started_at = 1800000200",
            ),
            hermes_answer("t"),
            hermes_session("cli", "cli", project, ""),
            hermes_answer("cli"),
            hermes_session("away", "cli", elsewhere, ""),
        ]
        .concat()
    }

    #[test]
    fn session_origin_matches_native_conversation_aliases() {
        use crate::agent_sessions::{begin_session_origin, bind_session_origin, block_on_io};
        use crate::identity::RuntimeHost;
        use svode_core::project::registry;

        let (temp, home, project) = project_dirs();
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let config = temp.path().join("device");
        let host = RuntimeHost::open(&config).unwrap();
        registry::register(&config, &project).unwrap();
        block_on_io(async {
            let origin = begin_session_origin(&host, None, project.clone())
                .await
                .unwrap();
            let key = SessionKey::from_acp("hermes", "t", true);
            bind_session_origin(origin, &key).await.unwrap();
        });

        let state = AgentSessionCatalog::with_home(home.clone()).for_host(&host);
        hermes_store(&state, &home, &hermes_conversations(&elsewhere, &elsewhere));
        let result = list_sessions(
            &state,
            project.to_string_lossy().into_owned(),
            Vec::new(),
            vec![runtime_session("hermes", "t", true, &elsewhere)],
        )
        .unwrap();

        assert_eq!(result.sessions.len(), 1);
        let session = by_id(&result, "hermes:r");
        assert_eq!(session.alias_ids, ["hermes:t"]);
        assert_eq!(session.scope_kind, AgentSessionScopeKind::Project);
        assert!(session.runtime.as_ref().unwrap().acp_session.is_some());
    }

    #[test]
    fn a_hermes_conversation_is_one_record_under_its_root_that_continues_at_its_tip() {
        let (temp, home, project) = project_dirs();
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let state = AgentSessionCatalog::with_home(home.clone());
        hermes_store(&state, &home, &hermes_conversations(&project, &elsewhere));

        let result = list(&state, &project);
        let mut ids = result
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, ["hermes:cli", "hermes:r"]);
        let report = result
            .sources
            .iter()
            .find(|report| report.source == AgentAdapterKind::Hermes.id())
            .expect("hermes report");
        assert_eq!(report.status, AgentSessionSourceStatus::Ok);

        let chain = by_id(&result, "hermes:r");
        assert_eq!(chain.alias_ids, ["hermes:t"]);
        assert_eq!(chain.scope_kind, AgentSessionScopeKind::Project);
        assert!(chain.capabilities.can_open_in_chat);
        let resume = chain.resume_command.as_ref().expect("resume command");
        assert_eq!(resume.program, "hermes");
        assert_eq!(resume.args, ["-p", "default", "--resume", "t"]);
        assert_eq!(
            chain.status.state,
            idle(Some(StopReason::EndTurn)),
            "the last message of the tip"
        );
        assert_eq!(chain.status.source, StatusSource::NativeStatusReader);

        let external = by_id(&result, "hermes:cli");
        assert!(
            !external.capabilities.can_open_in_chat,
            "Hermes loads only its ACP origin over ACP"
        );
        assert!(external.capabilities.can_resume);
        assert_eq!(
            external.resume_command.as_ref().unwrap().args,
            ["-p", "default", "--resume", "cli"]
        );

        let chat = |id: &str| {
            crate::agent_sessions::chat::chat_target(
                &state,
                project.to_string_lossy().into_owned(),
                id,
                Vec::new(),
                Vec::new(),
            )
            .expect("chat target")
        };
        let target = chat("hermes:r").expect("an ACP conversation opens in the chat");
        assert_eq!(target.key, SessionKey::from_acp("hermes", "t", true));
        assert_eq!(
            chat("hermes:t").expect("a key of another link").key,
            target.key
        );
        assert_eq!(chat("hermes:cli"), None, "an external session is not");

        let hot = hot(&state, &project, "hermes:t");
        assert_eq!(hot.sessions.len(), 1);
        assert_eq!(hot.sessions[0].id, "hermes:r");

        // The chat drives the tip: still the one record of the root.
        let result = list_with_runtime(
            &state,
            &project,
            vec![runtime_session("hermes", "t", true, &project)],
        );
        assert_eq!(
            result
                .sessions
                .iter()
                .filter(|session| session.source == AgentAdapterKind::Hermes.id())
                .count(),
            2
        );
        let driven = by_id(&result, "hermes:r");
        assert_eq!(driven.status.source, StatusSource::SvodeRuntime);
        assert_eq!(
            driven.runtime.as_ref().unwrap().acp_session,
            Some(SessionKey::from_acp("hermes", "t", true))
        );
    }

    #[test]
    fn the_saved_hermes_list_is_shown_after_a_restart_with_what_its_store_told() {
        let (temp, home, project) = project_dirs();
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let state = AgentSessionCatalog::with_home(home.clone());
        hermes_store(&state, &home, &hermes_conversations(&project, &elsewhere));
        list(&state, &project);

        let restarted = AgentSessionCatalog::with_home(home);
        let result = list(&restarted, &project);
        assert_eq!(result.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        let chain = by_id(&result, "hermes:r");
        assert_eq!(chain.alias_ids, ["hermes:t"]);
        assert_eq!(
            chain.resume_command.as_ref().unwrap().args,
            ["-p", "default", "--resume", "t"]
        );
        assert!(!by_id(&result, "hermes:cli").capabilities.can_open_in_chat);
        assert_eq!(
            result.sources[0].diagnostics[0].code,
            "native-catalog-snapshot"
        );

        read_hermes_store(&restarted);
        let result = list(&restarted, &project);
        assert_eq!(result.cache.mode, AgentSessionsCacheMode::Current);
        assert_eq!(result.sessions.len(), 2);
    }

    /// DF-173 acceptance 7: a Hermes conversation keeps the time of its last
    /// turn after Svode killed its process or a view disconnected it; a new
    /// turn moves it.
    #[test]
    fn a_hermes_conversation_keeps_the_time_of_its_last_turn_after_its_process_ends() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let said = |id: &str, role: &str, at: i64| {
            format!(
                "INSERT INTO messages (session_id, role, content, timestamp) \
                 VALUES ('{id}', '{role}', 'not read', {at});"
            )
        };
        let sessions = [
            hermes_session("killed", "acp", &project, "last_activity_at = NULL"),
            said("killed", "assistant", 1800000500),
            hermes_session(
                "between",
                "acp",
                &project,
                "last_activity_at = NULL, ended_at = 1800000610",
            ),
            said("between", "assistant", 1800000600),
            hermes_session(
                "viewed",
                "acp",
                &project,
                "last_activity_at = NULL, ended_at = 1800000900",
            ),
            said("viewed", "assistant", 1800000400),
        ]
        .concat();
        hermes_store(&state, &home, &sessions);
        let time = |at: i64| {
            chrono::TimeZone::timestamp_opt(&Utc, at, 0)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        };

        let result = list(&state, &project);
        assert_eq!(
            by_id(&result, "hermes:killed").last_activity_at,
            time(1800000500)
        );
        assert_eq!(
            by_id(&result, "hermes:viewed").last_activity_at,
            time(1800000400)
        );
        assert_eq!(
            order(&result),
            ["hermes:between", "hermes:killed", "hermes:viewed"]
        );
        assert_eq!(
            hot(&state, &project, "hermes:viewed").sessions[0].last_activity_at,
            time(1800000400)
        );
        let restarted = AgentSessionCatalog::with_home(home.clone());
        let saved = list(&restarted, &project);
        assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert_eq!(
            by_id(&saved, "hermes:viewed").last_activity_at,
            time(1800000400),
            "the saved list keeps the time after a restart"
        );

        fs::remove_file(home.join(".hermes/state.db")).unwrap();
        hermes_store(
            &state,
            &home,
            &[sessions, said("viewed", "user", 1800000950)].concat(),
        );
        let worked = list(&state, &project);
        assert_eq!(
            by_id(&worked, "hermes:viewed").last_activity_at,
            time(1800000950)
        );
        assert_eq!(order(&worked)[0], "hermes:viewed");
    }

    #[test]
    fn a_hermes_turn_lease_of_a_live_process_is_another_writer() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let mut child = live_child();
        let now = Utc::now().timestamp() as f64;
        let lease = |id: &str, acquired_at: f64, expires_at: f64| {
            format!(
                "INSERT INTO session_turn_leases VALUES ('{id}', 'pid={}:turn=1:platform=cli', \
                 {acquired_at}, {expires_at});",
                child.id()
            )
        };
        hermes_store(
            &state,
            &home,
            &[
                hermes_session("held", "acp", &project, ""),
                lease("held", now + 5.0, now + 240.0),
                hermes_session("expired", "acp", &project, ""),
                lease("expired", now + 5.0, now - 1.0),
                hermes_session("free", "acp", &project, ""),
                hermes_answer("free"),
            ]
            .concat(),
        );

        let result = list(&state, &project);
        let held = chat_liveness(&state, &project, "hermes:held");
        let expired = chat_liveness(&state, &project, "hermes:expired");
        let free = chat_liveness(&state, &project, "hermes:free");
        child.kill().ok();
        child.wait().ok();

        assert_eq!(
            by_id(&result, "hermes:held").status.state,
            SessionState::Running
        );
        assert_eq!(held, ExternalLiveness::ExternalActive);
        assert_eq!(
            by_id(&result, "hermes:expired").status.state,
            SessionState::Unknown
        );
        assert_eq!(expired, ExternalLiveness::Unknown);
        assert_eq!(free, ExternalLiveness::Unknown, "no lease is never free");
    }

    #[test]
    fn a_disabled_hermes_keeps_its_shown_sessions_and_its_store_is_not_read() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        hermes_store(
            &state,
            &home,
            &[
                hermes_session("h1", "cli", &project, ""),
                hermes_answer("h1"),
            ]
            .concat(),
        );
        assert_eq!(
            by_id(&list(&state, &project), "hermes:h1").status.state,
            idle(Some(StopReason::EndTurn))
        );

        assert!(state.native_catalogs.refresh(&[]).is_empty());
        let result = list(&state, &project);
        let session = by_id(&result, "hermes:h1");
        assert_eq!(
            session.status,
            SessionStatus::unknown(),
            "the store is not read"
        );
    }

    #[test]
    fn a_hermes_store_of_an_unknown_format_is_its_diagnostic_alone() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let id = codex_id(41);
        listed_codex(
            &state,
            &home,
            &project,
            &id,
            vec![task_started(&recent_source_log_timestamp())],
        );
        hermes_store(
            &state,
            &home,
            &[
                hermes_session("h1", "cli", &project, ""),
                "UPDATE schema_version SET version = 30;".to_string(),
            ]
            .concat(),
        );

        let result = list(&state, &project);
        assert_eq!(result.status, AgentSessionsListStatus::Partial);
        let hermes = result
            .sources
            .iter()
            .find(|report| report.source == AgentAdapterKind::Hermes.id())
            .expect("hermes report");
        assert_eq!(hermes.status, AgentSessionSourceStatus::Stale);
        assert_eq!(hermes.diagnostics[0].code, "native-catalog-stale");
        assert!(hermes.diagnostics[0].message.contains("Hermes"));
        assert!(
            result
                .sessions
                .iter()
                .all(|session| session.source != AgentAdapterKind::Hermes.id())
        );
        let codex = result
            .sources
            .iter()
            .find(|report| report.source == AgentAdapterKind::Codex.id())
            .expect("codex report");
        assert_eq!(codex.status, AgentSessionSourceStatus::Ok);
        assert_eq!(
            by_id(&result, &format!("codex:{id}")).status.state,
            SessionState::Running
        );
    }

    /// opencode's sessions listed in the project, read from this
    /// `opencode.db`.
    fn opencode_with(
        state: &AgentSessionCatalog,
        project: &Path,
        db: &Path,
        sessions: &[crate::agent_sessions::native_status::opencode::fixture::Session],
        extra: &[&str],
    ) {
        use crate::agent_sessions::native_status::opencode;

        opencode::fixture::write(db, sessions, extra);
        acp_list(
            state,
            "opencode",
            true,
            sessions
                .iter()
                .map(|(id, ..)| (*id, project, LISTED_AT))
                .collect(),
        );
        let db = db.to_path_buf();
        state.native_status.set_source(
            AgentAdapterKind::Opencode.id(),
            Arc::new(opencode::Database::new(move || Ok(db.clone()))),
        );
    }

    fn read_native_catalog(state: &AgentSessionCatalog, agent: AgentAdapterKind) {
        let reads = state.native_catalogs.refresh(&[agent]);
        crate::agent_sessions::block_on_io(async {
            for read in reads {
                read.await.expect("native catalogue read");
            }
        });
    }

    #[test]
    fn cursor_acp_sessions_terminal_chats_and_ide_chats_of_one_folder_and_title_are_apart() {
        use crate::agent_sessions::native_catalog::cursor_chats::tests::{chat, folder_of, meta};
        use crate::agent_sessions::native_catalog::cursor_ide::{self, tests as ide};

        let (temp, home, project) = project_dirs();
        let root = home.join(".cursor");
        chat(
            &root,
            &folder_of(&project),
            "c1",
            meta(&project, Some("ACP c1")),
            true,
        );
        let moved = folder_of(&temp.path().join("moved"));
        chat(&root, &moved, "c2", meta(&project, None), true);
        ide::store(
            &cursor_ide::app_data_dir(&home, |_| None),
            &[
                ide::HEADERS_TABLE.to_string(),
                ide::row(
                    "c1",
                    Some(1_800_000_100_000),
                    (0, 0),
                    &ide::in_folder("ACP c1", &project),
                ),
            ]
            .concat(),
        );
        let state = AgentSessionCatalog::with_home(home.clone());
        acp_list(&state, "cursor", false, vec![("c1", &project, LISTED_AT)]);
        read_native_catalog(&state, AgentAdapterKind::Cursor);

        let result = list(&state, &project);
        let mut ids = result
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(
            ids,
            ["cursor:acp:c1", "cursor:c1", "cursor:c2", "cursor:ide:c1"]
        );
        let reports = result
            .sources
            .iter()
            .filter(|report| report.source == AgentAdapterKind::Cursor.id())
            .collect::<Vec<_>>();
        assert_eq!(
            reports.len(),
            3,
            "its ACP list, its chat folders and its IDE chats"
        );
        assert!(
            reports
                .iter()
                .all(|report| report.status == AgentSessionSourceStatus::Ok)
        );

        let acp = by_id(&result, "cursor:acp:c1");
        assert!(acp.capabilities.can_open_in_chat);
        assert!(!acp.capabilities.can_resume);
        assert!(acp.resume_command.is_none());

        let terminal = by_id(&result, "cursor:c1");
        assert_eq!(terminal.title, "ACP c1");
        assert_eq!(terminal.cwd, acp.cwd);
        assert!(!terminal.capabilities.can_open_in_chat);
        assert!(terminal.capabilities.can_resume);
        let resume = terminal.resume_command.as_ref().expect("resume command");
        assert_eq!(resume.program, "cursor-agent");
        assert_eq!(resume.args, ["--resume", "c1"]);
        assert_eq!(resume.cwd, terminal.cwd, "in the folder of the chat");
        assert_eq!(terminal.status.state, SessionState::Unknown);
        assert!(!terminal.native_external_writer);

        assert!(!terminal.capabilities.continues_in_ide);

        let in_ide = by_id(&result, "cursor:ide:c1");
        assert_eq!(in_ide.source_session_id, "c1");
        assert_eq!(in_ide.title, "ACP c1");
        assert_eq!(in_ide.cwd, acp.cwd);
        assert!(!in_ide.capabilities.can_open_in_chat);
        assert!(!in_ide.capabilities.can_resume);
        assert!(in_ide.capabilities.continues_in_ide);
        assert!(in_ide.resume_command.is_none());
        assert_eq!(in_ide.status.state, SessionState::Unknown);
        assert!(!in_ide.native_external_writer);

        let elsewhere = by_id(&result, "cursor:c2");
        assert!(
            !elsewhere.capabilities.can_resume,
            "the CLI would look for the chat in another chat folder"
        );
        assert!(elsewhere.resume_command.is_none());

        let chat_target = |state: &AgentSessionCatalog, id: &str| {
            crate::agent_sessions::chat::chat_target(
                state,
                project.to_string_lossy().into_owned(),
                id,
                Vec::new(),
                Vec::new(),
            )
            .expect("chat target")
        };
        assert_eq!(chat_target(&state, "cursor:c1"), None);
        assert_eq!(chat_target(&state, "cursor:ide:c1"), None);
        assert!(chat_target(&state, "cursor:acp:c1").is_some());

        // What the chat folders told is saved with the list.
        let restarted = AgentSessionCatalog::with_home(home);
        let result = list(&restarted, &project);
        assert_eq!(result.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        assert!(by_id(&result, "cursor:c1").capabilities.can_resume);
        assert!(!by_id(&result, "cursor:c2").capabilities.can_resume);
        assert!(
            by_id(&result, "cursor:ide:c1")
                .capabilities
                .continues_in_ide
        );
    }

    #[test]
    fn an_ide_chat_of_a_multi_root_workspace_is_in_the_first_of_its_folders_the_project_holds() {
        use crate::agent_sessions::native_catalog::cursor_ide::{self, tests as ide};

        let temp = tempfile::tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let project = temp.path().join("project");
        let dev = project.join("dev");
        let other = temp.path().join("other");
        for dir in [&dev, &other] {
            fs::create_dir_all(dir).expect("dir");
        }
        write_root_config(&project, vec![space_ref("dev-space", "dev", None)]);
        let workspaces = temp.path().join("workspaces");
        let file = |name: &str, folders: &[&str]| {
            let file = workspaces.join(name);
            write(
                &file,
                &serde_json::json!({
                    "folders": folders
                        .iter()
                        .map(|path| serde_json::json!({ "path": path }))
                        .collect::<Vec<_>>()
                })
                .to_string(),
            );
            file
        };
        let work = file(
            "work.code-workspace",
            &["../other", "../project/dev", "../project"],
        );
        let elsewhere = file("elsewhere.code-workspace", &["../other"]);
        let chats = [
            ("work", work),
            ("elsewhere", elsewhere),
            ("deleted", workspaces.join("deleted.code-workspace")),
        ];
        ide::store(
            &cursor_ide::app_data_dir(&home, |_| None),
            &std::iter::once(ide::HEADERS_TABLE.to_string())
                .chain(chats.iter().map(|(id, file)| {
                    ide::row(
                        id,
                        Some(1_800_000_100_000),
                        (0, 0),
                        &ide::in_workspace(id, file),
                    )
                }))
                .collect::<String>(),
        );
        let state = AgentSessionCatalog::with_home(home);
        read_native_catalog(&state, AgentAdapterKind::Cursor);

        let result = list(&state, &project);
        let ids = result
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            ["cursor:ide:work"],
            "no folder of the project, or the workspace file is gone"
        );
        let work = by_id(&result, "cursor:ide:work");
        assert_eq!(work.scope_kind, AgentSessionScopeKind::Space);
        assert_eq!(work.space_id.as_deref(), Some("dev-space"));
        assert_eq!(
            work.cwd.as_deref(),
            Some(fs::canonicalize(&dev).unwrap().to_string_lossy().as_ref())
        );
        let hot = hot(&state, &project, "cursor:ide:work");
        assert_eq!(hot.sessions.len(), 1);
        assert_eq!(hot.sessions[0].space_id.as_deref(), Some("dev-space"));

        // The other project of its folders has it too.
        write_root_config(&other, Vec::new());
        let result = list(&state, &other);
        assert_eq!(
            by_id(&result, "cursor:ide:work").cwd.as_deref(),
            Some(fs::canonicalize(&other).unwrap().to_string_lossy().as_ref())
        );
        by_id(&result, "cursor:ide:elsewhere");
    }

    #[test]
    fn a_cursor_chat_of_another_format_is_the_diagnostic_of_its_chat_folders_alone() {
        use crate::agent_sessions::native_catalog::cursor_chats::tests::{chat, folder_of, meta};

        let (_temp, home, project) = project_dirs();
        let root = home.join(".cursor");
        let folder = folder_of(&project);
        chat(&root, &folder, "c1", meta(&project, None), true);
        let state = AgentSessionCatalog::with_home(home);
        acp_list(&state, "cursor", false, vec![("a1", &project, LISTED_AT)]);
        read_native_catalog(&state, AgentAdapterKind::Cursor);
        let mut newer = meta(&project, None);
        newer["schemaVersion"] = serde_json::json!(2);
        chat(&root, &folder, "c2", newer, true);
        read_native_catalog(&state, AgentAdapterKind::Cursor);

        let result = list(&state, &project);
        assert_eq!(result.status, AgentSessionsListStatus::Partial);
        by_id(&result, "cursor:acp:a1");
        by_id(&result, "cursor:c1");
        let stale = result
            .sources
            .iter()
            .filter(|report| report.status == AgentSessionSourceStatus::Stale)
            .collect::<Vec<_>>();
        assert_eq!(stale.len(), 1, "the ACP list is untouched");
        let diagnostic = &stale[0].diagnostics[0];
        assert_eq!(diagnostic.code, "native-catalog-stale");
        assert!(
            diagnostic.message.contains("Cursor"),
            "{}",
            diagnostic.message
        );
        assert!(diagnostic.message.contains("schemaVersion"));
    }

    #[test]
    fn a_cursor_ide_store_of_another_format_is_the_diagnostic_of_its_ide_chats_alone() {
        use crate::agent_sessions::native_catalog::cursor_chats::tests::{chat, folder_of, meta};
        use crate::agent_sessions::native_catalog::cursor_ide::{self, tests as ide};

        let (_temp, home, project) = project_dirs();
        chat(
            &home.join(".cursor"),
            &folder_of(&project),
            "c1",
            meta(&project, None),
            true,
        );
        let app_data = cursor_ide::app_data_dir(&home, |_| None);
        ide::store(
            &app_data,
            &[
                ide::HEADERS_TABLE.to_string(),
                ide::row(
                    "i1",
                    Some(1_800_000_100_000),
                    (0, 0),
                    &ide::in_folder("IDE", &project),
                ),
            ]
            .concat(),
        );
        let state = AgentSessionCatalog::with_home(home);
        acp_list(&state, "cursor", false, vec![("a1", &project, LISTED_AT)]);
        read_native_catalog(&state, AgentAdapterKind::Cursor);
        fs::remove_dir_all(&app_data).unwrap();
        ide::store(&app_data, "CREATE TABLE ItemTable (key TEXT, value BLOB);");
        read_native_catalog(&state, AgentAdapterKind::Cursor);

        let result = list(&state, &project);
        assert_eq!(result.status, AgentSessionsListStatus::Partial);
        by_id(&result, "cursor:acp:a1");
        by_id(&result, "cursor:c1");
        by_id(&result, "cursor:ide:i1");
        let stale = result
            .sources
            .iter()
            .filter(|report| report.status == AgentSessionSourceStatus::Stale)
            .collect::<Vec<_>>();
        assert_eq!(
            stale.len(),
            1,
            "the ACP list and the chat folders are untouched"
        );
        let diagnostic = &stale[0].diagnostics[0];
        assert_eq!(diagnostic.code, "native-catalog-stale");
        assert!(
            diagnostic
                .message
                .contains("Showing the last sessions read")
        );
        assert!(
            diagnostic.message.contains("Cursor")
                && diagnostic.message.contains("not the format Svode reads"),
            "{}",
            diagnostic.message
        );
    }

    #[test]
    fn an_opencode_session_shows_its_claimed_turn_and_the_outcome_of_its_last_one() {
        let (temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        let ms = |offset: chrono::Duration| (Utc::now() + offset).timestamp_millis();
        let recent = ms(chrono::Duration::minutes(-1));
        let stale = ms(chrono::Duration::seconds(
            -(SOURCE_LOG_ACTIVE_STALE_AFTER_SECS + 60),
        ));
        opencode_with(
            &state,
            &project,
            &temp.path().join("opencode.db"),
            &[
                ("claim", Some(recent), Some(recent), Some("succeeded")),
                ("stale-claim", Some(stale), None, None),
                ("succeeded", None, Some(recent), Some("succeeded")),
                ("failed", None, Some(recent), Some("failed")),
                ("interrupted", None, Some(recent), Some("interrupted")),
                ("no-turn", None, None, None),
            ],
            &[],
        );

        let result = list(&state, &project);

        assert_eq!(result.status, AgentSessionsListStatus::Ok);
        let status = |id: &str| by_id(&result, &format!("opencode:{id}")).status;
        assert_eq!(status("claim").state, SessionState::Running);
        assert_eq!(status("claim").source, StatusSource::NativeStatusReader);
        assert_eq!(status("claim").confidence, StatusConfidence::Approximate);
        assert_eq!(status("stale-claim").state, SessionState::Unknown);
        assert_eq!(status("succeeded").state, idle(Some(StopReason::EndTurn)));
        assert_eq!(status("failed").state, idle(Some(StopReason::Error)));
        assert_eq!(
            status("interrupted").state,
            idle(Some(StopReason::Cancelled))
        );
        assert_eq!(status("no-turn").state, idle(None));
        for id in ["claim", "stale-claim", "succeeded"] {
            assert_eq!(
                chat_liveness(&state, &project, &format!("opencode:{id}")),
                ExternalLiveness::Unknown,
                "a claim without a process signal is no other writer: {id}"
            );
        }
    }

    #[test]
    fn an_opencode_store_without_a_needed_migration_is_its_diagnostic() {
        let (temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        opencode_with(
            &state,
            &project,
            &temp.path().join("opencode.db"),
            &[("s1", Some(Utc::now().timestamp_millis()), None, None)],
            &["DELETE FROM migration WHERE id = '20260811161259_execution_claim_attempts'"],
        );

        let result = list(&state, &project);

        let report = result
            .sources
            .iter()
            .find(|report| report.source == AgentAdapterKind::Opencode.id())
            .expect("opencode report");
        assert_eq!(report.status, AgentSessionSourceStatus::Stale);
        assert_eq!(report.diagnostics[0].code, "native-status-unavailable");
        assert!(
            report.diagnostics[0].message.contains("opencode")
                && report.diagnostics[0]
                    .message
                    .contains("20260811161259_execution_claim_attempts"),
            "{}",
            report.diagnostics[0].message
        );
        assert_eq!(
            by_id(&result, "opencode:s1").status,
            SessionStatus::unknown()
        );
    }

    const PLAIN_TITLE: &str = "  Keep <!-- note --> as is  ";

    /// Listed titles of Routine launches, as the agent's list or native store
    /// gives them: the instruction with the Routine block, whole or cut short
    /// by the title bound (DF-224 R2), and titles without the block.
    const ROUTINE_TITLES: [(&str, &str); 7] = [
        (
            "t-whole",
            "Run the shell command ping and reply done\n\n<!-- svode-owner:project:. -->",
        ),
        (
            "t-launch",
            "Review backlog <!-- svode-owner:space:docs --> <!-- svode-launch:launch-1 --> <svode-event-context>{\"event\":1}</svode-event-context>",
        ),
        (
            "t-cut",
            "Run the shell command ping -c 90 127.0.0.1 and then reply with exactly one word: done <!-- svode-owner:project:",
        ),
        ("t-cut-mid", "Summarize the notes <!-- svode-ow"),
        ("t-only", "<!-- svode-owner:project:. -->"),
        ("t-plain", PLAIN_TITLE),
        (
            "t-inside",
            "Explain <!-- svode-owner:project:. --> markers in docs",
        ),
    ];

    /// `plain` is the title without the block as its source gives it.
    fn expect_routine_titles_shown(result: &AgentSessionsListResult, prefix: &str, plain: &str) {
        use crate::agent_sessions::catalog::AgentSessionTitleSource;
        use crate::agent_sessions::native_status::short_id;

        let session = |id: &str| by_id(result, &format!("{prefix}{id}"));
        let shown = |id: &str| (session(id).title.clone(), session(id).title_source);
        let cli = |title: &str| (title.to_string(), AgentSessionTitleSource::CliTitle);
        assert_eq!(
            shown("t-whole"),
            cli("Run the shell command ping and reply done")
        );
        assert_eq!(shown("t-launch"), cli("Review backlog"));
        assert_eq!(
            shown("t-cut"),
            cli(
                "Run the shell command ping -c 90 127.0.0.1 and then reply with exactly one word: done"
            )
        );
        assert_eq!(shown("t-cut-mid"), cli("Summarize the notes"));
        assert_eq!(
            shown("t-only"),
            (
                short_id(&session("t-only").source_session_id),
                AgentSessionTitleSource::SessionId
            ),
            "a title of the block only leaves the session untitled"
        );
        assert_eq!(shown("t-plain"), cli(plain));
        assert_eq!(
            shown("t-inside"),
            cli("Explain <!-- svode-owner:project:. --> markers in docs")
        );
    }

    fn listed_titled(
        agent: &str,
        native: bool,
        cwd: &Path,
        title: Option<&str>,
        id: &str,
    ) -> ListedSession {
        ListedSession {
            key: SessionKey::from_acp(agent, id, native),
            cwd: cwd.to_path_buf(),
            title: title.map(str::to_string),
            updated_at: LISTED_AT.map(str::to_string),
        }
    }

    #[test]
    fn listed_titles_show_without_the_routine_block_also_after_a_restart() {
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home.clone());
        let listed = SessionList {
            sessions: ROUTINE_TITLES
                .iter()
                .map(|(id, title)| listed_titled("codex", true, &project, Some(*title), id))
                .collect(),
            ..Default::default()
        };
        state.acp_lists.apply("codex", Ok(listed), 3);
        expect_routine_titles_shown(&list(&state, &project), "codex:", PLAIN_TITLE);

        // The last good list saved on disk keeps the listed titles.
        let restarted = AgentSessionCatalog::with_home(home);
        let saved = list(&restarted, &project);
        assert_eq!(saved.cache.mode, AgentSessionsCacheMode::StaleSnapshot);
        expect_routine_titles_shown(&saved, "codex:", PLAIN_TITLE);
    }

    #[test]
    fn runtime_titles_show_without_the_routine_block() {
        use crate::agent_sessions::native_status::short_id;
        let (_temp, home, project) = project_dirs();
        let state = AgentSessionCatalog::with_home(home);
        // Listed without a title, the runtime title is laid over it.
        let listed = SessionList {
            sessions: ROUTINE_TITLES
                .iter()
                .map(|(id, _)| {
                    listed_titled("codex", true, &project, None, &format!("listed-{id}"))
                })
                .collect(),
            ..Default::default()
        };
        state.acp_lists.apply("codex", Ok(listed), 3);
        let runtime = ROUTINE_TITLES
            .iter()
            .flat_map(|(id, title)| {
                ["listed-", "new-"].map(|prefix| RuntimeSession {
                    title: Some(title.to_string()),
                    ..runtime_session("codex", &format!("{prefix}{id}"), true, &project)
                })
            })
            .collect();

        let result = list_with_runtime(&state, &project, runtime);

        // Only the runtime knows the session so far.
        expect_routine_titles_shown(&result, "codex:new-", PLAIN_TITLE);
        let overlaid = |id: &str| by_id(&result, &format!("codex:listed-{id}")).title.clone();
        assert_eq!(overlaid("t-launch"), "Review backlog");
        assert_eq!(overlaid("t-cut-mid"), "Summarize the notes");
        assert_eq!(overlaid("t-only"), short_id("listed-t-only"));
        assert_eq!(overlaid("t-plain"), PLAIN_TITLE);
    }

    #[test]
    fn native_catalogue_titles_show_without_the_routine_block() {
        use crate::agent_sessions::native_catalog::cursor_chats::tests::{chat, folder_of, meta};

        let (_temp, home, project) = project_dirs();
        let root = home.join(".cursor");
        for (id, title) in ROUTINE_TITLES {
            chat(
                &root,
                &folder_of(&project),
                id,
                meta(&project, Some(title)),
                true,
            );
        }
        let state = AgentSessionCatalog::with_home(home);
        read_native_catalog(&state, AgentAdapterKind::Cursor);

        // The native store's title is trimmed when read, as before.
        expect_routine_titles_shown(&list(&state, &project), "cursor:", PLAIN_TITLE.trim());
    }
}

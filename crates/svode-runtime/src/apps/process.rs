use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::{Instant, sleep};

use super::{AppProcessLogs, AppProcessPhase};
use crate::error::AppError;
use crate::lifecycle::WorkLease;
use svode_agents::environment::ProcessPath;
use svode_core::apps::manifest::{
    AppCommandRecipe, AppProcessRuntime, ValidatedRuntime, read_and_validate_manifest,
    resolve_owner_in_space,
};
use svode_core::page::resolve_space_target;
use svode_core::process::ProcessTree;

const MAX_LOG_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppProcessSnapshot {
    Launching {
        phase: AppProcessPhase,
        has_setup: bool,
        logs: AppProcessLogs,
    },
    Ready {
        url: String,
        managed: bool,
        has_setup: bool,
        logs: AppProcessLogs,
    },
    Failed {
        reason: &'static str,
        url: String,
        has_setup: bool,
        logs: AppProcessLogs,
    },
    Stopped {
        url: String,
        has_setup: bool,
        logs: AppProcessLogs,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppProcessAction {
    Retry,
    Restart,
    RerunSetup,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct AppProcessKey {
    project_path: PathBuf,
    owner_path: PathBuf,
}

impl AppProcessKey {
    fn new(project_path: &Path, owner_path: &Path) -> Self {
        Self {
            project_path: std::fs::canonicalize(project_path)
                .unwrap_or_else(|_| project_path.to_path_buf()),
            owner_path: std::fs::canonicalize(owner_path)
                .unwrap_or_else(|_| owner_path.to_path_buf()),
        }
    }
}

/// Ownership of the physical project and its admitted runtime work. It is
/// kept by a live App, independently of the window/index interest.
#[derive(Clone)]
pub struct AppProjectHold {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) claim: crate::local::ProjectLease,
    #[cfg(windows)]
    pub(crate) claim: Option<crate::local::ProjectLease>,
    pub(crate) _work: Option<Arc<WorkLease>>,
}

impl AppProjectHold {
    fn validates(&self, _project: &Path) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.claim.validate(_project).is_ok()
        }
        #[cfg(windows)]
        {
            self.claim
                .as_ref()
                .is_none_or(|claim| claim.validate(_project).is_ok())
        }
    }
}

pub type AppProcessNotification = Arc<dyn Fn(&Path, &Path) + Send + Sync>;

/// The owner is resolved once, including its registered Space and filesystem
/// identity. Replacements at the old path are not the same owner.
struct OwnerProof {
    space_id: Option<String>,
    owner_relative: String,
    directory: same_file::Handle,
}

impl OwnerProof {
    fn resolve(key: &AppProcessKey, space_id: Option<&str>) -> Result<Self, AppError> {
        let scope = resolve_space_target(&key.project_path, space_id)?;
        let relative = key
            .owner_path
            .strip_prefix(&scope.space_path)
            .map_err(|_| AppError::PathNotAccessible(key.owner_path.display().to_string()))?;
        let owner_relative = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let resolved = resolve_owner_in_space(&scope.space_path, &owner_relative)?;
        if resolved != key.owner_path {
            return Err(AppError::PathNotAccessible(
                key.owner_path.display().to_string(),
            ));
        }
        Ok(Self {
            space_id: space_id.map(str::to_owned),
            owner_relative,
            directory: same_file::Handle::from_path(&key.owner_path)?,
        })
    }

    fn valid(&self, key: &AppProcessKey, fingerprint: &str) -> bool {
        let Ok(scope) = resolve_space_target(&key.project_path, self.space_id.as_deref()) else {
            return false;
        };
        let Ok(owner) = resolve_owner_in_space(&scope.space_path, &self.owner_relative) else {
            return false;
        };
        if owner != key.owner_path
            || same_file::Handle::from_path(&owner)
                .ok()
                .is_none_or(|directory| directory != self.directory)
        {
            return false;
        }
        matches!(read_and_validate_manifest(&owner),
            Ok(Some(Ok(ValidatedRuntime::Process(runtime))))
                if declaration_fingerprint(&runtime) == fingerprint)
    }
}

/// Admission fixes the source, ownership and project retirement generation
/// before environment resolution or launch. A hidden owner may be restarted
/// only while its exact previously admitted process is still alive.
#[derive(Clone)]
pub struct AppProcessAdmission {
    key: AppProcessKey,
    proof: Arc<OwnerProof>,
    hold: AppProjectHold,
    epoch: u64,
    retained_generation: Option<u64>,
    notify: AppProcessNotification,
}

impl AppProcessAdmission {
    fn valid(&self, fingerprint: &str) -> bool {
        self.hold.validates(&self.key.project_path) && self.proof.valid(&self.key, fingerprint)
    }

    fn publish(&self) {
        (self.notify)(&self.key.project_path, &self.key.owner_path);
    }
}

pub fn app_project_not_open() -> AppError {
    AppError::AppProjectNotOpen
}

type SharedChild = Arc<Mutex<ProcessTree>>;

struct ProcessEntry {
    declaration_fingerprint: String,
    generation: u64,
    runtime: AppProcessRuntime,
    phase: ProcessPhase,
    logs: ProcessLogBuffers,
    child: Option<SharedChild>,
    admission: Option<AppProcessAdmission>,
    owner_proof: Option<Arc<OwnerProof>>,
}

enum ProcessPhase {
    Launching(AppProcessPhase),
    Ready { managed: bool },
    Failed { reason: &'static str },
    Stopped,
}

#[derive(Default)]
struct ProcessLogBuffers {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl ProcessLogBuffers {
    fn snapshot(&self) -> AppProcessLogs {
        AppProcessLogs {
            stdout: String::from_utf8_lossy(&self.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&self.stderr).into_owned(),
        }
    }

    fn append(&mut self, stream: LogStream, bytes: &[u8]) {
        let target = match stream {
            LogStream::Stdout => &mut self.stdout,
            LogStream::Stderr => &mut self.stderr,
        };
        target.extend_from_slice(bytes);
        if target.len() > MAX_LOG_BYTES {
            target.drain(..target.len() - MAX_LOG_BYTES);
        }
    }
}

#[derive(Default)]
struct SetupCache {
    owner: Option<Arc<OwnerProof>>,
    completed: HashSet<String>,
}

struct ProcessStateInner {
    entries: HashMap<AppProcessKey, ProcessEntry>,
    setup_cache: HashMap<AppProcessKey, SetupCache>,
    next_generation: u64,
    project_epochs: HashMap<PathBuf, u64>,
    retired_projects: HashSet<PathBuf>,
    shutting_down: bool,
}

#[derive(Clone, Copy)]
struct ProcessRuntimeConfig {
    setup_timeout: Duration,
    readiness_timeout: Duration,
    probe_timeout: Duration,
    poll_interval: Duration,
}

impl Default for ProcessRuntimeConfig {
    fn default() -> Self {
        Self {
            setup_timeout: Duration::from_secs(5 * 60),
            readiness_timeout: Duration::from_secs(45),
            probe_timeout: Duration::from_secs(2),
            poll_interval: Duration::from_millis(250),
        }
    }
}

pub struct AppProcessState {
    inner: Arc<Mutex<ProcessStateInner>>,
    readiness_probe: Arc<dyn UrlReadinessProbe>,
    config: ProcessRuntimeConfig,
    search_path: Arc<ProcessPath>,
}

trait UrlReadinessProbe: Send + Sync {
    fn is_reachable<'a>(&'a self, url: &'a str) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

struct HttpUrlReadinessProbe {
    client: reqwest::Client,
}

impl UrlReadinessProbe for HttpUrlReadinessProbe {
    fn is_reachable<'a>(&'a self, url: &'a str) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { self.client.get(url).send().await.is_ok() })
    }
}

impl Default for AppProcessState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppProcessState {
    pub fn new() -> Self {
        Self::with_config(ProcessRuntimeConfig::default())
    }

    fn with_config(config: ProcessRuntimeConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(config.probe_timeout)
            .timeout(config.probe_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("Svode-App-Readiness/1")
            .build()
            .expect("failed to build App readiness HTTP client");
        Self::with_probe(
            config,
            Arc::new(HttpUrlReadinessProbe { client }),
            ProcessPath::session(),
        )
    }

    fn with_probe(
        config: ProcessRuntimeConfig,
        readiness_probe: Arc<dyn UrlReadinessProbe>,
        search_path: Arc<ProcessPath>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ProcessStateInner {
                entries: HashMap::new(),
                setup_cache: HashMap::new(),
                next_generation: 0,
                project_epochs: HashMap::new(),
                retired_projects: HashSet::new(),
                shutting_down: false,
            })),
            readiness_probe,
            config,
            search_path,
        }
    }

    /// A new project opening admits new work again; mere window release
    /// does not retire a process.
    pub(crate) fn activate_project(&self, project: &Path) {
        let project = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retired_projects
            .remove(&project);
    }

    pub fn retained_app(&self, project: &Path, owner: &Path) -> bool {
        let key = AppProcessKey::new(project, owner);
        let retained = {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if inner.shutting_down || inner.retired_projects.contains(&key.project_path) {
                return false;
            }
            inner.entries.get(&key).and_then(|entry| {
                entry
                    .admission
                    .clone()
                    .map(|admission| (admission, entry.declaration_fingerprint.clone()))
            })
        };
        retained.is_some_and(|(admission, fingerprint)| admission.valid(&fingerprint))
    }

    pub(crate) fn admit(
        &self,
        project: &Path,
        space_id: Option<&str>,
        owner: &Path,
        open_hold: Option<AppProjectHold>,
        notify: AppProcessNotification,
    ) -> Result<AppProcessAdmission, AppError> {
        let key = AppProcessKey::new(project, owner);
        let proof = Arc::new(OwnerProof::resolve(&key, space_id)?);
        let (epoch, retained) = {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if inner.shutting_down || inner.retired_projects.contains(&key.project_path) {
                return Err(app_project_not_open());
            }
            let epoch = inner
                .project_epochs
                .get(&key.project_path)
                .copied()
                .unwrap_or_default();
            let retained = inner.entries.get(&key).and_then(|entry| {
                entry.admission.clone().map(|admission| {
                    (
                        admission,
                        entry.declaration_fingerprint.clone(),
                        entry.generation,
                    )
                })
            });
            (epoch, retained)
        };
        let (hold, retained_generation) = match open_hold {
            Some(hold) => (hold, None),
            None => {
                let (retained, _fingerprint, generation) = retained
                    .filter(|(admission, fingerprint, _)| admission.valid(fingerprint))
                    .ok_or_else(app_project_not_open)?;
                (retained.hold, Some(generation))
            }
        };
        Ok(AppProcessAdmission {
            key,
            proof,
            hold,
            epoch,
            retained_generation,
            notify,
        })
    }

    /// Recheck the asynchronous admission after the caller resolved its
    /// Variables: a retired/replaced owner or ended hidden process cannot be
    /// relaunched by a delayed result.
    fn authorized(inner: &ProcessStateInner, admission: &AppProcessAdmission) -> bool {
        !inner.shutting_down
            && !inner.retired_projects.contains(&admission.key.project_path)
            && inner
                .project_epochs
                .get(&admission.key.project_path)
                .copied()
                .unwrap_or_default()
                == admission.epoch
            && admission.retained_generation.is_none_or(|generation| {
                inner.entries.get(&admission.key).is_some_and(|entry| {
                    entry.generation == generation && entry.admission.is_some()
                })
            })
    }

    pub fn launch_admitted(
        &self,
        admission: AppProcessAdmission,
        runtime: AppProcessRuntime,
        request: super::launch::LaunchRequest,
    ) -> Result<AppProcessSnapshot, AppError> {
        let key = admission.key.clone();
        self.launch(key, runtime, request, Some(admission))
    }

    pub fn remove_admitted(
        &self,
        admission: &AppProcessAdmission,
        runtime: &AppProcessRuntime,
    ) -> Result<(), AppError> {
        if !admission.valid(&declaration_fingerprint(runtime)) {
            return Err(app_project_not_open());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if !Self::authorized(&inner, admission) {
            return Err(app_project_not_open());
        }
        if let Some(entry) = inner.entries.remove(&admission.key) {
            stop_child(entry.child);
        }
        Ok(())
    }

    pub fn stop_admitted(
        &self,
        admission: &AppProcessAdmission,
        runtime: &AppProcessRuntime,
    ) -> Result<Option<AppProcessSnapshot>, AppError> {
        if !admission.valid(&declaration_fingerprint(runtime)) {
            return Err(app_project_not_open());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if !Self::authorized(&inner, admission) {
            return Err(app_project_not_open());
        }
        Ok(Self::stop_entry(&mut inner, &admission.key))
    }

    pub fn inspect_existing(
        &self,
        project_path: &Path,
        owner_path: &Path,
        runtime: &AppProcessRuntime,
    ) -> Option<AppProcessSnapshot> {
        let key = AppProcessKey::new(project_path, owner_path);
        let fingerprint = declaration_fingerprint(runtime);
        let generation = {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            let entry = inner
                .entries
                .get(&key)
                .filter(|entry| entry.declaration_fingerprint == fingerprint)?;
            entry.generation
        };
        if !generation_valid(&self.inner, &key, generation) {
            return None;
        }
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner
            .entries
            .get(&key)
            .filter(|entry| entry.generation == generation)
            .map(snapshot)
    }

    #[cfg(test)]
    pub fn inspect_or_launch(
        &self,
        project_path: &Path,
        owner_path: &Path,
        runtime: AppProcessRuntime,
    ) -> AppProcessSnapshot {
        self.launch(
            AppProcessKey::new(project_path, owner_path),
            runtime,
            super::launch::LaunchRequest::InspectOrLaunch,
            None,
        )
        .unwrap()
    }

    #[cfg(test)]
    pub fn control(
        &self,
        project_path: &Path,
        owner_path: &Path,
        runtime: AppProcessRuntime,
        action: AppProcessAction,
    ) -> AppProcessSnapshot {
        self.launch(
            AppProcessKey::new(project_path, owner_path),
            runtime,
            super::launch::LaunchRequest::Control(action),
            None,
        )
        .unwrap()
    }

    #[cfg(test)]
    pub(super) fn stop(
        &self,
        project_path: &Path,
        owner_path: &Path,
    ) -> Option<AppProcessSnapshot> {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        Self::stop_entry(&mut inner, &AppProcessKey::new(project_path, owner_path))
    }

    fn stop_entry(
        inner: &mut ProcessStateInner,
        key: &AppProcessKey,
    ) -> Option<AppProcessSnapshot> {
        let generation = next_generation(inner);
        let entry = inner.entries.get_mut(key)?;
        if matches!(entry.phase, ProcessPhase::Ready { managed: false }) {
            return Some(snapshot(entry));
        }
        stop_child(entry.child.take());
        entry.admission = None;
        entry.generation = generation;
        entry.phase = ProcessPhase::Stopped;
        Some(snapshot(entry))
    }

    /// Whether the declared URL of an App answers now, by the readiness
    /// probe of launches.
    pub async fn url_reachable(&self, url: &str) -> bool {
        self.readiness_probe.is_reachable(url).await
    }

    pub fn invalidate_owner(&self, project: &Path, owner: &Path) {
        let key = AppProcessKey::new(project, owner);
        let generation = {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            inner.entries.get(&key).map(|entry| entry.generation)
        };
        if let Some(generation) = generation {
            let _ = entry_is_active(&self.inner, &key, generation);
        }
    }

    #[cfg(test)]
    pub(super) fn remove_owner(&self, project: &Path, owner: &Path) {
        let key = AppProcessKey::new(project, owner);
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.setup_cache.remove(&key);
        if let Some(entry) = inner.entries.remove(&key) {
            stop_child(entry.child);
        }
    }

    pub fn stop_project(&self, project_path: &Path) {
        let canonical = std::fs::canonicalize(project_path).unwrap_or_else(|_| project_path.into());
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.retired_projects.insert(canonical.clone());
        let epoch = inner.project_epochs.entry(canonical.clone()).or_default();
        *epoch = epoch.wrapping_add(1);
        inner
            .setup_cache
            .retain(|key, _| key.project_path != canonical);
        let keys = inner
            .entries
            .keys()
            .filter(|key| key.project_path == canonical)
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(entry) = inner.entries.remove(&key) {
                stop_child(entry.child);
            }
        }
    }

    pub fn kill_all(&self) {
        let entries = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            inner.shutting_down = true;
            inner.setup_cache.clear();
            std::mem::take(&mut inner.entries)
        };
        for (_, entry) in entries {
            stop_child(entry.child);
        }
    }

    fn launch(
        &self,
        key: AppProcessKey,
        runtime: AppProcessRuntime,
        request: super::launch::LaunchRequest,
        admission: Option<AppProcessAdmission>,
    ) -> Result<AppProcessSnapshot, AppError> {
        use super::launch::LaunchRequest;
        let force_setup = request == LaunchRequest::Control(AppProcessAction::RerunSetup);
        let declaration_fingerprint = declaration_fingerprint(&runtime);
        let setup_key = setup_cache_key(&runtime, &key.owner_path);
        // Retire stale same-path proof before considering reuse (including a
        // directory that was removed and recreated with the same declaration).
        self.invalidate_owner(&key.project_path, &key.owner_path);
        if admission
            .as_ref()
            .is_some_and(|admission| !admission.valid(&declaration_fingerprint))
        {
            return Err(app_project_not_open());
        }
        let owner_proof = admission
            .as_ref()
            .map(|admission| Arc::clone(&admission.proof));
        let (generation, run_setup, initial) = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if inner.shutting_down
                || admission
                    .as_ref()
                    .is_some_and(|admission| !Self::authorized(&inner, admission))
            {
                return Err(app_project_not_open());
            }
            // Reuse and insertion share the same lock: simultaneous inspections
            // cannot create two generations of the same process.
            if let Some(entry) = inner.entries.get(&key)
                && entry.declaration_fingerprint == declaration_fingerprint
                && (request == LaunchRequest::InspectOrLaunch
                    || request == LaunchRequest::Control(AppProcessAction::Retry)
                        && matches!(
                            entry.phase,
                            ProcessPhase::Launching(_) | ProcessPhase::Ready { .. }
                        ))
            {
                return Ok(snapshot(entry));
            }
            if let Some(previous) = inner.entries.remove(&key) {
                stop_child(previous.child);
            }
            let generation = next_generation(&mut inner);
            let setup_cache = inner.setup_cache.entry(key.clone()).or_default();
            if let (Some(previous), Some(current)) = (&setup_cache.owner, &owner_proof)
                && previous.directory != current.directory
            {
                setup_cache.completed.clear();
            }
            setup_cache.owner = owner_proof.clone();
            let run_setup = runtime.setup.is_some()
                && (force_setup || !setup_cache.completed.contains(&setup_key));
            inner.entries.insert(
                key.clone(),
                ProcessEntry {
                    declaration_fingerprint,
                    generation,
                    runtime: runtime.clone(),
                    phase: ProcessPhase::Launching(if run_setup {
                        AppProcessPhase::Setup
                    } else {
                        AppProcessPhase::Starting
                    }),
                    logs: ProcessLogBuffers::default(),
                    child: None,
                    admission,
                    owner_proof,
                },
            );
            (
                generation,
                run_setup,
                snapshot(inner.entries.get(&key).expect("inserted entry")),
            )
        };

        let inner = Arc::clone(&self.inner);
        let readiness_probe = Arc::clone(&self.readiness_probe);
        let config = self.config;
        let task_key = key.clone();
        let search_path = Arc::clone(&self.search_path);
        tokio::spawn(async move {
            let path = if runtime.environment.keys().any(|name| {
                if cfg!(windows) {
                    name.eq_ignore_ascii_case("PATH")
                } else {
                    name == "PATH"
                }
            }) {
                None
            } else {
                search_path.get().await
            };
            if !entry_is_active(&inner, &task_key, generation) {
                return;
            }
            launch_process_flow(
                inner,
                readiness_probe,
                config,
                task_key,
                generation,
                runtime,
                run_setup,
                path,
            )
            .await;
        });

        Ok(initial)
    }
}

/// Probe that answers the same for every URL.
#[cfg(test)]
struct FixedProbe(bool);

#[cfg(test)]
impl UrlReadinessProbe for FixedProbe {
    fn is_reachable<'a>(
        &'a self,
        _url: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        let reachable = self.0;
        Box::pin(async move { reachable })
    }
}

#[cfg(test)]
impl AppProcessState {
    /// Runtime with short timeouts whose declared URLs answer as `reachable`
    /// says, for tests of its hosts.
    pub fn for_tests(reachable: bool) -> Self {
        Self::with_probe(
            ProcessRuntimeConfig {
                setup_timeout: Duration::from_secs(10),
                readiness_timeout: Duration::from_secs(2),
                probe_timeout: Duration::from_millis(200),
                poll_interval: Duration::from_millis(20),
            },
            Arc::new(FixedProbe(reachable)),
            Arc::new(ProcessPath::fixed(None)),
        )
    }
}

impl Drop for AppProcessState {
    fn drop(&mut self) {
        self.kill_all();
    }
}

fn next_generation(inner: &mut ProcessStateInner) -> u64 {
    inner.next_generation = inner.next_generation.wrapping_add(1).max(1);
    inner.next_generation
}

fn snapshot(entry: &ProcessEntry) -> AppProcessSnapshot {
    let has_setup = entry.runtime.setup.is_some();
    let logs = entry.logs.snapshot();
    match entry.phase {
        ProcessPhase::Launching(phase) => AppProcessSnapshot::Launching {
            phase,
            has_setup,
            logs,
        },
        ProcessPhase::Ready { managed } => AppProcessSnapshot::Ready {
            url: entry.runtime.url.clone(),
            managed,
            has_setup,
            logs,
        },
        ProcessPhase::Failed { reason } => AppProcessSnapshot::Failed {
            reason,
            url: entry.runtime.url.clone(),
            has_setup,
            logs,
        },
        ProcessPhase::Stopped => AppProcessSnapshot::Stopped {
            url: entry.runtime.url.clone(),
            has_setup,
            logs,
        },
    }
}

async fn launch_process_flow(
    inner: Arc<Mutex<ProcessStateInner>>,
    readiness_probe: Arc<dyn UrlReadinessProbe>,
    config: ProcessRuntimeConfig,
    key: AppProcessKey,
    generation: u64,
    runtime: AppProcessRuntime,
    run_setup: bool,
    search_path: Option<&OsStr>,
) {
    if run_setup {
        let setup = runtime.setup.as_ref().expect("setup is present");
        match run_setup_command(
            Arc::clone(&inner),
            config,
            &key,
            generation,
            setup,
            &runtime.environment,
            search_path,
        )
        .await
        {
            CommandOutcome::Success => {
                let current_setup_key = setup_cache_key(&runtime, &key.owner_path);
                let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
                if !is_active(&state, &key, generation) {
                    return;
                }
                state
                    .setup_cache
                    .entry(key.clone())
                    .or_default()
                    .completed
                    .insert(current_setup_key);
            }
            CommandOutcome::Failed(reason) => {
                set_failed(&inner, &key, generation, reason);
                return;
            }
            CommandOutcome::Cancelled => return,
        }
    }

    if !set_launch_phase(&inner, &key, generation, AppProcessPhase::Starting) {
        return;
    }
    let child = match spawn_command(
        Arc::clone(&inner),
        &key,
        generation,
        &key.owner_path,
        &runtime.start,
        &runtime.environment,
        search_path,
    ) {
        Ok(child) => child,
        Err(error) => {
            append_system_error(&inner, &key, generation, &error.to_string());
            set_failed(&inner, &key, generation, "start_spawn_failed");
            return;
        }
    };
    if !set_launch_phase(&inner, &key, generation, AppProcessPhase::WaitingForUrl) {
        stop_child(Some(child));
        return;
    }

    wait_for_readiness(
        inner,
        readiness_probe,
        config,
        key,
        generation,
        runtime.url,
        child,
    )
    .await;
}

enum CommandOutcome {
    Success,
    Failed(&'static str),
    Cancelled,
}

async fn run_setup_command(
    inner: Arc<Mutex<ProcessStateInner>>,
    config: ProcessRuntimeConfig,
    key: &AppProcessKey,
    generation: u64,
    recipe: &AppCommandRecipe,
    environment: &BTreeMap<String, String>,
    search_path: Option<&OsStr>,
) -> CommandOutcome {
    let child = match spawn_command(
        Arc::clone(&inner),
        key,
        generation,
        &key.owner_path,
        recipe,
        environment,
        search_path,
    ) {
        Ok(child) => child,
        Err(error) => {
            append_system_error(&inner, key, generation, &error.to_string());
            return CommandOutcome::Failed("setup_spawn_failed");
        }
    };
    let deadline = Instant::now() + config.setup_timeout;
    loop {
        if !entry_is_active(&inner, key, generation) {
            return CommandOutcome::Cancelled;
        }
        match try_wait(&child) {
            Ok(Some(status)) => {
                clear_child(&inner, key, generation, &child);
                if status.success() {
                    return CommandOutcome::Success;
                }
                append_exit_status(&inner, key, generation, "setup", status);
                return CommandOutcome::Failed("setup_exit_non_zero");
            }
            Ok(None) => {}
            Err(error) => {
                append_system_error(&inner, key, generation, &error.to_string());
                return CommandOutcome::Failed("setup_wait_failed");
            }
        }
        if Instant::now() >= deadline {
            stop_child(Some(Arc::clone(&child)));
            clear_child(&inner, key, generation, &child);
            append_system_error(&inner, key, generation, "setup command timed out");
            return CommandOutcome::Failed("setup_timeout");
        }
        sleep(config.poll_interval).await;
    }
}

async fn wait_for_readiness(
    inner: Arc<Mutex<ProcessStateInner>>,
    readiness_probe: Arc<dyn UrlReadinessProbe>,
    config: ProcessRuntimeConfig,
    key: AppProcessKey,
    generation: u64,
    url: String,
    child: SharedChild,
) {
    let deadline = Instant::now() + config.readiness_timeout;
    let mut exited_successfully = false;
    loop {
        if !entry_is_active(&inner, &key, generation) {
            return;
        }

        if readiness_probe.is_reachable(&url).await {
            let managed = match try_wait(&child) {
                Ok(Some(status)) if !status.success() => {
                    append_exit_status(&inner, &key, generation, "start", status);
                    set_failed(&inner, &key, generation, "start_exit_non_zero");
                    return;
                }
                Ok(Some(_)) => false,
                Ok(None) => true,
                Err(error) => {
                    append_system_error(&inner, &key, generation, &error.to_string());
                    set_failed(&inner, &key, generation, "start_wait_failed");
                    return;
                }
            };
            if !managed {
                clear_child(&inner, &key, generation, &child);
            }
            if !set_ready(&inner, &key, generation, managed) {
                return;
            }
            if managed {
                monitor_ready_child(inner, readiness_probe, config, key, generation, url, child)
                    .await;
            }
            return;
        }

        match try_wait(&child) {
            Ok(Some(status)) => {
                clear_child(&inner, &key, generation, &child);
                if !status.success() {
                    append_exit_status(&inner, &key, generation, "start", status);
                    set_failed(&inner, &key, generation, "start_exit_non_zero");
                    return;
                }
                exited_successfully = true;
            }
            Ok(None) => {}
            Err(error) => {
                append_system_error(&inner, &key, generation, &error.to_string());
                set_failed(&inner, &key, generation, "start_wait_failed");
                return;
            }
        }

        if Instant::now() >= deadline {
            if !exited_successfully {
                stop_child(Some(Arc::clone(&child)));
                clear_child(&inner, &key, generation, &child);
            }
            append_system_error(
                &inner,
                &key,
                generation,
                "declared App URL did not become reachable before the timeout",
            );
            set_failed(&inner, &key, generation, "url_readiness_timeout");
            return;
        }
        sleep(config.poll_interval).await;
    }
}

async fn monitor_ready_child(
    inner: Arc<Mutex<ProcessStateInner>>,
    readiness_probe: Arc<dyn UrlReadinessProbe>,
    config: ProcessRuntimeConfig,
    key: AppProcessKey,
    generation: u64,
    url: String,
    child: SharedChild,
) {
    loop {
        sleep(config.poll_interval).await;
        if !entry_is_active(&inner, &key, generation) {
            return;
        }
        match try_wait(&child) {
            Ok(None) => continue,
            Ok(Some(status)) => {
                clear_child(&inner, &key, generation, &child);
                if !status.success() {
                    append_exit_status(&inner, &key, generation, "start", status);
                    set_failed(&inner, &key, generation, "start_exit_non_zero");
                } else if readiness_probe.is_reachable(&url).await {
                    let _ = set_ready(&inner, &key, generation, false);
                } else {
                    append_exit_status(&inner, &key, generation, "start", status);
                    set_failed(&inner, &key, generation, "process_exited");
                }
                return;
            }
            Err(error) => {
                append_system_error(&inner, &key, generation, &error.to_string());
                set_failed(&inner, &key, generation, "start_wait_failed");
                return;
            }
        }
    }
}

/// The App's start command in `cwd`: the app's environment without its
/// Secret overrides, then the App's declared `environment`.
fn start_command(
    recipe: &AppCommandRecipe,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    search_path: Option<&OsStr>,
) -> Command {
    let mut command = Command::new(&recipe.argv[0]);
    if let Some(path) = search_path {
        command.env("PATH", path);
    }
    svode_core::variables::strip_secret_environment(command.as_std_mut());
    command
        .args(&recipe.argv[1..])
        .envs(environment)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

fn spawn_command(
    inner: Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
    owner_path: &Path,
    recipe: &AppCommandRecipe,
    environment: &BTreeMap<String, String>,
    search_path: Option<&OsStr>,
) -> std::io::Result<SharedChild> {
    let cwd = recipe
        .cwd
        .as_deref()
        .map_or_else(|| owner_path.to_path_buf(), |cwd| owner_path.join(cwd));
    let mut command = start_command(recipe, &cwd, environment, search_path);
    if !entry_is_active(&inner, key, generation) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "App owner changed",
        ));
    }
    let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
    let Some(entry) = state.entries.get_mut(key) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "App process launch was cancelled",
        ));
    };
    if entry.generation != generation {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "App process launch was superseded",
        ));
    }
    let mut child = ProcessTree::spawn_without_terminal(&mut command).map_err(|error| {
        let hint = if !cwd.is_dir() {
            "The working directory does not exist or is not a directory."
        } else if error.kind() == std::io::ErrorKind::NotFound {
            "Check that the executable (and its interpreter) is installed and available on PATH."
        } else {
            "Check executable permissions and the working directory."
        };
        // Arguments and environment may contain secrets; include only program and cwd.
        std::io::Error::new(
            error.kind(),
            format!(
                "Cannot launch {:?} in {:?}: {error}. {hint}",
                recipe.argv[0], cwd,
            ),
        )
    })?;
    let stdout = child.child().stdout.take();
    let stderr = child.child().stderr.take();
    let child = Arc::new(Mutex::new(child));
    entry.child = Some(Arc::clone(&child));
    drop(state);

    if let Some(stdout) = stdout {
        spawn_log_reader(
            Arc::clone(&inner),
            key.clone(),
            generation,
            LogStream::Stdout,
            stdout,
        );
    }
    if let Some(stderr) = stderr {
        spawn_log_reader(inner, key.clone(), generation, LogStream::Stderr, stderr);
    }
    Ok(child)
}

#[derive(Clone, Copy)]
enum LogStream {
    Stdout,
    Stderr,
}

fn spawn_log_reader<R>(
    inner: Arc<Mutex<ProcessStateInner>>,
    key: AppProcessKey,
    generation: u64,
    stream: LogStream,
    reader: R,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        drain_log(reader, inner, key, generation, stream).await;
    });
}

async fn drain_log<R>(
    mut reader: R,
    inner: Arc<Mutex<ProcessStateInner>>,
    key: AppProcessKey,
    generation: u64,
    stream: LogStream,
) where
    R: AsyncRead + Unpin,
{
    let mut chunk = [0_u8; 4096];
    loop {
        let Ok(read) = reader.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entry) = state.entries.get_mut(&key) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        entry.logs.append(stream, &chunk[..read]);
    }
}

fn try_wait(child: &SharedChild) -> std::io::Result<Option<ExitStatus>> {
    child
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .try_wait()
}

fn stop_child(child: Option<SharedChild>) {
    if let Some(child) = child {
        child
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .stop()
            .kill();
    }
}

fn clear_child(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
    child: &SharedChild,
) {
    let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
    let Some(entry) = state.entries.get_mut(key) else {
        return;
    };
    if entry.generation == generation
        && entry
            .child
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, child))
    {
        entry.child = None;
    }
}

fn generation_valid(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
) -> bool {
    let (proof, fingerprint, admission) = {
        let state = inner.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entry) = state
            .entries
            .get(key)
            .filter(|entry| entry.generation == generation)
        else {
            return false;
        };
        (
            entry.owner_proof.clone(),
            entry.declaration_fingerprint.clone(),
            entry.admission.clone(),
        )
    };
    admission
        .as_ref()
        .is_none_or(|admission| admission.hold.validates(&key.project_path))
        && proof
            .as_ref()
            .is_none_or(|proof| proof.valid(key, &fingerprint))
}

fn entry_is_active(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
) -> bool {
    let valid = generation_valid(inner, key, generation);
    let removed = {
        let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
        if !is_active(&state, key, generation) {
            return false;
        }
        if valid {
            return true;
        }
        let entry = state.entries.remove(key).expect("checked entry");
        state.setup_cache.remove(key);
        stop_child(entry.child);
        entry.admission
    };
    if let Some(admission) = removed {
        admission.publish();
    }
    false
}

fn is_active(state: &ProcessStateInner, key: &AppProcessKey, generation: u64) -> bool {
    state
        .entries
        .get(key)
        .is_some_and(|entry| entry.generation == generation)
}

fn set_launch_phase(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
    phase: AppProcessPhase,
) -> bool {
    let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
    let Some(entry) = state.entries.get_mut(key) else {
        return false;
    };
    if entry.generation != generation {
        return false;
    }
    entry.phase = ProcessPhase::Launching(phase);
    let changed = entry
        .admission
        .as_ref()
        .map(|admission| admission.notify.clone());
    drop(state);
    if let Some(changed) = changed {
        changed(&key.project_path, &key.owner_path);
    }
    true
}

fn set_ready(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
    managed: bool,
) -> bool {
    let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
    let Some(entry) = state.entries.get_mut(key) else {
        return false;
    };
    if entry.generation != generation {
        return false;
    }
    entry.phase = ProcessPhase::Ready { managed };
    let completed = if managed {
        entry.admission.clone()
    } else {
        entry.admission.take()
    };
    drop(state);
    if let Some(admission) = completed {
        admission.publish();
    }
    true
}

fn set_failed(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
    reason: &'static str,
) {
    let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
    let Some(entry) = state.entries.get_mut(key) else {
        return;
    };
    if entry.generation != generation {
        return;
    }
    stop_child(entry.child.take());
    entry.phase = ProcessPhase::Failed { reason };
    let completed = entry.admission.take();
    drop(state);
    if let Some(admission) = completed {
        admission.publish();
    }
}

fn append_system_error(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
    message: &str,
) {
    let mut text = message.as_bytes().to_vec();
    text.push(b'\n');
    let mut state = inner.lock().unwrap_or_else(|error| error.into_inner());
    let Some(entry) = state.entries.get_mut(key) else {
        return;
    };
    if entry.generation == generation {
        entry.logs.append(LogStream::Stderr, &text);
    }
}

fn append_exit_status(
    inner: &Arc<Mutex<ProcessStateInner>>,
    key: &AppProcessKey,
    generation: u64,
    command: &str,
    status: ExitStatus,
) {
    append_system_error(
        inner,
        key,
        generation,
        &format!("{command} command exited with {status}"),
    );
}

fn declaration_fingerprint(runtime: &AppProcessRuntime) -> String {
    let mut hasher = Sha256::new();
    hash_recipe(&mut hasher, runtime.setup.as_ref());
    hash_recipe(&mut hasher, Some(&runtime.start));
    hash_text(&mut hasher, &runtime.url);
    for (name, value) in &runtime.environment_declaration {
        hash_text(&mut hasher, name);
        hash_text(&mut hasher, value);
    }
    hex_digest(hasher.finalize())
}

fn setup_cache_key(runtime: &AppProcessRuntime, owner_path: &Path) -> String {
    let mut hasher = Sha256::new();
    hash_text(&mut hasher, &owner_path.to_string_lossy());
    hash_text(&mut hasher, &declaration_fingerprint(runtime));
    for (name, value) in &runtime.environment {
        hash_text(&mut hasher, name);
        hash_text(&mut hasher, value);
    }
    if let Some(setup) = runtime.setup.as_ref() {
        for input in &setup.inputs {
            hash_text(&mut hasher, input);
            let path = owner_path.join(input);
            match std::fs::symlink_metadata(path) {
                Ok(metadata) => {
                    hasher.update([1]);
                    hasher.update(metadata.len().to_le_bytes());
                    hash_system_time(&mut hasher, metadata.modified().ok());
                    hasher.update([metadata.is_file() as u8, metadata.is_dir() as u8]);
                }
                Err(_) => hasher.update([0]),
            }
        }
    }
    hex_digest(hasher.finalize())
}

fn hash_recipe(hasher: &mut Sha256, recipe: Option<&AppCommandRecipe>) {
    let Some(recipe) = recipe else {
        hasher.update([0]);
        return;
    };
    hasher.update([1]);
    for value in &recipe.argv {
        hash_text(hasher, value);
    }
    hash_text(hasher, recipe.cwd.as_deref().unwrap_or(""));
    for value in &recipe.inputs {
        hash_text(hasher, value);
    }
}

fn hash_text(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_le_bytes());
    hasher.update(value.as_bytes());
}

fn hash_system_time(hasher: &mut Sha256, value: Option<SystemTime>) {
    let duration = value
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    hasher.update(duration.as_secs().to_le_bytes());
    hasher.update(duration.subsec_nanos().to_le_bytes());
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    struct AlwaysReady;

    impl UrlReadinessProbe for AlwaysReady {
        fn is_reachable<'a>(
            &'a self,
            _url: &'a str,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async { true })
        }
    }

    struct NeverReady;

    impl UrlReadinessProbe for NeverReady {
        fn is_reachable<'a>(
            &'a self,
            _url: &'a str,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async { false })
        }
    }

    fn test_config() -> ProcessRuntimeConfig {
        ProcessRuntimeConfig {
            setup_timeout: Duration::from_secs(2),
            readiness_timeout: Duration::from_secs(2),
            probe_timeout: Duration::from_millis(200),
            poll_interval: Duration::from_millis(20),
        }
    }

    fn runtime(
        url: String,
        setup: Option<AppCommandRecipe>,
        start: AppCommandRecipe,
    ) -> AppProcessRuntime {
        AppProcessRuntime {
            setup,
            start,
            url,
            environment: Default::default(),
            environment_declaration: Default::default(),
        }
    }

    #[cfg(unix)]
    fn shell(script: impl Into<String>) -> AppCommandRecipe {
        AppCommandRecipe {
            argv: vec!["sh".to_string(), "-c".to_string(), script.into()],
            cwd: None,
            inputs: Vec::new(),
        }
    }

    /// R9 of DF-367: an App gets no `SVODE_SECRET_*` of the app, while the
    /// environment it declares stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_app_does_not_inherit_secret_overrides() {
        const CHILD: &str = "SVODE_APP_SECRET_ENV_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let output = start_command(
                &shell("env"),
                dir.path(),
                &BTreeMap::from([("SVODE_DECLARED".into(), "declared".into())]),
                None,
            )
            .output()
            .await
            .unwrap();
            let seen = String::from_utf8(output.stdout).unwrap();
            assert!(!seen.contains("SVODE_SECRET_"), "{seen}");
            assert!(seen.contains("SVODE_VISIBLE=visible"), "{seen}");
            assert!(seen.contains("SVODE_DECLARED=declared"), "{seen}");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "apps::process::tests::an_app_does_not_inherit_secret_overrides",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SVODE_SECRET_LEAK", "leak")
            .env("SVODE_VISIBLE", "visible")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("1 passed;"), "{stdout}");
    }

    async fn wait_for_snapshot(
        state: &AppProcessState,
        project: &Path,
        owner: &Path,
        runtime: &AppProcessRuntime,
        predicate: impl Fn(&AppProcessSnapshot) -> bool,
    ) -> AppProcessSnapshot {
        // A loaded machine can take seconds to spawn a freshly written
        // script for the first time; failure snapshots still come from the
        // shorter runtime timeouts of `test_config`.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = state.inspect_or_launch(project, owner, runtime.clone());
            if predicate(&snapshot) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "process runtime did not converge: {snapshot:?}"
            );
            sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_setup_reuses_it_and_can_stop_its_managed_start_tree() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let owner = project.join("app");
        std::fs::create_dir(&owner).unwrap();
        std::fs::write(owner.join("input.lock"), "one").unwrap();
        let url = "http://127.0.0.1:3210/".to_string();
        let state = AppProcessState::with_probe(
            test_config(),
            Arc::new(AlwaysReady),
            Arc::new(ProcessPath::fixed(None)),
        );
        let mut setup = shell("printf 'run\\n' >> setup.log");
        setup.inputs.push("input.lock".to_string());
        let runtime = runtime(url, Some(setup), shell("sleep 10"));

        let ready = wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { managed: true, .. })
        })
        .await;
        assert!(matches!(
            ready,
            AppProcessSnapshot::Ready { managed: true, .. }
        ));
        assert_eq!(
            std::fs::read_to_string(owner.join("setup.log")).unwrap(),
            "run\n"
        );

        state.control(&project, &owner, runtime.clone(), AppProcessAction::Restart);
        wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { managed: true, .. })
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(owner.join("setup.log")).unwrap(),
            "run\n"
        );

        state.control(
            &project,
            &owner,
            runtime.clone(),
            AppProcessAction::RerunSetup,
        );
        wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { managed: true, .. })
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(owner.join("setup.log")).unwrap(),
            "run\nrun\n"
        );

        std::fs::write(owner.join("input.lock"), "two values").unwrap();
        state.control(&project, &owner, runtime.clone(), AppProcessAction::Restart);
        wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { managed: true, .. })
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(owner.join("setup.log")).unwrap(),
            "run\nrun\nrun\n"
        );

        let key = AppProcessKey::new(&project, &owner);
        let child = state
            .inner
            .lock()
            .unwrap()
            .entries
            .get(&key)
            .unwrap()
            .child
            .as_ref()
            .unwrap()
            .clone();
        let stopped = state.stop(&project, &owner).unwrap();
        assert!(matches!(stopped, AppProcessSnapshot::Stopped { .. }));
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if try_wait(&child).unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "managed child was not stopped");
            sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn passes_resolved_environment_to_setup_and_start_and_restarts_on_change() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let owner = project.join("environment-app");
        std::fs::create_dir(&owner).unwrap();
        let state = AppProcessState::with_probe(
            test_config(),
            Arc::new(AlwaysReady),
            Arc::new(ProcessPath::fixed(None)),
        );
        let mut runtime = runtime(
            "http://127.0.0.1:3210/".to_string(),
            Some(shell("printf '%s' \"$APP_TOKEN\" > setup.env")),
            shell("printf '%s' \"$APP_TOKEN\" > start.env; sleep 10"),
        );
        runtime
            .environment
            .insert("APP_TOKEN".to_string(), "first".to_string());
        runtime
            .environment_declaration
            .insert("APP_TOKEN".to_string(), "${APP_TOKEN}".to_string());

        wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { .. })
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(owner.join("setup.env")).unwrap(),
            "first"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while std::fs::read_to_string(owner.join("start.env"))
            .ok()
            .as_deref()
            != Some("first")
        {
            assert!(
                Instant::now() < deadline,
                "start did not record its environment"
            );
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            std::fs::read_to_string(owner.join("start.env")).unwrap(),
            "first"
        );

        let mut unresolved = runtime.clone();
        unresolved.environment.clear();
        assert!(matches!(
            state.inspect_existing(&project, &owner, &unresolved),
            Some(AppProcessSnapshot::Ready { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(owner.join("start.env")).unwrap(),
            "first"
        );
        runtime
            .environment
            .insert("APP_TOKEN".to_string(), "second".to_string());
        assert!(matches!(
            state.inspect_or_launch(&project, &owner, runtime.clone()),
            AppProcessSnapshot::Ready { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(owner.join("start.env")).unwrap(),
            "first"
        );
        state.control(&project, &owner, runtime.clone(), AppProcessAction::Restart);
        wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { .. })
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(owner.join("setup.env")).unwrap(),
            "second"
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        while std::fs::read_to_string(owner.join("start.env")).unwrap() != "second" {
            assert!(
                Instant::now() < deadline,
                "restarted process did not receive the changed environment"
            );
            sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            std::fs::read_to_string(owner.join("start.env")).unwrap(),
            "second"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn setup_and_start_share_recovered_path_including_children_and_respect_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let recovered_bin = temp.path().join("recovered bin");
        let override_bin = temp.path().join("override bin");
        for (bin, label) in [(&recovered_bin, "recovered"), (&override_bin, "explicit")] {
            std::fs::create_dir(bin).unwrap();
            let program = bin.join("svode-path-probe");
            let helper = bin.join("svode-path-helper");
            svode_testkit::write_executable(&program, "#!/bin/sh\nexec svode-path-helper \"$@\"\n")
                .unwrap();
            svode_testkit::write_executable(&helper, format!(
                "#!/bin/sh\nphase=$1\nshift\nprintf '%s\\n' '{label}' \"$@\" > \"$phase.txt\"\nif [ \"$phase\" = start ]; then exec /bin/sleep 30; fi\n",
            )).unwrap();
        }
        let recovered_path = std::env::join_paths([
            recovered_bin.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .unwrap();
        let literal = "$(touch injected); * ${PRIVATE}";
        for (label, explicit) in [("recovered", false), ("explicit", true)] {
            let owner = temp.path().join(label);
            std::fs::create_dir(&owner).unwrap();
            let recipe = |phase: &str| AppCommandRecipe {
                argv: vec!["svode-path-probe".into(), phase.into(), literal.into()],
                cwd: None,
                inputs: Vec::new(),
            };
            let mut runtime = runtime(
                "http://127.0.0.1:9/".into(),
                Some(recipe("setup")),
                recipe("start"),
            );
            if explicit {
                runtime
                    .environment
                    .insert("PATH".into(), override_bin.to_str().unwrap().into());
            }
            let state = AppProcessState::with_probe(
                // The setup spawns two freshly written scripts, which may
                // outlast the short test timeout under a full test run.
                ProcessRuntimeConfig {
                    setup_timeout: Duration::from_secs(10),
                    ..test_config()
                },
                Arc::new(AlwaysReady),
                Arc::new(ProcessPath::fixed(Some(recovered_path.clone()))),
            );
            wait_for_snapshot(&state, temp.path(), &owner, &runtime, |snapshot| {
                matches!(snapshot, AppProcessSnapshot::Ready { managed: true, .. })
            })
            .await;
            let expected = format!("{label}\n{literal}\n");
            let deadline = Instant::now() + Duration::from_secs(2);
            while std::fs::read_to_string(owner.join("start.txt"))
                .ok()
                .as_deref()
                != Some(&expected)
            {
                assert!(
                    Instant::now() < deadline,
                    "start did not inherit expected PATH/argv"
                );
                sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(
                std::fs::read_to_string(owner.join("setup.txt")).unwrap(),
                expected
            );
            assert!(!owner.join("injected").exists());
            state.stop(temp.path(), &owner);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_working_directory_is_distinguished_from_missing_executable() {
        let temp = tempfile::tempdir().unwrap();
        let mut start = shell("exit 0");
        start.cwd = Some("missing-directory".into());
        let runtime = runtime("http://127.0.0.1:9/".into(), None, start);
        let state = AppProcessState::with_probe(
            test_config(),
            Arc::new(NeverReady),
            Arc::new(ProcessPath::fixed(None)),
        );
        let failed = wait_for_snapshot(&state, temp.path(), temp.path(), &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Failed { .. })
        })
        .await;
        let AppProcessSnapshot::Failed { reason, logs, .. } = failed else {
            unreachable!()
        };
        assert_eq!(reason, "start_spawn_failed");
        assert!(logs.stderr.contains("missing-directory"));
        assert!(logs.stderr.contains("working directory does not exist"));
        assert!(!logs.stderr.contains("available on PATH"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_start_failure_with_bounded_logs_and_can_retry() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let owner = project.join("app");
        std::fs::create_dir(&owner).unwrap();
        let runtime = runtime(
            "http://127.0.0.1:9/".to_string(),
            None,
            shell("printf failure >&2; exit 7"),
        );
        let state = AppProcessState::with_probe(
            test_config(),
            Arc::new(NeverReady),
            Arc::new(ProcessPath::fixed(None)),
        );

        let failed = wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Failed { .. })
        })
        .await;
        let AppProcessSnapshot::Failed { reason, logs, .. } = failed else {
            unreachable!()
        };
        assert_eq!(reason, "start_exit_non_zero");
        assert!(logs.stderr.contains("failure"));
        assert!(logs.stderr.contains("exit status: 7"));

        let retried = state.control(&project, &owner, runtime, AppProcessAction::Retry);
        assert!(matches!(retried, AppProcessSnapshot::Launching { .. }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_missing_commands_and_setup_timeouts_without_environment_repair() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let owner = project.join("app");
        std::fs::create_dir(&owner).unwrap();
        let mut config = test_config();
        config.setup_timeout = Duration::from_millis(80);

        let missing = runtime(
            "http://127.0.0.1:3210/".to_string(),
            None,
            AppCommandRecipe {
                argv: vec![
                    "svode-command-that-does-not-exist".to_string(),
                    "private-argument".to_string(),
                ],
                cwd: None,
                inputs: Vec::new(),
            },
        );
        let state = AppProcessState::with_probe(
            config,
            Arc::new(NeverReady),
            Arc::new(ProcessPath::fixed(None)),
        );
        let failed = wait_for_snapshot(&state, &project, &owner, &missing, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Failed { .. })
        })
        .await;
        let AppProcessSnapshot::Failed { reason, logs, .. } = failed else {
            unreachable!()
        };
        assert_eq!(reason, "start_spawn_failed");
        assert!(logs.stderr.contains("svode-command-that-does-not-exist"));
        assert!(logs.stderr.contains(&owner.to_string_lossy().to_string()));
        assert!(logs.stderr.contains("PATH"));
        assert!(!logs.stderr.contains("private-argument"));

        let setup_timeout = runtime(
            "http://127.0.0.1:3210/".to_string(),
            Some(shell("sleep 10")),
            shell("exit 0"),
        );
        state.control(
            &project,
            &owner,
            setup_timeout.clone(),
            AppProcessAction::Restart,
        );
        let failed = wait_for_snapshot(&state, &project, &owner, &setup_timeout, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Failed { .. })
        })
        .await;
        assert!(matches!(
            failed,
            AppProcessSnapshot::Failed {
                reason: "setup_timeout",
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reachable_url_does_not_mask_start_failure_before_or_after_ready() {
        for already_ready in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let project = temp.path().to_path_buf();
            let owner = project.join("app");
            std::fs::create_dir(&owner).unwrap();
            let runtime = runtime("http://127.0.0.1:3210/".to_string(), None, shell("exit 1"));
            let state = AppProcessState::with_probe(
                test_config(),
                Arc::new(AlwaysReady),
                Arc::new(ProcessPath::fixed(None)),
            );
            let key = AppProcessKey::new(&project, &owner);
            let generation = 1;
            state.inner.lock().unwrap().entries.insert(
                key.clone(),
                ProcessEntry {
                    declaration_fingerprint: declaration_fingerprint(&runtime),
                    generation,
                    runtime: runtime.clone(),
                    phase: if already_ready {
                        ProcessPhase::Ready { managed: true }
                    } else {
                        ProcessPhase::Launching(AppProcessPhase::WaitingForUrl)
                    },
                    logs: ProcessLogBuffers::default(),
                    child: None,
                    admission: None,
                    owner_proof: None,
                },
            );
            let child = spawn_command(
                Arc::clone(&state.inner),
                &key,
                generation,
                &owner,
                &runtime.start,
                &runtime.environment,
                None,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while try_wait(&child).unwrap().is_none() {
                assert!(Instant::now() < deadline, "start command did not exit");
                sleep(Duration::from_millis(10)).await;
            }
            if already_ready {
                monitor_ready_child(
                    Arc::clone(&state.inner),
                    Arc::clone(&state.readiness_probe),
                    state.config,
                    key.clone(),
                    generation,
                    runtime.url.clone(),
                    child,
                )
                .await;
            } else {
                wait_for_readiness(
                    Arc::clone(&state.inner),
                    Arc::clone(&state.readiness_probe),
                    state.config,
                    key.clone(),
                    generation,
                    runtime.url.clone(),
                    child,
                )
                .await;
            }
            let AppProcessSnapshot::Failed { reason, logs, .. } =
                state.inspect_or_launch(&project, &owner, runtime)
            else {
                panic!("reachable URL masked failed start (already_ready={already_ready})");
            };
            assert_eq!(reason, "start_exit_non_zero");
            assert!(logs.stderr.contains("1"));
            assert!(state.inner.lock().unwrap().entries[&key].child.is_none());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepts_an_external_service_and_drops_project_owned_runtime_state() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let owner = project.join("app");
        std::fs::create_dir(&owner).unwrap();
        let runtime = runtime("https://example.com/app".to_string(), None, shell("exit 0"));
        let state = AppProcessState::with_probe(
            test_config(),
            Arc::new(AlwaysReady),
            Arc::new(ProcessPath::fixed(None)),
        );

        let ready = wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { managed: false, .. })
        })
        .await;
        assert!(matches!(
            ready,
            AppProcessSnapshot::Ready { managed: false, .. }
        ));

        let key = AppProcessKey::new(&project, &owner);
        let first_generation = state
            .inner
            .lock()
            .unwrap()
            .entries
            .get(&key)
            .unwrap()
            .generation;

        state.stop_project(&project);
        let _ = state.inspect_or_launch(&project, &owner, runtime);
        let next_generation = state
            .inner
            .lock()
            .unwrap()
            .entries
            .get(&key)
            .unwrap()
            .generation;
        assert_ne!(first_generation, next_generation);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_independent_external_process_is_not_adopted_or_killed() {
        let temp = tempfile::tempdir().unwrap();
        let owner = temp.path().join("app");
        std::fs::create_dir(&owner).unwrap();
        // A fixture service is owned elsewhere, not a descendant of our
        // start command. The probe represents its answering endpoint.
        let mut external_command = Command::new("/bin/sh");
        external_command.args(["-c", "exec sleep 60"]);
        let mut external = ProcessTree::spawn_without_terminal(&mut external_command).unwrap();
        let runtime = runtime("http://127.0.0.1:3210".into(), None, shell("exit 0"));
        let state = AppProcessState::for_tests(true);
        wait_for_snapshot(&state, temp.path(), &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { managed: false, .. })
        })
        .await;
        let stopped = state.stop(temp.path(), &owner).unwrap();
        assert!(matches!(
            stopped,
            AppProcessSnapshot::Ready { managed: false, .. }
        ));
        state.kill_all();
        assert!(external.try_wait().unwrap().is_none());
        external.kill().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn project_retirement_stops_its_managed_child() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let owner = project.join("app");
        std::fs::create_dir(&owner).unwrap();
        let runtime = runtime(
            "http://127.0.0.1:3210/".to_string(),
            None,
            shell("sleep 10"),
        );
        let state = AppProcessState::with_probe(
            test_config(),
            Arc::new(AlwaysReady),
            Arc::new(ProcessPath::fixed(None)),
        );
        wait_for_snapshot(&state, &project, &owner, &runtime, |snapshot| {
            matches!(snapshot, AppProcessSnapshot::Ready { managed: true, .. })
        })
        .await;

        let key = AppProcessKey::new(&project, &owner);
        let child = state
            .inner
            .lock()
            .unwrap()
            .entries
            .get(&key)
            .unwrap()
            .child
            .as_ref()
            .unwrap()
            .clone();
        state.stop_project(&project);
        assert!(!state.inner.lock().unwrap().entries.contains_key(&key));

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if try_wait(&child).unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "managed child was not stopped");
            sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn log_buffers_keep_only_the_latest_bounded_output() {
        let mut logs = ProcessLogBuffers::default();
        logs.append(LogStream::Stdout, &vec![b'a'; MAX_LOG_BYTES]);
        logs.append(LogStream::Stdout, b"tail");
        assert_eq!(logs.stdout.len(), MAX_LOG_BYTES);
        assert!(logs.stdout.ends_with(b"tail"));
    }

    #[cfg(unix)]
    #[test]
    fn setup_cache_is_scoped_to_its_app_owner() {
        let runtime = runtime(
            "http://127.0.0.1:3210/".to_string(),
            Some(shell("exit 0")),
            shell("exit 0"),
        );
        assert_ne!(
            setup_cache_key(&runtime, Path::new("/project/first")),
            setup_cache_key(&runtime, Path::new("/project/second")),
        );
    }
}

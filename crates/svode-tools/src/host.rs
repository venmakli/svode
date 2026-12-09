//! Host seam of the shared tool surface.
//!
//! A host decides the project and default Space of a request before dispatch
//! and owns every runtime handle (index pools, repository access, Routine
//! runtime). The library resolves public selectors inside that frozen target
//! and calls `svode-core`; it never opens stores or looks up a window.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use svode_core::actors::resolver::ActorCatalogState;
use svode_core::apps::manifest::AppProcessRuntime;
use svode_core::attachments::import::{LfsReadiness, ManagedImportDelivery};
use svode_core::git::access::RepositoryAccessSnapshot;
use svode_core::git::host::GitHost;
use svode_core::git::state::GitRuntime;
use svode_core::index::IndexKey;
use svode_core::index::freshness::IndexFreshness;
use svode_core::index::knowledge::KnowledgeScope;
use svode_core::index::state::IndexRuntimeState;
use svode_core::index::update::IndexUpdateState;
use svode_core::page::nonce::WriteNonceRegistry;
use svode_core::project::root::{self, ProjectCreate, ProjectCreated};
use svode_core::project::space::{self, SpaceCreate, SpaceCreated};
use svode_core::routines::model::{
    ResolvedRoutineOwner, RoutineDispatchResult, RoutineLiveEvidence,
};
use svode_core::routines::store_state::RoutineStoreState;

use crate::error::ToolError;

/// Host-owned runtime a managed mutation publishes into: the Project index,
/// Routine observation updates and watcher echo nonces. One instance per
/// host, shared with its other writers.
#[derive(Clone, Copy)]
pub struct MutationRuntime<'a> {
    pub index: &'a IndexRuntimeState,
    pub updates: &'a IndexUpdateState<'a>,
    pub nonces: &'a WriteNonceRegistry,
}

/// Host-owned runtime shared by index-backed reads: the Project index state
/// with its pools and knowledge snapshots, the Actor catalog and the Git
/// runtime. The library reads through them and never opens its own.
#[derive(Clone, Copy)]
pub struct ReadRuntime<'a> {
    pub index: &'a IndexRuntimeState,
    pub actors: &'a ActorCatalogState,
    pub git: &'a GitRuntime,
}

/// Host-owned Routine runtime of one call: the shared operational stores and
/// the live execution evidence observed by the host when the call started.
pub struct RoutineRuntime<'a> {
    pub stores: &'a RoutineStoreState,
    pub live_evidence: RoutineLiveEvidence,
}

/// Environment variable that carries the opaque caller token of a managed
/// Routine launch into the processes it starts.
pub const ROUTINE_CALLER_TOKEN_ENV: &str = "SVODE_MCP_ROUTINE_CALLER_TOKEN";

/// Runtime-issued context supplied only to a dedicated managed launch.
pub const MANAGED_AGENT_TOKEN_ENV: &str = "SVODE_MCP_MANAGED_AGENT_TOKEN";

/// Routine-launched caller of a request. The library only distinguishes
/// Routine origin and never takes caller identity from public arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutineCaller {
    /// Provenance the host verified against a live managed launch before
    /// dispatch.
    Launch {
        routine_run_id: String,
        launch_id: String,
    },
    /// Routine origin claimed by the environment of a standalone process
    /// started from a Routine launch. No host there can verify it, so it
    /// only restricts the caller.
    Claimed,
}

/// Explicit launch of a manual or schedule Routine by the host execution
/// owner. It returns once the launch is decided, without waiting for the run.
pub trait RoutineRunner: Sync {
    fn run(
        &self,
        owner: ResolvedRoutineOwner,
        routine_id: String,
        expected_fingerprint: String,
    ) -> Pin<Box<dyn Future<Output = Result<RoutineDispatchResult, ToolError>> + Send + '_>>;
}

/// Process App a request addresses: its Project, the registered Space id
/// its Variables resolve in (`None` for the root), its canonical owner
/// directory and the process runtime its current manifest declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppProcessTarget {
    pub project_path: PathBuf,
    pub space_id: Option<String>,
    pub owner_path: PathBuf,
    pub runtime: AppProcessRuntime,
}

/// Control action on the process of an App.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppProcessAction {
    /// Launch as opening the App does, unless the process is starting or
    /// ready.
    Start,
    /// New launch that reuses setup.
    Restart,
    /// Stop the managed process; an external service is left untouched.
    Stop,
    /// New launch that repeats setup.
    RerunSetup,
}

/// State of the process of an App as the host execution owner holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppProcessPhase {
    NotRunning,
    Setup,
    Starting,
    WaitingForUrl,
    Ready,
    /// The start command exited while the declared URL answers: a service
    /// Svode does not manage.
    External,
    Failed,
    /// The managed process exited after it was ready.
    Exited,
    Stopped,
}

impl AppProcessPhase {
    pub fn is_launching(self) -> bool {
        matches!(self, Self::Setup | Self::Starting | Self::WaitingForUrl)
    }
}

/// Process state of an App with the bounded setup/start output the App
/// surface shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppProcessReport {
    pub phase: AppProcessPhase,
    /// Failure reason code of a failed launch.
    pub reason: Option<String>,
    pub managed: bool,
    /// Whether the declared URL answered when the report was taken.
    pub url_reachable: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Variable an App references without a value: the name in app.yaml and
/// the Settings entry it resolves to. Never a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppMissingVariable {
    pub reference_name: String,
    pub entry_name: String,
}

/// Result of a control action: the process state after it, or the
/// Variables that keep the process from launching.
#[derive(Debug, Clone, PartialEq)]
pub enum AppControlOutcome {
    Process(AppProcessReport),
    /// Referenced Variables without a value, by name only.
    VariablesMissing(Vec<AppMissingVariable>),
    /// Variables that cannot be read: the cause and the affected scope,
    /// without names or values.
    VariablesUnreadable(serde_json::Value),
}

/// Process App runtime of the host execution owner: the same process the
/// App surface shows. A host without it serves neither `get_app_status`
/// nor `control_app`.
pub trait AppProcessHost: Sync {
    /// Whether the host serves all its App owners through an open Project.
    fn project_open<'a>(
        &'a self,
        project: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

    /// The exact already admitted live App owner, not a different App of a
    /// project whose window has closed. Does not grant new project access.
    fn retained_app<'a>(
        &'a self,
        _project: &'a Path,
        _owner: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { false })
    }

    /// Current process state, read without launching, resolving Variables
    /// or reading Secrets.
    fn status(
        &self,
        target: AppProcessTarget,
    ) -> Pin<Box<dyn Future<Output = Result<AppProcessReport, ToolError>> + Send + '_>>;

    /// Applies `action` with the launch steps of opening the App and
    /// returns once the launch settles or a bounded wait ends.
    fn control(
        &self,
        target: AppProcessTarget,
        action: AppProcessAction,
    ) -> Pin<Box<dyn Future<Output = Result<AppControlOutcome, ToolError>> + Send + '_>>;
}

/// Project, default Space and caller provenance frozen by the host for one
/// request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestTarget {
    pub project_path: String,
    /// Registered child Space id of the default Space; `None` means the root.
    pub default_space_id: Option<String>,
    pub default_space_path: String,
    /// Routine origin of the caller; `None` for an ordinary external caller.
    pub routine_caller: Option<RoutineCaller>,
}

pub trait ToolHost: Sync {
    /// Build version of the host process, reported as `serverInfo.version`.
    fn version(&self) -> &str;

    /// Whether this host serves a catalog tool. Tools outside the declared
    /// set are neither published nor dispatched.
    fn serves_tool(&self, name: &str) -> bool;

    /// Binds the host runtime to the frozen target Project of a process
    /// before its first operation. A host whose runtime already serves its
    /// open Projects needs nothing.
    fn open_project(&self, _project: &Path) -> impl Future<Output = Result<(), ToolError>> + Send {
        async { Ok(()) }
    }

    /// Prepares the index pools and Routine observation a managed mutation
    /// of `paths` publishes into, once its repositories are authorized and
    /// before its source phase. A host whose watcher keeps its open pools
    /// current needs nothing. A projection-only preparation failure may be
    /// reported as a warning by a host, but a lost admission must refuse
    /// before the source phase.
    fn prepare_mutation(
        &self,
        _paths: &[PathBuf],
    ) -> impl Future<Output = Result<(), ToolError>> + Send {
        async { Ok(()) }
    }

    /// Explicit verification of the repository access of a Space through
    /// the shared service-ref probe, recorded in the evidence store of the
    /// install. It is CLI diagnostics, not a catalog tool; a host that does
    /// not run it refuses.
    fn verify_repository_access(
        &self,
        _space_path: &Path,
    ) -> impl Future<Output = Result<RepositoryAccessSnapshot, ToolError>> + Send {
        async {
            Err(ToolError::new(
                "MODE_UNAVAILABLE",
                "This Svode host does not verify repository access",
            ))
        }
    }

    /// Map the original public selector onto the existing physical index.
    /// Ordinary targets are already physical. Alias hosts must prove the
    /// mapping from the request's admitted source, not from a sibling pool.
    fn physical_index_key(&self, key: &IndexKey) -> Result<IndexKey, ToolError> {
        Ok(key.clone())
    }

    /// Prepares the index pools of an index-backed read in `scope` and
    /// reports their freshness; an index that cannot answer fails with
    /// `INDEX_UNAVAILABLE`, never as an empty result. By default the host
    /// reports the pools its runtime keeps open without preparing them.
    fn prepare_index(
        &self,
        project: &Path,
        scope: &KnowledgeScope,
    ) -> impl Future<Output = Result<IndexFreshness, ToolError>> + Send {
        open_index_freshness(self.read_runtime().index, project, scope)
    }

    /// Existing index pool for a read target. `None` leaves filesystem
    /// facts intact; the host never rebuilds an index for this call.
    fn index_pool(
        &self,
        key: &IndexKey,
        space_path: &Path,
    ) -> impl Future<Output = Option<SqlitePool>> + Send;

    /// Current repository access state of a Space directory.
    fn repository_access(
        &self,
        space_path: &Path,
    ) -> impl Future<Output = Result<RepositoryAccessSnapshot, ToolError>> + Send;

    /// Authorizes a managed mutation of one local repository from its
    /// current access state, without a network probe.
    fn require_mutation_access(
        &self,
        repository: &Path,
    ) -> impl Future<Output = Result<(), ToolError>> + Send;

    /// Shared runtime handles of managed mutations.
    fn mutation_runtime(&self) -> MutationRuntime<'_>;

    /// Shared runtime handles of index-backed reads.
    fn read_runtime(&self) -> ReadRuntime<'_>;

    /// Git LFS import readiness of the host device. `None` means the host
    /// cannot check it, so a managed import refuses LFS routes.
    fn lfs_readiness(&self) -> Option<&dyn LfsReadiness>;

    /// Delivers the invalidation of a successful managed import to the host
    /// consumers. The source result does not depend on it.
    fn deliver_managed_import(&self, delivery: &ManagedImportDelivery);

    /// Shared Routine runtime of one call.
    fn routine_runtime(&self) -> Result<RoutineRuntime<'_>, ToolError>;

    /// Delivers the invalidation of an applied Routine definition change to
    /// the host consumers of that owner. The source result does not depend
    /// on it.
    fn deliver_routine_invalidation(&self, owner: &ResolvedRoutineOwner);

    /// Explicit Routine launch of the host. `None` means the host cannot run
    /// Routines, so `run_routine` is neither published nor dispatched.
    fn routine_runner(&self) -> Option<&dyn RoutineRunner>;

    /// Process App runtime of the host. `None` means the host does not own
    /// App processes, so `get_app_status` and `control_app` are neither
    /// published nor dispatched.
    fn app_process(&self) -> Option<&dyn AppProcessHost> {
        None
    }

    /// Git host of an operation that applies the shared Git policy itself,
    /// such as creating a Space: it authorizes repositories from the access
    /// evidence of the host and delivers the notifications the host has
    /// consumers for. `None` means the host serves no such operation, so
    /// `create_space` and `create_project` are neither published nor
    /// dispatched.
    fn git_host(&self) -> Option<&dyn GitHost> {
        None
    }

    /// The shared source creation; a protected runtime must wrap this
    /// operation with its existing topology transaction before effects.
    fn create_space(
        &self,
        request: SpaceCreate,
    ) -> impl Future<Output = Result<SpaceCreated, ToolError>> + Send {
        async move {
            let git = self.git_host().ok_or_else(|| {
                ToolError::new("UNKNOWN_TOOL", "unknown Svode MCP tool: create_space")
            })?;
            Ok(space::create(self.read_runtime().git, git, request).await?)
        }
    }

    fn create_project(
        &self,
        request: ProjectCreate,
    ) -> impl Future<Output = Result<ProjectCreated, ToolError>> + Send {
        async move {
            let git = self.git_host().ok_or_else(|| {
                ToolError::new("UNKNOWN_TOOL", "unknown Svode MCP tool: create_project")
            })?;
            let list = self.project_list_dir();
            Ok(root::create(self.read_runtime().git, git, list.as_deref(), request).await?)
        }
    }

    /// A Space was created as a child of `project`: the host takes it into
    /// the runtime that serves the Project. The result of the creation does
    /// not depend on it.
    fn space_created(
        &self,
        _project: &Path,
        _created: &SpaceCreated,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Directory of the list of Projects of the device a created Project is
    /// registered in; `None` when the device has none. By default the
    /// device config directory the desktop app reads.
    fn project_list_dir(&self) -> Option<PathBuf> {
        svode_core::runtime::device::config_dir()
    }

    /// A Project was created by a request with `target`: the host decides
    /// which Project its next requests address. The creation itself does not
    /// depend on it. By default each request addresses its own Project.
    fn project_created(
        &self,
        _target: Option<&RequestTarget>,
        _created: &ProjectCreated,
    ) -> impl Future<Output = NextRequests> + Send {
        async { NextRequests::PerCommand }
    }

    /// A content move of `space` starts: the host holds what shows content of
    /// that Space at a path the move may leave until `content_relocated`.
    fn content_relocating(&self, _space: &Path) {}

    /// The content move of `space` announced by `content_relocating` ended;
    /// `relocations` lists the paths it moved, the moved content and every
    /// converted parent, and is empty when it failed. The source result does
    /// not depend on it.
    fn content_relocated(&self, _space: &Path, _relocations: &[ContentRelocation]) {}
}

/// Which Project the requests after a Project creation address (Stage 11 05
/// «Сессия MCP после создания проекта»).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextRequests {
    /// A session that had no Project now addresses the created one.
    BoundToCreated,
    /// A session keeps the Project it had; `None` when it still has none.
    KeptProject(Option<PathBuf>),
    /// Each request is addressed by the directory of the calling process:
    /// `addresses_created` when that directory now resolves to the created
    /// Project.
    ByCallerDirectory { addresses_created: bool },
    /// Each command addresses the Project of its own directory or selector.
    PerCommand,
}

/// One path a content move left and the path the same content has after it,
/// both relative to its Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentRelocation {
    pub from: String,
    pub to: String,
    /// A parent Page that changed form, a leaf into a folder Page or back:
    /// only its own file moves, the Pages inside a moved folder go with it.
    pub converted: bool,
}

/// Freshness of the pools `index` already holds open for a read in `scope`,
/// without opening or checking them: a pool that is not open makes the read
/// unavailable.
pub async fn open_index_freshness(
    index: &IndexRuntimeState,
    project: &Path,
    scope: &KnowledgeScope,
) -> Result<IndexFreshness, ToolError> {
    let keys = index.keys_for_scope(project, scope).await?;
    Ok(index.freshness(&keys).await?)
}

/// Environment used by a tool client started in a project terminal.
pub const MCP_DISCOVERY_ENV: &str = "SVODE_MCP_DISCOVERY";
pub const MCP_PROJECT_PATH_ENV: &str = "SVODE_MCP_PROJECT_PATH";

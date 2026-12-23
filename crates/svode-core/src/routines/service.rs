//! Shared Routine definition owner: owner resolution, catalog read with its
//! operational projection, and managed definition CRUD under fingerprint CAS.
//!
//! The host supplies only the Git target repository of an owner, the
//! repository authorization of its runtime and live execution evidence.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};

use super::model::{
    ResolvedRoutineOwner, RoutineCatalogSnapshot, RoutineDefinition, RoutineDiagnostic,
    RoutineItem, RoutineLaunchLink, RoutineLiveEvidence, RoutineNameConflict,
    RoutineNameConflictEvidence, RoutineOwnerDescriptor, RoutineOwnerInputKind, RoutineOwnerKind,
    RoutineRunOrigin, RoutineTimeBasis, RoutineTrigger,
};
use super::store_state::{CurrentShortRoutineStore, RoutineStoreState};
use super::{RoutineStoreError, authority, operational, parser, schedule};
use crate::git::GitError;
use crate::git::path::{RootMode, normalize_repo_relative};
use crate::git::state::GitRepositoryState;
use crate::index::resolver::{ProjectSpacesCache, SpaceStatus};
use crate::index::state::IndexRuntimeState;
use crate::index::{CurrentShortSourceGuard, IndexError, IndexKey, check_short_source};
use crate::page::filename::{self, FilenameProjection};
use crate::page::{PageError, PageSourceError};
use crate::space_config::{self, SpaceConfig, SpaceConfigError, Unreadable};

/// Failure of a shared Routine definition operation. The categories mirror the
/// existing Desktop error identities, so transport mapping stays unchanged.
#[derive(Debug, thiserror::Error)]
pub enum RoutineServiceError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("File not found: {0}")]
    FileNotFound(String),
    #[error("File already exists: {0}")]
    FileAlreadyExists(String),
    #[error("Space not found: {0}")]
    SpaceNotFound(String),
    #[error("Path not accessible: {0}")]
    PathNotAccessible(String),
    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    General(String),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
    /// The `.svode/config.json` of the owner's Space or project cannot be
    /// read (DF-235 R3): the reason names neither the path nor the contents.
    #[error(transparent)]
    SpaceConfig(SpaceConfigError),
}

impl From<PageError> for RoutineServiceError {
    fn from(error: PageError) -> Self {
        match error {
            PageError::Io(error) => Self::Io(error),
            PageError::Serde(error) => Self::Serde(error),
            PageError::FileNotFound(path) => Self::FileNotFound(path),
            PageError::FileAlreadyExists(path) => Self::FileAlreadyExists(path),
            PageError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            PageError::PathNotAccessible(path) => Self::PathNotAccessible(path),
            PageError::Db(error) => Self::Db(error),
            PageError::Git(error) => Self::Git(error),
            PageError::Routine(error) => Self::Store(error),
            error => Self::General(error.to_string()),
        }
    }
}

impl From<PageSourceError> for RoutineServiceError {
    fn from(error: PageSourceError) -> Self {
        match error {
            PageSourceError::Missing(path) => Self::FileNotFound(path),
            PageSourceError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            PageSourceError::InvalidConfig(error) => Self::Serde(error),
            PageSourceError::InvalidPath(path)
            | PageSourceError::Forbidden(path)
            | PageSourceError::InvalidOwner(path) => Self::PathNotAccessible(path),
            PageSourceError::InvalidEncoding(path) => Self::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid UTF-8: {path}"),
            )),
            PageSourceError::Access(path) => Self::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                path,
            )),
            PageSourceError::Io(error) => Self::Io(error),
        }
    }
}

/// The Git target repository of a Routine owner. Target selection stays with
/// the host runtime; owner identity and the comparison belong to this owner.
pub trait RoutineRepositoryTarget {
    type Error: From<RoutineServiceError>;

    fn mutation_repository(
        &self,
        owner: &ResolvedRoutineOwner,
    ) -> impl Future<Output = Result<PathBuf, Self::Error>>;
}

/// Host capabilities of one managed Routine mutation: the Git target
/// repository of an owner and the repository authorization of the current
/// runtime. Validation, lock order, CAS and projection stay with this owner.
pub trait RoutineMutationHost: RoutineRepositoryTarget {
    /// A placement that owns definitions but not execution must not create or
    /// repair schedule/run projections or claim automatic authority.
    fn defines_only(&self) -> bool {
        false
    }

    fn authorize_mutation(
        &self,
        repository: &Path,
    ) -> impl Future<Output = Result<(), Self::Error>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineValidationIntent {
    IntermediateEdit,
    CompleteDefinition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineNamingIntent {
    PreserveCurrentFilename,
    MaterializeCanonicalFilename,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineMutationIntent {
    pub validation: RoutineValidationIntent,
    pub naming: RoutineNamingIntent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineMutationOrigin {
    User,
    ExternalAgent,
    RoutineAgent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutineMutationPolicyContext {
    pub origin: RoutineMutationOrigin,
    pub automatic_execution_acknowledged: bool,
}

/// Shared state one managed Routine mutation reads and publishes through.
pub struct RoutineMutationContext<'a> {
    pub repositories: &'a GitRepositoryState,
    pub routine_stores: &'a RoutineStoreState,
    pub index_state: &'a IndexRuntimeState,
    pub live_evidence: &'a RoutineLiveEvidence,
    pub short_source: Option<&'a dyn CurrentShortSourceGuard>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineMutationBlockedCode {
    Invalid,
    AutomaticConfirmationRequired,
    RecursionGuard,
}

impl RoutineMutationBlockedCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "ROUTINE_INVALID",
            Self::AutomaticConfirmationRequired => "ROUTINE_AUTOMATIC_CONFIRMATION_REQUIRED",
            Self::RecursionGuard => "ROUTINE_RECURSION_GUARD",
        }
    }
}

#[derive(Debug)]
pub enum ManagedRoutineMutationResult {
    Applied {
        routine_id: String,
        snapshot: RoutineCatalogSnapshot,
        changed_paths: Vec<String>,
        warnings: Vec<RoutineDiagnostic>,
    },
    Conflict {
        current_fingerprint: Option<String>,
    },
    NameConflict {
        conflict: RoutineNameConflict,
    },
    Blocked {
        code: RoutineMutationBlockedCode,
        message: String,
        diagnostics: Vec<RoutineDiagnostic>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum FileCasOutcome {
    Applied,
    Stale(Option<String>),
}

#[derive(Debug, PartialEq, Eq)]
enum DefinitionUpdateOutcome {
    Applied {
        filename: String,
        renamed: bool,
    },
    Collision {
        filename: String,
        target_filename: String,
    },
    Stale(Option<String>),
}

pub fn resolve_owner(
    project_path: &Path,
    space_path: &Path,
    space_id: &str,
    owner_path: &str,
    owner_kind: RoutineOwnerInputKind,
) -> Result<ResolvedRoutineOwner, RoutineServiceError> {
    if space_id.trim().is_empty() {
        return Err(RoutineServiceError::PathNotAccessible(
            "missing Space id".into(),
        ));
    }
    let project = canonical_space_path(project_path)?;
    let space = canonical_space_path(space_path)?;
    read_owner_config(&space)?;
    if project != space {
        let registered = read_owner_config(&project)?
            .spaces
            .unwrap_or_default()
            .into_iter()
            .any(|candidate| {
                candidate.id == space_id
                    && fs::canonicalize(project.join(candidate.path))
                        .is_ok_and(|candidate| candidate == space)
            });
        if !registered {
            return Err(RoutineServiceError::PathNotAccessible(
                space.display().to_string(),
            ));
        }
    }
    let index_key = if project == space {
        IndexKey::Root(project.clone())
    } else {
        IndexKey::Space {
            project: project.clone(),
            space_id: space_id.to_string(),
        }
    };
    let (kind, normalized_owner_path, owner_root) = match owner_kind {
        RoutineOwnerInputKind::RegisteredSpace => {
            if owner_path != "." {
                return Err(RoutineServiceError::PathNotAccessible(
                    owner_path.to_string(),
                ));
            }
            let kind = if project == space {
                RoutineOwnerKind::Project
            } else {
                RoutineOwnerKind::Space
            };
            (kind, ".".to_string(), space.clone())
        }
        RoutineOwnerInputKind::CollectionDirectory => {
            let normalized = normalize_repo_relative(owner_path, RootMode::Reject)?;
            let collection = fs::canonicalize(space.join(&normalized)).map_err(|error| {
                RoutineServiceError::General(format!(
                    "failed to resolve routine collection owner {normalized}: {error}"
                ))
            })?;
            if !collection.starts_with(&space) || !collection.is_dir() {
                return Err(RoutineServiceError::PathNotAccessible(
                    owner_path.to_string(),
                ));
            }
            ensure_collection_schema(&collection)?;
            (RoutineOwnerKind::Collection, normalized, collection)
        }
    };
    Ok(ResolvedRoutineOwner {
        descriptor: RoutineOwnerDescriptor {
            kind,
            space_id: space_id.to_string(),
            owner_path: normalized_owner_path,
        },
        project_path: project,
        space_path: space,
        owner_root,
        index_key,
    })
}

/// The `.svode/config.json` of an owner's Space or project. A file that is
/// there but cannot be read refuses with its DF-235 reason.
fn read_owner_config(dir: &Path) -> Result<SpaceConfig, RoutineServiceError> {
    space_config::read(dir).map_err(|error| match error {
        SpaceConfigError::Missing(path) => RoutineServiceError::FileNotFound(path),
        error => RoutineServiceError::SpaceConfig(error),
    })
}

/// The Routine owners of a project a scheduler checks, and the child Spaces
/// it leaves out until their owner can be determined again.
#[derive(Debug)]
pub struct ProjectRoutineOwners {
    pub owners: Vec<ResolvedRoutineOwner>,
    pub excluded_spaces: Vec<ExcludedRoutineSpace>,
}

/// A child Space whose owner cannot be determined. Neither its Routines nor
/// those of its Collections are checked, so none of them runs or claims a
/// slot or an event on this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedRoutineSpace {
    pub space_id: String,
    pub reason: ExcludedSpaceReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcludedSpaceReason {
    /// Its `.svode/config.json` cannot be read (DF-235 R3).
    Config(Unreadable),
    /// Its folder or its config is not there.
    Unavailable,
}

impl ExcludedSpaceReason {
    fn of(error: &RoutineServiceError) -> Self {
        match error {
            RoutineServiceError::SpaceConfig(SpaceConfigError::Unreadable(reason)) => {
                Self::Config(reason.clone())
            }
            _ => Self::Unavailable,
        }
    }
}

impl std::fmt::Display for ExcludedSpaceReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(reason) => write!(f, ".svode/config.json cannot be read: {reason}"),
            Self::Unavailable => f.write_str("its folder or config is unavailable"),
        }
    }
}

/// Every Routine owner of a project, whether a window has it open or not:
/// the root and each ready child Space from the portable config, and the
/// Collection owners the operational store of each already knows. It reads
/// no index and starts no index runtime. A project whose config cannot be
/// read has no owners; a child Space whose owner cannot be determined is
/// left out with its Collections and does not hide the others.
pub async fn discover_project_owners(
    routine_stores: &RoutineStoreState,
    project_path: &Path,
) -> Result<ProjectRoutineOwners, RoutineServiceError> {
    let project_path = project_path.to_path_buf();
    let root = resolve_owner(
        &project_path,
        &project_path,
        "root",
        ".",
        RoutineOwnerInputKind::RegisteredSpace,
    )?;
    let spaces = ProjectSpacesCache::from_project(&project_path)?;
    let mut children = spaces
        .status_by_id
        .iter()
        .filter(|(_, status)| **status == SpaceStatus::Ready)
        .filter_map(|(space_id, _)| {
            let folder = spaces.folder_by_id.get(space_id)?;
            Some((space_id.clone(), project_path.join(folder)))
        })
        .collect::<Vec<_>>();
    children.sort();
    let mut discovered = ProjectRoutineOwners {
        owners: Vec::new(),
        excluded_spaces: Vec::new(),
    };
    push_space_owners(
        routine_stores,
        &mut discovered.owners,
        IndexKey::Root(project_path.clone()),
        &project_path,
        &project_path,
        root,
    )
    .await?;
    for (space_id, space_path) in children {
        match resolve_owner(
            &project_path,
            &space_path,
            &space_id,
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        ) {
            Ok(owner) => {
                let key = IndexKey::Space {
                    project: project_path.clone(),
                    space_id,
                };
                push_space_owners(
                    routine_stores,
                    &mut discovered.owners,
                    key,
                    &project_path,
                    &space_path,
                    owner,
                )
                .await?;
            }
            Err(error) => discovered.excluded_spaces.push(ExcludedRoutineSpace {
                reason: ExcludedSpaceReason::of(&error),
                space_id,
            }),
        }
    }
    Ok(discovered)
}

/// A Space owner followed by the Collection owners its store knows.
async fn push_space_owners(
    routine_stores: &RoutineStoreState,
    owners: &mut Vec<ResolvedRoutineOwner>,
    key: IndexKey,
    project_path: &Path,
    space_path: &Path,
    space: ResolvedRoutineOwner,
) -> Result<(), RoutineServiceError> {
    let space_id = space.descriptor.space_id.clone();
    owners.push(space);
    // A Collection removed while no window watched the project stays in
    // the store until the next full index; it does not hide the others.
    for owner_path in routine_stores.owner_paths(&key, space_path).await? {
        match resolve_owner(
            project_path,
            space_path,
            &space_id,
            &owner_path,
            RoutineOwnerInputKind::CollectionDirectory,
        ) {
            Ok(owner) => owners.push(owner),
            Err(error) => {
                tracing::warn!(owner = %owner_path, "routine collection owner is unavailable: {error}")
            }
        }
    }
    Ok(())
}

/// The Routines that launched sessions, resolved across every Space of an
/// open project by the launch ids the sessions carry and by their catalog
/// ids, which identify an ACP launch (Stage 10 `02`, Identity). A session
/// without a run is not a Routine launch and gets no link. The name follows the current
/// definition; once the owner or the definition cannot be read, it is the name
/// of the Routine's newest launch. An unreadable store of one Space leaves only
/// its launches unresolved.
pub async fn resolve_launches(
    routine_stores: &RoutineStoreState,
    index_state: &IndexRuntimeState,
    project_path: &Path,
    launch_ids: &[String],
    session_ids: &[String],
) -> Result<Vec<RoutineLaunchLink>, RoutineServiceError> {
    let mut links = Vec::new();
    if launch_ids.is_empty() && session_ids.is_empty() {
        return Ok(links);
    }
    for key in index_state.routine_inventory_keys(project_path).await? {
        let space_path = index_state.dir_for_key(&key).await?;
        let space_id = match &key {
            IndexKey::Root(_) => None,
            IndexKey::Space { space_id, .. } => Some(space_id.clone()),
        };
        let pool = match routine_stores.get_or_create(&key, &space_path).await {
            Ok(pool) => pool,
            Err(error) => {
                tracing::warn!(space = ?space_id, "routine store is unavailable: {error}");
                continue;
            }
        };
        let runs = match operational::runs_by_launch_identity(&pool, launch_ids, session_ids).await
        {
            Ok(runs) => runs,
            Err(error) => {
                tracing::warn!(space = ?space_id, "failed to read routine launches: {error}");
                continue;
            }
        };
        let mut owners = HashMap::<String, Option<RoutineCatalogSnapshot>>::new();
        for run in runs {
            if !owners.contains_key(&run.owner_path) {
                let snapshot = launch_owner_snapshot(
                    project_path,
                    &space_path,
                    space_id.as_deref(),
                    &run.owner_path,
                )
                .await;
                owners.insert(run.owner_path.clone(), snapshot);
            }
            let current = owners[&run.owner_path].as_ref().and_then(|snapshot| {
                snapshot
                    .routines
                    .iter()
                    .find(|item| item.routine_id.as_deref() == Some(run.routine_id.as_str()))
            });
            let (name, definition_present) = match current {
                Some(item) => (item.name.clone(), true),
                None => (
                    operational::last_launched_name(&pool, &run.owner_path, &run.routine_id)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| run.routine_id.clone()),
                    false,
                ),
            };
            links.push(RoutineLaunchLink {
                owner_kind: RoutineOwnerKind::for_owner_path(&run.owner_path, space_id.is_none()),
                space_id: space_id.clone(),
                launch_id: run.launch_id,
                agent_session_id: run.agent_session_id,
                launch: run.launch,
                routine_id: run.routine_id,
                owner_path: run.owner_path,
                name,
                definition_present,
            });
        }
    }
    Ok(links)
}

/// Current definitions of a launch owner, or `None` when the owner can no
/// longer be resolved or read.
async fn launch_owner_snapshot(
    project_path: &Path,
    space_path: &Path,
    space_id: Option<&str>,
    owner_path: &str,
) -> Option<RoutineCatalogSnapshot> {
    let owner_kind = if owner_path == "." {
        RoutineOwnerInputKind::RegisteredSpace
    } else {
        RoutineOwnerInputKind::CollectionDirectory
    };
    let owner = resolve_owner(
        project_path,
        space_path,
        space_id.unwrap_or("root"),
        owner_path,
        owner_kind,
    )
    .ok()?;
    discover_owner(&owner).await.ok()
}

/// The create candidate of a complete definition: bounded identity, trimmed
/// text and an `enabled` value that only exists for an automatic trigger.
pub fn normalize_create_candidate(
    mut definition: RoutineDefinition,
) -> Result<RoutineDefinition, String> {
    let name = definition
        .name
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "routine name must contain 1 to 240 characters".to_string())?;
    if name.chars().count() > 240 {
        return Err("routine name must contain 1 to 240 characters".into());
    }
    definition.name = Some(name);
    definition.description = definition
        .description
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if definition
        .description
        .as_ref()
        .is_some_and(|value| value.chars().count() > 2_000)
    {
        return Err("routine description must contain at most 2000 characters".into());
    }
    definition.enabled = if matches!(definition.trigger, RoutineTrigger::Manual) {
        None
    } else {
        Some(false)
    };
    Ok(definition)
}

pub async fn read_catalog(
    routine_stores: &RoutineStoreState,
    index_state: &IndexRuntimeState,
    live_evidence: &RoutineLiveEvidence,
    owner: &ResolvedRoutineOwner,
) -> Result<RoutineCatalogSnapshot, RoutineServiceError> {
    read_catalog_with_source(routine_stores, index_state, live_evidence, owner, None).await
}

pub async fn read_catalog_with_source(
    routine_stores: &RoutineStoreState,
    index_state: &IndexRuntimeState,
    live_evidence: &RoutineLiveEvidence,
    owner: &ResolvedRoutineOwner,
    source: Option<&dyn CurrentShortSourceGuard>,
) -> Result<RoutineCatalogSnapshot, RoutineServiceError> {
    let short_store = if let Some(source) = source {
        check_short_source(Some(source), &owner.index_key, &owner.space_path).await?;
        Some(Box::pin(routine_stores.hold_current_short_source(source)).await?)
    } else {
        None
    };
    let mut snapshot = discover_owner(owner).await?;
    let opened = match &short_store {
        Some(store) => {
            store.recheck().await?;
            Ok(store.pool().clone())
        }
        None => open_owner_store(routine_stores, index_state, &owner.index_key).await,
    };
    match opened {
        Ok(pool) => {
            if let Err(error) = operational::replace_catalog_snapshot_with_source(
                &pool,
                &snapshot,
                short_store.as_ref(),
            )
            .await
            {
                if let Some(store) = &short_store {
                    store.recheck().await?;
                    return Err(error.into());
                }
                tracing::warn!(
                    owner = %owner.descriptor.owner_path,
                    "failed to refresh routine definition cache: {error}"
                );
                snapshot.diagnostics.push(RoutineDiagnostic::new(
                    "routine_cache_unavailable",
                    "routine files were read, but the local definition cache could not be refreshed",
                ));
            }
            let now = Utc::now();
            let mut schedule_diagnostics = Vec::new();
            for item in &mut snapshot.routines {
                let Some(routine_id) = item.routine_id.as_deref() else {
                    continue;
                };
                if item.diagnostics.is_empty()
                    && let Some(RoutineDefinition {
                        trigger:
                            RoutineTrigger::Schedule {
                                cron, time_basis, ..
                            },
                        ..
                    }) = item.definition.as_ref()
                {
                    let current = operational::schedule_state(
                        &pool,
                        &owner.descriptor.owner_path,
                        routine_id,
                    )
                    .await?;
                    if let Some(current) = current
                        .filter(|state| state.definition_fingerprint == item.execution_fingerprint)
                    {
                        if matches!(time_basis, RoutineTimeBasis::Local) {
                            match schedule::next_after(cron, time_basis, now) {
                                Ok(next) => {
                                    let next = next.to_rfc3339_opts(SecondsFormat::Secs, true);
                                    if next != current.next_run_at {
                                        write_catalog_schedule_state(
                                            &pool,
                                            short_store.as_ref(),
                                            &owner.descriptor.owner_path,
                                            routine_id,
                                            &item.execution_fingerprint,
                                            &current.checkpoint_at,
                                            &next,
                                        )
                                        .await?;
                                    }
                                    item.next_run_at = Some(next);
                                }
                                Err(error) => schedule_diagnostics.push(
                                    RoutineDiagnostic::new(
                                        "routine_local_timezone_unavailable",
                                        error,
                                    )
                                    .path(item.path.clone()),
                                ),
                            }
                        } else {
                            item.next_run_at = Some(current.next_run_at);
                        }
                    } else {
                        match schedule::next_after(cron, time_basis, now) {
                            Ok(next) => {
                                let checkpoint = now.to_rfc3339_opts(SecondsFormat::Secs, true);
                                let next = next.to_rfc3339_opts(SecondsFormat::Secs, true);
                                write_catalog_schedule_state(
                                    &pool,
                                    short_store.as_ref(),
                                    &owner.descriptor.owner_path,
                                    routine_id,
                                    &item.execution_fingerprint,
                                    &checkpoint,
                                    &next,
                                )
                                .await?;
                                item.next_run_at = Some(next);
                            }
                            Err(error) if matches!(time_basis, RoutineTimeBasis::Local) => {
                                schedule_diagnostics.push(
                                    RoutineDiagnostic::new(
                                        "routine_local_timezone_unavailable",
                                        error,
                                    )
                                    .path(item.path.clone()),
                                );
                            }
                            Err(_) => {}
                        }
                    }
                }

                let local = match operational::latest_run_record(
                    &pool,
                    &owner.descriptor.owner_path,
                    routine_id,
                )
                .await
                {
                    Ok(run) => run,
                    Err(error) => {
                        tracing::warn!(routine_id, "failed to load latest routine run: {error}");
                        snapshot.diagnostics.push(RoutineDiagnostic::new(
                            "routine_run_cache_unavailable",
                            "routine definitions were read, but latest local run references are unavailable",
                        ));
                        break;
                    }
                };
                let remote = operational::latest_remote_claim(
                    &pool,
                    &owner.descriptor.owner_path,
                    routine_id,
                )
                .await?;
                if operational::remote_claim_is_latest(remote.as_ref(), local.as_ref()) {
                    let claim = remote.expect("checked remote claim");
                    item.last_run_at = Some(claim.claimed_at);
                    item.last_run_origin = Some(RoutineRunOrigin::Remote);
                    item.last_run = None;
                } else if let Some(run) = local {
                    item.last_run_at = Some(run.created_at.clone());
                    item.last_run_origin = Some(RoutineRunOrigin::Local);
                    item.last_run = Some(run.to_ref(live_evidence));
                }
            }
            snapshot.diagnostics.extend(schedule_diagnostics);
        }
        Err(error) => {
            tracing::warn!(
                owner = %owner.descriptor.owner_path,
                "failed to open routine definition cache: {error}"
            );
            snapshot.diagnostics.push(RoutineDiagnostic::new(
                "routine_cache_unavailable",
                "routine files were read, but the local definition cache is unavailable",
            ));
        }
    }
    if let Some(store) = &short_store {
        store.recheck().await?;
    }
    snapshot.catalog_fingerprint = publication_fingerprint(&snapshot);
    Ok(snapshot)
}

async fn write_catalog_schedule_state(
    pool: &sqlx::SqlitePool,
    store: Option<&CurrentShortRoutineStore<'_>>,
    owner_path: &str,
    routine_id: &str,
    fingerprint: &str,
    checkpoint_at: &str,
    next_run_at: &str,
) -> Result<(), RoutineServiceError> {
    if let Some(store) = store {
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        store.recheck().await?;
        operational::write_schedule_state_on(
            &mut transaction,
            owner_path,
            routine_id,
            fingerprint,
            checkpoint_at,
            next_run_at,
        )
        .await?;
        store.recheck().await?;
        transaction.commit().await?;
    } else {
        operational::write_schedule_state(
            pool,
            owner_path,
            routine_id,
            fingerprint,
            checkpoint_at,
            next_run_at,
        )
        .await?;
    }
    Ok(())
}

pub async fn read_automatic_authority(
    routine_stores: &RoutineStoreState,
    index_state: &IndexRuntimeState,
    owner: &ResolvedRoutineOwner,
) -> Result<bool, RoutineServiceError> {
    read_automatic_authority_with_source(routine_stores, index_state, owner, None).await
}

pub async fn read_automatic_authority_with_source(
    routine_stores: &RoutineStoreState,
    index_state: &IndexRuntimeState,
    owner: &ResolvedRoutineOwner,
    source: Option<&dyn CurrentShortSourceGuard>,
) -> Result<bool, RoutineServiceError> {
    if let Some(source) = source {
        check_short_source(Some(source), &owner.index_key, &owner.space_path).await?;
        let hold = Box::pin(routine_stores.hold_current_short_source(source)).await?;
        let enabled = authority::read_key(&owner.space_path, &owner.identity())?;
        hold.recheck().await?;
        return Ok(enabled);
    }
    open_owner_store(routine_stores, index_state, &owner.index_key).await?;
    Ok(authority::read_key(&owner.space_path, &owner.identity())?)
}

/// The operational store of one owner, opened through the shared registry over
/// the Space directory of its index key.
async fn open_owner_store(
    routine_stores: &RoutineStoreState,
    index_state: &IndexRuntimeState,
    key: &IndexKey,
) -> Result<sqlx::SqlitePool, RoutineServiceError> {
    let space_dir = index_state.dir_for_key(key).await?;
    Ok(routine_stores.get_or_create(key, &space_dir).await?)
}

pub async fn discover_owner(
    owner: &ResolvedRoutineOwner,
) -> Result<RoutineCatalogSnapshot, RoutineServiceError> {
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || snapshot_with_executor_diagnostics(&owner))
        .await
        .map_err(blocking_task_error)
}

/// Re-observe the same definition catalog used by dispatch selection. This
/// synchronous form is for admission owners that must recheck the source
/// inside their existing checked transaction, not another selection rule.
pub fn matches_dispatch_catalog(
    owner: &ResolvedRoutineOwner,
    expected: &RoutineCatalogSnapshot,
) -> bool {
    same_dispatch_catalog(&snapshot_with_executor_diagnostics(owner), expected)
}

pub fn same_dispatch_catalog(
    observed: &RoutineCatalogSnapshot,
    expected: &RoutineCatalogSnapshot,
) -> bool {
    observed.catalog_fingerprint == expected.catalog_fingerprint
        && observed.routines == expected.routines
        && observed.diagnostics == expected.diagnostics
}

#[allow(clippy::too_many_arguments)]
pub async fn create_managed<H: RoutineMutationHost>(
    owner: ResolvedRoutineOwner,
    definition: RoutineDefinition,
    intent: RoutineMutationIntent,
    policy: RoutineMutationPolicyContext,
    context: &RoutineMutationContext<'_>,
    host: &H,
) -> Result<ManagedRoutineMutationResult, H::Error> {
    if let Err(result) = validate_candidate(&owner, &definition, intent, policy) {
        return Ok(*result);
    }
    let name = managed_name(&definition).expect("validated managed Routine name");
    let repository = host.mutation_repository(&owner).await?;
    let lock = context.repositories.get_lock(&repository).await;
    let _guard = lock.lock().await;
    let _write_guard = source_write_guard(&repository, &owner).await?;
    let owner = revalidate_owner(host, &owner, &repository).await?;
    crate::git::version_context::admit_mutation_paths(&[owner.routines_dir()])
        .await
        .map_err(RoutineServiceError::from)?;
    host.authorize_mutation(&repository).await?;

    check_short_source(context.short_source, &owner.index_key, &owner.space_path)
        .await
        .map_err(RoutineServiceError::from)?;
    let current = discover_owner(&owner).await?;
    check_short_source(context.short_source, &owner.index_key, &owner.space_path)
        .await
        .map_err(RoutineServiceError::from)?;
    if let Some(conflict) = routine_name_conflict(&current, name, None) {
        return Ok(ManagedRoutineMutationResult::NameConflict { conflict });
    }

    let portable_id = ulid::Ulid::new().to_string().to_ascii_lowercase();
    let content = match serialize_candidate(&definition, &portable_id) {
        Ok(content) => content,
        Err(result) => return Ok(*result),
    };

    let write_owner = owner.clone();
    let write_name = name.to_string();
    let create = move || create_definition_file(&write_owner, &write_name, &content);
    let (filename, filename_projection, allocated_suffix) =
        if let Some(source) = context.short_source {
            check_short_source(Some(source), &owner.index_key, &owner.space_path)
                .await
                .map_err(RoutineServiceError::from)?;
            create()?
        } else {
            tokio::task::spawn_blocking(create)
                .await
                .map_err(blocking_task_error)??
        };
    let changed_path = definition_path(&owner, &filename);
    retain_definition_work(context, &owner, std::slice::from_ref(&changed_path));
    let (snapshot, mut warnings) = projection_after_write(
        context.routine_stores,
        context.index_state,
        context.live_evidence,
        &owner,
        &changed_path,
        host.defines_only(),
        context.short_source,
    )
    .await?;
    if filename_projection.is_lossy() {
        warnings.push(
            RoutineDiagnostic::new(
                "routine_filename_projection",
                format!(
                    "the Routine filename was safely projected ({})",
                    filename_projection.reason_codes()
                ),
            )
            .path(changed_path.clone()),
        );
    }
    if allocated_suffix {
        warnings.push(
            RoutineDiagnostic::new(
                "routine_filename_collision",
                "the desired Routine filename was occupied, so the first available numeric suffix was used",
            )
            .path(changed_path.clone()),
        );
    }
    let Some(item) = snapshot
        .routines
        .iter()
        .find(|item| item.filename == filename)
    else {
        return Err(RoutineServiceError::General(
            "created routine was not discoverable after its atomic write".into(),
        )
        .into());
    };
    let routine_id = item.routine_id.clone().ok_or_else(|| {
        RoutineServiceError::General("created Routine has no portable identity".into())
    })?;
    Ok(ManagedRoutineMutationResult::Applied {
        routine_id,
        snapshot,
        changed_paths: vec![changed_path],
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn update_managed<H: RoutineMutationHost>(
    owner: ResolvedRoutineOwner,
    routine_id: String,
    expected_fingerprint: String,
    definition: RoutineDefinition,
    intent: RoutineMutationIntent,
    policy: RoutineMutationPolicyContext,
    context: &RoutineMutationContext<'_>,
    host: &H,
) -> Result<ManagedRoutineMutationResult, H::Error> {
    if let Err(result) = validate_candidate(&owner, &definition, intent, policy) {
        return Ok(*result);
    }
    let name = managed_name(&definition)
        .expect("validated managed Routine name")
        .to_string();
    let repository = host.mutation_repository(&owner).await?;
    let lock = context.repositories.get_lock(&repository).await;
    let _guard = lock.lock().await;
    let _write_guard = source_write_guard(&repository, &owner).await?;
    let owner = revalidate_owner(host, &owner, &repository).await?;
    crate::git::version_context::VersionWork::unscoped(host.authorize_mutation(&repository))
        .await?;

    check_short_source(context.short_source, &owner.index_key, &owner.space_path)
        .await
        .map_err(RoutineServiceError::from)?;
    let current = discover_owner(&owner).await?;
    check_short_source(context.short_source, &owner.index_key, &owner.space_path)
        .await
        .map_err(RoutineServiceError::from)?;
    let Some(item) = current
        .routines
        .iter()
        .find(|item| item.routine_id.as_deref() == Some(routine_id.as_str()))
    else {
        return Ok(ManagedRoutineMutationResult::Conflict {
            current_fingerprint: None,
        });
    };
    if item.fingerprint != expected_fingerprint {
        return Ok(ManagedRoutineMutationResult::Conflict {
            current_fingerprint: Some(item.fingerprint.clone()),
        });
    }
    if update_requires_name_check(item, &name, intent.naming)
        && let Some(conflict) = routine_name_conflict(&current, &name, Some(&routine_id))
    {
        return Ok(ManagedRoutineMutationResult::NameConflict { conflict });
    }
    let Some(portable_id) = item.portable_id.clone() else {
        return Ok(ManagedRoutineMutationResult::Conflict {
            current_fingerprint: None,
        });
    };
    let content = match serialize_candidate(&definition, &portable_id) {
        Ok(content) => content,
        Err(result) => return Ok(*result),
    };
    let old_filename = item.filename.clone();
    let old_path = item.path.clone();
    let (target_filename, filename_projection) =
        update_target_filename(&old_filename, &name, intent.naming);
    let directory = owner.routines_dir();
    crate::git::version_context::admit_mutation_paths(&[
        directory.join(&old_filename),
        directory.join(&target_filename),
    ])
    .await
    .map_err(RoutineServiceError::from)?;
    let write_fingerprint = expected_fingerprint.clone();
    let update = move || {
        update_definition_file_cas(
            &directory,
            &old_filename,
            &target_filename,
            &write_fingerprint,
            &content,
        )
    };
    let outcome = if let Some(source) = context.short_source {
        check_short_source(Some(source), &owner.index_key, &owner.space_path)
            .await
            .map_err(RoutineServiceError::from)?;
        update()?
    } else {
        tokio::task::spawn_blocking(update)
            .await
            .map_err(blocking_task_error)??
    };
    let (current_filename, mut changed_paths, collision_target) = match outcome {
        DefinitionUpdateOutcome::Applied { filename, renamed } => {
            let current_path = definition_path(&owner, &filename);
            let changed_paths = if renamed {
                vec![old_path.clone(), current_path]
            } else {
                vec![old_path.clone()]
            };
            (filename, changed_paths, None)
        }
        DefinitionUpdateOutcome::Collision {
            filename,
            target_filename,
        } => (
            filename,
            vec![old_path.clone()],
            Some(definition_path(&owner, &target_filename)),
        ),
        DefinitionUpdateOutcome::Stale(current_fingerprint) => {
            return Ok(ManagedRoutineMutationResult::Conflict {
                current_fingerprint,
            });
        }
    };
    let current_path = definition_path(&owner, &current_filename);
    retain_definition_work(context, &owner, &changed_paths);
    let (snapshot, mut warnings) = projection_after_write(
        context.routine_stores,
        context.index_state,
        context.live_evidence,
        &owner,
        &current_path,
        host.defines_only(),
        context.short_source,
    )
    .await?;
    if let Some(projection) = filename_projection
        && projection.is_lossy()
    {
        warnings.push(
            RoutineDiagnostic::new(
                "routine_filename_projection",
                format!(
                    "the Routine filename was safely projected ({})",
                    projection.reason_codes()
                ),
            )
            .path(current_path.clone()),
        );
    }
    if collision_target.is_some() {
        warnings.push(
            RoutineDiagnostic::new(
                "routine_rename_collision",
                "the Routine was saved, but its desired filename is already used by another Routine",
            )
            .path(current_path.clone()),
        );
    }
    changed_paths.dedup();
    if !snapshot
        .routines
        .iter()
        .any(|item| item.routine_id.as_deref() == Some(routine_id.as_str()))
    {
        warnings.push(RoutineDiagnostic::new(
            "routine_projection_identity_missing",
            "the Routine source was saved, but its stable identity is temporarily unavailable; automatic dispatch remains fail-closed until reconciliation",
        ));
    }
    Ok(ManagedRoutineMutationResult::Applied {
        routine_id,
        snapshot,
        changed_paths,
        warnings,
    })
}

fn update_target_filename(
    current_filename: &str,
    definition_name: &str,
    naming: RoutineNamingIntent,
) -> (String, Option<FilenameProjection>) {
    if naming == RoutineNamingIntent::MaterializeCanonicalFilename {
        let projection = filename::project(definition_name);
        (
            filename::component_name(&projection.stem, Some("md")),
            Some(projection),
        )
    } else {
        (current_filename.to_string(), None)
    }
}

fn update_requires_name_check(
    current: &RoutineItem,
    candidate_name: &str,
    naming: RoutineNamingIntent,
) -> bool {
    naming == RoutineNamingIntent::MaterializeCanonicalFilename
        || crate::page::naming::display_name_key(&current.name)
            != crate::page::naming::display_name_key(candidate_name)
}

fn routine_name_conflict(
    snapshot: &RoutineCatalogSnapshot,
    candidate_name: &str,
    exclude_routine_id: Option<&str>,
) -> Option<RoutineNameConflict> {
    let candidate_key = crate::page::naming::display_name_key(candidate_name);
    let conflicts = snapshot
        .routines
        .iter()
        .filter(|item| {
            exclude_routine_id
                .is_none_or(|routine_id| item.routine_id.as_deref() != Some(routine_id))
                && crate::page::naming::display_name_key(&item.name) == candidate_key
        })
        .map(|item| RoutineNameConflictEvidence {
            routine_id: item.routine_id.clone(),
            name: item.name.clone(),
            filename: item.filename.clone(),
            path: item.path.clone(),
        })
        .collect::<Vec<_>>();
    (!conflicts.is_empty()).then(|| RoutineNameConflict {
        owner: snapshot.owner.clone(),
        conflicts,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn delete_managed<H: RoutineMutationHost>(
    owner: ResolvedRoutineOwner,
    routine_id: String,
    expected_fingerprint: String,
    context: &RoutineMutationContext<'_>,
    host: &H,
) -> Result<ManagedRoutineMutationResult, H::Error> {
    let repository = host.mutation_repository(&owner).await?;
    let lock = context.repositories.get_lock(&repository).await;
    let _guard = lock.lock().await;
    let _write_guard = source_write_guard(&repository, &owner).await?;
    let owner = revalidate_owner(host, &owner, &repository).await?;
    crate::git::version_context::VersionWork::unscoped(host.authorize_mutation(&repository))
        .await?;

    check_short_source(context.short_source, &owner.index_key, &owner.space_path)
        .await
        .map_err(RoutineServiceError::from)?;
    let current = discover_owner(&owner).await?;
    check_short_source(context.short_source, &owner.index_key, &owner.space_path)
        .await
        .map_err(RoutineServiceError::from)?;
    let Some(item) = current
        .routines
        .iter()
        .find(|item| item.routine_id.as_deref() == Some(routine_id.as_str()))
    else {
        return Ok(ManagedRoutineMutationResult::Conflict {
            current_fingerprint: None,
        });
    };
    if item.fingerprint != expected_fingerprint {
        return Ok(ManagedRoutineMutationResult::Conflict {
            current_fingerprint: Some(item.fingerprint.clone()),
        });
    }
    let path = owner.routines_dir().join(&item.filename);
    crate::git::version_context::admit_mutation_paths(std::slice::from_ref(&path))
        .await
        .map_err(RoutineServiceError::from)?;
    let directory = owner.routines_dir();
    let changed_path = item.path.clone();
    let delete_fingerprint = expected_fingerprint.clone();
    let delete = move || delete_definition_file_cas(&directory, &path, &delete_fingerprint);
    let outcome = if let Some(source) = context.short_source {
        check_short_source(Some(source), &owner.index_key, &owner.space_path)
            .await
            .map_err(RoutineServiceError::from)?;
        delete()?
    } else {
        tokio::task::spawn_blocking(delete)
            .await
            .map_err(blocking_task_error)??
    };
    if let FileCasOutcome::Stale(current_fingerprint) = outcome {
        return Ok(ManagedRoutineMutationResult::Conflict {
            current_fingerprint,
        });
    }
    retain_definition_work(context, &owner, std::slice::from_ref(&changed_path));
    let (snapshot, warnings) = projection_after_write(
        context.routine_stores,
        context.index_state,
        context.live_evidence,
        &owner,
        &changed_path,
        host.defines_only(),
        context.short_source,
    )
    .await?;
    Ok(ManagedRoutineMutationResult::Applied {
        routine_id,
        snapshot,
        changed_paths: vec![changed_path],
        warnings,
    })
}

fn validate_candidate(
    owner: &ResolvedRoutineOwner,
    definition: &RoutineDefinition,
    intent: RoutineMutationIntent,
    policy: RoutineMutationPolicyContext,
) -> Result<(), Box<ManagedRoutineMutationResult>> {
    if managed_name(definition).is_none() {
        return Err(Box::new(ManagedRoutineMutationResult::Blocked {
            code: RoutineMutationBlockedCode::Invalid,
            message: "routine name must contain 1 to 240 characters".into(),
            diagnostics: vec![
                RoutineDiagnostic::new(
                    "routine_name_required",
                    "managed Routine mutations require a non-empty name",
                )
                .field("name"),
            ],
        }));
    }
    let diagnostics = candidate_diagnostics(owner, definition);
    if intent.validation == RoutineValidationIntent::CompleteDefinition && !diagnostics.is_empty() {
        return Err(Box::new(ManagedRoutineMutationResult::Blocked {
            code: RoutineMutationBlockedCode::Invalid,
            message: diagnostics
                .first()
                .map(|diagnostic| diagnostic.message.clone())
                .unwrap_or_else(|| "routine definition is invalid".into()),
            diagnostics,
        }));
    }
    if automatic_execution_enabled(definition) {
        if policy.origin == RoutineMutationOrigin::RoutineAgent {
            return Err(Box::new(ManagedRoutineMutationResult::Blocked {
                code: RoutineMutationBlockedCode::RecursionGuard,
                message: "a routine-launched MCP caller cannot save enabled automation".into(),
                diagnostics: Vec::new(),
            }));
        }
        if policy.origin != RoutineMutationOrigin::User && !policy.automatic_execution_acknowledged
        {
            return Err(Box::new(ManagedRoutineMutationResult::Blocked {
                code: RoutineMutationBlockedCode::AutomaticConfirmationRequired,
                message:
                    "enabled schedule or event routines require confirmAutomaticExecution=true"
                        .into(),
                diagnostics: Vec::new(),
            }));
        }
    }
    Ok(())
}

fn serialize_candidate(
    definition: &RoutineDefinition,
    portable_id: &str,
) -> Result<Vec<u8>, Box<ManagedRoutineMutationResult>> {
    let content = parser::serialize_definition(definition, portable_id).map_err(|message| {
        ManagedRoutineMutationResult::Blocked {
            code: RoutineMutationBlockedCode::Invalid,
            message,
            diagnostics: Vec::new(),
        }
    })?;
    if content.len() as u64 > parser::MAX_ROUTINE_BYTES {
        return Err(Box::new(ManagedRoutineMutationResult::Blocked {
            code: RoutineMutationBlockedCode::Invalid,
            message: "routine definition exceeds the 1 MiB limit".into(),
            diagnostics: vec![RoutineDiagnostic::new(
                "routine_definition_too_large",
                "serialized routine definition exceeds the 1 MiB limit",
            )],
        }));
    }
    Ok(content.into_bytes())
}

fn managed_name(definition: &RoutineDefinition) -> Option<&str> {
    definition
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.chars().count() <= 240)
}

fn candidate_diagnostics(
    owner: &ResolvedRoutineOwner,
    definition: &RoutineDefinition,
) -> Vec<RoutineDiagnostic> {
    let mut diagnostics = parser::validate_definition(definition, owner.descriptor.kind);
    if let Some(diagnostic) = executor_availability_diagnostic(owner, definition) {
        diagnostics.push(diagnostic);
    }
    diagnostics
}

fn automatic_execution_enabled(definition: &RoutineDefinition) -> bool {
    definition.enabled == Some(true)
        && matches!(
            definition.trigger,
            RoutineTrigger::Schedule { .. } | RoutineTrigger::Event { .. }
        )
}

pub async fn revalidate_owner<H: RoutineRepositoryTarget>(
    host: &H,
    owner: &ResolvedRoutineOwner,
    expected_repository: &Path,
) -> Result<ResolvedRoutineOwner, H::Error> {
    let input_kind = match owner.descriptor.kind {
        RoutineOwnerKind::Project | RoutineOwnerKind::Space => {
            RoutineOwnerInputKind::RegisteredSpace
        }
        RoutineOwnerKind::Collection => RoutineOwnerInputKind::CollectionDirectory,
    };
    let revalidated = resolve_owner(
        &owner.project_path,
        &owner.space_path,
        &owner.descriptor.space_id,
        &owner.descriptor.owner_path,
        input_kind,
    )?;
    let repository = host.mutation_repository(&revalidated).await?;
    if repository != expected_repository {
        return Err(RoutineServiceError::PathNotAccessible(
            "routine owner repository changed during mutation planning".into(),
        )
        .into());
    }
    Ok(revalidated)
}

async fn projection_after_write(
    routine_stores: &RoutineStoreState,
    index_state: &IndexRuntimeState,
    live_evidence: &RoutineLiveEvidence,
    owner: &ResolvedRoutineOwner,
    changed_path: &str,
    defines_only: bool,
    source: Option<&dyn CurrentShortSourceGuard>,
) -> Result<(RoutineCatalogSnapshot, Vec<RoutineDiagnostic>), RoutineServiceError> {
    if defines_only {
        return Ok((discover_owner(owner).await?, Vec::new()));
    }
    match read_catalog_with_source(routine_stores, index_state, live_evidence, owner, source).await
    {
        Ok(snapshot) => {
            let warnings = snapshot
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    matches!(
                        diagnostic.code.as_str(),
                        "routine_cache_unavailable" | "routine_run_cache_unavailable"
                    )
                })
                .cloned()
                .collect();
            Ok((snapshot, warnings))
        }
        Err(error) => {
            tracing::warn!(
                owner = %owner.descriptor.owner_path,
                "routine source write applied, but derived projection refresh failed: {error}"
            );
            check_short_source(source, &owner.index_key, &owner.space_path).await?;
            let snapshot = discover_owner(owner).await?;
            check_short_source(source, &owner.index_key, &owner.space_path).await?;
            Ok((
                snapshot,
                vec![RoutineDiagnostic::new(
                    "routine_projection_refresh_failed",
                    "routine source change was applied, but derived runtime projection refresh failed; retry the read",
                )
                .path(changed_path.to_string())],
            ))
        }
    }
}

// A managed definition is known content work, not an unattributed watcher
// change. Register it immediately after source CAS, even if projection fails.
fn retain_definition_work(
    context: &RoutineMutationContext<'_>,
    owner: &ResolvedRoutineOwner,
    paths: &[String],
) {
    if crate::git::version_context::VersionWork::current().is_some() {
        context.repositories.pending().record(
            &owner.space_path,
            None,
            paths
                .iter()
                .map(|path| owner.space_path.join(path))
                .collect(),
        );
    }
}

fn definition_path(owner: &ResolvedRoutineOwner, filename: &str) -> String {
    if owner.descriptor.owner_path == "." {
        format!(".routines/{filename}")
    } else {
        format!("{}/.routines/{filename}", owner.descriptor.owner_path)
    }
}

fn create_definition_file(
    owner: &ResolvedRoutineOwner,
    name: &str,
    content: &[u8],
) -> Result<(String, FilenameProjection, bool), RoutineServiceError> {
    let directory = owner.routines_dir();
    ensure_routines_directory(&directory)?;
    let projection = filename::project(name);
    for suffix in 0..=10_000 {
        let candidate = projection.with_numeric_suffix(suffix);
        let filename = filename::component_name(&candidate.stem, Some("md"));
        if filename::component_conflicts_portably(&directory, &filename, None)? {
            continue;
        }
        let path = directory.join(&filename);
        match write_new_file(&path, content) {
            Ok(()) => {
                sync_directory(&directory)?;
                return Ok((filename, candidate, suffix > 0));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(RoutineServiceError::Io(error)),
        }
    }
    Err(RoutineServiceError::FileAlreadyExists(
        "failed to allocate a unique routine filename".into(),
    ))
}

fn ensure_routines_directory(directory: &Path) -> Result<(), RoutineServiceError> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(
            RoutineServiceError::PathNotAccessible(directory.display().to_string()),
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(directory)?;
            let parent = directory.parent().ok_or_else(|| {
                RoutineServiceError::PathNotAccessible(directory.display().to_string())
            })?;
            sync_directory(parent)
        }
        Err(error) => Err(RoutineServiceError::Io(error)),
    }
}

/// Write guard of the owner repository for the source phase of one
/// definition change.
async fn source_write_guard(
    repository: &Path,
    owner: &ResolvedRoutineOwner,
) -> Result<crate::git::write_guard::WriteGuard, RoutineServiceError> {
    Ok(crate::git::write_guard::acquire(
        &std::collections::BTreeSet::from([repository.to_path_buf()]),
        &[owner.routines_dir()],
    )
    .await?)
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn atomic_replace_cas(
    path: &Path,
    expected_fingerprint: &str,
    bytes: &[u8],
) -> Result<FileCasOutcome, RoutineServiceError> {
    let parent = path
        .parent()
        .ok_or_else(|| RoutineServiceError::PathNotAccessible(path.display().to_string()))?;
    ensure_routines_directory(parent)?;
    let Some(current_fingerprint) = definition_file_fingerprint(path)? else {
        return Ok(FileCasOutcome::Stale(None));
    };
    if current_fingerprint != expected_fingerprint {
        return Ok(FileCasOutcome::Stale(Some(current_fingerprint)));
    }
    let temp = parent.join(format!(".routine-{}.tmp", ulid::Ulid::new()));
    write_new_file(&temp, bytes)?;
    let current_fingerprint = definition_file_fingerprint(path)?;
    if current_fingerprint.as_deref() != Some(expected_fingerprint) {
        let _ = fs::remove_file(&temp);
        return Ok(FileCasOutcome::Stale(current_fingerprint));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(RoutineServiceError::Io(error));
    }
    sync_directory(parent)?;
    Ok(FileCasOutcome::Applied)
}

fn update_definition_file_cas(
    directory: &Path,
    current_filename: &str,
    target_filename: &str,
    expected_fingerprint: &str,
    bytes: &[u8],
) -> Result<DefinitionUpdateOutcome, RoutineServiceError> {
    ensure_routines_directory(directory)?;
    let current_path = directory.join(current_filename);
    let Some(current_fingerprint) = definition_file_fingerprint(&current_path)? else {
        return Ok(DefinitionUpdateOutcome::Stale(None));
    };
    if current_fingerprint != expected_fingerprint {
        return Ok(DefinitionUpdateOutcome::Stale(Some(current_fingerprint)));
    }
    if current_filename == target_filename {
        return match atomic_replace_cas(&current_path, expected_fingerprint, bytes)? {
            FileCasOutcome::Applied => Ok(DefinitionUpdateOutcome::Applied {
                filename: current_filename.to_string(),
                renamed: false,
            }),
            FileCasOutcome::Stale(current) => Ok(DefinitionUpdateOutcome::Stale(current)),
        };
    }

    if filename::portable_component_key(current_filename)
        == filename::portable_component_key(target_filename)
    {
        return match atomic_replace_cas(&current_path, expected_fingerprint, bytes)? {
            FileCasOutcome::Applied => {
                let intermediate = directory.join(format!(".routine-{}.rename", ulid::Ulid::new()));
                fs::rename(&current_path, &intermediate)?;
                let target_path = directory.join(target_filename);
                if let Err(error) = fs::rename(&intermediate, &target_path) {
                    let _ = fs::rename(&intermediate, &current_path);
                    return Err(RoutineServiceError::Io(error));
                }
                sync_directory(directory)?;
                Ok(DefinitionUpdateOutcome::Applied {
                    filename: target_filename.to_string(),
                    renamed: true,
                })
            }
            FileCasOutcome::Stale(current) => Ok(DefinitionUpdateOutcome::Stale(current)),
        };
    }

    let target_path = directory.join(target_filename);
    if filename::component_conflicts_portably(directory, target_filename, Some(current_filename))? {
        return match atomic_replace_cas(&current_path, expected_fingerprint, bytes)? {
            FileCasOutcome::Applied => Ok(DefinitionUpdateOutcome::Collision {
                filename: current_filename.to_string(),
                target_filename: target_filename.to_string(),
            }),
            FileCasOutcome::Stale(current) => Ok(DefinitionUpdateOutcome::Stale(current)),
        };
    }

    let current_fingerprint = definition_file_fingerprint(&current_path)?;
    if current_fingerprint.as_deref() != Some(expected_fingerprint) {
        return Ok(DefinitionUpdateOutcome::Stale(current_fingerprint));
    }
    match write_new_file(&target_path, bytes) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return match atomic_replace_cas(&current_path, expected_fingerprint, bytes)? {
                FileCasOutcome::Applied => Ok(DefinitionUpdateOutcome::Collision {
                    filename: current_filename.to_string(),
                    target_filename: target_filename.to_string(),
                }),
                FileCasOutcome::Stale(current) => Ok(DefinitionUpdateOutcome::Stale(current)),
            };
        }
        Err(error) => return Err(RoutineServiceError::Io(error)),
    }
    if let Err(error) = fs::remove_file(&current_path) {
        let _ = fs::remove_file(&target_path);
        return Err(RoutineServiceError::Io(error));
    }
    sync_directory(directory)?;
    Ok(DefinitionUpdateOutcome::Applied {
        filename: target_filename.to_string(),
        renamed: true,
    })
}

fn delete_definition_file_cas(
    directory: &Path,
    path: &Path,
    expected_fingerprint: &str,
) -> Result<FileCasOutcome, RoutineServiceError> {
    ensure_routines_directory(directory)?;
    let Some(current_fingerprint) = definition_file_fingerprint(path)? else {
        return Ok(FileCasOutcome::Stale(None));
    };
    if current_fingerprint != expected_fingerprint {
        return Ok(FileCasOutcome::Stale(Some(current_fingerprint)));
    }
    fs::remove_file(path)?;
    sync_directory(directory)?;
    Ok(FileCasOutcome::Applied)
}

fn definition_file_fingerprint(path: &Path) -> Result<Option<String>, RoutineServiceError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(RoutineServiceError::Io(error)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(RoutineServiceError::PathNotAccessible(
            path.display().to_string(),
        ));
    }
    let bytes = fs::read(path)?;
    if bytes.len() as u64 > parser::MAX_ROUTINE_BYTES {
        return Err(RoutineServiceError::PathNotAccessible(format!(
            "routine definition exceeds the 1 MiB limit: {}",
            path.display()
        )));
    }
    Ok(Some(parser::fingerprint(&bytes)))
}

fn sync_directory(path: &Path) -> Result<(), RoutineServiceError> {
    #[cfg(windows)]
    let directory = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };

        // Windows requires backup semantics to open a directory and write access to flush it.
        OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?
    };
    #[cfg(not(windows))]
    let directory = fs::File::open(path)?;
    directory.sync_all()?;
    Ok(())
}

fn publication_fingerprint(snapshot: &RoutineCatalogSnapshot) -> String {
    let mut value = String::new();
    for item in &snapshot.routines {
        for field in [
            item.routine_id.as_deref().unwrap_or_default(),
            item.fingerprint.as_str(),
            item.execution_fingerprint.as_str(),
            item.last_run_at.as_deref().unwrap_or_default(),
            item.next_run_at.as_deref().unwrap_or_default(),
        ] {
            value.push_str(field);
            value.push('\0');
        }
        value.push_str(match item.last_run_origin {
            Some(RoutineRunOrigin::Local) => "local",
            Some(RoutineRunOrigin::Remote) => "remote",
            None => "",
        });
        value.push('\0');
        if let Some(last_run) = &item.last_run {
            value.push_str(&serde_json::to_string(last_run).unwrap_or_default());
        }
        value.push('\0');
        for diagnostic in &item.diagnostics {
            value.push_str(&diagnostic.code);
            value.push('\0');
            value.push_str(&diagnostic.message);
            value.push('\0');
            value.push_str(diagnostic.field.as_deref().unwrap_or_default());
            value.push('\0');
            value.push_str(diagnostic.path.as_deref().unwrap_or_default());
            value.push('\0');
        }
    }
    for diagnostic in &snapshot.diagnostics {
        value.push_str(&diagnostic.code);
        value.push('\0');
        value.push_str(&diagnostic.message);
        value.push('\0');
        value.push_str(diagnostic.path.as_deref().unwrap_or_default());
        value.push('\0');
    }
    parser::fingerprint(value.as_bytes())
}

fn snapshot_with_executor_diagnostics(owner: &ResolvedRoutineOwner) -> RoutineCatalogSnapshot {
    let mut snapshot = parser::discover_owner(owner);
    for item in &mut snapshot.routines {
        if !item
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "routine_executor_invalid")
            && let Some(definition) = item.definition.as_ref()
            && let Some(diagnostic) = executor_availability_diagnostic(owner, definition)
        {
            item.diagnostics.push(diagnostic.path(item.path.clone()));
        }
    }
    snapshot.catalog_fingerprint =
        parser::catalog_fingerprint(&snapshot.routines, &snapshot.diagnostics);
    snapshot
}

fn executor_availability_diagnostic(
    owner: &ResolvedRoutineOwner,
    definition: &RoutineDefinition,
) -> Option<RoutineDiagnostic> {
    let executor = definition.action.executor()?;
    if executor.is_empty() {
        return None;
    }
    let actors =
        crate::agent_actors::resolve_space_catalogs(&owner.project_path, &owner.space_path)
            .actors
            .into_iter()
            .map(|resolved| format!("agent:{}", resolved.actor.id))
            .collect::<HashSet<_>>();
    (!actors.contains(executor)).then(|| {
        RoutineDiagnostic::new(
            "routine_executor_unavailable",
            format!("executor {executor} is not available in the effective Agent Actors catalog"),
        )
        .field("action.executor")
    })
}

fn canonical_space_path(path: &Path) -> Result<PathBuf, RoutineServiceError> {
    fs::canonicalize(path).map_err(|error| {
        RoutineServiceError::General(format!(
            "failed to resolve routine Space {}: {error}",
            path.display()
        ))
    })
}

fn ensure_collection_schema(collection: &Path) -> Result<(), RoutineServiceError> {
    let schema = collection.join("schema.yaml");
    let metadata = fs::symlink_metadata(&schema).map_err(|_| {
        RoutineServiceError::PathNotAccessible(format!(
            "routine collection owner has no direct schema.yaml: {}",
            collection.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(RoutineServiceError::PathNotAccessible(
            schema.display().to_string(),
        ));
    }
    Ok(())
}

fn blocking_task_error(error: impl std::fmt::Display) -> RoutineServiceError {
    RoutineServiceError::General(format!("routine filesystem task failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::routines::model::{
        CollectionEvent, RoutineAction, RoutineActionTarget, RoutineTrigger,
    };
    use crate::routines::model::{
        MissedRuns, RoutineRunLaunch, RoutineTerminalChoice, RoutineTimeBasis,
    };

    #[test]
    fn full_create_candidate_is_preserved_and_automatic_routines_are_disabled() {
        let definition = normalize_create_candidate(RoutineDefinition {
            name: Some("  Weekly review  ".into()),
            description: Some("  Summarizes weekly changes.  ".into()),
            enabled: Some(true),
            trigger: RoutineTrigger::Schedule {
                cron: "30 8 * * 1".into(),
                time_basis: RoutineTimeBasis::Fixed {
                    timezone: "Europe/Paris".into(),
                },
                missed_runs: MissedRuns::RunOnce,
            },
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: "Review the week.".into(),
        })
        .unwrap();
        assert_eq!(definition.enabled, Some(false));
        assert_eq!(definition.name.as_deref(), Some("Weekly review"));
        assert_eq!(
            definition.description.as_deref(),
            Some("Summarizes weekly changes.")
        );
        assert!(matches!(
            definition.trigger,
            RoutineTrigger::Schedule {
                missed_runs: MissedRuns::RunOnce,
                ..
            }
        ));
        assert_eq!(
            definition.action.executor(),
            Some("agent:01arz3ndektsv4rrffq69g5fav")
        );
        assert_eq!(definition.body, "Review the week.");
    }

    #[test]
    fn manual_create_candidate_drops_an_inapplicable_enabled_value() {
        let definition = normalize_create_candidate(RoutineDefinition {
            name: Some("Manual".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: String::new(),
        })
        .unwrap();
        assert_eq!(definition.enabled, None);
    }

    #[test]
    fn full_create_candidate_requires_bounded_identity_before_service_write() {
        let result = normalize_create_candidate(RoutineDefinition {
            name: Some("   ".into()),
            description: None,
            enabled: None,
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: String::new(),
        });
        assert!(result.is_err());
    }

    /// Minimal Space config fixture: `spaces` registers child `(id, folder)`
    /// references of a Project.
    fn write_space_config(path: &Path, name: &str, spaces: &[(&str, &str)]) {
        fs::create_dir_all(path.join(".svode")).unwrap();
        let mut config = serde_json::json!({ "name": name, "description": "", "icon": "folder" });
        if !spaces.is_empty() {
            config["spaces"] = serde_json::Value::Array(
                spaces
                    .iter()
                    .map(|(id, folder)| serde_json::json!({ "id": id, "path": folder }))
                    .collect(),
            );
        }
        fs::write(
            path.join(".svode/config.json"),
            serde_json::to_vec_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    fn project_owner(root: &Path) -> ResolvedRoutineOwner {
        ResolvedRoutineOwner {
            descriptor: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Project,
                space_id: "root".into(),
                owner_path: ".".into(),
            },
            project_path: root.into(),
            space_path: root.into(),
            owner_root: root.into(),
            index_key: IndexKey::Root(root.into()),
        }
    }

    fn collection_owner(root: &Path) -> ResolvedRoutineOwner {
        ResolvedRoutineOwner {
            descriptor: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Collection,
                space_id: "root".into(),
                owner_path: "tasks".into(),
            },
            project_path: root.into(),
            space_path: root.into(),
            owner_root: root.join("tasks"),
            index_key: IndexKey::Root(root.into()),
        }
    }

    fn event_definition(enabled: bool) -> RoutineDefinition {
        RoutineDefinition {
            name: Some("Keep review state".into()),
            description: None,
            enabled: Some(enabled),
            trigger: RoutineTrigger::Event {
                event: CollectionEvent::ItemCreated,
                match_: None,
            },
            action: RoutineAction::UpdateProperties {
                target: RoutineActionTarget::TriggerItem,
                set: BTreeMap::from([("reviewed".into(), serde_json::Value::Bool(true))]),
            },
            body: "Managed by Svode.".into(),
        }
    }

    fn manual_definition(name: &str) -> RoutineDefinition {
        RoutineDefinition {
            name: Some(name.into()),
            description: None,
            enabled: None,
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: String::new(),
        }
    }

    fn mutation_intent(
        validation: RoutineValidationIntent,
        naming: RoutineNamingIntent,
    ) -> RoutineMutationIntent {
        RoutineMutationIntent { validation, naming }
    }

    fn policy_context(
        origin: RoutineMutationOrigin,
        automatic_execution_acknowledged: bool,
    ) -> RoutineMutationPolicyContext {
        RoutineMutationPolicyContext {
            origin,
            automatic_execution_acknowledged,
        }
    }

    #[test]
    fn resolves_project_space_and_collection_owners_without_ambiguity() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        let child = project.join("child");
        let collection = child.join("tasks");
        fs::create_dir_all(&collection).unwrap();
        fs::write(collection.join("schema.yaml"), "name: Tasks\n").unwrap();
        write_space_config(&child, "Child", &[]);
        write_space_config(project, "Project", &[("child-id", "child")]);

        let root = resolve_owner(
            project,
            project,
            "root",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        assert_eq!(root.descriptor.kind, RoutineOwnerKind::Project);

        let space = resolve_owner(
            project,
            &child,
            "child-id",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        assert_eq!(space.descriptor.kind, RoutineOwnerKind::Space);

        let collection = resolve_owner(
            project,
            &child,
            "child-id",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap();
        assert_eq!(collection.descriptor.kind, RoutineOwnerKind::Collection);
        assert_eq!(collection.descriptor.owner_path, "tasks");

        assert!(
            resolve_owner(
                project,
                &child,
                "wrong-child-id",
                "tasks",
                RoutineOwnerInputKind::CollectionDirectory,
            )
            .is_err()
        );
        assert!(
            resolve_owner(
                project,
                &child,
                "child-id",
                "tasks",
                RoutineOwnerInputKind::RegisteredSpace,
            )
            .is_err()
        );
        for unsafe_path in ["/tasks", "../tasks", "tasks/../other"] {
            assert!(
                resolve_owner(
                    project,
                    &child,
                    "child-id",
                    unsafe_path,
                    RoutineOwnerInputKind::CollectionDirectory,
                )
                .is_err(),
                "{unsafe_path}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn collection_owner_rejects_symlink_escape() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("schema.yaml"), "name: Outside\n").unwrap();
        write_space_config(project.path(), "Project", &[]);
        std::os::unix::fs::symlink(outside.path(), project.path().join("linked")).unwrap();

        assert!(
            resolve_owner(
                project.path(),
                project.path(),
                "root",
                "linked",
                RoutineOwnerInputKind::CollectionDirectory,
            )
            .is_err()
        );
    }

    #[test]
    fn publication_fingerprint_tracks_runtime_but_not_authority() {
        let item = super::super::model::RoutineItem {
            routine_id: Some("routine:one".into()),
            portable_id: Some("01arz3ndektsv4rrffq69g5fav".into()),
            filename: "one.md".into(),
            path: ".routines/one.md".into(),
            name: "One".into(),
            name_conflict: None,
            description: None,
            enabled: Some(true),
            trigger_type: Some(super::super::model::RoutineTriggerType::Manual),
            trigger_summary: None,
            action_type: None,
            action_summary: None,
            executor: None,
            last_run_at: Some("2026-08-19T10:00:00Z".into()),
            last_run_origin: Some(RoutineRunOrigin::Local),
            next_run_at: None,
            last_run: None,
            fingerprint: "definition".into(),
            execution_fingerprint: "execution".into(),
            definition: None,
            diagnostics: Vec::new(),
        };
        let snapshot = RoutineCatalogSnapshot {
            owner: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Project,
                space_id: "root".into(),
                owner_path: ".".into(),
            },
            routines: vec![item],
            diagnostics: Vec::new(),
            catalog_fingerprint: String::new(),
            refreshed_at: "2026-08-19T10:00:00Z".into(),
        };
        let initial = publication_fingerprint(&snapshot);
        let mut changed = snapshot.clone();
        changed.routines[0].last_run_origin = Some(RoutineRunOrigin::Remote);
        assert_ne!(publication_fingerprint(&changed), initial);
        changed.routines[0].last_run_origin = Some(RoutineRunOrigin::Local);
        assert_eq!(publication_fingerprint(&changed), initial);
        changed.routines[0].next_run_at = Some("2026-08-20T10:00:00Z".into());
        assert_ne!(publication_fingerprint(&changed), initial);
    }

    #[test]
    fn managed_policy_validates_before_write_and_requires_automatic_acknowledgement() {
        let temp = tempfile::tempdir().unwrap();
        let owner = collection_owner(temp.path());

        let blocked = validate_candidate(
            &owner,
            &event_definition(true),
            mutation_intent(
                RoutineValidationIntent::CompleteDefinition,
                RoutineNamingIntent::MaterializeCanonicalFilename,
            ),
            policy_context(RoutineMutationOrigin::ExternalAgent, false),
        )
        .unwrap_err();
        assert!(matches!(
            *blocked,
            ManagedRoutineMutationResult::Blocked {
                code: RoutineMutationBlockedCode::AutomaticConfirmationRequired,
                ..
            }
        ));
        assert!(!owner.routines_dir().exists());

        assert!(
            validate_candidate(
                &owner,
                &event_definition(true),
                mutation_intent(
                    RoutineValidationIntent::CompleteDefinition,
                    RoutineNamingIntent::MaterializeCanonicalFilename,
                ),
                policy_context(RoutineMutationOrigin::ExternalAgent, true),
            )
            .is_ok()
        );
        assert!(
            validate_candidate(
                &owner,
                &event_definition(false),
                mutation_intent(
                    RoutineValidationIntent::CompleteDefinition,
                    RoutineNamingIntent::MaterializeCanonicalFilename,
                ),
                policy_context(RoutineMutationOrigin::ExternalAgent, false),
            )
            .is_ok()
        );
    }

    #[test]
    fn routine_mcp_cannot_save_enabled_automation() {
        let temp = tempfile::tempdir().unwrap();
        let blocked = validate_candidate(
            &collection_owner(temp.path()),
            &event_definition(true),
            mutation_intent(
                RoutineValidationIntent::CompleteDefinition,
                RoutineNamingIntent::MaterializeCanonicalFilename,
            ),
            policy_context(RoutineMutationOrigin::RoutineAgent, true),
        )
        .unwrap_err();
        assert!(matches!(
            *blocked,
            ManagedRoutineMutationResult::Blocked {
                code: RoutineMutationBlockedCode::RecursionGuard,
                ..
            }
        ));
    }

    #[test]
    fn desktop_inline_update_preserves_the_current_filename() {
        assert_eq!(
            update_target_filename(
                "current-name.md",
                "Another Routine",
                RoutineNamingIntent::PreserveCurrentFilename,
            )
            .0,
            "current-name.md"
        );
        assert_eq!(
            update_target_filename(
                "current-name.md",
                "Another Routine",
                RoutineNamingIntent::MaterializeCanonicalFilename,
            )
            .0,
            "Another Routine.md"
        );
    }

    #[test]
    fn serialized_create_and_update_rechecks_allow_only_one_equivalent_name() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        let first_id = "01arz3ndektsv4rrffq69g5fav";
        let second_id = "01arz3ndektsv4rrffq69g5faw";

        let empty = parser::discover_owner(&owner);
        assert!(routine_name_conflict(&empty, "Quarterly Review", None).is_none());
        let first_definition = manual_definition("Quarterly Review");
        let first = parser::serialize_definition(&first_definition, first_id).unwrap();
        create_definition_file(&owner, "Quarterly Review", first.as_bytes()).unwrap();

        let after_first = parser::discover_owner(&owner);
        let create_conflict =
            routine_name_conflict(&after_first, "  ＱＵＡＲＴＥＲＬＹ\u{2003}review ", None)
                .expect("second serialized create must observe the winner");
        assert_eq!(create_conflict.conflicts.len(), 1);
        assert_eq!(fs::read_dir(owner.routines_dir()).unwrap().count(), 1);
        assert!(
            routine_name_conflict(
                &parser::discover_owner(&collection_owner(temp.path())),
                "Quarterly Review",
                None,
            )
            .is_none(),
            "the same display name remains available in another exact owner"
        );

        let second_definition = manual_definition("Other");
        let second = parser::serialize_definition(&second_definition, second_id).unwrap();
        create_definition_file(&owner, "Other", second.as_bytes()).unwrap();
        let before_updates = parser::discover_owner(&owner);
        let first_item = before_updates
            .routines
            .iter()
            .find(|item| item.name == "Quarterly Review")
            .unwrap();
        let second_item = before_updates
            .routines
            .iter()
            .find(|item| item.name == "Other")
            .unwrap();
        let second_routine_id = second_item.routine_id.clone().unwrap();

        let shared_definition = manual_definition("Shared");
        let shared = parser::serialize_definition(&shared_definition, first_id).unwrap();
        assert!(matches!(
            update_definition_file_cas(
                &owner.routines_dir(),
                &first_item.filename,
                "shared.md",
                &first_item.fingerprint,
                shared.as_bytes(),
            )
            .unwrap(),
            DefinitionUpdateOutcome::Applied { .. }
        ));
        let after_winner = parser::discover_owner(&owner);
        let update_conflict =
            routine_name_conflict(&after_winner, "SHARED", Some(second_routine_id.as_str()))
                .expect("second serialized update must observe the winner");
        assert_eq!(update_conflict.conflicts[0].name, "Shared");
        assert_eq!(
            parser::discover_owner(&owner)
                .routines
                .iter()
                .find(|item| item.routine_id.as_deref() == Some(&second_routine_id))
                .unwrap()
                .name,
            "Other"
        );
    }

    #[test]
    fn explicit_name_intent_checks_conflicts_but_unrelated_inline_save_does_not() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        let content = parser::serialize_definition(
            &manual_definition("Existing duplicate"),
            "01arz3ndektsv4rrffq69g5fav",
        )
        .unwrap();
        create_definition_file(&owner, "Existing duplicate", content.as_bytes()).unwrap();
        let item = parser::discover_owner(&owner).routines.remove(0);

        assert!(update_requires_name_check(
            &item,
            "Existing duplicate",
            RoutineNamingIntent::MaterializeCanonicalFilename,
        ));
        assert!(!update_requires_name_check(
            &item,
            "  EXISTING\u{2003}DUPLICATE ",
            RoutineNamingIntent::PreserveCurrentFilename,
        ));
        assert!(update_requires_name_check(
            &item,
            "Different",
            RoutineNamingIntent::PreserveCurrentFilename,
        ));
    }

    #[test]
    fn strict_candidate_rejects_invalid_source_while_intermediate_edit_preserves_diagnostics() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        let definition = event_definition(false);
        let blocked = validate_candidate(
            &owner,
            &definition,
            mutation_intent(
                RoutineValidationIntent::CompleteDefinition,
                RoutineNamingIntent::MaterializeCanonicalFilename,
            ),
            policy_context(RoutineMutationOrigin::ExternalAgent, false),
        )
        .unwrap_err();
        assert!(matches!(
            *blocked,
            ManagedRoutineMutationResult::Blocked {
                code: RoutineMutationBlockedCode::Invalid,
                diagnostics,
                ..
            } if diagnostics.iter().any(|diagnostic| diagnostic.code == "routine_event_owner_invalid")
        ));
        assert!(!owner.routines_dir().exists());

        assert!(
            validate_candidate(
                &owner,
                &definition,
                mutation_intent(
                    RoutineValidationIntent::IntermediateEdit,
                    RoutineNamingIntent::PreserveCurrentFilename,
                ),
                policy_context(RoutineMutationOrigin::User, true),
            )
            .is_ok()
        );
        let content =
            parser::serialize_definition(&definition, "01arz3ndektsv4rrffq69g5fav").unwrap();
        create_definition_file(&owner, "Keep invalid draft", content.as_bytes()).unwrap();
        let draft = parser::discover_owner(&owner).routines.remove(0);
        assert!(
            draft
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "routine_event_owner_invalid")
        );
    }

    #[test]
    fn definition_file_crud_is_owner_local_stable_and_conflict_safe() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        assert!(!owner.routines_dir().exists());
        let mut definition = RoutineDefinition {
            name: Some("Initial title".into()),
            description: None,
            enabled: None,
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: String::new(),
        };
        let portable_id = "01arz3ndektsv4rrffq69g5fav";
        let content = parser::serialize_definition(&definition, portable_id).unwrap();
        let filename = create_definition_file(&owner, "Initial title", content.as_bytes())
            .unwrap()
            .0;
        assert_eq!(filename, "Initial title.md");
        assert!(!owner.routines_dir().join("schema.yaml").exists());
        let first = parser::discover_owner(&owner);
        let first_item = first
            .routines
            .iter()
            .find(|item| item.filename == filename)
            .unwrap();
        let routine_id = first_item.routine_id.clone();
        let fingerprint = first_item.fingerprint.clone();

        definition.name = Some("Changed title".into());
        let content = parser::serialize_definition(&definition, portable_id).unwrap();
        assert_eq!(
            atomic_replace_cas(
                &owner.routines_dir().join(&filename),
                &fingerprint,
                content.as_bytes(),
            )
            .unwrap(),
            FileCasOutcome::Applied
        );
        let second = parser::discover_owner(&owner);
        let second_item = second
            .routines
            .iter()
            .find(|item| item.filename == filename)
            .unwrap();
        assert_eq!(second_item.routine_id, routine_id);
        assert_ne!(second_item.fingerprint, fingerprint);
        assert_eq!(second_item.name, "Changed title");

        assert_eq!(
            atomic_replace_cas(
                &owner.routines_dir().join(&filename),
                &fingerprint,
                b"must not replace the current definition",
            )
            .unwrap(),
            FileCasOutcome::Stale(Some(second_item.fingerprint.clone()))
        );
        assert_eq!(
            fs::read_to_string(owner.routines_dir().join(&filename)).unwrap(),
            content
        );
        assert!(fs::read_dir(owner.routines_dir()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".routine-")
        }));

        definition.name = Some("Renamed title".into());
        let content = parser::serialize_definition(&definition, portable_id).unwrap();
        let directory = owner.routines_dir();
        let renamed_filename = "Renamed title.md";
        assert_eq!(
            update_definition_file_cas(
                &directory,
                &filename,
                renamed_filename,
                &second_item.fingerprint,
                content.as_bytes(),
            )
            .unwrap(),
            DefinitionUpdateOutcome::Applied {
                filename: renamed_filename.into(),
                renamed: true,
            }
        );
        assert!(!directory.join(filename).exists());
        let renamed_path = directory.join(renamed_filename);
        let renamed = parser::discover_owner(&owner);
        assert_eq!(renamed.routines.len(), 1);
        let renamed_item = &renamed.routines[0];
        assert_eq!(renamed_item.routine_id, routine_id);
        assert_eq!(
            delete_definition_file_cas(&directory, &renamed_path, &second_item.fingerprint)
                .unwrap(),
            FileCasOutcome::Stale(Some(renamed_item.fingerprint.clone()))
        );
        assert_eq!(fs::read_to_string(&renamed_path).unwrap(), content);

        assert_eq!(
            delete_definition_file_cas(&directory, &renamed_path, &renamed_item.fingerprint)
                .unwrap(),
            FileCasOutcome::Applied
        );
        assert!(!renamed_path.exists());
        assert!(parser::discover_owner(&owner).routines.is_empty());
        assert_eq!(
            delete_definition_file_cas(&directory, &renamed_path, &renamed_item.fingerprint)
                .unwrap(),
            FileCasOutcome::Stale(None)
        );
    }

    #[test]
    fn managed_filename_allocation_rename_and_collision_are_deterministic() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        let first_id = "01arz3ndektsv4rrffq69g5fav";
        let second_id = "01arz3ndektsv4rrffq69g5faw";
        let mut definition = RoutineDefinition {
            name: Some("Same name".into()),
            description: None,
            enabled: None,
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: String::new(),
        };
        let first = parser::serialize_definition(&definition, first_id).unwrap();
        definition.name = Some("Same-name".into());
        let second = parser::serialize_definition(&definition, second_id).unwrap();
        assert_eq!(
            create_definition_file(&owner, "Same name", first.as_bytes())
                .unwrap()
                .0,
            "Same name.md"
        );
        assert_eq!(
            create_definition_file(&owner, "Same name", second.as_bytes())
                .unwrap()
                .0,
            "Same name-1.md"
        );

        let before = parser::discover_owner(&owner);
        let item = before
            .routines
            .iter()
            .find(|item| item.filename == "Same name.md")
            .unwrap();
        let stable_id = item.routine_id.clone();
        definition.name = Some("Renamed".into());
        let renamed = parser::serialize_definition(&definition, first_id).unwrap();
        let outcome = update_definition_file_cas(
            &owner.routines_dir(),
            "Same name.md",
            "Renamed.md",
            &item.fingerprint,
            renamed.as_bytes(),
        )
        .unwrap();
        assert!(matches!(
            outcome,
            DefinitionUpdateOutcome::Applied {
                filename,
                renamed: true,
            } if filename == "Renamed.md"
        ));
        let renamed_snapshot = parser::discover_owner(&owner);
        let renamed_item = renamed_snapshot
            .routines
            .iter()
            .find(|item| item.filename == "Renamed.md")
            .unwrap();
        assert_eq!(renamed_item.routine_id, stable_id);

        definition.name = Some("Same name".into());
        let collision_content = parser::serialize_definition(&definition, first_id).unwrap();
        let collision = update_definition_file_cas(
            &owner.routines_dir(),
            "Renamed.md",
            "Same name-1.md",
            &renamed_item.fingerprint,
            collision_content.as_bytes(),
        )
        .unwrap();
        assert!(matches!(
            collision,
            DefinitionUpdateOutcome::Collision {
                filename,
                target_filename,
            } if filename == "Renamed.md" && target_filename == "Same name-1.md"
        ));
        assert!(owner.routines_dir().join("Renamed.md").is_file());
        assert!(owner.routines_dir().join("Same name-1.md").is_file());
        let after_collision = parser::discover_owner(&owner);
        assert_eq!(after_collision.routines.len(), 2);
        assert_eq!(
            after_collision
                .routines
                .iter()
                .find(|item| item.filename == "Renamed.md")
                .unwrap()
                .routine_id,
            stable_id
        );
    }

    #[test]
    fn invalid_source_can_be_repaired_with_its_current_fingerprint() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        fs::create_dir_all(owner.routines_dir()).unwrap();
        let path = owner.routines_dir().join("repair.md");
        fs::write(&path, "---\ntrigger: [\n---\nBroken\n").unwrap();
        let invalid = parser::discover_owner(&owner).routines.remove(0);
        assert!(invalid.definition.is_none());
        let routine_id = invalid.routine_id;

        let definition = RoutineDefinition {
            name: Some("Repaired".into()),
            description: None,
            enabled: None,
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "agent:01arz3ndektsv4rrffq69g5fav".into(),
            },
            body: "Valid replacement.".into(),
        };
        let content =
            parser::serialize_definition(&definition, "01arz3ndektsv4rrffq69g5fav").unwrap();
        assert_eq!(
            atomic_replace_cas(&path, &invalid.fingerprint, content.as_bytes()).unwrap(),
            FileCasOutcome::Applied
        );

        let repaired = parser::discover_owner(&owner).routines.remove(0);
        assert!(routine_id.is_none());
        assert!(repaired.routine_id.is_some());
        assert_eq!(repaired.name, "Repaired");
        assert!(repaired.definition.is_some());
        assert!(repaired.diagnostics.is_empty());
    }

    #[test]
    fn routine_filename_projection_preserves_safe_unicode_and_punctuation() {
        assert_eq!(filename::project("  Привет, мир!  ").stem, "Привет, мир!");
        assert_eq!(filename::project("Ёжик и щука").stem, "Ёжик и щука");
        assert_eq!(filename::project("日本語").stem, "日本語");
        assert_eq!(
            filename::project("Quarterly Review!").stem,
            "Quarterly Review!"
        );

        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        let (created, projection, suffixed) =
            create_definition_file(&owner, "日本語 Routine 🚀", b"managed").unwrap();
        assert_eq!(created, "日本語 Routine 🚀.md");
        assert!(projection.reasons.is_empty());
        assert!(!suffixed);
    }

    #[tokio::test]
    async fn post_write_projection_failure_keeps_source_snapshot_and_warning() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        fs::create_dir_all(owner.routines_dir()).unwrap();
        fs::write(
            owner.routines_dir().join("kept.md"),
            "---\ntrigger:\n  type: manual\naction:\n  type: run_agent\n  executor: agent:01arz3ndektsv4rrffq69g5fav\n---\nKept\n",
        )
        .unwrap();
        // The store registry transparently reopens a closed pool, so an unavailable
        // cache is simulated by making the database path itself unopenable.
        fs::create_dir_all(temp.path().join(".svode/routines.db")).unwrap();
        let routine_stores = RoutineStoreState::new();
        let index_state = IndexRuntimeState::default();

        let (snapshot, warnings) = projection_after_write(
            &routine_stores,
            &index_state,
            &RoutineLiveEvidence::default(),
            &owner,
            ".routines/kept.md",
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(snapshot.routines.len(), 1);
        assert!(warnings.iter().any(|diagnostic| {
            matches!(
                diagnostic.code.as_str(),
                "routine_cache_unavailable" | "routine_run_cache_unavailable"
            )
        }));
        assert!(owner.routines_dir().join("kept.md").is_file());
    }

    #[tokio::test]
    async fn definition_only_projection_does_not_open_or_change_execution_storage() {
        let temp = tempfile::tempdir().unwrap();
        let owner = project_owner(temp.path());
        fs::create_dir_all(owner.routines_dir()).unwrap();
        fs::write(
            owner.routines_dir().join("kept.md"),
            "---\ntrigger:\n  type: manual\naction:\n  type: run_agent\n  executor: agent:01arz3ndektsv4rrffq69g5fav\n---\nKept\n",
        ).unwrap();
        let store = temp.path().join(".svode/routines.db");
        let routine_stores = RoutineStoreState::new();
        let index_state = IndexRuntimeState::default();
        let (snapshot, warnings) = projection_after_write(
            &routine_stores,
            &index_state,
            &RoutineLiveEvidence::default(),
            &owner,
            ".routines/kept.md",
            true,
            None,
        )
        .await
        .unwrap();
        assert_eq!(snapshot.routines.len(), 1);
        assert!(snapshot.routines[0].next_run_at.is_none());
        assert!(snapshot.routines[0].last_run.is_none());
        assert!(warnings.is_empty());
        assert!(!store.exists());
    }

    #[tokio::test]
    async fn shared_read_keeps_valid_and_malformed_items_and_exact_owner_authority() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        let collection = project.join("tasks");
        let routines = collection.join(".routines");
        fs::create_dir_all(&routines).unwrap();
        fs::write(collection.join("schema.yaml"), "name: Tasks\n").unwrap();
        fs::write(
            routines.join("valid.md"),
            "---\nid: 01arz3ndektsv4rrffq69g5fav\nname: Valid\ntrigger:\n  type: event\n  event: collection.entry_created\naction:\n  type: update_properties\n  target: trigger.entry\n  set:\n    reviewed: true\n---\nBody\n",
        )
        .unwrap();
        fs::write(routines.join("invalid.md"), "---\ntrigger: [\n---\n").unwrap();
        write_space_config(project, "Project", &[]);
        let owner = resolve_owner(
            project,
            project,
            "root",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap();
        let routine_stores = RoutineStoreState::new();
        let index_state = IndexRuntimeState::default();
        let live_evidence = RoutineLiveEvidence::default();

        let snapshot = read_catalog(&routine_stores, &index_state, &live_evidence, &owner)
            .await
            .unwrap();

        assert_eq!(snapshot.routines.len(), 2);
        let valid = snapshot
            .routines
            .iter()
            .find(|item| item.filename == "valid.md")
            .unwrap();
        assert!(valid.definition.is_some());
        assert!(valid.diagnostics.is_empty());
        let invalid = snapshot
            .routines
            .iter()
            .find(|item| item.filename == "invalid.md")
            .unwrap();
        assert!(invalid.definition.is_none());
        assert_eq!(invalid.diagnostics[0].code, "routine_frontmatter_invalid");

        assert!(
            !read_automatic_authority(&routine_stores, &index_state, &owner)
                .await
                .unwrap()
        );
        authority::set_key(&owner.space_path, &owner.identity(), true).unwrap();
        assert!(
            read_automatic_authority(&routine_stores, &index_state, &owner)
                .await
                .unwrap()
        );
    }

    async fn record_launch(
        routine_stores: &RoutineStoreState,
        index_state: &IndexRuntimeState,
        owner: &ResolvedRoutineOwner,
        launch_id: &str,
        created_at: &str,
        launch: &RoutineRunLaunch,
    ) -> String {
        let snapshot = discover_owner(owner).await.unwrap();
        let routine = &snapshot.routines[0];
        let routine_id = routine.routine_id.clone().unwrap();
        let pool = open_owner_store(routine_stores, index_state, &owner.index_key)
            .await
            .unwrap();
        operational::create_run(
            &pool,
            operational::NewRoutineRun {
                routine_run_id: &format!("run-{launch_id}"),
                routine_id: &routine_id,
                owner_path: &owner.descriptor.owner_path,
                trigger_type: "manual",
                definition_fingerprint: &routine.execution_fingerprint,
                definition_json: &serde_json::to_string(routine.definition.as_ref().unwrap())
                    .unwrap(),
                launch_id,
                source: "codex",
                source_session_id: None,
                agent_session_id: &format!("codex:launch:{launch_id}"),
                created_at,
                launch,
            },
        )
        .await
        .unwrap();
        routine_id
    }

    fn write_manual_routine(dir: &Path, filename: &str, id: &str, name: &str) {
        fs::create_dir_all(dir.join(".routines")).unwrap();
        fs::write(
            dir.join(".routines").join(filename),
            format!(
                "---\nid: {id}\nname: {name}\ntrigger:\n  type: manual\naction:\n  type: run_agent\n  executor: agent:01arz3ndektsv4rrffq69g5fav\n---\nReview\n"
            ),
        )
        .unwrap();
    }

    /// Stage 10 `09`, Routines of every project: the owners of a project no
    /// window has open come from its config and operational stores.
    #[tokio::test]
    async fn project_owners_are_found_without_an_index_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let project = &fs::canonicalize(temp.path()).unwrap();
        let design = project.join("design");
        write_space_config(
            project,
            "Project",
            &[("design", "design"), ("gone", "gone")],
        );
        write_space_config(&design, "Design", &[]);
        fs::create_dir_all(project.join("tasks")).unwrap();
        fs::write(
            project.join("tasks/schema.yaml"),
            "columns: []\nviews: []\n",
        )
        .unwrap();
        let routine_stores = RoutineStoreState::new();
        let root_store = routine_stores
            .get_or_create(&IndexKey::Root(project.clone()), project)
            .await
            .unwrap();
        for owner in ["tasks", "removed"] {
            sqlx::query("INSERT INTO routine_owner_roots VALUES (?)")
                .bind(owner)
                .execute(&root_store)
                .await
                .unwrap();
        }

        let discovered = discover_project_owners(&routine_stores, project)
            .await
            .unwrap();
        assert!(discovered.excluded_spaces.is_empty());
        let owners = owner_keys(&discovered.owners);

        assert_eq!(
            owners,
            [
                (RoutineOwnerKind::Project, "root".into(), ".".into()),
                (RoutineOwnerKind::Collection, "root".into(), "tasks".into()),
                (RoutineOwnerKind::Space, "design".into(), ".".into()),
            ]
        );
    }

    fn owner_keys(owners: &[ResolvedRoutineOwner]) -> Vec<(RoutineOwnerKind, String, String)> {
        owners
            .iter()
            .map(|owner| {
                (
                    owner.descriptor.kind,
                    owner.descriptor.space_id.clone(),
                    owner.descriptor.owner_path.clone(),
                )
            })
            .collect()
    }

    /// DF-279 R1, R2: a child Space whose config cannot be read is left out
    /// with its Collections, named with its DF-235 reason, and the root and
    /// the other Spaces with their Collections stay; once its config reads
    /// again it is back.
    #[tokio::test]
    async fn an_unreadable_space_config_leaves_out_only_that_space() {
        let temp = tempfile::tempdir().unwrap();
        let project = &fs::canonicalize(temp.path()).unwrap();
        let broken = project.join("broken");
        let design = project.join("design");
        write_space_config(
            project,
            "Project",
            &[("broken", "broken"), ("design", "design")],
        );
        write_space_config(&broken, "Broken", &[]);
        write_space_config(&design, "Design", &[]);
        let routine_stores = RoutineStoreState::new();
        for (key, dir) in [
            (IndexKey::Root(project.clone()), project.clone()),
            (
                IndexKey::Space {
                    project: project.clone(),
                    space_id: "broken".into(),
                },
                broken.clone(),
            ),
            (
                IndexKey::Space {
                    project: project.clone(),
                    space_id: "design".into(),
                },
                design.clone(),
            ),
        ] {
            fs::create_dir_all(dir.join("tasks")).unwrap();
            fs::write(dir.join("tasks/schema.yaml"), "columns: []\nviews: []\n").unwrap();
            let store = routine_stores.get_or_create(&key, &dir).await.unwrap();
            sqlx::query("INSERT INTO routine_owner_roots VALUES ('tasks')")
                .execute(&store)
                .await
                .unwrap();
        }
        let readable = [
            (RoutineOwnerKind::Project, "root".into(), ".".into()),
            (RoutineOwnerKind::Collection, "root".into(), "tasks".into()),
            (RoutineOwnerKind::Space, "broken".into(), ".".into()),
            (
                RoutineOwnerKind::Collection,
                "broken".into(),
                "tasks".into(),
            ),
            (RoutineOwnerKind::Space, "design".into(), ".".into()),
            (
                RoutineOwnerKind::Collection,
                "design".into(),
                "tasks".into(),
            ),
        ];
        let discovered = discover_project_owners(&routine_stores, project)
            .await
            .unwrap();
        assert_eq!(owner_keys(&discovered.owners), readable);
        assert!(discovered.excluded_spaces.is_empty());

        let cases = [
            (
                r#"{"description":"","icon":"folder"}"#,
                Unreadable::Field {
                    field: "name".into(),
                },
            ),
            (
                "<<<<<<< ours\n{\"name\":\"A\"}\n=======\n{\"name\":\"B\"}\n>>>>>>> theirs\n",
                Unreadable::Conflict,
            ),
            ("not json", Unreadable::NotJson),
            (
                r#"{"name":"Broken","icon":5}"#,
                Unreadable::Field {
                    field: "icon".into(),
                },
            ),
        ];
        for (config, reason) in cases {
            fs::write(broken.join(".svode/config.json"), config).unwrap();

            let discovered = discover_project_owners(&routine_stores, project)
                .await
                .unwrap();

            assert_eq!(
                owner_keys(&discovered.owners),
                [
                    readable[0].clone(),
                    readable[1].clone(),
                    readable[4].clone(),
                    readable[5].clone(),
                ],
                "{config}"
            );
            assert_eq!(
                discovered.excluded_spaces,
                [ExcludedRoutineSpace {
                    space_id: "broken".into(),
                    reason: ExcludedSpaceReason::Config(reason),
                }]
            );
        }

        write_space_config(&broken, "Broken", &[]);
        let discovered = discover_project_owners(&routine_stores, project)
            .await
            .unwrap();
        assert_eq!(owner_keys(&discovered.owners), readable);
        assert!(discovered.excluded_spaces.is_empty());
    }

    /// DF-279 R1: a project whose config cannot be read has no owners and
    /// refuses with its DF-235 reason.
    #[tokio::test]
    async fn an_unreadable_project_config_refuses_with_its_reason() {
        let temp = tempfile::tempdir().unwrap();
        let project = &fs::canonicalize(temp.path()).unwrap();
        let design = project.join("design");
        write_space_config(&design, "Design", &[]);
        fs::create_dir_all(project.join(".svode")).unwrap();
        fs::write(
            project.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"design","path":"design"}],"icon":{"a":1}}"#,
        )
        .unwrap();
        let routine_stores = RoutineStoreState::new();

        let error = discover_project_owners(&routine_stores, project)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            RoutineServiceError::SpaceConfig(SpaceConfigError::Unreadable(Unreadable::Field { ref field }))
                if field == "icon"
        ));
    }

    /// DF-279 R4: resolving the owner of a Space or project whose config
    /// cannot be read refuses with the DF-235 reason, without a path.
    #[test]
    fn an_owner_with_an_unreadable_config_refuses_with_its_reason() {
        let temp = tempfile::tempdir().unwrap();
        let project = &fs::canonicalize(temp.path()).unwrap();
        let child = project.join("child");
        write_space_config(project, "Project", &[("child-id", "child")]);
        fs::create_dir_all(child.join(".svode")).unwrap();
        fs::write(child.join(".svode/config.json"), r#"{"description":""}"#).unwrap();

        let error = resolve_owner(
            project,
            &child,
            "child-id",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            RoutineServiceError::SpaceConfig(SpaceConfigError::Unreadable(_))
        ));
        let message = error.to_string();
        assert_eq!(
            message,
            ".svode/config.json cannot be read: Svode cannot read the field `name`"
        );
        assert!(!message.contains(&*project.to_string_lossy()));

        fs::write(child.join(".svode/config.json"), "not json").unwrap();
        let error = resolve_owner(
            project,
            &child,
            "child-id",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            ".svode/config.json cannot be read: it is not JSON"
        );

        write_space_config(&child, "Child", &[]);
        fs::write(
            project.join(".svode/config.json"),
            "<<<<<<< ours\n>>>>>>> theirs\n",
        )
        .unwrap();
        let error = resolve_owner(
            project,
            project,
            "root",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            ".svode/config.json cannot be read: it is in a conflict after sync"
        );

        // A missing config keeps its own refusal.
        write_space_config(project, "Project", &[("child-id", "child")]);
        fs::remove_file(child.join(".svode/config.json")).unwrap();
        assert!(matches!(
            resolve_owner(
                project,
                &child,
                "child-id",
                ".",
                RoutineOwnerInputKind::RegisteredSpace,
            ),
            Err(RoutineServiceError::FileNotFound(_))
        ));
    }

    #[tokio::test]
    async fn an_unavailable_project_has_no_owners() {
        let temp = tempfile::tempdir().unwrap();
        let routine_stores = RoutineStoreState::new();

        assert!(
            discover_project_owners(&routine_stores, &temp.path().join("missing"))
                .await
                .is_err()
        );
        assert!(!temp.path().join("missing").exists());
    }

    #[tokio::test]
    async fn launches_resolve_to_their_routine_across_spaces_by_launch_identity() {
        let temp = tempfile::tempdir().unwrap();
        let project = &fs::canonicalize(temp.path()).unwrap();
        let design = project.join("design");
        write_space_config(project, "Project", &[("design", "design")]);
        write_space_config(&design, "Design", &[]);
        write_manual_routine(project, "review.md", "01arz3ndektsv4rrffq69g5fav", "Review");
        write_manual_routine(&design, "sync.md", "01arz3ndektsv4rrffq69g5fbw", "Sync");
        let index_state = IndexRuntimeState::default();
        index_state
            .upsert_space(
                project,
                "design",
                "design",
                crate::index::resolver::SpaceStatus::Ready,
                None,
            )
            .await;
        let routine_stores = RoutineStoreState::new();
        let root_owner = resolve_owner(
            project,
            project,
            "root",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        let design_owner = resolve_owner(
            project,
            &design,
            "design",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        let review_id = record_launch(
            &routine_stores,
            &index_state,
            &root_owner,
            "launch-root",
            "2026-09-29T10:00:00Z",
            &RoutineRunLaunch::Terminal {
                reason: Some(RoutineTerminalChoice::BindingNotAcp),
                detail: Some("codex has no ACP effort none".into()),
            },
        )
        .await;
        let sync_id = record_launch(
            &routine_stores,
            &index_state,
            &design_owner,
            "launch-design",
            "2026-09-29T10:01:00Z",
            &RoutineRunLaunch::Acp,
        )
        .await;
        let launch_ids = ["launch-root".to_string(), "launch-manual".to_string()];
        // An ACP launch writes no launch marker: its session is found by the
        // catalog id the run recorded.
        let session_ids = [
            "codex:launch:launch-design".to_string(),
            "codex:launch:launch-root".to_string(),
            "codex:manual".to_string(),
        ];

        let mut links = resolve_launches(
            &routine_stores,
            &index_state,
            project,
            &launch_ids,
            &session_ids,
        )
        .await
        .unwrap();
        links.sort_by(|left, right| left.launch_id.cmp(&right.launch_id));
        assert_eq!(
            links,
            vec![
                RoutineLaunchLink {
                    launch_id: "launch-design".into(),
                    agent_session_id: "codex:launch:launch-design".into(),
                    launch: RoutineRunLaunch::Acp,
                    routine_id: sync_id,
                    owner_kind: RoutineOwnerKind::Space,
                    space_id: Some("design".into()),
                    owner_path: ".".into(),
                    name: "Sync".into(),
                    definition_present: true,
                },
                RoutineLaunchLink {
                    launch_id: "launch-root".into(),
                    agent_session_id: "codex:launch:launch-root".into(),
                    launch: RoutineRunLaunch::Terminal {
                        reason: Some(RoutineTerminalChoice::BindingNotAcp),
                        detail: Some("codex has no ACP effort none".into()),
                    },
                    routine_id: review_id.clone(),
                    owner_kind: RoutineOwnerKind::Project,
                    space_id: None,
                    owner_path: ".".into(),
                    name: "Review".into(),
                    definition_present: true,
                },
            ]
        );
        assert!(
            resolve_launches(&routine_stores, &index_state, project, &[], &[])
                .await
                .unwrap()
                .is_empty()
        );

        // A renamed definition shows its current name.
        write_manual_routine(
            project,
            "review.md",
            "01arz3ndektsv4rrffq69g5fav",
            "Weekly review",
        );
        let renamed = resolve_launches(
            &routine_stores,
            &index_state,
            project,
            &["launch-root".to_string()],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(renamed[0].name, "Weekly review");
        assert!(renamed[0].definition_present);

        // A deleted definition keeps the name of its newest launch.
        record_launch(
            &routine_stores,
            &index_state,
            &root_owner,
            "launch-root-later",
            "2026-09-29T11:00:00Z",
            &RoutineRunLaunch::Terminal {
                reason: None,
                detail: None,
            },
        )
        .await;
        fs::remove_file(project.join(".routines/review.md")).unwrap();
        let deleted = resolve_launches(
            &routine_stores,
            &index_state,
            project,
            &["launch-root".to_string()],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(deleted[0].routine_id, review_id);
        assert_eq!(deleted[0].name, "Weekly review");
        assert!(!deleted[0].definition_present);
    }

    #[tokio::test]
    async fn shared_read_projects_explicit_live_evidence_and_newer_remote_claims() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        fs::create_dir_all(project.join(".routines")).unwrap();
        fs::write(
            project.join(".routines/review.md"),
            "---\nid: 01arz3ndektsv4rrffq69g5fav\nname: Review\ntrigger:\n  type: manual\naction:\n  type: run_agent\n  executor: agent:01arz3ndektsv4rrffq69g5fav\n---\nReview\n",
        )
        .unwrap();
        write_space_config(project, "Project", &[]);
        let owner = resolve_owner(
            project,
            project,
            "root",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        let routine_stores = RoutineStoreState::new();
        let index_state = IndexRuntimeState::default();
        let initial = read_catalog(
            &routine_stores,
            &index_state,
            &RoutineLiveEvidence::default(),
            &owner,
        )
        .await
        .unwrap();
        let routine = &initial.routines[0];
        let routine_id = routine.routine_id.as_deref().unwrap();
        let definition = routine.definition.as_ref().unwrap();
        let pool = open_owner_store(&routine_stores, &index_state, &owner.index_key)
            .await
            .unwrap();
        let definition_json = serde_json::to_string(definition).unwrap();
        operational::create_run(
            &pool,
            operational::NewRoutineRun {
                routine_run_id: "run-local",
                routine_id,
                owner_path: ".",
                trigger_type: "manual",
                definition_fingerprint: &routine.execution_fingerprint,
                definition_json: &definition_json,
                launch_id: "launch-local",
                source: "codex",
                source_session_id: Some("source-local"),
                agent_session_id: "codex:source-local",
                created_at: "2026-09-19T10:00:00Z",
                launch: &RoutineRunLaunch::Acp,
            },
        )
        .await
        .unwrap();

        let local = read_catalog(
            &routine_stores,
            &index_state,
            &RoutineLiveEvidence::new(HashSet::from(["run-local".to_string()])),
            &owner,
        )
        .await
        .unwrap();
        assert_eq!(
            local.routines[0].last_run_origin,
            Some(RoutineRunOrigin::Local)
        );
        assert!(!local.routines[0].last_run.as_ref().unwrap().active);
        assert!(
            local.routines[0]
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "routine_executor_unavailable")
        );

        operational::record_remote_claim(
            &pool,
            ".",
            routine_id,
            "slot-remote",
            &routine.execution_fingerprint,
            "device-two",
            "2026-09-19T10:01:00Z",
        )
        .await
        .unwrap();
        let remote = read_catalog(
            &routine_stores,
            &index_state,
            &RoutineLiveEvidence::new(HashSet::from(["run-local".to_string()])),
            &owner,
        )
        .await
        .unwrap();
        assert_eq!(
            remote.routines[0].last_run_origin,
            Some(RoutineRunOrigin::Remote)
        );
        assert_eq!(
            remote.routines[0].last_run_at.as_deref(),
            Some("2026-09-19T10:01:00Z")
        );
        assert!(remote.routines[0].last_run.is_none());
        assert_ne!(remote.catalog_fingerprint, local.catalog_fingerprint);
    }

    /// Host fixture: a fixed Git target repository and a recorded repository
    /// authorization. `moved_repository` simulates an owner whose target
    /// repository changes between planning and the locked mutation.
    struct TestHost {
        repository: PathBuf,
        moved_repository: Option<PathBuf>,
        authorize: Result<(), &'static str>,
        calls: std::sync::Mutex<Vec<PathBuf>>,
        resolutions: std::sync::Mutex<usize>,
    }

    impl TestHost {
        fn new(repository: &Path) -> Self {
            Self {
                repository: repository.to_path_buf(),
                moved_repository: None,
                authorize: Ok(()),
                calls: std::sync::Mutex::new(Vec::new()),
                resolutions: std::sync::Mutex::new(0),
            }
        }

        fn authorized(&self) -> Vec<PathBuf> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RoutineRepositoryTarget for TestHost {
        type Error = RoutineServiceError;

        async fn mutation_repository(
            &self,
            _owner: &ResolvedRoutineOwner,
        ) -> Result<PathBuf, RoutineServiceError> {
            let mut resolutions = self.resolutions.lock().unwrap();
            *resolutions += 1;
            Ok(match (&self.moved_repository, *resolutions) {
                (Some(moved), 2..) => moved.clone(),
                _ => self.repository.clone(),
            })
        }
    }

    impl RoutineMutationHost for TestHost {
        async fn authorize_mutation(&self, repository: &Path) -> Result<(), RoutineServiceError> {
            self.calls.lock().unwrap().push(repository.to_path_buf());
            self.authorize
                .map_err(|reason| RoutineServiceError::PathNotAccessible(reason.into()))
        }
    }

    fn mutation_context<'a>(
        repositories: &'a GitRepositoryState,
        routine_stores: &'a RoutineStoreState,
        index_state: &'a IndexRuntimeState,
        live_evidence: &'a RoutineLiveEvidence,
    ) -> RoutineMutationContext<'a> {
        RoutineMutationContext {
            repositories,
            routine_stores,
            index_state,
            live_evidence,
            short_source: None,
        }
    }

    #[tokio::test]
    async fn managed_crud_authorizes_the_target_repository_and_publishes_one_projection() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        let collection = project.join("tasks");
        fs::create_dir_all(&collection).unwrap();
        fs::write(collection.join("schema.yaml"), "name: Tasks\n").unwrap();
        write_space_config(project, "Project", &[]);
        let owner = resolve_owner(
            project,
            project,
            "root",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap();
        let repositories = GitRepositoryState::new();
        let routine_stores = RoutineStoreState::new();
        let index_state = IndexRuntimeState::default();
        let live_evidence = RoutineLiveEvidence::default();
        let context =
            mutation_context(&repositories, &routine_stores, &index_state, &live_evidence);
        let host = TestHost::new(project);

        let created = create_managed(
            owner.clone(),
            event_definition(false),
            mutation_intent(
                RoutineValidationIntent::CompleteDefinition,
                RoutineNamingIntent::MaterializeCanonicalFilename,
            ),
            policy_context(RoutineMutationOrigin::User, true),
            &context,
            &host,
        )
        .await
        .unwrap();
        let (routine_id, created_paths) = match created {
            ManagedRoutineMutationResult::Applied {
                routine_id,
                snapshot,
                changed_paths,
                warnings,
            } => {
                assert_eq!(snapshot.routines.len(), 1);
                assert!(warnings.is_empty(), "{warnings:?}");
                (routine_id, changed_paths)
            }
            other => panic!("unexpected create result: {other:?}"),
        };
        assert_eq!(created_paths, vec!["tasks/.routines/Keep review state.md"]);
        assert_eq!(host.authorized(), vec![project.to_path_buf()]);

        let current = discover_owner(&owner).await.unwrap();
        let fingerprint = current.routines[0].fingerprint.clone();
        let mut renamed = event_definition(false);
        renamed.name = Some("Review state".into());
        let updated = update_managed(
            owner.clone(),
            routine_id.clone(),
            fingerprint.clone(),
            renamed,
            mutation_intent(
                RoutineValidationIntent::CompleteDefinition,
                RoutineNamingIntent::MaterializeCanonicalFilename,
            ),
            policy_context(RoutineMutationOrigin::User, true),
            &context,
            &host,
        )
        .await
        .unwrap();
        match updated {
            ManagedRoutineMutationResult::Applied { changed_paths, .. } => assert_eq!(
                changed_paths,
                vec![
                    "tasks/.routines/Keep review state.md".to_string(),
                    "tasks/.routines/Review state.md".to_string(),
                ]
            ),
            other => panic!("unexpected update result: {other:?}"),
        }

        let stale = update_managed(
            owner.clone(),
            routine_id.clone(),
            fingerprint,
            event_definition(false),
            mutation_intent(
                RoutineValidationIntent::IntermediateEdit,
                RoutineNamingIntent::PreserveCurrentFilename,
            ),
            policy_context(RoutineMutationOrigin::User, true),
            &context,
            &host,
        )
        .await
        .unwrap();
        assert!(matches!(
            stale,
            ManagedRoutineMutationResult::Conflict {
                current_fingerprint: Some(_)
            }
        ));

        let current = discover_owner(&owner).await.unwrap();
        let deleted = delete_managed(
            owner.clone(),
            routine_id,
            current.routines[0].fingerprint.clone(),
            &context,
            &host,
        )
        .await
        .unwrap();
        assert!(matches!(
            deleted,
            ManagedRoutineMutationResult::Applied { .. }
        ));
        assert!(discover_owner(&owner).await.unwrap().routines.is_empty());
        assert_eq!(host.authorized().len(), 4);
    }

    #[tokio::test]
    async fn managed_routine_paths_keep_accepted_work_across_create_rename_and_delete() {
        use crate::git::cli::GitCli;
        use crate::git::state::GitRuntime;
        use crate::git::version_context::AuthorSource;
        use crate::runtime::identity::{ParticipantProfile, ProfileSnapshot};
        use uuid::Uuid;

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        let cli = GitCli::detect().unwrap();
        assert_eq!(cli.exec(&project, &["init"]).await.unwrap().exit_code, 0);
        write_space_config(&project, "Project", &[]);
        let collection = project.join("tasks");
        fs::create_dir_all(&collection).unwrap();
        fs::write(collection.join("schema.yaml"), "name: Tasks\n").unwrap();
        let owner = resolve_owner(
            &project,
            &project,
            "root",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap();
        let runtime = GitRuntime::with_cli(cli);
        let routine_stores = RoutineStoreState::new();
        let index_state = IndexRuntimeState::default();
        let live_evidence = RoutineLiveEvidence::default();
        let context = mutation_context(
            runtime.repository(),
            &routine_stores,
            &index_state,
            &live_evidence,
        );
        let host = TestHost::new(&project);
        let source = |email: &str| {
            AuthorSource::Participant(ProfileSnapshot {
                participant_id: Uuid::new_v4(),
                profile: Some(ParticipantProfile {
                    name: "Participant".into(),
                    email: email.into(),
                }),
                revision: Uuid::new_v4(),
            })
        };
        let first = runtime.version_work(source("first@example.test"));
        let created = first
            .scope(create_managed(
                owner.clone(),
                event_definition(false),
                mutation_intent(
                    RoutineValidationIntent::CompleteDefinition,
                    RoutineNamingIntent::MaterializeCanonicalFilename,
                ),
                policy_context(RoutineMutationOrigin::User, true),
                &context,
                &host,
            ))
            .await
            .unwrap();
        let ManagedRoutineMutationResult::Applied { routine_id, .. } = created else {
            panic!("managed Routine creation did not apply");
        };
        drop(first);
        let current = discover_owner(&owner).await.unwrap();
        let fingerprint = current.routines[0].fingerprint.clone();
        let pending = runtime.pending().peek_under(&project);
        assert_eq!(pending.len(), 1);
        assert!(pending[0].work.is_some());
        assert_eq!(
            pending[0].paths,
            vec![project.join("tasks/.routines/Keep review state.md")]
        );
        drop(pending);

        let wrong = runtime.version_work(source("wrong@example.test"));
        let mut renamed = event_definition(false);
        renamed.name = Some("Review state".into());
        let rename = || {
            update_managed(
                owner.clone(),
                routine_id.clone(),
                fingerprint.clone(),
                renamed.clone(),
                mutation_intent(
                    RoutineValidationIntent::CompleteDefinition,
                    RoutineNamingIntent::MaterializeCanonicalFilename,
                ),
                policy_context(RoutineMutationOrigin::User, true),
                &context,
                &host,
            )
        };
        assert!(matches!(
            wrong.scope(rename()).await,
            Err(RoutineServiceError::Git(GitError::VersionAuthorConflict))
        ));
        drop(wrong);
        assert_eq!(
            discover_owner(&owner).await.unwrap().routines[0].fingerprint,
            fingerprint
        );

        let compatible = runtime.version_work(source("first@example.test"));
        assert!(matches!(
            compatible.scope(rename()).await.unwrap(),
            ManagedRoutineMutationResult::Applied { .. }
        ));
        drop(compatible);
        let current = discover_owner(&owner).await.unwrap();
        let deleter = runtime.version_work(source("first@example.test"));
        assert!(matches!(
            deleter
                .scope(delete_managed(
                    owner.clone(),
                    routine_id,
                    current.routines[0].fingerprint.clone(),
                    &context,
                    &host,
                ))
                .await
                .unwrap(),
            ManagedRoutineMutationResult::Applied { .. }
        ));
        drop(deleter);
        let pending = runtime.pending().peek_under(&project);
        assert_eq!(pending.len(), 3);
        assert!(
            pending
                .iter()
                .all(|registration| registration.work.is_some())
        );
        assert_eq!(
            pending[1].paths,
            vec![
                project.join("tasks/.routines/Keep review state.md"),
                project.join("tasks/.routines/Review state.md"),
            ]
        );
        assert_eq!(
            pending[2].paths,
            vec![project.join("tasks/.routines/Review state.md")]
        );
        assert!(discover_owner(&owner).await.unwrap().routines.is_empty());
    }

    #[tokio::test]
    async fn denied_access_and_changed_target_repository_leave_the_source_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        let collection = project.join("tasks");
        fs::create_dir_all(&collection).unwrap();
        fs::write(collection.join("schema.yaml"), "name: Tasks\n").unwrap();
        write_space_config(project, "Project", &[]);
        let owner = resolve_owner(
            project,
            project,
            "root",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap();
        let repositories = GitRepositoryState::new();
        let routine_stores = RoutineStoreState::new();
        let index_state = IndexRuntimeState::default();
        let live_evidence = RoutineLiveEvidence::default();
        let context =
            mutation_context(&repositories, &routine_stores, &index_state, &live_evidence);

        let denied = TestHost {
            authorize: Err("repository access denied"),
            ..TestHost::new(project)
        };
        let error = create_managed(
            owner.clone(),
            event_definition(false),
            mutation_intent(
                RoutineValidationIntent::CompleteDefinition,
                RoutineNamingIntent::MaterializeCanonicalFilename,
            ),
            policy_context(RoutineMutationOrigin::User, true),
            &context,
            &denied,
        )
        .await
        .expect_err("denied access must fail the mutation");
        assert!(matches!(error, RoutineServiceError::PathNotAccessible(_)));
        assert!(!owner.routines_dir().exists());

        let moved = TestHost {
            moved_repository: Some(project.join("moved")),
            ..TestHost::new(project)
        };
        let error = create_managed(
            owner.clone(),
            event_definition(false),
            mutation_intent(
                RoutineValidationIntent::CompleteDefinition,
                RoutineNamingIntent::MaterializeCanonicalFilename,
            ),
            policy_context(RoutineMutationOrigin::User, true),
            &context,
            &moved,
        )
        .await
        .expect_err("a changed target repository must fail before the write");
        assert!(matches!(error, RoutineServiceError::PathNotAccessible(_)));
        assert!(moved.authorized().is_empty());
        assert!(!owner.routines_dir().exists());
    }
}

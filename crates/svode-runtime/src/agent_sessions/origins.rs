use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use svode_agents::identity::SessionKey;
use svode_core::project::registry::{self, RegistryError};
use svode_core::runtime::session_origin::{
    PendingSessionOrigin, SessionOrigin, SessionOriginStore,
};

use super::catalog::{AgentSessionScope, AgentSessionScopeConfidence};
use super::scope::{ScopeIndex, load_child_spaces};
use crate::error::AppError;
use crate::identity::RuntimeHost;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CatalogOwner {
    pub machine_id: uuid::Uuid,
    pub participant_id: uuid::Uuid,
}

impl CatalogOwner {
    pub fn for_host(host: &RuntimeHost) -> Self {
        Self {
            machine_id: host.identity().machine.id,
            participant_id: host.embedded_connection().identity().participant_id,
        }
    }
}

/// The local provider stores belong to the authenticated personal runtime.
#[derive(Clone)]
pub(super) struct SessionOrigins {
    config_dir: PathBuf,
    pub(super) owner: CatalogOwner,
    store: SessionOriginStore,
}

impl SessionOrigins {
    pub(super) fn for_host(host: &RuntimeHost) -> Self {
        let config_dir = host.config_dir().to_path_buf();
        let owner = CatalogOwner::for_host(host);
        let store = SessionOriginStore::new(&config_dir, owner.machine_id, owner.participant_id);
        Self {
            config_dir,
            owner,
            store,
        }
    }

    pub(super) fn project_id(&self, path: &Path) -> Result<Option<String>, AppError> {
        match registry::find_by_path(&self.config_dir, path) {
            Ok(entry) => Ok(Some(entry.id)),
            Err(RegistryError::NotRegistered) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn lookup(&self, key: &SessionKey) -> Result<Option<SessionOrigin>, AppError> {
        self.store
            .lookup(&key.origin_storage_key())
            .map_err(origin_error)
    }

    fn begin(
        &self,
        project_hint: Option<&Path>,
        cwd: &Path,
    ) -> Result<Option<PendingSessionOrigin>, AppError> {
        let cwd = cwd.canonicalize()?;
        let mut best = None;
        let mut ambiguous = false;

        // The window's selected Project (or the Routine's owner) disambiguates
        // Spaces registered in more than one Project.
        if let Some(hint) = project_hint
            && let Ok(root) = hint.canonicalize()
            && let Some(scope) = scope(&root, &cwd)?
        {
            if scope.confidence == AgentSessionScopeConfidence::Exact {
                return self.record(&root, scope.space_id);
            }
            best = Some((scope_depth(&scope), root, scope.space_id));
        }

        // Home/peek can start an agent for a Project outside the window's
        // own active Project. A legacy call may carry only the working folder.
        for entry in registry::read(&self.config_dir)?.spaces {
            let Ok(root) = Path::new(&entry.path).canonicalize() else {
                continue;
            };
            if !cwd.starts_with(&root) || best.as_ref().is_some_and(|(_, path, _)| path == &root) {
                continue;
            }
            let Some(scope) = scope(&root, &cwd)? else {
                continue;
            };
            let depth = scope_depth(&scope);
            match best.as_ref().map(|(previous, _, _)| depth.cmp(previous)) {
                Some(std::cmp::Ordering::Less) => {}
                Some(std::cmp::Ordering::Equal) => ambiguous = true,
                Some(std::cmp::Ordering::Greater) | None => {
                    best = Some((depth, root, scope.space_id));
                    ambiguous = false;
                }
            }
        }
        if ambiguous {
            return Err(RegistryError::Ambiguous.into());
        }

        match best {
            Some((_, path, space_id)) => self.record(&path, space_id),
            None => Ok(None),
        }
    }

    fn record(
        &self,
        project: &Path,
        space_id: Option<String>,
    ) -> Result<Option<PendingSessionOrigin>, AppError> {
        let project_id = self
            .project_id(project)?
            .ok_or(RegistryError::NotRegistered)?;
        self.store
            .begin(SessionOrigin {
                project_id,
                space_id,
            })
            .map(Some)
            .map_err(origin_error)
    }
}

/// Record a Svode launch before creating or admitting its provider session.
pub async fn begin_session_origin(
    host: &RuntimeHost,
    project_hint: Option<PathBuf>,
    cwd: PathBuf,
) -> Result<Option<PendingSessionOrigin>, AppError> {
    let origins = SessionOrigins::for_host(host);
    super::executor()
        .spawn_blocking(move || origins.begin(project_hint.as_deref(), &cwd))
        .await
        .map_err(|error| AppError::General(error.to_string()))?
}

/// The prepared managed start already has an observed exact physical
/// Project/Space; it must not infer a different origin from folder aliases
/// or the catalogue. Use the same existing origin owner and pending record.
pub(crate) async fn begin_accepted_work_origin(
    host: &RuntimeHost,
    work: &crate::identity::AcceptedHostWorkWitness,
) -> Result<PendingSessionOrigin, AppError> {
    let origins = SessionOrigins::for_host(host);
    let origin = accepted_work_origin(work);
    super::executor()
        .spawn_blocking(move || origins.store.begin(origin).map_err(origin_error))
        .await
        .map_err(|error| AppError::General(error.to_string()))?
}

fn accepted_work_origin(work: &crate::identity::AcceptedHostWorkWitness) -> SessionOrigin {
    SessionOrigin {
        project_id: work.project().project_id.clone(),
        space_id: work.space_id().map(str::to_owned),
    }
}

/// The same durable binding must read back for the exact original launch
/// Space as well as Project. This is catalogue attribution, not authority.
pub(crate) fn matches_accepted_work_origin(
    host: &RuntimeHost,
    work: &crate::identity::AcceptedHostWorkWitness,
    session: &SessionKey,
) -> Result<bool, AppError> {
    Ok(SessionOrigins::for_host(host).lookup(session)?.as_ref()
        == Some(&accepted_work_origin(work)))
}

/// Bind a separately attributed launch, such as a Routine, as soon as
/// the provider reports a session. A refusal can also leave provider evidence.
pub async fn bind_session_origin(
    origin: Option<PendingSessionOrigin>,
    session: &SessionKey,
) -> Result<(), AppError> {
    let Some(origin) = origin else {
        return Ok(());
    };
    let key = session.origin_storage_key();
    super::executor()
        .spawn_blocking(move || origin.bind(&key).map_err(origin_error))
        .await
        .map_err(|error| AppError::General(error.to_string()))?
}

fn origin_error(error: svode_core::runtime::session_origin::SessionOriginError) -> AppError {
    AppError::General(error.to_string())
}

fn scope(project: &Path, cwd: &Path) -> Result<Option<AgentSessionScope>, AppError> {
    let index = ScopeIndex::new(project, load_child_spaces(project)?)?;
    Ok(index.resolve(cwd))
}

fn scope_depth(scope: &AgentSessionScope) -> usize {
    Path::new(scope.space_path.as_deref().unwrap_or(&scope.project_path))
        .components()
        .count()
}

/// A managed session remains attributable to its original project even
/// when the provider changes its working-directory spelling.
pub fn session_origin_project(
    host: &RuntimeHost,
    session: &SessionKey,
) -> Result<Option<String>, AppError> {
    Ok(SessionOrigins::for_host(host)
        .lookup(session)?
        .map(|origin| origin.project_id))
}

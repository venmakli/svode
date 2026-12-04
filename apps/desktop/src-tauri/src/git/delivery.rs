//! Desktop effects of the shared Git service.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_core::git::GitError;
use svode_core::git::cli::GitCli;
use svode_core::git::host::HostFuture;
use svode_core::git::state::GitRuntime;
use svode_core::git::versions::MessageLanguage;
use svode_runtime::git::GitSignal;
use svode_runtime::git::service::{GitEffects, GitService};
use svode_runtime::project_runtime::ProjectRuntime;
use svode_runtime::signals::Signal;
use tauri::{AppHandle, Manager, State};

use super::GitState;
use super::access::{self, RepositoryAccessState};
use crate::runtime::RuntimeSignals;

pub(crate) fn service(app: &AppHandle) -> State<'_, Arc<GitService>> {
    app.state()
}

pub(crate) fn runtime(app: &AppHandle) -> Arc<GitRuntime> {
    app.state::<GitState>().runtime().clone()
}

pub(crate) fn initialize(app: &AppHandle, config_dir: &Path) {
    let service = Arc::new(GitService::new(
        runtime(app),
        DesktopGitHost { app: app.clone() },
        tauri::async_runtime::handle().inner().clone(),
        config_dir,
    ));
    app.manage(RuntimeSignals::new(service.transfers().clone()));
    app.manage(Arc::new(service.autocommit()));
    app.manage(service);
}

struct DesktopGitHost {
    app: AppHandle,
}

impl DesktopGitHost {
    async fn authorize(&self, repository: &Path) -> Result<(), GitError> {
        let git_state = self.app.state::<GitState>();
        let cli = git_state.runtime().require_cli()?;
        let store = store_path(&self.app)?;
        self.app
            .state::<RepositoryAccessState>()
            .core()
            .require_mutation(&cli, repository, &store)
            .await
            .map(|_| ())
    }
}

fn store_path(app: &AppHandle) -> Result<PathBuf, GitError> {
    access::access_store_path(app).map_err(|error| GitError::General(error.to_string()))
}

impl GitEffects for DesktopGitHost {
    fn authorize_repository<'a>(
        &'a self,
        repository: &'a Path,
    ) -> HostFuture<'a, Result<(), GitError>> {
        Box::pin(self.authorize(repository))
    }

    fn invalidate_repository_access<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            match self
                .app
                .state::<RepositoryAccessState>()
                .core()
                .invalidate(cli, repository)
                .await
            {
                Ok(repository_id) => {
                    access::emit_repository_access_changed(&self.app, &repository_id);
                }
                Err(error) => tracing::warn!(
                    repository = %repository.display(),
                    "failed to invalidate repository access: {error}"
                ),
            }
        })
    }

    fn record_write_evidence<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let evidence = async {
                let store = store_path(&self.app)?;
                self.app
                    .state::<RepositoryAccessState>()
                    .core()
                    .record_writable_evidence(cli, repository, &store)
                    .await
            }
            .await;
            match evidence {
                Ok(snapshot) => {
                    access::emit_repository_access_changed(&self.app, &snapshot.repository_id)
                }
                Err(error) => {
                    tracing::warn!("failed to record repository write evidence: {error}")
                }
            }
        })
    }

    fn refresh_synced_repository<'a>(
        &'a self,
        cli: &'a GitCli,
        repository: &'a Path,
    ) -> HostFuture<'a, ()> {
        Box::pin(super::commands::refresh_synced_repository(
            &self.app, cli, repository,
        ))
    }

    fn invalidate_actor_space<'a>(&'a self, space: &'a Path) -> HostFuture<'a, ()> {
        Box::pin(super::commands::invalidate_actor_space(&self.app, space))
    }

    fn message_language(&self) -> MessageLanguage {
        super::commands::message_language(&self.app)
    }

    fn client_visible(&self, client: &str) -> bool {
        self.app.get_webview_window(client).is_some_and(|window| {
            window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(true)
        })
    }

    fn project_runtime(&self) -> &ProjectRuntime {
        self.app
            .state::<crate::project_runtime::ProjectRuntimeState>()
            .inner()
            .runtime()
    }

    fn signal(&self, signal: GitSignal) {
        self.app
            .state::<RuntimeSignals>()
            .publish(&Signal::Git(signal));
    }

    fn invalidate_committed_actors(&self, repository: &Path) {
        if let Err(error) = crate::actors::invalidate_repository(&self.app, repository) {
            tracing::warn!(repository = %repository.display(), "failed to invalidate actor catalog after commit: {error}");
        }
    }

    fn refresh_unsent_lfs(&self, repository: &Path) {
        crate::storage::lfs::refresh_unsent_in_background(&self.app, repository);
    }
}

pub(crate) fn publish_commit(app: &AppHandle, space: &Path, repo: &Path) {
    service(app).deliver_commit(space, repo);
}

pub(crate) async fn repair_scope_best_effort(app: &AppHandle, project: &Path, space: &Path) {
    service(app).repair_scope_best_effort(project, space).await;
}

pub(crate) async fn repair_scope(
    app: &AppHandle,
    project: &Path,
    space: &Path,
) -> Result<svode_core::git::local_repair::RepairOutcome, crate::AppError> {
    Ok(service(app).repair_scope(project, space).await?)
}

pub(crate) async fn repair_project(app: &AppHandle, root: &Path) {
    service(app).repair_project(root).await;
}

pub(crate) async fn commit_space_creations(app: &AppHandle, project: &Path) {
    service(app)
        .commit_space_creations(
            &app.state::<Arc<svode_core::git::autocommit::AutocommitService>>(),
            project,
        )
        .await;
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use svode_core::git::publication::{BlockedSpace, PublicationBlockReason, SpaceBlockClass};

    use svode_core::git::GitError;
    use svode_runtime::git::service::warn_sync_failed;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_publication_refusal_names_its_repository_and_every_blocked_space_with_its_class() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let error = GitError::PublicationBlocked {
            repository: "/projects/bigquest".into(),
            reason: PublicationBlockReason::Spaces {
                spaces: vec![
                    BlockedSpace {
                        path: "marketing".into(),
                        class: SpaceBlockClass::Unverified,
                    },
                    BlockedSpace {
                        path: "sales".into(),
                        class: SpaceBlockClass::LocalCommits,
                    },
                ],
            },
        };

        tracing::subscriber::with_default(subscriber, || {
            warn_sync_failed("background", &error);
            warn_sync_failed("explicit", &GitError::NoRemote);
        });

        let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let mut lines = logs.lines();
        let refusal = lines.next().unwrap();
        assert!(refusal.contains("background sync failed"), "{logs}");
        assert!(
            refusal.contains("kind=\"git_publication_blocked\""),
            "{logs}"
        );
        assert!(
            refusal.contains("repository=\"/projects/bigquest\""),
            "{logs}"
        );
        assert!(
            refusal.contains(
                r#"{"reason":"spaces","spaces":[{"path":"marketing","class":"unverified"},{"path":"sales","class":"local_commits"}]}"#
            ),
            "{logs}"
        );
        let other = lines.next().unwrap();
        assert!(other.contains("explicit sync failed"), "{logs}");
        assert!(other.contains("kind=\"git_no_remote\""), "{logs}");
    }
}

impl svode_runtime::git::operations_host::GitOperationHost for crate::runtime::LocalRuntime<'_> {
    fn git_service(&self) -> &GitService {
        self.app.state::<Arc<GitService>>().inner().as_ref()
    }
    fn git_client_id(&self) -> &str {
        self.window_label
    }
    fn local_git_config_allowed(&self) -> bool {
        true
    }
    fn git_credentials_allowed(&self) -> bool {
        true
    }
    fn git_credential_identity(&self) -> String {
        self.host
            .embedded_connection()
            .identity()
            .device_id
            .to_string()
    }
    fn git_credential_boundary(&self, space: &Path) -> Result<Option<PathBuf>, crate::AppError> {
        self.app
            .state::<crate::project_runtime::ProjectRuntimeState>()
            .project_for_path(space)
            .or_else(|| {
                let space = space.canonicalize().ok()?;
                self.host
                    .projects()
                    .ok()?
                    .spaces
                    .into_iter()
                    .filter_map(|entry| Path::new(&entry.path).canonicalize().ok())
                    .filter(|root| space.starts_with(root))
                    .max_by_key(|root| root.components().count())
            })
            .map(Some)
            .ok_or(crate::AppError::RuntimeCapabilityUnavailable)
    }
    fn git_credential_machine(&self) -> String {
        self.host.identity().machine.name.clone()
    }
}

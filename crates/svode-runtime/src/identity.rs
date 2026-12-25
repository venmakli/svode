//! Identity and project addresses shared by both runtime placements.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use svode_core::git::{
    state::GitRuntime,
    version_context::{AuthorSource, VersionWork},
};
use svode_core::page::{PageSourceError, ResolvedSpaceTarget, resolve_space_target};
use svode_core::project::registry::{self, ProjectRegistry, RegistryEntry, RegistryError};
use svode_core::runtime::identity::{IdentityError, ProfileSnapshot, RuntimeIdentity};
use uuid::Uuid;

use crate::outcomes::OperationOutcomes;
use crate::{Connection, Kind, Projection, RuntimeError};

mod host_work;
pub use host_work::AcceptedHostWorkWitness;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectAddress {
    pub machine_id: Uuid,
    pub project_id: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectAddressError {
    #[error("The project address belongs to another machine")]
    WrongMachine,
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error(transparent)]
    Space(#[from] PageSourceError),
}

// The group and turn owners must acquire and retain this same context before
// any placement activates participant identity. Stage 12 3.7a.2c flips the
// boundary only after .2a/.2b/.2c writers share admission.
use svode_core::git::version_context::VERSION_AUTHORITY_ACTIVE;

pub async fn scope_version_work<F: std::future::Future>(
    work: Option<VersionWork>,
    future: F,
) -> F::Output {
    match work {
        Some(work) => work.scope(future).await,
        None => future.await,
    }
}

pub struct RuntimeHost {
    config_dir: PathBuf,
    identity: RuntimeIdentity,
    pub(crate) outcomes: OperationOutcomes,
    queues: std::sync::Arc<crate::agent_sessions::queue::Queues>,
    session_attachments: crate::session_attachments::SessionAttachments,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    local_interface_generation: std::sync::atomic::AtomicU64,
}

impl RuntimeHost {
    pub fn open(config_dir: &Path) -> Result<Self, IdentityError> {
        let identity = RuntimeIdentity::load(config_dir)?;
        Ok(Self::with_identity(config_dir, identity))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn open_preserving_binding(config_dir: &Path) -> Result<Self, IdentityError> {
        let identity = RuntimeIdentity::load_preserving_binding(config_dir)?;
        Ok(Self::with_identity(config_dir, identity))
    }

    pub(crate) fn open_existing(config_dir: &Path) -> Result<Self, IdentityError> {
        Ok(Self::with_identity(
            config_dir,
            RuntimeIdentity::load_existing(config_dir)?,
        ))
    }

    fn with_identity(config_dir: &Path, identity: RuntimeIdentity) -> Self {
        let session_attachments =
            crate::session_attachments::SessionAttachments::new(config_dir, &identity);
        let queues = std::sync::Arc::default();
        session_attachments.bind_queues(&queues);
        Self {
            queues,
            config_dir: config_dir.to_path_buf(),
            identity,
            outcomes: OperationOutcomes::default(),
            session_attachments,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            local_interface_generation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn next_local_interface_generation(&self) -> Option<u64> {
        use std::sync::atomic::Ordering;
        self.local_interface_generation
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                previous.checked_add(1)
            })
            .ok()
            .map(|previous| previous + 1)
    }

    pub fn queues(&self) -> &crate::agent_sessions::queue::Queues {
        &self.queues
    }
    pub fn session_attachments(&self) -> &crate::session_attachments::SessionAttachments {
        &self.session_attachments
    }

    pub fn identity(&self) -> &RuntimeIdentity {
        &self.identity
    }

    pub fn embedded_connection(&self) -> Connection {
        Connection::authenticated(Projection::Interface, self.identity.owner())
    }

    /// Current profile source at admission; the version owner must snapshot it
    /// at the start of managed work (never re-read it during a later commit).
    pub fn caller_author_profile(
        &self,
        connection: &Connection,
    ) -> Result<Option<ProfileSnapshot>, IdentityError> {
        match connection.author_source() {
            crate::AuthorSource::GitConfig => Ok(None),
            crate::AuthorSource::ParticipantProfile => self
                .identity
                .read_owner_profile(self.config_dir(), connection.identity())
                .map(Some),
        }
    }

    /// Capture authenticated authority once, before the accepted request runs.
    /// An operation key replay reuses the accepted call, not a fresh identity.
    pub fn caller_version_work(
        &self,
        git: &GitRuntime,
        connection: &Connection,
    ) -> Result<VersionWork, IdentityError> {
        let source = self
            .caller_author_profile(connection)?
            .map_or(AuthorSource::GitConfig, AuthorSource::Participant);
        Ok(git.version_work(source))
    }

    pub fn request_version_work(
        &self,
        git: &GitRuntime,
        connection: &Connection,
        kind: Kind,
    ) -> Result<Option<VersionWork>, RuntimeError> {
        if !VERSION_AUTHORITY_ACTIVE || !matches!(kind, Kind::Create | Kind::Change) {
            return Ok(None);
        }
        self.caller_version_work(git, connection)
            .map(Some)
            .map_err(crate::channel::owner_profile::profile_error)
    }

    pub fn embedded_version_work(
        &self,
        git: &GitRuntime,
        connection: &Connection,
        operation: &str,
        params: &serde_json::Value,
    ) -> Result<Option<VersionWork>, RuntimeError> {
        if !VERSION_AUTHORITY_ACTIVE {
            return Ok(None);
        }
        let kind = crate::inspect_operation(operation, params, |_, routing| routing.kind)?;
        self.request_version_work(git, connection, kind)
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn projects(&self) -> Result<ProjectRegistry, RegistryError> {
        registry::read(&self.config_dir)
    }

    pub fn local_project_address(&self, project_id: String) -> ProjectAddress {
        ProjectAddress {
            machine_id: self.identity.machine.id,
            project_id,
        }
    }

    /// Resolve a project registry address. The accepting placement separately
    /// admits projects according to its serving and connection access policy.
    pub fn resolve_project(
        &self,
        address: &ProjectAddress,
    ) -> Result<RegistryEntry, ProjectAddressError> {
        if address.machine_id != self.identity.machine.id {
            return Err(ProjectAddressError::WrongMachine);
        }
        Ok(registry::resolve_id(&self.config_dir, &address.project_id)?)
    }

    pub fn resolve_space(
        &self,
        address: &ProjectAddress,
        space_id: Option<&str>,
    ) -> Result<ResolvedSpaceTarget, ProjectAddressError> {
        let project = self.resolve_project(address)?;
        Ok(resolve_space_target(Path::new(&project.path), space_id)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_core::git::{GitError, ops};
    use svode_core::runtime::identity::{DeviceIdentity, ParticipantProfile, ProfileMutation};

    #[tokio::test]
    async fn caller_version_work_retains_profile_and_local_service_keeps_git_config() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("installation");
        std::fs::create_dir(&config).unwrap();
        let host = RuntimeHost::open(&config).unwrap();
        let git = GitRuntime::new();
        let cli = git.require_cli().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Host"],
            vec!["config", "user.email", "host@example.test"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            let output = cli.exec_redacted(&root, &args).await.unwrap();
            assert_eq!(output.exit_code, 0, "{}", output.stderr);
        }
        let device = |name: &str| {
            let (identity, _) = host
                .identity()
                .register_owner_device(
                    &config,
                    DeviceIdentity {
                        id: Uuid::new_v4(),
                        name: name.into(),
                    },
                )
                .unwrap();
            Connection::authenticated_owner_device(Projection::Interface, identity)
        };
        let first = device("first");
        let second = device("second");
        let pending = host.caller_version_work(&git, &first).unwrap();
        pending.admit([root.clone()]).await.unwrap();
        host.identity()
            .confirm_owner_profile(
                &config,
                first.identity(),
                ParticipantProfile {
                    name: "Initial".into(),
                    email: "initial@example.test".into(),
                },
            )
            .unwrap();
        let current = host.caller_version_work(&git, &second).unwrap();
        assert!(matches!(
            current.admit([root.clone()]).await,
            Err(GitError::VersionAuthorConflict)
        ));

        pending
            .scope(async {
                std::fs::write(root.join("old.md"), "before confirmation").unwrap();
                assert!(
                    ops::commit_exact_path(&cli, &root, "old.md", "old work")
                        .await
                        .unwrap()
                );
            })
            .await;
        drop(pending);
        current.admit([root.clone()]).await.unwrap();
        let previous = host.caller_author_profile(&first).unwrap().unwrap();
        assert!(matches!(
            host.identity()
                .update_owner_profile(
                    &config,
                    first.identity(),
                    previous.revision,
                    ParticipantProfile {
                        name: "Updated".into(),
                        email: "updated@example.test".into()
                    },
                )
                .unwrap(),
            ProfileMutation::Saved { .. }
        ));
        current
            .scope(async {
                std::fs::write(root.join("initial.md"), "started with initial profile").unwrap();
                assert!(
                    ops::commit_exact_path(&cli, &root, "initial.md", "initial work")
                        .await
                        .unwrap()
                );
            })
            .await;
        drop(current);

        let updated = host.caller_version_work(&git, &second).unwrap();
        updated
            .scope(async {
                std::fs::write(root.join("updated.md"), "new profile").unwrap();
                assert!(
                    ops::commit_exact_path(&cli, &root, "updated.md", "new work")
                        .await
                        .unwrap()
                );
            })
            .await;
        drop(updated);

        let local = host
            .caller_version_work(&git, &host.embedded_connection())
            .unwrap();
        local
            .scope(async {
                std::fs::write(root.join("local.md"), "local service").unwrap();
                assert!(
                    ops::commit_exact_path(&cli, &root, "local.md", "local work")
                        .await
                        .unwrap()
                );
            })
            .await;
        let output = cli
            .exec_redacted(&root, &["log", "--format=%an|%ae|%cn|%ce", "-4"])
            .await
            .unwrap();
        assert_eq!(
            output.stdout.lines().collect::<Vec<_>>(),
            vec![
                "Host|host@example.test|Host|host@example.test",
                "Updated|updated@example.test|Svode|runtime@svode.invalid",
                "Initial|initial@example.test|Svode|runtime@svode.invalid",
                "Host|host@example.test|Host|host@example.test",
            ]
        );

        // Explicit, group and turn writers are now activated together.
        assert!(
            host.request_version_work(&git, &second, Kind::Change)
                .unwrap()
                .is_some()
        );
        assert!(
            host.request_version_work(&git, &host.embedded_connection(), Kind::Change)
                .unwrap()
                .is_some()
        );
    }
}

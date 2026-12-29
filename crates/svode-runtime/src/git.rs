pub mod access;
pub mod clone;
pub mod credentials;
pub mod identity;
use std::collections::BTreeMap;

pub mod channel_projection;
pub mod config_repair;
mod inspection;
mod inspection_stats;
#[cfg(test)]
mod inspection_tests;
pub mod operations_host;
pub mod post_sync;
pub mod service;

use serde::{Deserialize, Serialize};
use svode_core::git::cli::GitAvailability;
use svode_core::git::operations::SharedError;
use svode_core::git::ops::{GitStatus, UnpushedCommit};
use svode_core::git::policy::GitUserPolicy;
use svode_core::git::transfer::TransferProgress;
use svode_core::git::{conflict_file, conflict_kind, flow, page_merge, sync, versions};
use svode_core::storage::config::SpaceGitType;

use crate::error::AppError;
use crate::registry::{OperationError, operations};
use svode_protocol::RuntimeError;

impl OperationError for SharedError {
    fn into_runtime_error(self) -> RuntimeError {
        RuntimeError::operation(self.kind(), &self)
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GitTrackedRemoteReconciliationStatus {
    NotRequired,
    Updated,
    PendingRepositoryAccess,
    Failed,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitTrackedRemoteReconciliation {
    pub status: GitTrackedRemoteReconciliationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitSetRemoteResult {
    pub local_remote_updated: bool,
    pub tracked_reconciliation: GitTrackedRemoteReconciliation,
}

impl GitTrackedRemoteReconciliation {
    pub fn not_required() -> Self {
        Self {
            status: GitTrackedRemoteReconciliationStatus::NotRequired,
            repository_id: None,
            access_status: None,
            access_reason: None,
            message: None,
        }
    }

    pub fn updated() -> Self {
        Self {
            status: GitTrackedRemoteReconciliationStatus::Updated,
            ..Self::not_required()
        }
    }

    pub fn from_error(error: AppError) -> Self {
        match error {
            AppError::RepositoryAccessDenied {
                repository_id,
                status,
                reason,
                ..
            } => Self {
                status: GitTrackedRemoteReconciliationStatus::PendingRepositoryAccess,
                repository_id: Some(repository_id),
                access_status: Some(status),
                access_reason: Some(reason),
                message: None,
            },
            error => Self {
                status: GitTrackedRemoteReconciliationStatus::Failed,
                repository_id: None,
                access_status: None,
                access_reason: None,
                message: Some(error.to_string()),
            },
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingTreeItem {
    pub path: String,
    pub generation: String,
    pub state: &'static str,
    pub before: Option<String>,
    pub after: Option<String>,
    pub previous_path: Option<String>,
    pub title: Option<String>,
    pub before_bytes: usize,
    pub after_bytes: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectionScope {
    pub kind: InspectionScopeKind,
    pub path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectionScopeKind {
    File,
    Directory,
    Repository,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ItemStats {
    pub path: String,
    pub additions: Option<usize>,
    pub deletions: Option<usize>,
}

#[derive(Serialize)]
pub struct InspectionStats {
    pub generation: String,
    pub items: Vec<ItemStats>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityFieldSources {
    pub name: &'static str,
    pub email: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalIdentityResult {
    pub global: Option<GitIdentity>,
    pub source: &'static str,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalIdentityMutationResult {
    pub status: &'static str,
    pub canonical: GlobalIdentityResult,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoIdentityResult {
    pub local: Option<GitIdentity>,
    pub local_name: Option<String>,
    pub local_email: Option<String>,
    pub effective: Option<GitIdentity>,
    pub field_sources: IdentityFieldSources,
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FanoutPreviewEntry {
    pub space_path: String,
    pub space_name: String,
    pub current_local: Option<GitIdentity>,
    pub current_effective: Option<GitIdentity>,
    pub source: &'static str,
    pub field_sources: IdentityFieldSources,
    pub will_replace: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AutoVersionOutcome {
    Unknown,
    Cleared,
    Stopped { error: serde_json::Value },
}

#[derive(Debug, Serialize)]
pub struct AutoVersionSnapshot {
    pub repository: String,
    #[serde(flatten)]
    pub outcome: AutoVersionOutcome,
}

/// Cross-window invalidations from the current Git and watcher owners.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "name", content = "payload", rename_all_fields = "camelCase")]
pub enum GitSignal {
    #[serde(rename = "git-identity:global-changed")]
    GlobalIdentityChanged(()),
    #[serde(rename = "git:repository-access-changed")]
    RepositoryAccessChanged { repository_id: String },
    #[serde(rename = "git:committed")]
    Committed {
        space_path: String,
        repo_path: String,
    },
    #[serde(rename = "git:auto-version")]
    AutoVersion {
        project_path: String,
        repository: String,
        error: Option<serde_json::Value>,
    },
    #[serde(rename = "git:sync-state")]
    SyncState {
        project_path: String,
        repository: String,
        active: bool,
        background: bool,
        report: Option<Box<flow::SyncReport>>,
        error: Option<SharedError>,
        synced_at: Option<u64>,
    },
    #[serde(rename = "git:publication")]
    Publication {
        project_path: String,
        space_path: String,
        child_head: String,
        child: &'static str,
        parent: Option<Box<flow::ParentPublication>>,
    },
    #[serde(rename = "space:dirty")]
    SpaceDirty { space: String, affects_tree: bool },
    #[serde(rename = "space:synced")]
    SpaceSynced {
        project_path: String,
        space_id: Option<String>,
    },
}

impl GitSignal {
    pub(crate) fn target(&self) -> crate::signals::SignalTarget<'_> {
        use crate::signals::SignalTarget;

        match self {
            // The host stores access evidence by opaque repository ID. Clients
            // refresh only the paths associated with that ID.
            Self::RepositoryAccessChanged { .. } | Self::GlobalIdentityChanged(()) => {
                SignalTarget::Host
            }
            Self::Committed { space_path, .. }
            | Self::SpaceDirty {
                space: space_path, ..
            } => SignalTarget::FileWatch(space_path),
            Self::AutoVersion { project_path, .. }
            | Self::SyncState { project_path, .. }
            | Self::Publication { project_path, .. }
            | Self::SpaceSynced { project_path, .. } => SignalTarget::Project(project_path),
        }
    }
}

/// A file transfer update, with no progress once that transfer has ended.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitTransferUpdate {
    pub repository: String,
    pub progress: Option<TransferProgress>,
}

/// The initial state and ordered updates of a project transfer subscription.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GitTransferFrame {
    Snapshot {
        position: u64,
        items: Vec<GitTransferUpdate>,
    },
    Update {
        position: u64,
        update: GitTransferUpdate,
    },
}

operations! {
    routes svode_protocol::routing::operations;
    trait GitTransferOperations {
        SubscribeGitTransfer => subscribe_git_transfer(project_path: String)
          -> u64, AppError;
        UnsubscribeGitTransfer => unsubscribe_git_transfer(subscription_id: u64, project_path: Option<String>)
          -> (), AppError;
    }
    trait GitOperations {
        GitCheckAvailability => git_check_availability()
          -> GitAvailability, AppError;
        GitInitSpace => git_init_space(space_path: String)
          -> (), AppError;
        GitGetRemote => git_get_remote(space_path: String)
          -> Option<String>, AppError;
        GitSetRemote => git_set_remote(space_path: String, url: String, project_path: Option<String>, space_id: Option<String>)
          -> GitSetRemoteResult, AppError;
        GitPush => git_push(space_path: String)
          -> GitStatus, SharedError;
        GitStatus => git_status(space_path: String, remote_counts: Option<bool>)
          -> GitStatus, AppError;
        GitAutoVersion => git_auto_version(space_path: String)
          -> AutoVersionSnapshot, AppError;
        GitSyncPreflight => git_sync_preflight(space_path: String)
          -> Option<sync::SyncResult>, AppError;
        GitFetchStatus => git_fetch_status(space_path: String)
          -> GitStatus, SharedError;
        GitCommitFile => git_commit_file(project_path: Option<String>, space_path: String, file_path: String)
          -> flow::SaveReport, AppError;
        GitCommitAll => git_commit_all(project_path: Option<String>, space_path: String)
          -> flow::SaveReport, AppError;
        GitCommitPaths => git_commit_paths(project_path: Option<String>, space_path: String, file_paths: Vec<String>)
          -> flow::SaveReport, AppError;
        GitSync => git_sync(space_path: String, background: Option<bool>)
          -> flow::SyncReport, SharedError;
        GitSyncTrigger => git_sync_trigger(space_path: String, trigger: String)
          -> Option<GitStatus>, SharedError;
        GitLastSynced => git_last_synced(space_path: String)
          -> Option<u64>, AppError;
        GitUncommittedGroups => git_uncommitted_groups(space_path: String, paths: Vec<String>)
          -> versions::UncommittedGroups, AppError;
        GitAgentRules => git_agent_rules()
          -> &'static str, AppError;
        GitCloseVersionGroups => git_close_version_groups(space_paths: Vec<String>, left: Option<String>)
          -> (), AppError;
        GitPublishSpaces => git_publish_spaces(project_path: String, spaces: Vec<String>)
          -> flow::SpacesPublication, SharedError;
        GitCredentialPlanRepository => git_credential_plan_repository(space_path: String, remote_url: String)
          -> credentials::Plan, AppError;
        GitCredentialSaveRepository => git_credential_save_repository(space_path: String, remote_url: String, plan_id: String, username: String, password: String)
          -> (), AppError;
        GitCredentialPlanChild => git_credential_plan_child(project_path: String, target_path: String, git_type: String, remote_url: String)
          -> credentials::Plan, AppError;
        GitCredentialSaveChild => git_credential_save_child(project_path: String, target_path: String, git_type: String, remote_url: String, plan_id: String, username: String, password: String)
          -> (), AppError;
        GitCredentialCheckRepository => git_credential_check_repository(space_path: String, remote_url: String, plan_id: String)
          -> credentials::SaveOutcome, AppError;
        GitCredentialCheckChild => git_credential_check_child(project_path: String, target_path: String, git_type: String, remote_url: String, plan_id: String)
          -> credentials::SaveOutcome, AppError;
        GitConflictFiles => git_conflict_files(space_path: String)
          -> Vec<String>, AppError;
        GitConflictMarkerSize => git_conflict_marker_size(space_path: String, path: String)
          -> usize, AppError;
        GitResolveContinue => git_resolve_continue(space_path: String, paths: Vec<String>)
          -> flow::SyncReport, SharedError;
        GitConflictKinds => git_conflict_kinds(space_path: String)
          -> Vec<conflict_kind::PathConflict>, AppError;
        GitConflictFile => git_conflict_file(space_path: String, path: String)
          -> conflict_file::ConflictFile, AppError;
        GitPageMerge => git_page_merge(space_path: String, path: String)
          -> page_merge::PageMerge, AppError;
        GitComposePageMerge => git_compose_page_merge(space_path: String, path: String, decisions: BTreeMap<String, page_merge::PropertyDecision>, body: String)
          -> page_merge::PageMergeResult, AppError;
        GitPageConflictBases => git_page_conflict_bases(space_path: String, path: String, content: String, marker_size: usize)
          -> Vec<Option<String>>, AppError;
        GitResolveConflictFile => git_resolve_conflict_file(space_path: String, path: String, resolution: conflict_file::FileResolution)
          -> flow::SyncReport, SharedError;
        GitMergeServiceFiles => git_merge_service_files(space_path: String, paths: Option<Vec<String>>)
          -> flow::SyncReport, SharedError;
        GitMergeAbort => git_merge_abort(space_path: String)
          -> GitStatus, SharedError;
        GitOperationAbort => git_operation_abort(space_path: String, expected_head: Option<String>)
          -> GitStatus, SharedError;
        GetSpaceGitType => get_space_git_type(project_path: String, space_path: String)
          -> SpaceGitType, AppError;
        GitGetSubmoduleUrl => git_get_submodule_url(project_path: String, space_folder: String)
          -> Option<String>, AppError;
        GitUnpushedCommits => git_unpushed_commits(space_path: String)
          -> Vec<UnpushedCommit>, AppError;
        GitPublish => git_publish(space_path: String)
          -> GitStatus, SharedError;
        GitGetUserPolicy => git_get_user_policy(space_path: String, project_path: Option<String>)
          -> GitUserPolicy, AppError;
        GitSetUserPolicy => git_set_user_policy(space_path: String, project_path: Option<String>, policy: GitUserPolicy)
          -> (), AppError;
        GitPublicationStatus => git_publication_status(space_path: String)
          -> Option<flow::PublicationStatus>, SharedError;
        GitRetryParent => git_retry_parent(space_path: String, expected_head: String, expected_parent: String, expected_target: String)
          -> flow::PublicationStatus, SharedError;
    }

    trait GitWorkingTreeOperations {
        GitWorkingTreeItem => git_working_tree_item(space_path: String, path: String, generation: String, scope: Option<InspectionScope>)
          -> WorkingTreeItem, AppError;
    }
    trait GitInspectionStatsOperations {
        GitInspectionStats => git_inspection_stats(space_path: String, paths: Vec<String>, generation: String, scope: InspectionScope)
          -> InspectionStats, AppError;
    }
    trait GitIdentityOperations {
        GetGitIdentity => get_git_identity()
          -> GlobalIdentityResult, AppError;
        SetGitIdentity => set_git_identity(name: String, email: String, expected_fingerprint: String)
          -> GlobalIdentityMutationResult, AppError;
        GetRepoIdentity => get_repo_identity(repo_path: String)
          -> RepoIdentityResult, AppError;
        SetRepoIdentity => set_repo_identity(repo_path: String, name: Option<String>, email: Option<String>)
          -> (), AppError;
        GetProjectFanoutPreview => get_project_fanout_preview(root_path: String)
          -> Vec<FanoutPreviewEntry>, AppError;
        SetProjectIdentity => set_project_identity(root_path: String, name: Option<String>, email: Option<String>, target_spaces: Vec<String>)
          -> (), AppError;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, to_value};
    use svode_core::git::GitError;

    use super::*;

    #[test]
    fn git_inventory_keeps_existing_calls_scoped_credentials_and_positioned_transfer_pair() {
        use std::collections::BTreeSet;
        use svode_protocol::{
            Capability,
            routing::{Kind, Scope},
        };

        let credentials = [
            ("git_credential_plan_repository", Scope::Space, Kind::Read),
            ("git_credential_save_repository", Scope::Space, Kind::Change),
            ("git_credential_check_repository", Scope::Space, Kind::Read),
            ("git_credential_plan_child", Scope::Project, Kind::Read),
            ("git_credential_save_child", Scope::Project, Kind::Change),
            ("git_credential_check_child", Scope::Project, Kind::Read),
        ];
        let declared = Operation::ALL
            .iter()
            .filter(|operation| !operation.uses_channel_stream())
            .count();
        let actual_credentials = Operation::ALL
            .iter()
            .filter(|operation| operation.name().starts_with("git_credential_"))
            .map(|operation| operation.name())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            actual_credentials,
            credentials.iter().map(|(name, _, _)| *name).collect()
        );
        for (name, scope, kind) in credentials {
            let operation = Operation::lookup(name).unwrap();
            assert_eq!(operation.capability(), Capability::Git);
            assert_eq!(operation.scope(), scope);
            assert_eq!(operation.kind(), kind);
            assert!(!operation.uses_channel_stream());
        }
        assert!(Operation::lookup("git_save_http_credentials").is_none());
        for name in ["git_status", "git_auto_version"] {
            let operation = Operation::lookup(name).unwrap();
            assert_eq!(operation.capability(), Capability::Git);
            assert_eq!(operation.scope(), Scope::Space);
            assert_eq!(operation.kind(), Kind::Read);
            assert!(!operation.uses_channel_stream());
        }
        assert_eq!(declared - actual_credentials.len(), 47);
        assert_eq!(declared, 53);
        let streams = Operation::ALL
            .iter()
            .filter(|operation| operation.uses_channel_stream())
            .map(|operation| {
                assert_eq!(operation.scope(), Scope::Project);
                assert_eq!(operation.kind(), Kind::Subscription);
                operation.name()
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            streams,
            BTreeSet::from(["subscribe_git_transfer", "unsubscribe_git_transfer"])
        );
        assert_eq!(
            access::Operation::ALL
                .iter()
                .map(|operation| operation.name())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "repository_access_get",
                "repository_access_verify",
                "repository_access_activate"
            ])
        );
        assert_eq!(declared + access::Operation::ALL.len(), 56);

        use crate::project_provisioning::Operation as Provisioning;
        assert_eq!(
            Provisioning::ALL
                .iter()
                .map(|operation| operation.name())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "create_project",
                "project_clone",
                "project_target_exists",
                "git_credential_plan_clone",
                "git_credential_save_clone",
                "git_credential_check_clone",
            ])
        );
        for (name, kind) in [
            ("git_credential_plan_clone", Kind::Read),
            ("git_credential_save_clone", Kind::Change),
            ("git_credential_check_clone", Kind::Read),
        ] {
            let operation = Provisioning::lookup(name).unwrap();
            assert_eq!(operation.capability(), Capability::ProjectProvisioning);
            assert_eq!(operation.scope(), Scope::Host);
            assert_eq!(operation.kind(), kind);
            assert!(!operation.uses_channel_stream());
        }
    }

    #[test]
    fn shared_git_error_keeps_the_legacy_ipc_evidence() {
        let conflict = SharedError::from(GitError::ConflictMarkers {
            path: "docs/plan.md".into(),
        });
        let legacy = to_value(&conflict).unwrap();
        let kind = conflict.kind();
        assert_eq!(
            to_value(conflict.into_runtime_error()).unwrap(),
            json!({ "class": "operation", "code": kind, "evidence": legacy })
        );
    }
}

/// Version messages use the installation's current author language.
pub fn message_language(
    config_dir: &std::path::Path,
) -> svode_core::git::versions::MessageLanguage {
    use svode_core::git::versions::MessageLanguage;

    let read = || {
        svode_core::variables::files::check_pending(config_dir).ok()?;
        let data = std::fs::read(config_dir.join("settings.json")).ok()?;
        let settings: serde_json::Value = serde_json::from_slice(&data).ok()?;
        let locale = settings.get("appearance")?.get("language")?.as_str()?;
        matches!(locale, "en" | "ru").then(|| MessageLanguage::from_locale(locale))
    };
    read().unwrap_or_default()
}

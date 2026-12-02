mod bindings;
pub mod host;
pub mod lfs;
mod policy;
pub mod scope;
pub use host::list_asset_rows;
use serde::Serialize;
use svode_core::storage::config::{AssetsS3Config, AssetsStrategy, BinaryRoutingConfig};
use svode_core::storage::lfs::LfsState;
use svode_core::storage::lfs_download::LfsStatus;
use svode_core::storage::policy::{EffectiveBinaryRouting, LfsPolicyDiagnostic};
use svode_core::storage::s3::SecretBindings;
use svode_core::storage::strategy::ApplyStrategyResult;

use crate::Address;
use crate::error::AppError;
use crate::registry::operations;

operations! {
    capability Storage;
    trait StorageOperations {
        ListAssets => list_assets(project_path: String, space_id: Option<String>)
          -> Vec<Asset>, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        GetAssetsConfig => get_assets_config(project_path: String, space_id: Option<String>)
          -> EffectiveAssetsConfig, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        SetAssetsStrategy => set_assets_strategy(project_path: String, space_id: Option<String>,
          strategy: AssetsStrategy, binary_routing: BinaryRoutingConfig, s3_config: Option<AssetsS3Config>,
          s3_bindings: Option<SecretBindings>)
          -> ApplyStrategyResult, AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        CountLocalFiles => count_local_files(project_path: String, space_id: Option<String>)
          -> usize, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        HasS3Credentials => has_s3_credentials(project_path: String, space_id: Option<String>)
          -> bool, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
    trait S3BindingOperations {
        GetS3Bindings => get_s3_bindings(project_path: String, space_id: Option<String>)
          -> S3BindingState, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        CheckS3Bindings => check_s3_bindings(project_path: String, space_id: Option<String>,
          target: AssetsS3Config, bindings: SecretBindings)
          -> bool, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
    trait LfsOperations {
        DiagnoseLfsRemote => diagnose_lfs_remote(project_path: String, space_id: Option<String>)
          -> LfsRemoteDiagnostic, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        GetLfsStatus => get_lfs_status(project_path: String, space_id: Option<String>)
          -> LfsStatusSnapshot, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        RefreshLfsUnsent => refresh_lfs_unsent(project_path: String)
          -> (), AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        RepairLfs => repair_lfs(project_path: String, space_id: Option<String>)
          -> LfsState, AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
    trait LfsPolicyOperations {
        DiagnoseLfsPolicy => diagnose_lfs_policy(project_path: String, space_id: Option<String>)
          -> LfsPolicyDiagnostic, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub id: String,
    pub rel_path: String,
    pub file_name: String,
    pub document_id: Option<String>,
    pub mime: Option<String>,
    pub size_bytes: Option<i64>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveAssetsConfig {
    pub strategy: AssetsStrategy,
    /// The strategy was set by a newer Svode version; Settings shows why
    /// storage cannot be changed instead of the strategy choice.
    pub unknown_strategy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s3: Option<AssetsS3Config>,
    pub default_s3_prefix: String,
    pub inherited_from_project: bool,
    pub owner_space_id: Option<String>,
    pub binary_routing: EffectiveBinaryRouting,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct S3BindingState {
    pub bindings: Option<SecretBindings>,
    pub ready: bool,
    pub error: Option<String>,
}

/// Read-specific host availability, separate from transfer-only signals.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LfsStatusSnapshot {
    #[serde(flatten)]
    pub status: LfsStatus,
    pub git_lfs_available: bool,
    pub git_lfs_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LfsRemoteDiagnosticReason {
    Ready,
    GitLfsMissing,
    RemoteMissing,
    AuthRequired,
    LfsUnavailable,
    /// The server is out of reach of the network: no refusal of access
    /// (DF-368 R6).
    Unreachable,
    ProbeFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LfsRemoteAuthMethod {
    Https,
    Ssh,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LfsRemoteDiagnostic {
    pub state: LfsState,
    pub reason: LfsRemoteDiagnosticReason,
    pub auth_method: LfsRemoteAuthMethod,
    pub remote_url: Option<String>,
    pub terminal_command: Option<String>,
    pub detail: Option<String>,
}

pub mod catalog;
pub mod host;
mod mutations;

use std::sync::{Arc, Mutex};

/// One actor per installation serializes catalog and secret operations on a blocking worker.
#[derive(Default)]
pub struct VariableState {
    operation_lock: Arc<Mutex<()>>,
}

impl VariableState {
    pub async fn run_locked<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        let lock = self.operation_lock.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = lock
                .lock()
                .map_err(|_| AppError::General("app settings mutex poisoned".into()))?;
            operation()
        })
        .await
        .map_err(|_| AppError::General("App variables task failed".into()))?
    }
}

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use svode_core::git::autocommit::ExactPathPersistenceOutcome;
use svode_core::variables::{self as core, Context, SourceOwner, SourceReference};

use crate::Address;
use crate::error::{AppError, VariablesProblem};
use crate::registry::operations;

operations! {
    capability Variables;
    trait VariableOperations {
        GetAppVariables => get_app_variables(context: Option<AppVariableContextInput>,
          scope: Option<VariableScope>, include_global: Option<bool>)
          -> AppVariablesCatalog, AppError; HostOrProject, Read; |p| variable_address(
            p.context.as_ref().map(|context| context.project_path.as_str())
                .or_else(|| p.scope.as_ref().map(|scope| scope.project_path.as_str())));
          @channel ["context.projectPath" => project_path, "scope.projectPath" => project_path];
        GetSecretStore => get_secret_store()
          -> SecretStoreLocation, AppError; Host, Read; |_p| Address::Host;
          @channel [];
        UpsertAppVariable => upsert_app_variable(input: UpsertAppVariableInput)
          -> VariableMutationResult, AppError; HostOrProject, Change; |p| variable_address(
            p.input.scope.as_ref().map(|scope| scope.project_path.as_str()));
          @channel ["input.scope.projectPath" => project_path];
        RemoveAppVariable => remove_app_variable(input: RemoveAppVariableInput)
          -> VariableMutationResult, AppError; HostOrProject, Change; |p| variable_address(
            p.input.scope.as_ref().map(|scope| scope.project_path.as_str()));
          @channel ["input.scope.projectPath" => project_path];
        RecoverAppVariables => recover_app_variables(scope: Option<VariableScope>, source: SourceOwner)
          -> VariableRecoveryResult, AppError; HostOrProject, Change; |p| variable_address(
            p.scope.as_ref().map(|scope| scope.project_path.as_str()));
          @channel ["scope.projectPath" => project_path];
        SetAppVariableBinding => set_app_variable_binding(input: AppVariableBindingInput)
          -> (), AppError; Project, Change; |p| Address::Project(&p.input.context.project_path);
          @channel ["input.context.projectPath" => project_path];
    }
}

fn variable_address(project: Option<&str>) -> Address<'_> {
    project.map_or(Address::Host, Address::Project)
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VariableScope {
    pub project_path: String,
    pub space_id: Option<String>,
}

impl VariableScope {
    pub fn context(&self, config: &Path) -> Result<Context, core::Failure> {
        Context::new(
            Path::new(&self.project_path),
            self.space_id.as_deref(),
            config,
        )
    }
    pub fn owner(&self) -> SourceOwner {
        self.space_id
            .as_ref()
            .map(|id| SourceOwner::Space { id: id.clone() })
            .unwrap_or(SourceOwner::Project)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppVariableContextInput {
    pub project_path: String,
    pub space_id: Option<String>,
    pub owner_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppVariableUsage {
    pub owner_directory: String,
    pub reference_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppVariableEntry {
    #[serde(flatten)]
    pub entry: core::Entry,
    pub source: SourceReference,
    pub revision: core::Revision,
    pub owner_label: String,
    pub collision: bool,
    pub inherited: bool,
    pub used_in: Vec<AppVariableUsage>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppVariableReference {
    pub reference_name: String,
    pub entry_name: String,
    pub source: SourceReference,
    pub explicit: bool,
    pub resolved: bool,
    pub kind: Option<core::Kind>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogOwner {
    pub owner: SourceOwner,
    pub label: String,
    pub revision: Option<core::Revision>,
    pub problem: Option<VariablesProblem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppVariablesCatalog {
    pub entries: Vec<AppVariableEntry>,
    pub owners: Vec<CatalogOwner>,
    pub default_owner: SourceOwner,
    pub binding_revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Vec<AppVariableReference>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariableGitOutcome {
    pub owner_path: PathBuf,
    pub config: ExactPathPersistenceOutcome,
    pub root_pointer: Option<ExactPathPersistenceOutcome>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariableMutationResult {
    pub effects: Vec<VariableGitOutcome>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariableRecoveryResult {
    pub completed: bool,
    pub effects: Vec<VariableGitOutcome>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpsertAppVariableInput {
    pub scope: Option<VariableScope>,
    pub source: SourceReference,
    pub mode: core::Mode,
    pub kind: core::Kind,
    pub value: Option<String>,
    pub operation: core::SaveOperation,
    pub revision: core::Revision,
    pub keep: Option<core::Mode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoveAppVariableInput {
    pub scope: Option<VariableScope>,
    pub source: SourceReference,
    pub revision: core::Revision,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppVariableBindingInput {
    pub context: AppVariableContextInput,
    pub reference_name: String,
    pub source: Option<SourceReference>,
    pub revision: String,
}

/// Where Secret values of this device are stored; the file path is given
/// only while the secrets file is the active store.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretStoreLocation {
    pub kind: core::StoreKind,
    pub file: Option<String>,
}

use super::catalog::{self as app_variables, AppVariableOwnerContext, storage_error};
use super::mutations::{self, Mutation};
use super::{
    AppVariableBindingInput, AppVariableContextInput, AppVariablesCatalog, RemoveAppVariableInput,
    SecretStoreLocation, UpsertAppVariableInput, VariableMutationResult, VariableOperations,
    VariableRecoveryResult,
};
use super::{VariableScope, VariableState};
use crate::error::AppError;
use crate::signals::VariablesChange;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use svode_core::apps::manifest::{read_and_validate_manifest, resolve_app_owner};
use svode_core::git::state::GitRuntime;
use svode_core::system_path;
use svode_core::variables::{self as core, DeviceSecretStore, Service, SourceOwner};

pub trait VariableHost: Sync {
    fn variables_state(&self) -> &VariableState;
    fn variables_config_dir(&self) -> Result<PathBuf, AppError>;
    fn variables_git(&self) -> &GitRuntime;
    fn repair_variable_owner(
        &self,
        project: &Path,
        owner: &Path,
    ) -> impl Future<Output = ()> + Send;
    fn variable_owner_committed(&self, owner: &Path, repository: &Path);
    fn publish_variable_signal(&self, change: VariablesChange);
}

impl<T: VariableHost> VariableOperations for T {
    async fn get_app_variables(
        &self,
        context: Option<AppVariableContextInput>,
        scope: Option<VariableScope>,
        include_global: Option<bool>,
    ) -> Result<AppVariablesCatalog, AppError> {
        let config = self.variables_config_dir()?;
        self.variables_state()
            .run_locked(move || {
                let context = context.map(resolve_context).transpose()?;
                let scope = context.as_ref().map(|c| &c.scope).or(scope.as_ref());
                let secrets = DeviceSecretStore::new(&config);
                if include_global == Some(true) && context.is_none() {
                    app_variables::get_source_catalog(&config, scope, &secrets)
                } else {
                    app_variables::get_catalog(&config, scope, context.as_ref(), &secrets)
                }
            })
            .await
    }
    async fn get_secret_store(&self) -> Result<SecretStoreLocation, AppError> {
        let active = DeviceSecretStore::new(&self.variables_config_dir()?).active();
        Ok(SecretStoreLocation {
            kind: active.kind,
            file: (active.kind == core::StoreKind::File)
                .then(|| system_path::user_facing_path(&active.file)),
        })
    }

    async fn upsert_app_variable(
        &self,
        input: UpsertAppVariableInput,
    ) -> Result<VariableMutationResult, AppError> {
        let mutation = run_mutation(
            self,
            input.scope,
            input.source.owner,
            move |owner, secrets| {
                Service::new(secrets)
                    .save(
                        owner,
                        core::Save {
                            name: input.source.name,
                            mode: input.mode,
                            kind: input.kind,
                            value: input.value,
                            revision: input.revision,
                            operation: input.operation,
                            keep: input.keep,
                        },
                    )
                    .map(Some)
                    .map_err(storage_error)
            },
        )
        .await?;
        Ok(VariableMutationResult {
            effects: mutation.effect.into_iter().collect(),
        })
    }
    async fn remove_app_variable(
        &self,
        input: RemoveAppVariableInput,
    ) -> Result<VariableMutationResult, AppError> {
        let mutation = run_mutation(
            self,
            input.scope,
            input.source.owner,
            move |owner, secrets| {
                Service::new(secrets)
                    .remove(owner, &input.source.name, &input.revision)
                    .map(Some)
                    .map_err(storage_error)
            },
        )
        .await?;
        Ok(VariableMutationResult {
            effects: mutation.effect.into_iter().collect(),
        })
    }
    /// Finishes the pending change of exactly one owner. `completed` is false when
    /// no journal remained, so a no-op is never reported as a finished save.
    async fn recover_app_variables(
        &self,
        scope: Option<VariableScope>,
        source: SourceOwner,
    ) -> Result<VariableRecoveryResult, AppError> {
        let mutation = run_mutation(self, scope, source, |owner, secrets| {
            Service::new(secrets).recover(owner).map_err(storage_error)
        })
        .await?;
        Ok(VariableRecoveryResult {
            completed: mutation.change.is_some(),
            effects: mutation.effect.into_iter().collect(),
        })
    }

    async fn set_app_variable_binding(
        &self,
        input: AppVariableBindingInput,
    ) -> Result<(), AppError> {
        let config = self.variables_config_dir()?;
        self.variables_state()
            .run_locked(move || {
                let context = resolve_context(input.context)?;
                app_variables::bind(
                    &config,
                    &context,
                    &input.reference_name,
                    input.source,
                    &input.revision,
                    &DeviceSecretStore::new(&config),
                )
            })
            .await?;
        self.publish_variable_signal(VariablesChange::Unspecified(()));
        Ok(())
    }
}

async fn run_mutation(
    host: &impl VariableHost,
    scope: Option<VariableScope>,
    source: SourceOwner,
    operation: impl FnOnce(&core::Owner, &DeviceSecretStore) -> Result<Option<core::Change>, AppError>
    + Send
    + 'static,
) -> Result<Mutation, AppError> {
    let config = host.variables_config_dir()?;
    let secrets = DeviceSecretStore::new(&config);
    let project = scope
        .as_ref()
        .map(|s| std::path::PathBuf::from(&s.project_path));
    let result = async {
        let owner = host
            .variables_state()
            .run_locked(move || Ok(app_variables::owner(&config, scope.as_ref(), &source)?))
            .await?;
        if let (Some(project), Ok(path)) = (project.as_deref(), owner.scope_path()) {
            host.repair_variable_owner(project, path).await;
        }
        let write_owner = owner.clone();
        let git = host.variables_git();
        mutations::apply(
            &owner,
            project.as_deref(),
            git,
            host.variables_state()
                .run_locked(move || operation(&write_owner, &secrets)),
            |_cli, space, repo| host.variable_owner_committed(space, repo),
        )
        .await
    }
    .await;
    // Partial publication must invalidate readers even when recovery has not finished.
    let change = match &result {
        Ok(Mutation {
            change: Some(change),
            ..
        }) => VariablesChange::Mutation(change.clone()),
        _ => VariablesChange::Unspecified(()),
    };
    host.publish_variable_signal(change);
    result
}
fn resolve_context(input: AppVariableContextInput) -> Result<AppVariableOwnerContext, AppError> {
    let owner = resolve_app_owner(
        Path::new(&input.project_path),
        input.space_id.as_deref(),
        &input.owner_path,
    )?;
    let references = match read_and_validate_manifest(&owner.owner_path)? {
        Some(Ok(runtime)) => runtime.settings_references(),
        _ => Vec::new(),
    };
    let owner_directory = system_path::user_facing_path(&owner.owner_path);
    Ok(AppVariableOwnerContext {
        scope: VariableScope {
            project_path: owner.project_path.to_string_lossy().into(),
            space_id: input.space_id,
        },
        owner_key: owner_directory.clone(),
        owner_directory,
        references,
    })
}

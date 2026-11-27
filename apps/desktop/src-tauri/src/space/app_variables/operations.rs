use super::mutations::{self, Mutation};
use super::{
    self as app_variables, AppVariableOwnerContext, VariableScope, config_dir, run_locked,
    storage_error,
};
use crate::AppError;
use crate::runtime::{LocalRuntime, RuntimeSignals};
use crate::space::settings::AppSettingsState;
use std::path::Path;
use svode_core::apps::manifest::{read_and_validate_manifest, resolve_app_owner};
use svode_core::system_path;
use svode_core::variables::{self as core, DeviceSecretStore, Service, SourceOwner};
use svode_runtime::signals::{Signal, VariablesChange};
use svode_runtime::variables::{
    AppVariableBindingInput, AppVariableContextInput, AppVariablesCatalog, RemoveAppVariableInput,
    SecretStoreLocation, UpsertAppVariableInput, VariableMutationResult, VariableOperations,
    VariableRecoveryResult,
};
use tauri::{AppHandle, Manager};

impl VariableOperations for LocalRuntime<'_> {
    async fn get_app_variables(
        &self,
        context: Option<AppVariableContextInput>,
        scope: Option<VariableScope>,
        include_global: Option<bool>,
    ) -> Result<AppVariablesCatalog, AppError> {
        let app = self.app;
        let state = app.state::<AppSettingsState>();
        let config = config_dir(app)?;
        run_locked(&state, move || {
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
        let app = self.app;
        let active = DeviceSecretStore::new(&config_dir(app)?).active();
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
        let app = self.app;
        let state = app.state::<AppSettingsState>();
        let mutation = run_mutation(
            app,
            &state,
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
        let app = self.app;
        let state = app.state::<AppSettingsState>();
        let mutation = run_mutation(
            app,
            &state,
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
        let app = self.app;
        let state = app.state::<AppSettingsState>();
        let mutation = run_mutation(app, &state, scope, source, |owner, secrets| {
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
        let app = self.app;
        let state = app.state::<AppSettingsState>();
        let config = config_dir(app)?;
        run_locked(&state, move || {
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
        super::publish_variables_changed(app);
        Ok(())
    }
}

async fn run_mutation(
    app: &AppHandle,
    state: &AppSettingsState,
    scope: Option<VariableScope>,
    source: SourceOwner,
    operation: impl FnOnce(&core::Owner, &DeviceSecretStore) -> Result<Option<core::Change>, AppError>
    + Send
    + 'static,
) -> Result<Mutation, AppError> {
    let config = config_dir(app)?;
    let secrets = DeviceSecretStore::new(&config);
    let project = scope
        .as_ref()
        .map(|s| std::path::PathBuf::from(&s.project_path));
    let result = async {
        let owner = run_locked(state, move || {
            Ok(app_variables::owner(&config, scope.as_ref(), &source)?)
        })
        .await?;
        if let (Some(project), Ok(path)) = (project.as_deref(), owner.scope_path()) {
            crate::git::delivery::repair_scope_best_effort(app, project, path).await;
        }
        let write_owner = owner.clone();
        let git = app.state::<crate::git::GitState>();
        mutations::apply(
            &owner,
            project.as_deref(),
            &git,
            run_locked(state, move || operation(&write_owner, &secrets)),
            |_cli, space, repo| crate::git::delivery::publish_commit(app, space, repo),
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
    app.state::<RuntimeSignals>()
        .publish(&Signal::variables(change));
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

//! Field ownership for settings, catalogues and Routine commands. The
//! adapter only converts individual physical paths and opaque device keys.

use serde_json::{Map, Value, json};
use svode_protocol::{Capability, RequestAddress, RuntimeError, routing::OperationRouting};
use uuid::Uuid;

use crate::project::{Keys, Project};

pub trait Addresses: Keys {
    fn decode_related(&self, value: &mut Value, kind: &str) -> Result<(), RuntimeError>;
    fn repository(&self, value: &mut Value);
    fn local_agent_path(&self, path: &str) -> String;
    fn host_artifact(&self, root: &str, path: &str) -> Result<String, RuntimeError>;
    fn absolute(&self, path: &str) -> bool;
    fn catalogue_path<'a>(&self, path: &'a str) -> &'a str;
    fn admits_catalogue(&self, path: &str, standalone: Option<&str>) -> bool;
}

impl<K: Addresses> Project<'_, K> {
    pub fn settings_params(
        &self,
        declaration: OperationRouting,
        target: &RequestAddress,
        params: &mut Map<String, Value>,
        capabilities: &[Capability],
    ) -> Result<Option<String>, RuntimeError> {
        let operation = declaration.name;
        if operation == "routines_dispatch_manual" {
            // Negotiate on the channel carrying this attempt. A reconnect
            // may have replaced the server that returned the warning.
            if capabilities.contains(&Capability::RoutineRestartConfirmation) {
                params.insert("supportsConfirmation".into(), json!(true));
            } else if params.contains_key("confirmedPreviousRunId") {
                return Err(RuntimeError::CapabilityUnavailable);
            } else {
                params.remove("supportsConfirmation");
            }
        }

        self.un_scope_storage_call(operation, params, declaration.capability)?;
        if self.is_external() {
            if matches!(
                operation,
                "content_source_issue" | "content_source_web_issue"
            ) && let Some(item) = params.get_mut("itemId")
                && !item.is_null()
            {
                self.0.decode_related(item, "context-item")?;
            }
            if matches!(
                operation,
                "agent_context_list_skill_files" | "agent_context_read_skill_file"
            ) {
                let item = params
                    .get_mut("itemId")
                    .ok_or(RuntimeError::AddressDenied)?;
                self.0.decode_related(item, "context-item")?;
            }
            if matches!(
                operation,
                "actors_apply_mutation" | "actors_save_mailmap" | "agent_actors_save_catalog"
            ) {
                let review = params
                    .get_mut("review")
                    .ok_or(RuntimeError::AddressDenied)?;
                self.0
                    .decode_related(&mut review["repositoryId"], "repository")?;
                if operation == "agent_actors_save_catalog" {
                    self.0
                        .decode_related(&mut review["ownerPath"], "actor-owner-review")?;
                }
            }
            if matches!(
                declaration.capability,
                Capability::Routines | Capability::RoutineDefinitions
            ) && let Some(id) = params.get_mut("spaceId")
            {
                let key = id.as_str().ok_or(RuntimeError::AddressDenied)?;
                // Root SpaceInfo.id is the opaque project key, not a child
                // Space key. Resolve both owner fields against the same copy.
                // The legacy literal root is valid only for its exact root target.
                let RequestAddress::Space { project, space_id } = target else {
                    return Err(RuntimeError::AddressDenied);
                };
                let issued = if key == "root" {
                    None
                } else {
                    self.0.space_id(key)?
                };
                if project != self.0.address() || &issued != space_id {
                    return Err(RuntimeError::AddressDenied);
                }
                *id = json!(space_id.as_deref().unwrap_or("root"));
            }
        } else if declaration.capability == Capability::Routines
            && let Some(id) = params.get_mut("spaceId")
        {
            // Local SpaceInfo names the root by project ID. Execution and
            // history share the scheduler's "root" owner, including Collections.
            let RequestAddress::Space { project, space_id } = target else {
                return Err(RuntimeError::AddressDenied);
            };
            let issued = id.as_str().ok_or(RuntimeError::AddressDenied)?;
            match space_id {
                None if issued == project.project_id || issued == "root" => *id = json!("root"),
                Some(child) if issued == child => {}
                _ => return Err(RuntimeError::AddressDenied),
            }
        }
        let standalone_space = (operation == "agent_actors_get"
            && params
                .get("standalone")
                .and_then(Value::as_bool)
                .unwrap_or(false))
        .then(|| self.space_path(target))
        .flatten();
        Ok(standalone_space)
    }

    pub fn settings_error(&self, error: &mut RuntimeError) {
        if self.is_external()
            && let RuntimeError::Operation { code, evidence } = error
            && code == "variables_problem"
        {
            self.scope_variable_owner(&mut evidence["problem"]["owner"]);
        }
    }

    pub fn settings_result(
        &self,
        operation: &str,
        value: &mut Value,
        standalone_space: Option<&str>,
        instance: Uuid,
    ) -> Result<(), RuntimeError> {
        self.scope_catalogue(operation, value, standalone_space)?;
        self.scope_storage_result(operation, value);
        let instance = json!(instance);
        if matches!(
            operation,
            "actors_get_catalog"
                | "actors_refresh_catalog"
                | "actors_get_activity"
                | "agent_context_get_items"
                | "agent_context_refresh_items"
        ) {
            value["runtimeInstanceId"] = instance;
        } else if operation == "actors_apply_mutation"
            && let Some(catalog) = value.get_mut("catalog")
        {
            catalog["runtimeInstanceId"] = instance;
        }
        Ok(())
    }

    fn scope_review(&self, review: &mut Value) {
        self.0.repository(review);
        if let Some(path) = review["ownerPath"].as_str() {
            review["ownerPath"] = json!(self.0.related("actor-owner-review", path));
        }
    }

    fn scope_context_item(&self, item: &mut Value) -> Result<(), RuntimeError> {
        let id = item["id"].as_str().ok_or(RuntimeError::AddressDenied)?;
        item["id"] = json!(self.0.related("context-item", id));
        // A host path is evidence for display; any action that would use it as
        // a local filesystem path is fenced and uses the opaque item handle instead.
        if let Some(components) = item["components"].as_array_mut() {
            for component in components {
                self.scope_context_item(component)?;
            }
        }
        Ok(())
    }

    fn scope_routine_snapshot(&self, snapshot: &mut Value) {
        if let Some(id) = snapshot["owner"]["spaceId"].as_str() {
            snapshot["owner"]["spaceId"] = json!(if id == "root" {
                self.0.root()
            } else {
                self.0.space_key(id)
            });
        }
    }

    fn scope_agent_actor_result(
        &self,
        value: &mut Value,
        standalone_space: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let host_project = value["projectPath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?
            .to_owned();
        if !self.is_external() && !self.0.admits_catalogue(&host_project, standalone_space) {
            return Err(RuntimeError::AddressDenied);
        }
        let scope = |path: &str| {
            let path = self.0.catalogue_path(path);
            if let Some(space) = standalone_space {
                // The owner is read as an independent catalogue (not inherited).
                return (path == host_project)
                    .then_some(space.to_owned())
                    .ok_or(RuntimeError::AddressDenied);
            }
            self.0.host_artifact(&host_project, path)
        };
        for pointer in [
            "/resolution/actors",
            "/resolution/diagnostics",
            "/references",
            "/diagnostics",
        ] {
            if let Some(rows) = value.pointer_mut(pointer).and_then(Value::as_array_mut) {
                for row in rows {
                    if let Some(path) = row["ownerPath"].as_str() {
                        row["ownerPath"] = if pointer.ends_with("diagnostics") {
                            json!(scope(path).unwrap_or_else(|_| if self.is_external() {
                                self.0.related("diagnostic-owner", path)
                            } else {
                                path.to_owned()
                            }))
                        } else {
                            json!(scope(path)?)
                        };
                    }
                    if let Some(path) = row["path"].as_str() {
                        // Reference paths may already be relative. Keep those
                        // portable paths and scope actual host absolute paths.
                        let path = self.0.catalogue_path(path);
                        if self.0.absolute(path) {
                            row["path"] = if pointer.ends_with("diagnostics") {
                                json!(self.0.host_artifact(&host_project, path).unwrap_or_else(
                                    |_| {
                                        if self.is_external() {
                                            self.0.related("diagnostic-path", path)
                                        } else {
                                            path.to_owned()
                                        }
                                    }
                                ))
                            } else {
                                json!(self.0.host_artifact(&host_project, path)?)
                            };
                        }
                    }
                }
            }
        }
        if let Some(fingerprints) = value
            .get_mut("ownerFingerprints")
            .and_then(Value::as_object_mut)
        {
            let raw = std::mem::take(fingerprints);
            for (path, version) in raw {
                if fingerprints.insert(scope(&path)?, version).is_some() {
                    return Err(RuntimeError::AddressDenied);
                }
            }
        }
        value["projectPath"] = json!(
            standalone_space
                .map(str::to_owned)
                .unwrap_or_else(|| self.0.root())
        );
        Ok(())
    }

    fn scope_catalogue(
        &self,
        operation: &str,
        value: &mut Value,
        standalone_space: Option<&str>,
    ) -> Result<(), RuntimeError> {
        if !self.is_external() {
            match operation {
                "agent_actors_get" | "agent_actors_preview_delete_references" => {
                    self.scope_agent_actor_result(value, standalone_space)?;
                }
                "agent_context_get_items" | "agent_context_refresh_items" => {
                    // Keep the raw Skill handle and its server evidence;
                    // only the selected surface's root paths are projected.
                    let root = value["projectRoot"]
                        .as_str()
                        .ok_or(RuntimeError::AddressDenied)?;
                    if !self.0.is_root_key(root) {
                        return Err(RuntimeError::AddressDenied);
                    }
                    value["projectRoot"] = json!(self.0.root());
                    for field in ["targetRoot", "repositoryRoot"] {
                        let path = value[field].as_str().ok_or(RuntimeError::AddressDenied)?;
                        value[field] = json!(self.0.local_agent_path(path));
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        match operation {
            "actors_get_catalog" | "actors_refresh_catalog" | "actors_get_activity" => {
                self.0.repository(value)
            }
            "actors_apply_mutation" => {
                if let Some(catalog) = value.get_mut("catalog") {
                    self.0.repository(catalog);
                }
            }
            "actors_preview_mutation"
            | "actors_get_mailmap_save_review"
            | "agent_actors_get_catalog_save_review" => {
                if let Some(review) = value.get_mut("review") {
                    self.scope_review(review);
                }
            }
            "agent_actors_get" | "agent_actors_preview_delete_references" => {
                self.scope_agent_actor_result(value, standalone_space)?
            }
            "agent_context_get_items" | "agent_context_refresh_items" => {
                let project = value["projectRoot"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned();
                for field in ["targetRoot", "repositoryRoot"] {
                    let path = value[field].as_str().ok_or(RuntimeError::AddressDenied)?;
                    value[field] = json!(self.0.host_artifact(&project, path)?);
                }
                value["projectRoot"] = json!(self.0.root());
                if let Some(items) = value["items"].as_array_mut() {
                    for item in items {
                        self.scope_context_item(item)?;
                    }
                }
            }
            "agent_context_list_skill_files" => {
                if let Some(files) = value["files"].as_array_mut() {
                    for file in files {
                        if let Some(path) = file["canonicalPath"].as_str() {
                            file["canonicalPath"] = json!(self.0.related("context-file", path));
                        }
                    }
                }
            }
            "routines_list" | "routines_refresh" => self.scope_routine_snapshot(value),
            "routines_create" | "routines_update" | "routines_delete" => {
                if let Some(snapshot) = value.get_mut("snapshot") {
                    self.scope_routine_snapshot(snapshot);
                }
                if let Some(conflict) = value.get_mut("conflict") {
                    self.scope_routine_snapshot(conflict);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn un_scope_variable_owner(&self, owner: &mut Value) -> Result<(), RuntimeError> {
        if owner["scope"] == "space" {
            self.un_scope_space_id(&mut owner["id"])?;
        }
        Ok(())
    }

    fn un_scope_variable_scope(&self, scope: &mut Value) -> Result<(), RuntimeError> {
        if let Some(project) = scope.get("projectPath").and_then(Value::as_str)
            && !self.0.is_root_key(project)
        {
            return Err(RuntimeError::AddressDenied);
        }
        if let Some(id) = scope.get_mut("spaceId") {
            self.un_scope_space_id(id)?;
        }
        Ok(())
    }

    fn un_scope_bindings(&self, bindings: &mut Value) -> Result<(), RuntimeError> {
        if !bindings.is_null() {
            for field in ["accessKey", "secretKey"] {
                if let Some(source) = bindings.get_mut(field) {
                    self.un_scope_variable_owner(&mut source["owner"])?;
                }
            }
        }
        Ok(())
    }

    fn un_scope_storage_call(
        &self,
        operation: &str,
        params: &mut Map<String, Value>,
        capability: Capability,
    ) -> Result<(), RuntimeError> {
        match capability {
            Capability::Storage => {
                if let Some(id) = params.get_mut("spaceId") {
                    self.un_scope_space_id(id)?;
                }
                for field in ["s3Bindings", "bindings"] {
                    if let Some(bindings) = params.get_mut(field) {
                        self.un_scope_bindings(bindings)?;
                    }
                }
            }
            Capability::Variables => {
                for field in ["context", "scope"] {
                    if let Some(scope) = params.get_mut(field) {
                        self.un_scope_variable_scope(scope)?;
                    }
                }
                if let Some(input) = params.get_mut("input") {
                    for field in ["scope", "context"] {
                        if let Some(scope) = input.get_mut(field) {
                            self.un_scope_variable_scope(scope)?;
                        }
                    }
                    if let Some(source) = input.get_mut("source").filter(|source| !source.is_null())
                    {
                        self.un_scope_variable_owner(&mut source["owner"])?;
                    }
                }
                if operation == "recover_app_variables" {
                    if let Some(source) = params.get_mut("source") {
                        self.un_scope_variable_owner(source)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn scope_variable_owner(&self, owner: &mut Value) {
        if owner["scope"] == "space"
            && let Some(id) = owner["id"].as_str()
        {
            owner["id"] = json!(self.0.space_key(id));
        }
    }

    fn scope_storage_result(&self, operation: &str, value: &mut Value) {
        if !self.is_external() {
            return;
        }
        match operation {
            "app_process_control_host" => {
                if let Some(problem) = value.get_mut("variablesProblem") {
                    self.scope_variable_owner(&mut problem["owner"]);
                }
            }
            "list_assets" => {
                if let Some(rows) = value.as_array_mut() {
                    for row in rows {
                        if let Some(id) = row["id"].as_str() {
                            row["id"] = json!(self.0.related("asset", id));
                        }
                    }
                }
            }
            "get_assets_config" => {
                if let Some(id) = value["ownerSpaceId"].as_str() {
                    value["ownerSpaceId"] = json!(self.0.space_key(id));
                }
            }
            "get_s3_bindings" => {
                for field in ["accessKey", "secretKey"] {
                    if let Some(source) = value["bindings"].get_mut(field) {
                        self.scope_variable_owner(&mut source["owner"]);
                    }
                }
            }
            "get_app_variables" => {
                self.scope_variable_owner(&mut value["defaultOwner"]);
                if let Some(owners) = value["owners"].as_array_mut() {
                    for owner in owners {
                        if owner["owner"]["scope"] == "project" {
                            owner["label"] = json!(self.0.root());
                        }
                        self.scope_variable_owner(&mut owner["owner"]);
                        if !owner["problem"].is_null() {
                            self.scope_variable_owner(&mut owner["problem"]["owner"]);
                        }
                    }
                }
                if let Some(entries) = value["entries"].as_array_mut() {
                    for entry in entries {
                        if entry["source"]["owner"]["scope"] == "project" {
                            entry["ownerLabel"] = json!(self.0.root());
                        }
                        self.scope_variable_owner(&mut entry["source"]["owner"]);
                    }
                }
                if let Some(context) = value["context"].as_array_mut() {
                    for reference in context {
                        self.scope_variable_owner(&mut reference["source"]["owner"]);
                    }
                }
                // usedIn.ownerDirectory and problem.file are display evidence for
                // this host, never client filesystem targets.
            }
            "upsert_app_variable" | "remove_app_variable" | "recover_app_variables" => {
                if let Some(effects) = value["effects"].as_array_mut() {
                    for effect in effects {
                        if let Some(path) = effect["ownerPath"].as_str() {
                            effect["ownerPath"] = json!(self.0.related("variable-owner", path));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

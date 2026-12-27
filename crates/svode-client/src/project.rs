//! Projection rules for one selected or explicitly addressed copy.
//! The adapter supplies the device spelling of keys and verifies local paths.
use crate::targets::ProjectCopy;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use svode_protocol::{
    Capability, RequestAddress, RuntimeError,
    routing::{OperationRouting, Scope, TargetAddress},
};

pub trait Keys: ProjectCopy {
    fn root(&self) -> String;
    fn is_root_key(&self, key: &str) -> bool;
    fn space_id(&self, key: &str) -> Result<Option<String>, RuntimeError>;
    fn space_key(&self, id: &str) -> String;
    fn issued_path(&self, id: &str) -> Option<String>;
    fn absolute(&self, path: &str) -> bool;
    fn folder_space(&self, relative: &str) -> Option<String>;
    fn child_id(&self, key: &str) -> Result<String, RuntimeError>;
    fn related(&self, kind: &str, id: &str) -> String;
    fn local_path(&self, path: &str) -> Result<String, RuntimeError>;
    fn relative(&self, path: &str) -> Result<String, RuntimeError>;
    fn artifact(&self, path: &str) -> Result<String, RuntimeError>;
}

/// Agent paths are host observations. Keep exact out-of-project evidence
/// and use the selected local alias only for paths inside the admitted copy.
pub trait AgentPaths: Keys {
    fn host_artifact(&self, root: &str, path: &str) -> Result<String, RuntimeError>;
    fn local_agent_path(&self, path: &str) -> String {
        self.relative(path)
            .and_then(|relative| self.artifact(&relative))
            .unwrap_or_else(|_| path.to_owned())
    }
}

#[derive(Default)]
pub struct Spaces {
    pub keys: HashMap<String, String>,
    pub folders: HashMap<String, String>,
}

/// Select the effect before the adapter starts any transport work.
pub enum Plan<'a> {
    ReleaseWatch(&'a str),
    ReadPage(Option<String>, &'a str),
    VersionGroups(OperationRouting, Vec<RequestAddress>),
    Call(OperationRouting, RequestAddress),
}

pub struct Project<'a, K>(pub &'a K);

impl<K: Keys> Project<'_, K> {
    pub(crate) fn is_external(&self) -> bool {
        self.0.session().is_some()
    }

    pub fn space_path(&self, target: &RequestAddress) -> Option<String> {
        match target {
            RequestAddress::Space { project, space_id } if project == self.0.address() => {
                match space_id {
                    Some(id) => self.0.issued_path(id),
                    None => Some(self.0.root()),
                }
            }
            _ => None,
        }
    }

    /// The caller refreshes membership before projecting a newly issued Space.
    pub fn signal(
        &self,
        route: crate::signals::Route,
        address: &RequestAddress,
        name: &str,
        mut evidence: Value,
    ) -> Option<Value>
    where
        K: AgentPaths,
    {
        use crate::signals::Route;
        match route {
            Route::Host => evidence = Value::Null,
            Route::Actors | Route::AgentActors | Route::Context => {
                let root = evidence["projectPath"].as_str()?;
                if route == Route::Actors {
                    self.repository(&mut evidence);
                } else {
                    let field = if route == Route::AgentActors {
                        "ownerPath"
                    } else {
                        "spacePath"
                    };
                    evidence[field] =
                        json!(self.0.host_artifact(root, evidence[field].as_str()?).ok()?);
                }
                evidence["projectPath"] = json!(self.0.root());
            }
            Route::Git | Route::Repository | Route::Assets | Route::Lfs => {
                return self.git_signal(route, address, name, evidence);
            }
            Route::Attachments => {
                evidence["spacePath"] = json!(self.space_path(address)?);
                evidence["projectPath"] = json!(self.0.root());
            }
            Route::Process => {
                evidence = json!({"projectPath":self.0.root(),"ownerDirectory":self.0.artifact(evidence["ownerPath"].as_str()?).ok()?})
            }
            Route::Project => evidence = json!({"projectPath":self.0.root()}),
            Route::Space => evidence["space"] = json!(self.space_path(address)?),
            Route::Membership => {
                evidence["projectPath"] = json!(self.0.root());
                if name == "space:added" {
                    evidence["spacePath"] =
                        json!(self.0.issued_path(evidence["spaceId"].as_str()?)?);
                }
                if self.is_external() && name != "spaces:list_changed" {
                    evidence["spaceId"] = json!(self.0.space_key(evidence["spaceId"].as_str()?));
                }
            }
            _ => return None,
        }
        Some(json!({"name":name,"payload":evidence}))
    }

    /// Choose a candidate copy. This does not grant access: target() checks
    /// the complete address and the device still verifies local paths.
    pub fn matches(
        &self,
        target: &TargetAddress,
        route: OperationRouting,
        contains: impl Fn(&str) -> bool,
        external_key: impl Fn(&str) -> bool,
    ) -> bool {
        use TargetAddress as A;
        match target {
            A::Host => matches!(
                route.capability,
                Capability::AgentSessions
                    | Capability::DeviceAgents
                    | Capability::AgentContext
                    | Capability::Actors
                    | Capability::Mcp
                    | Capability::Variables
                    | Capability::Git
            ),
            A::Project(path) | A::AgentWorkdir(path) => contains(path),
            A::Space { space, project } | A::SpaceConfig { space, project } => {
                contains(space) || project.as_deref().is_some_and(contains)
            }
            A::DocumentPair { source, target } => {
                self.0.relative(source).is_ok() || self.0.relative(target).is_ok()
            }
            A::SpaceSet(keys) => keys.iter().any(|key| contains(key)),
            A::ReleaseSpace(path) if self.is_external() => external_key(path),
            A::ReleaseSpace(path) => contains(path),
        }
    }

    /// The native preflight also validates typed parameters. Releases must
    /// work for an issued Space key even if the Space has since disappeared.
    pub fn plan<'a>(
        &self,
        operation: &str,
        params: &'a Value,
        preflight: impl FnOnce(&str, &Value) -> Result<(OperationRouting, TargetAddress), RuntimeError>,
    ) -> Result<Plan<'a>, RuntimeError> {
        use svode_protocol::routing::operations;
        crate::apps::admit_call(operation, self.is_external())?;
        if operation == operations::unwatch_space.name {
            return Ok(Plan::ReleaseWatch(
                params["space"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?,
            ));
        }
        let (route, address) = preflight(operation, params)?;
        if route.name == operations::git_close_version_groups.name {
            return Ok(Plan::VersionGroups(route, self.version_groups(address)?));
        }
        let target = self.target(route, address)?;
        if route.name == operations::read_page.name {
            let RequestAddress::Space { space_id, .. } = target else {
                return Err(RuntimeError::AddressDenied);
            };
            return Ok(Plan::ReadPage(
                space_id,
                params["path"].as_str().ok_or(RuntimeError::AddressDenied)?,
            ));
        }
        Ok(Plan::Call(route, target))
    }

    pub fn target(
        &self,
        route: OperationRouting,
        address: TargetAddress,
    ) -> Result<RequestAddress, RuntimeError> {
        use TargetAddress as A;
        if route.channel_fields.is_none() && !route.channel_stream {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let project = self.0.address().clone();
        let space = |key: &str| {
            Ok(RequestAddress::Space {
                project: project.clone(),
                space_id: self.0.space_id(key)?,
            })
        };
        match address {
            A::Host if route.scope != Scope::Project && route.capability != Capability::Mcp => {
                return Ok(RequestAddress::Host);
            }
            A::Host => {}
            A::Project(path) if self.0.is_root_key(&path) => {}
            A::Space {
                space: key,
                project,
            }
            | A::SpaceConfig {
                space: key,
                project,
            } => {
                if project.is_some_and(|p| !p.is_empty() && !self.0.is_root_key(&p)) {
                    return Err(RuntimeError::AddressDenied);
                }
                return space(&key);
            }
            A::SpaceSet(keys) if keys.len() == 1 => return space(&keys[0]),
            A::AgentWorkdir(key) | A::ReleaseSpace(key) => return space(&key),
            A::DocumentPair { source, target } => {
                self.0.relative(&source)?;
                self.0.relative(&target)?;
            }
            _ => return Err(RuntimeError::AddressDenied),
        }
        Ok(RequestAddress::Project { project })
    }

    /// An admitted local copy stores its overlay on this device. A missing
    /// capability or an unavailable remote owner never selects this mode.
    pub fn personal_view(&self, route: OperationRouting) -> Result<Option<Value>, RuntimeError> {
        if self.is_external() || route.capability != Capability::PersonalViewQuery {
            return Ok(None);
        }
        if route.name == "personal_view_read" {
            Ok(Some(json!({"owner":"client"})))
        } else {
            Err(RuntimeError::CapabilityUnavailable)
        }
    }

    pub fn params(
        &self,
        declaration: OperationRouting,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        let operation = declaration.name;
        match operation {
            "add_schema_column" => {
                if let Some(column) = params.get_mut("column") {
                    self.un_scope_relation_column(column)?;
                }
            }
            "update_schema_column" => {
                if let Some(patch) = params.get_mut("patch") {
                    self.un_scope_relation_column(patch)?;
                }
            }
            "change_schema_type" => {
                if let Some(strategy) = params.get_mut("conversionStrategy") {
                    self.un_scope_relation_column(strategy)?;
                }
            }
            _ => {}
        }
        if matches!(
            operation,
            "attachments_list"
                | "app_manifest_metadata"
                | "content_source_issue"
                | "content_source_web_issue"
                | "content_source_html_app_directory"
                | "app_process_status"
                | "app_process_control_host"
                | "reindex_space"
                | "delete_space"
                | "clone_missing_space"
                | "remove_missing_space"
        ) {
            if let Some(id) = params.get_mut("spaceId") {
                self.un_scope_space_id(id)?;
            }
        }
        if self.is_external() {
            for name in ["sourceSpaceId", "targetSpaceId"] {
                if matches!(operation, "resolve_doc_link" | "suggest_link_fix")
                    && let Some(value) = params.get_mut(name)
                {
                    self.un_scope_space_id(value)?;
                }
            }
            if operation == "reorder_spaces"
                && let Some(ids) = params
                    .get_mut("orderedSpaceIds")
                    .and_then(Value::as_array_mut)
            {
                for id in ids {
                    self.un_scope_space_id(id)?;
                }
            }
            if matches!(
                operation,
                "search_project_pages_by_title" | "get_knowledge_documents"
            ) {
                for field in ["scope", "filters"] {
                    if let Some(value) = params.get_mut(field) {
                        self.un_scope_index_filters(value)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn channel_params(
        &self,
        declaration: OperationRouting,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        for (field, _) in declaration.channel_fields.unwrap_or_default() {
            let mut owner = &mut *params;
            let mut pieces = field.split('.').peekable();
            while let Some(piece) = pieces.next() {
                if pieces.peek().is_none() {
                    owner.remove(piece);
                    break;
                }
                match owner.get_mut(piece) {
                    Some(Value::Object(nested)) => owner = nested,
                    None | Some(Value::Null) => break,
                    _ => return Err(RuntimeError::AddressDenied),
                }
            }
        }
        for field in declaration.relative_fields {
            let value = params.get_mut(*field).ok_or(RuntimeError::AddressDenied)?;
            *value = json!(
                self.0
                    .relative(value.as_str().ok_or(RuntimeError::AddressDenied)?)?
            );
        }
        Ok(())
    }

    pub fn result(
        &self,
        route: OperationRouting,
        value: &mut Value,
    ) -> Result<Option<Spaces>, RuntimeError> {
        let operation = route.name;
        if matches!(
            operation,
            "list_spaces" | "reorder_spaces" | "create_space" | "register_cloned_space"
        ) {
            let mut spaces = Spaces::default();
            let rows = if replaces_spaces(operation) {
                value
                    .as_array_mut()
                    .ok_or(RuntimeError::RuntimeUnavailable)?
                    .as_mut_slice()
            } else {
                std::slice::from_mut(value)
            };
            for row in rows {
                let id = row["id"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned();
                let key = if self.is_external() {
                    let key = self.0.space_key(&id);
                    row["id"] = json!(&key);
                    key
                } else {
                    self.0
                        .local_path(row["path"].as_str().ok_or(RuntimeError::AddressDenied)?)?
                };
                if let Some(folder) = row["relativePath"].as_str() {
                    spaces.folders.insert(id.clone(), folder.to_owned());
                }
                row["path"] = json!(&key);
                spaces.keys.insert(id, key);
            }
            return Ok(Some(spaces));
        }
        self.scope_collection_result(operation, value);
        if self.is_external() && route.capability == Capability::Pages {
            self.scope_page_result(operation, value);
        }
        self.scope_structure_index_result(operation, value)?;
        Ok(None)
    }

    fn scope_collection_schema(&self, schema: &mut Value) {
        if !self.is_external() {
            return;
        }
        let Some(columns) = schema.get_mut("columns").and_then(Value::as_array_mut) else {
            return;
        };
        for column in columns {
            if let Some(scope) = column.get_mut("relation_scope")
                && scope["type"] == "space"
                && let Some(id) = scope["id"].as_str()
            {
                scope["id"] = json!(self.0.space_key(id));
            }
        }
    }

    fn scope_collection_result(&self, operation: &str, value: &mut Value) {
        match operation {
            "get_page_schema" | "change_schema_type" => {
                if let Some(schema) = value.get_mut("schema") {
                    self.scope_collection_schema(schema);
                }
            }
            // Only schema-valued operations; never rewrite user Page fields.
            "get_collection_schema"
            | "set_default_template"
            | "reorder_templates"
            | "add_view"
            | "rename_view"
            | "update_view"
            | "delete_view"
            | "duplicate_view"
            | "reorder_views"
            | "add_schema_column"
            | "normalize_unique_id_counter"
            | "rename_schema_column"
            | "update_schema_column"
            | "delete_schema_column"
            | "add_option"
            | "rename_option"
            | "delete_option"
            | "update_option"
            | "promote_orphan"
            | "update_system_field_label" => self.scope_collection_schema(value),
            _ => {}
        }
    }

    fn un_scope_relation_column(&self, column: &mut Value) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Ok(());
        }
        if let Some(scope) = column.get_mut("relation_scope")
            && scope["type"] == "space"
        {
            let key = scope["id"].as_str().ok_or(RuntimeError::AddressDenied)?;
            scope["id"] = json!(self.0.child_id(key)?);
        }
        Ok(())
    }

    pub fn un_scope_space_id(&self, value: &mut Value) -> Result<(), RuntimeError> {
        if self.is_external() && !value.is_null() {
            let key = value.as_str().ok_or(RuntimeError::AddressDenied)?;
            *value = json!(self.0.child_id(key)?);
        }
        Ok(())
    }

    fn un_scope_index_filters(&self, value: &mut Value) -> Result<(), RuntimeError> {
        match value {
            Value::Object(fields) => {
                if let Some(id) = fields.get_mut("spaceId") {
                    self.un_scope_space_id(id)?;
                }
                for child in fields.values_mut() {
                    self.un_scope_index_filters(child)?;
                }
            }
            Value::Array(children) => {
                for child in children {
                    self.un_scope_index_filters(child)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn scope_index_source(&self, source: &mut Value) {
        if let Some(raw) = source["spaceId"].as_str() {
            source["spaceId"] = json!(self.0.space_key(raw));
        }
    }

    fn scope_knowledge_sources(&self, value: &mut Value) {
        for (list, sources) in [
            ("nodes", &["source"][..]),
            ("edges", &["source", "target"][..]),
            ("searchItems", &["source"][..]),
        ] {
            if let Some(rows) = value[list].as_array_mut() {
                for row in rows {
                    for field in sources {
                        if let Some(source) = row.get_mut(*field) {
                            self.scope_index_source(source);
                        }
                    }
                    if let Some(provenance) = row.get_mut("provenance")
                        && let Some(id) = provenance["effectiveSpaceId"].as_str()
                    {
                        provenance["effectiveSpaceId"] = json!(self.0.space_key(id));
                    }
                }
            }
        }
        for list in ["freshness", "diagnostics"] {
            if let Some(rows) = value[list].as_array_mut() {
                for row in rows {
                    self.scope_index_source(row);
                }
            }
        }
    }

    fn scope_structure_index_result(
        &self,
        operation: &str,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        match operation {
            "search_project_files" => {
                for path in value.as_array_mut().ok_or(RuntimeError::AddressDenied)? {
                    *path = json!(
                        self.0
                            .artifact(path.as_str().ok_or(RuntimeError::AddressDenied)?)?
                    );
                }
            }
            "resolve_doc_link" if !self.is_external() => {
                if let Some(path) = value["targetSpacePath"].as_str() {
                    value["targetSpacePath"] = json!(self.0.local_path(path)?);
                }
            }
            "search_project_pages_by_title" if !self.is_external() => {
                if let Some(items) = value["items"].as_array_mut() {
                    for item in items {
                        let path = item["spacePath"]
                            .as_str()
                            .ok_or(RuntimeError::AddressDenied)?;
                        item["spacePath"] = json!(self.0.local_path(path)?);
                    }
                }
            }
            "resolve_doc_link" if self.is_external() => {
                let key = value["targetSpaceId"]
                    .as_str()
                    .map(|id| self.0.space_key(id));
                if !value["targetSpacePath"].is_null() {
                    value["targetSpacePath"] = json!(key.clone().unwrap_or_else(|| self.0.root()));
                }
                value["targetSpaceId"] = json!(key);
            }
            "search_project_pages_by_title" if self.is_external() => {
                if let Some(items) = value["items"].as_array_mut() {
                    for item in items {
                        let key = item["spaceId"].as_str().map(|id| self.0.space_key(id));
                        item["spacePath"] = json!(key.clone().unwrap_or_else(|| self.0.root()));
                        item["spaceId"] = json!(key);
                        if let Some(id) = item["id"].as_str() {
                            item["id"] = json!(self.0.related("search", id));
                        }
                    }
                }
            }
            "get_knowledge_documents" if self.is_external() => {
                self.scope_knowledge_sources(value);
                for (list, fields) in [
                    ("nodes", &["id"][..]),
                    ("edges", &["sourceId", "targetId"][..]),
                    ("searchItems", &["nodeId"][..]),
                ] {
                    if let Some(rows) = value[list].as_array_mut() {
                        for row in rows {
                            for field in fields {
                                if let Some(id) = row[*field].as_str() {
                                    row[*field] = json!(self.0.related("knowledge", id));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn scope_page_result(&self, operation: &str, value: &mut Value) {
        let (sources, key) = match operation {
            "write_page_body" | "restore_page_file" => {
                (value.get_mut("modified_sources"), "spaceId")
            }
            "get_backlinks" => (Some(value), "sourceSpaceId"),
            _ => return,
        };
        if let Some(sources) = sources.and_then(Value::as_array_mut) {
            for source in sources {
                if let Some(id) = source[key].as_str() {
                    source[key] = json!(self.0.space_key(id));
                }
            }
        }
    }
}

pub fn replaces_spaces(operation: &str) -> bool {
    matches!(operation, "list_spaces" | "reorder_spaces")
}

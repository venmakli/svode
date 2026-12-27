//! Device representation of the keys bound to one admitted project.
use super::{RemoteProject, decode, linked_sessions::NavigationAdmission};
use crate::runtime::copy_address::{is_remote_key, navigation_session_ref, related_key, space_key};
use serde_json::Value;
use std::path::Path;
use svode_client::{
    navigation::SessionKeys,
    project::{AgentPaths, Keys, Project, replaces_spaces},
};
use svode_protocol::{
    ProjectAddress, RuntimeError,
    routing::{OperationRouting, operations},
};
use svode_runtime::{channel::ChannelClient, projects::SpaceInfo};

impl Keys for RemoteProject {
    fn root(&self) -> String {
        self.root_key()
    }
    fn is_root_key(&self, key: &str) -> bool {
        self.is_root(Path::new(key))
    }
    fn space_id(&self, key: &str) -> Result<Option<String>, RuntimeError> {
        self.issued_space_id(Path::new(key))
    }
    fn space_key(&self, id: &str) -> String {
        space_key(&self.address, id)
    }
    fn issued_path(&self, id: &str) -> Option<String> {
        self.spaces.lock().unwrap().get(id).cloned()
    }
    fn absolute(&self, path: &str) -> bool {
        path.starts_with('/') || super::settings::drive_absolute(path)
    }
    fn folder_space(&self, relative: &str) -> Option<String> {
        self.space_folders
            .lock()
            .unwrap()
            .iter()
            .find_map(|(id, folder)| (relative == folder).then(|| id.clone()))
    }
    fn child_id(&self, key: &str) -> Result<String, RuntimeError> {
        self.spaces
            .lock()
            .unwrap()
            .iter()
            .find(|(_, issued)| issued.as_str() == key)
            .map(|(id, _)| id.clone())
            .ok_or(RuntimeError::AddressDenied)
    }
    fn related(&self, kind: &str, id: &str) -> String {
        related_key(&self.address, kind, id)
    }
    fn local_path(&self, path: &str) -> Result<String, RuntimeError> {
        Ok(self
            .root
            .join(self.relative(Path::new(path))?)
            .to_string_lossy()
            .into_owned())
    }
    fn relative(&self, path: &str) -> Result<String, RuntimeError> {
        self.relative_wire(path)
    }
    fn artifact(&self, path: &str) -> Result<String, RuntimeError> {
        self.artifact_key(path)
    }
}

impl AgentPaths for RemoteProject {
    fn host_artifact(&self, root: &str, path: &str) -> Result<String, RuntimeError> {
        self.scope_host_artifact(root, path)
    }
}

impl RemoteProject {
    pub(super) fn project_result(
        &self,
        route: OperationRouting,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        let replace = replaces_spaces(route.name);
        if replace {
            for row in value.as_array().ok_or(RuntimeError::RuntimeUnavailable)? {
                decode::<SpaceInfo>(row.clone())?;
            }
        }
        if let Some(update) = Project(self).result(route, value)? {
            let mut keys = self.spaces.lock().unwrap();
            let mut folders = self.space_folders.lock().unwrap();
            if replace {
                *keys = update.keys;
                *folders = update.folders;
            } else {
                keys.extend(update.keys);
                folders.extend(update.folders);
            }
        }
        Ok(())
    }

    pub(super) fn install_spaces(&self, value: &mut Value) -> Result<(), RuntimeError> {
        self.project_result(operations::list_spaces, value)
    }
}

pub(super) struct NavigationKeys<'a> {
    pub project: &'a RemoteProject,
    pub client: &'a ChannelClient,
    pub operation: &'a str,
    pub admission: Option<&'a NavigationAdmission>,
}

impl SessionKeys for NavigationKeys<'_> {
    fn owner(&self, kind: &str, key: &str) -> Result<Option<ProjectAddress>, RuntimeError> {
        if !is_remote_key(key) {
            return Ok(None);
        }
        navigation_session_ref(key, kind)
            .map(|(project, _)| Some(project))
            .ok_or(RuntimeError::AddressDenied)
    }
    fn permits(&self, kind: &str, key: &str) -> bool {
        self.admission.is_some_and(|permit| {
            permit.permits_reference(&self.project.address, self.operation, kind, key)
        })
    }
    fn decode(&self, kind: &str, value: &mut Value) -> Result<(), RuntimeError> {
        self.project
            .un_scope_agent_id(self.project.agent_owner(self.client), kind, value)
    }
    fn encode(&self, kind: &str, id: &str) -> String {
        self.project
            .scope_agent_id(self.project.agent_owner(self.client), kind, id)
    }
    fn decode_item(&self, value: &mut Value) -> Result<(), RuntimeError> {
        self.project.un_scope_related(value, "context-item")
    }
}

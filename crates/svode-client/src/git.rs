//! UI addressing and observation only. The server owns every Git effect.
pub mod credentials;
pub mod progress;

use crate::project::{Keys, Project};
use serde_json::{Map, Value, json};
use svode_protocol::{
    Capability, RequestAddress, RuntimeError,
    routing::{OperationRouting, TargetAddress},
};

impl<K: Keys> Project<'_, K> {
    pub(crate) fn version_groups(
        &self,
        address: TargetAddress,
    ) -> Result<Vec<RequestAddress>, RuntimeError> {
        let TargetAddress::SpaceSet(keys) = address else {
            return Err(RuntimeError::AddressDenied);
        };
        keys.into_iter()
            .map(|key| {
                Ok(RequestAddress::Space {
                    project: self.0.address().clone(),
                    space_id: self.0.space_id(&key)?,
                })
            })
            .collect()
    }

    pub fn git_params(
        &self,
        declaration: OperationRouting,
        target: &RequestAddress,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        let operation = declaration.name;
        if declaration.capability == Capability::Git {
            if operation == "git_retry_parent"
                && !params
                    .get("expectedParent")
                    .and_then(Value::as_str)
                    .is_some_and(|path| self.0.is_root_key(path))
            {
                return Err(RuntimeError::AddressDenied);
            }
            if operation == "git_set_remote"
                && self.is_external()
                && let Some(id) = params.get_mut("spaceId").filter(|value| !value.is_null())
            {
                let space_id = self
                    .0
                    .space_id(id.as_str().ok_or(RuntimeError::AddressDenied)?)?;
                if !matches!(target,RequestAddress::Space{project,space_id:issued} if project==self.0.address() && issued==&space_id)
                {
                    return Err(RuntimeError::AddressDenied);
                }
                *id = json!(space_id);
            }
        }

        Ok(())
    }

    pub fn clone_path(&self, operation: &str, params: &Map<String, Value>) -> Option<Value> {
        match operation {
            "git_clone_space" => params.get("targetPath"),
            "clone_missing_space" if self.is_external() => params.get("spaceId"),
            _ => None,
        }
        .cloned()
        .or_else(|| {
            if operation != "clone_missing_space" || self.is_external() {
                return None;
            }
            let id = params.get("spaceId")?.as_str()?;
            self.0.issued_path(id).map(Value::String)
        })
    }

    pub fn git_result(
        &self,
        capability: Capability,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        match capability {
            Capability::Git => self.git_evidence(value)?,
            Capability::RepositoryAccess => self.repository(value),
            _ => {}
        }
        Ok(())
    }

    pub fn git_error(&self, capability: Capability, mut error: RuntimeError) -> RuntimeError {
        if capability == Capability::Git {
            if let RuntimeError::Operation { evidence, .. } = &mut error
                && self.git_evidence(evidence).is_err()
            {
                return RuntimeError::AddressDenied;
            }
        } else {
            self.access_error(&mut error);
        }
        error
    }

    pub fn repository(&self, value: &mut Value) {
        if self.is_external()
            && let Some(id) = value["repositoryId"].as_str()
        {
            value["repositoryId"] = json!(self.0.related("repository", id));
        }
    }

    pub fn access_error(&self, error: &mut RuntimeError) {
        if self.is_external()
            && let RuntimeError::Operation { code, evidence } = error
            && code == "repository_access_denied"
        {
            self.repository(evidence);
            if let Some(blockers) = evidence["blockers"].as_array_mut() {
                for blocker in blockers {
                    self.repository(blocker);
                }
            }
        }
    }

    fn git_evidence(&self, value: &mut Value) -> Result<(), RuntimeError> {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.git_evidence(item)?;
                }
            }
            Value::Object(fields) => {
                for (field, value) in fields {
                    if field == "repositoryId" && self.is_external() {
                        if let Some(id) = value.as_str() {
                            *value = json!(self.0.related("repository", id));
                        }
                    } else if matches!(
                        field.as_str(),
                        "repository"
                            | "repositoryPath"
                            | "repoPath"
                            | "spacePath"
                            | "projectPath"
                            | "space"
                            | "project"
                            | "path"
                    ) && let Some(path) = value.as_str()
                    {
                        if let Some(relative) = path.strip_prefix("./") {
                            let exact_space = if self.is_external() {
                                self.0.folder_space(relative)
                            } else {
                                None
                            };
                            *value = json!(if relative.is_empty() {
                                self.0.root()
                            } else if let Some(id) = exact_space {
                                self.0.space_key(&id)
                            } else {
                                self.0.artifact(relative)?
                            });
                        } else if self.is_external()
                            && (path.starts_with('\\') || self.0.absolute(path))
                        {
                            // A host's legacy absolute path is not an issued
                            // copy handle, even when it happens to exist here.
                            return Err(RuntimeError::AddressDenied);
                        }
                    } else {
                        self.git_evidence(value)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn git_signal(
        &self,
        route: crate::signals::Route,
        address: &RequestAddress,
        name: &str,
        mut evidence: Value,
    ) -> Option<Value> {
        use crate::signals::Route;
        if route == Route::Lfs {
            let mut payload = evidence["status"].take();
            let id = evidence["spaceId"].as_str();
            payload["spaceId"] = match id {
                Some(id) if self.is_external() => json!(self.0.space_key(id)),
                Some(id) => json!(id),
                None => Value::Null,
            };
            payload["projectPath"] = json!(self.0.root());
            return Some(json!({ "name": name, "payload": payload }));
        }
        if route == Route::Assets {
            let space = if *address
                == (RequestAddress::Project {
                    project: self.0.address().clone(),
                }) {
                let key = self.0.artifact(evidence["relativePath"].as_str()?).ok()?;
                let target = RequestAddress::Space {
                    project: self.0.address().clone(),
                    space_id: self.0.space_id(&key).ok()?,
                };
                self.space_path(&target)?
            } else {
                self.space_path(address)?
            };
            return Some(
                json!({ "name": name, "payload": { "projectPath": self.0.root(), "space": space } }),
            );
        }
        if route == Route::Git {
            self.git_evidence(&mut evidence).ok()?;
            if name == "space:synced"
                && self.is_external()
                && let Some(id) = evidence["spaceId"].as_str()
            {
                evidence["spaceId"] = json!(self.0.space_key(id));
            }
            return Some(json!({"name":name,"payload":evidence}));
        }
        if route == Route::Repository {
            evidence["repositoryId"].as_str()?;
            self.repository(&mut evidence);
        } else {
            return None;
        }
        Some(json!({"name":name,"payload":evidence}))
    }
}

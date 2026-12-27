//! Project-relative Git wire evidence becomes the issuing copy's handles.
use super::RemoteProject;
use crate::runtime::copy_address::related_key;
use serde_json::{Value, json};
use svode_protocol::RuntimeError;

impl RemoteProject {
    pub(super) fn scope_git_evidence(&self, value: &mut Value) -> Result<(), RuntimeError> {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.scope_git_evidence(item)?;
                }
            }
            Value::Object(fields) => {
                for (field, value) in fields {
                    if field == "repositoryId" && self.is_external() {
                        if let Some(id) = value.as_str() {
                            *value = json!(related_key(&self.address, "repository", id));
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
                                self.space_folders.lock().unwrap().iter().find_map(
                                    |(id, folder)| (relative == folder).then(|| id.clone()),
                                )
                            } else {
                                None
                            };
                            *value = json!(if relative.is_empty() {
                                self.root_key()
                            } else if let Some(id) = exact_space {
                                super::space_key(&self.address, &id)
                            } else {
                                self.artifact_key(relative)?
                            });
                        } else if self.is_external()
                            && (path.starts_with('/')
                                || path.starts_with('\\')
                                || matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic()))
                        {
                            // A host's legacy absolute path is not an issued
                            // copy handle, even when it happens to exist here.
                            return Err(RuntimeError::AddressDenied);
                        }
                    } else {
                        self.scope_git_evidence(value)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

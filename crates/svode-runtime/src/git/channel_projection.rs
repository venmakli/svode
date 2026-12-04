//! Git wire evidence uses project-relative path markers, never host paths
//! as handles. Display repository names in diagnostics remain unchanged.
use std::{path::Path, sync::Arc};

use serde_json::Value;
use svode_core::git::path::{RootMode, repo_relative_from_base};

use super::{
    GitIdentityOperations, GitInspectionStatsOperations, GitOperations, GitTransferOperations,
    GitWorkingTreeOperations, Operation,
};
use crate::{
    AddressResolver, ChannelCapability, RuntimeError, channel::ResolvedAddress,
    registry::Invocation,
};

pub fn bind_channel(
    host: Arc<
        impl GitOperations
        + GitIdentityOperations
        + GitTransferOperations
        + GitWorkingTreeOperations
        + GitInspectionStatsOperations
        + AddressResolver
        + Send
        + Sync
        + 'static,
    >,
) -> Option<ChannelCapability> {
    let mut capability = Operation::bind_channel(host)?;
    let dispatch = capability.dispatch;
    capability.dispatch =
        Box::new(move |name, invocation| {
            let project = match &invocation {
                Invocation::Channel {
                    address: ResolvedAddress::Project(project),
                    ..
                }
                | Invocation::Channel {
                    address: ResolvedAddress::Space { project, .. },
                    ..
                } => Some(project.clone()),
                _ => None,
            };
            let result = dispatch(name, invocation);
            Box::pin(async move {
                match result.await {
                    Ok(mut reply) => {
                        if let Some(project) = &project {
                            let mut evidence: Value = serde_json::from_str(&reply.encoded)
                                .map_err(|error| RuntimeError::ResponseEncoding {
                                    message: error.to_string(),
                                })?;
                            project_paths(project, &mut evidence)?;
                            reply.encoded = serde_json::to_string(&evidence).map_err(|error| {
                                RuntimeError::ResponseEncoding {
                                    message: error.to_string(),
                                }
                            })?;
                        }
                        Ok(reply)
                    }
                    Err(mut error) => {
                        if let (Some(project), RuntimeError::Operation { evidence, .. }) =
                            (&project, &mut error)
                        {
                            project_paths(project, evidence)?;
                        }
                        Err(error)
                    }
                }
            })
        });
    Some(capability)
}

pub(crate) fn relative_path(project: &Path, path: &Path) -> Result<String, RuntimeError> {
    let project = svode_core::system_path::user_facing_path(project);
    let path = svode_core::system_path::user_facing_path(path);
    let relative = repo_relative_from_base(Path::new(&project), Path::new(&path), RootMode::Allow)
        .map_err(|_| RuntimeError::AddressDenied)?;
    Ok(if relative == "." {
        "./".into()
    } else {
        format!("./{relative}")
    })
}

pub(crate) fn project_paths(project: &Path, value: &mut Value) -> Result<(), RuntimeError> {
    match value {
        Value::Array(items) => {
            for item in items {
                project_paths(project, item)?;
            }
        }
        Value::Object(fields) => {
            for (field, value) in fields {
                if matches!(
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
                    && Path::new(path).is_absolute()
                {
                    *value = Value::String(relative_path(project, Path::new(path))?);
                } else {
                    project_paths(project, value)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_git_evidence_uses_project_relative_paths_only() {
        let root = if cfg!(windows) {
            "C:/Project"
        } else {
            "/Project"
        };
        let mut value = json!({
            "repository": root,
            "parent": {
                "repository": format!("{root}/child"),
                "error": {"kind": "git_sync_failed", "repository": "Project"}
            },
            "files": [{"path": "Page.md"}]
        });
        project_paths(Path::new(root), &mut value).unwrap();
        assert_eq!(value["repository"], "./");
        assert_eq!(value["parent"]["repository"], "./child");
        assert_eq!(value["parent"]["error"]["repository"], "Project");
        assert_eq!(value["files"][0]["path"], "Page.md");
        let mut outside = json!({"repository": if cfg!(windows) { "C:/Other" } else { "/Other" }});
        assert!(project_paths(Path::new(root), &mut outside).is_err());
    }
}

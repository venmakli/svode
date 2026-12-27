//! Interface routes describe wire parameters. Only the accepting runtime
//! can grant an operation or turn opaque addresses into local paths.

use crate::{Capability, Projection, RuntimeError};
use serde_json::Value;

pub mod names;
pub mod operations;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Space,
    Project,
    Host,
    HostOrProject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Read,
    Change,
    Create,
    Subscription,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    ProjectPath,
    OptionalProjectPath,
    SpacePath,
    SpaceSet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectField {
    Absent,
    Required,
    Optional,
    UnlessStandalone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Host,
    Project(&'static str),
    OptionalProject,
    NestedProject,
    Space(&'static str, ProjectField),
    SpaceConfig(&'static str, ProjectField),
    SpaceSet,
    ReleaseSpace,
    AgentWorkdir,
    DocumentPair,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationRouting {
    pub name: &'static str,
    pub scope: Scope,
    pub kind: Kind,
    pub capability: Capability,
    pub alternative: Option<Capability>,
    pub target: Target,
    pub channel_fields: Option<&'static [(&'static str, Binding)]>,
    pub relative_fields: &'static [&'static str],
    pub channel_stream: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TargetAddress {
    Host,
    Project(String),
    Space {
        space: String,
        project: Option<String>,
    },
    SpaceConfig {
        space: String,
        project: Option<String>,
    },
    SpaceSet(Vec<String>),
    ReleaseSpace(String),
    AgentWorkdir(String),
    DocumentPair {
        source: String,
        target: String,
    },
}

fn invalid(field: &str) -> RuntimeError {
    RuntimeError::InvalidParameters {
        message: format!("invalid address field {field}"),
    }
}

fn field<'a>(params: &'a Value, path: &str) -> Result<Option<&'a Value>, RuntimeError> {
    let mut value = params;
    for name in path.split('.') {
        if !value.is_object() {
            return Err(invalid(path));
        }
        match value.get(name) {
            None | Some(Value::Null) => return Ok(None),
            Some(next) => value = next,
        }
    }
    Ok(Some(value))
}

fn required(params: &Value, path: &str) -> Result<String, RuntimeError> {
    field(params, path)?
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid(path))
}

impl OperationRouting {
    pub fn supports(self, capability: Capability) -> bool {
        self.capability == capability || self.alternative == Some(capability)
    }

    /// The caller still validates the full operation signature at its native boundary.
    pub fn address(self, params: &Value) -> Result<TargetAddress, RuntimeError> {
        use TargetAddress as A;
        if !params.is_object() {
            return Err(invalid("params"));
        }
        let project = |mode| {
            let path = "projectPath";
            match mode {
                ProjectField::Absent => Ok(None),
                ProjectField::Required => required(params, path).map(Some),
                ProjectField::Optional | ProjectField::UnlessStandalone => {
                    let value = field(params, path)?
                        .map(|v| v.as_str().map(str::to_owned).ok_or_else(|| invalid(path)))
                        .transpose()?;
                    if mode == ProjectField::UnlessStandalone
                        && let Some(flag) = field(params, "standalone")?
                        && flag.as_bool().ok_or_else(|| invalid("standalone"))?
                    {
                        return Ok(None);
                    }
                    Ok(value)
                }
            }
        };
        Ok(match self.target {
            Target::Host => A::Host,
            Target::Project(path) => A::Project(required(params, path)?),
            Target::OptionalProject => project(ProjectField::Optional)?.map_or(A::Host, A::Project),
            Target::NestedProject => {
                let mut selected = None;
                for (path, _) in self.channel_fields.unwrap_or_default() {
                    let (owner, _) = path.rsplit_once('.').ok_or_else(|| invalid(path))?;
                    if let Some((parent, _)) = owner.rsplit_once('.')
                        && !field(params, parent)?.is_some_and(Value::is_object)
                    {
                        return Err(invalid(parent));
                    }
                    if field(params, owner)?.is_some() {
                        let value = required(params, path)?;
                        selected.get_or_insert(value);
                    }
                }
                selected.map_or(A::Host, A::Project)
            }
            Target::Space(path, mode) => A::Space {
                space: required(params, path)?,
                project: project(mode)?,
            },
            Target::SpaceConfig(path, mode) => A::SpaceConfig {
                space: required(params, path)?,
                project: project(mode)?,
            },
            Target::SpaceSet => A::SpaceSet(
                params
                    .get("spacePaths")
                    .and_then(Value::as_array)
                    .ok_or_else(|| invalid("spacePaths"))?
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| invalid("spacePaths"))
                    })
                    .collect::<Result<_, _>>()?,
            ),
            Target::ReleaseSpace => A::ReleaseSpace(required(params, "space")?),
            Target::AgentWorkdir => A::AgentWorkdir(required(params, "cwd")?),
            Target::DocumentPair => A::DocumentPair {
                source: required(params, "sourceDocPath")?,
                target: required(params, "targetDocPath")?,
            },
        })
    }
}

/// A declaration never grants access. Agent operations have a separate,
/// dynamically served catalogue and are not looked up here.
pub fn interface_operation(
    projection: Projection,
    name: &str,
    enabled: impl Fn(Capability) -> bool,
) -> Result<OperationRouting, RuntimeError> {
    if projection != Projection::Interface {
        return Err(RuntimeError::ProjectionDenied);
    }
    let mut route = operations::lookup(name).ok_or(RuntimeError::CapabilityUnavailable)?;
    if !enabled(route.capability) {
        route.capability = route
            .alternative
            .filter(|cap| enabled(*cap))
            .ok_or(RuntimeError::CapabilityUnavailable)?;
    }
    Ok(route)
}

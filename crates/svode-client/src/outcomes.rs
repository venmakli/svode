//! Evidence retained across a lost reply. None of the transitions can issue a write.
use serde_json::{Map, Value, json};
use svode_protocol::{
    Capability, OperationKey, OperationOutcome, ProjectAddress, RequestAddress, RuntimeError,
    routing::{Kind, OperationRouting, TargetAddress, operations},
};
use uuid::Uuid;

use RuntimeError::OperationOutcomeUnknown as Unknown;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Check {
    Home,
    Body,
    Page,
    Collection,
    Terminal,
}

impl Check {
    /// Explicit readback accepts only address evidence and the issued key.
    /// No clone URL or mutation payload is needed by the renderer.
    pub fn creation(
        operation: &str,
        params: &Value,
        key: OperationKey,
    ) -> Result<(Self, OperationRouting, TargetAddress), RuntimeError> {
        let check = Self::explicit(operation)?;
        match check {
            Self::Home | Self::Body => return Err(RuntimeError::AddressDenied),
            Self::Terminal => attempt(params, key)?,
            _ => {}
        }
        let route = operations::lookup(operation).ok_or(RuntimeError::AddressDenied)?;
        let address = route.address(params)?;
        if !matches!(
            address,
            TargetAddress::Project(_) | TargetAddress::Space { .. }
        ) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok((check, route, address))
    }

    pub fn explicit(operation: &str) -> Result<Self, RuntimeError> {
        let route = operations::lookup(operation).ok_or(RuntimeError::AddressDenied)?;
        match operation {
            "create_project" | "project_clone" => Ok(Self::Home),
            "write_page_body" => Ok(Self::Body),
            "create_page" => Ok(Self::Page),
            "terminal_spawn_session" => Ok(Self::Terminal),
            _ if route.kind == Kind::Create
                && matches!(
                    route.capability,
                    Capability::Collections | Capability::Spaces
                ) =>
            {
                Ok(Self::Collection)
            }
            _ => Err(RuntimeError::AddressDenied),
        }
    }
}

/// A selection-independent recipient must belong to a typed source
/// workflow or to a pending shell. It never grants access to a new route.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recipient {
    Source,
    Handle,
}

impl Recipient {
    pub fn admit(self, operation: &str) -> Result<(), RuntimeError> {
        let allowed = match self {
            Self::Handle => original_handle(operation),
            Self::Source => matches!(
                operation,
                "attachments_import_file"
                    | "session_attachments_send"
                    | "content_source_session_issue"
                    | "content_source_session_web_issue"
            ),
        };
        allowed.then_some(()).ok_or(RuntimeError::AddressDenied)
    }
}

/// A pending shell is projected back to its initiating handle, even after
/// the window has detached. This does not grant access to a new route.
pub fn original_handle(operation: &str) -> bool {
    operation == operations::terminal_spawn_session.name
}

pub fn key_for(
    route: OperationRouting,
    params: &Map<String, Value>,
    allocate: impl FnOnce() -> OperationKey,
) -> Result<Option<OperationKey>, RuntimeError> {
    if route.kind != Kind::Create {
        return Ok(None);
    }
    let mut key = allocate();
    if route.name == "agent_runtime_queue" {
        key.key = serde_json::from_value(
            params.get("request").unwrap_or(&Value::Null)["operation"].clone(),
        )
        .map_err(|error| RuntimeError::InvalidParameters {
            message: error.to_string(),
        })?;
    } else if original_handle(route.name) {
        key.key = params
            .get("attemptId")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or(RuntimeError::AddressDenied)?;
    }
    Ok(Some(key))
}

/// Only retain fields needed after the native transport takes the request.
pub struct Submission {
    pub key: Option<OperationKey>,
    pub opened_id: Option<String>,
    route: OperationRouting,
    body: Option<Body>,
}

impl Submission {
    pub fn capture(
        route: OperationRouting,
        params: &Map<String, Value>,
        allocate: impl FnOnce() -> OperationKey,
    ) -> Result<Self, RuntimeError> {
        let opened_id = if route.capability == Capability::AgentSessions {
            params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        Ok(Self {
            key: key_for(route, params, allocate)?,
            opened_id,
            route,
            body: Body::capture(route.name, params),
        })
    }

    pub fn interrupted(self, interactive: bool) -> Result<ReadBack, RuntimeError> {
        interrupted(self.route, self.key, self.body, interactive)
    }
}

pub enum ReadBack {
    Key(OperationKey),
    Body(Body),
}

pub fn lost_host(key: Option<OperationKey>, kind: Kind) -> RuntimeError {
    match (key, kind) {
        (Some(key), _) => RuntimeError::CreationOutcomeUnknown { key },
        (_, Kind::Read | Kind::Subscription) => RuntimeError::RuntimeUnavailable,
        _ => Unknown,
    }
}

/// Interactive creation waits for an explicit check.
/// Other keyed effects can be polled immediately, without replay.
pub fn interrupted(
    route: OperationRouting,
    key: Option<OperationKey>,
    body: Option<Body>,
    interactive: bool,
) -> Result<ReadBack, RuntimeError> {
    match (key, body, route.kind) {
        (Some(key), _, _)
            if interactive
                && matches!(
                    Check::explicit(route.name),
                    Ok(Check::Page | Check::Collection)
                ) =>
        {
            Err(RuntimeError::CreationOutcomeUnknown { key })
        }
        (Some(key), _, _) => Ok(ReadBack::Key(key)),
        (None, Some(body), _) => Ok(ReadBack::Body(body)),
        (_, _, Kind::Read | Kind::Subscription) => Err(RuntimeError::RuntimeUnavailable),
        _ => Err(Unknown),
    }
}

/// Only the durable dispatch record is meaningful beyond its instance.
/// Keep the original key intact when asking the owner for that record.
pub fn admit_key(operation: &str, key: OperationKey, instance: Uuid) -> Result<(), RuntimeError> {
    if key.instance_id == instance || operation == operations::routines_dispatch_manual.name {
        Ok(())
    } else {
        Err(Unknown)
    }
}

/// A failed read is never a recorded refusal. Automatic recovery may wait
/// for Running, but an explicit check immediately reports it to its caller.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Explicit,
    Automatic,
}

impl Mode {
    pub fn observe(self, outcome: Option<OperationOutcome>) -> Option<OperationOutcome> {
        match outcome {
            Some(OperationOutcome::Running) if self == Self::Automatic => None,
            result => result,
        }
    }
}

pub fn recorded(outcome: OperationOutcome) -> Result<Value, RuntimeError> {
    match outcome {
        OperationOutcome::Completed { value } => Ok(value),
        OperationOutcome::Failed { error } => Err(error),
        OperationOutcome::Unknown | OperationOutcome::Running => Err(Unknown),
    }
}

pub fn attempt(params: &Value, key: OperationKey) -> Result<(), RuntimeError> {
    if params["attemptId"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        == Some(key.key)
    {
        Ok(())
    } else {
        Err(RuntimeError::AddressDenied)
    }
}

pub fn require_attempt(
    operation: &str,
    value: &Value,
    key: OperationKey,
) -> Result<(), RuntimeError> {
    if original_handle(operation) && value["attemptId"] != json!(key.key) {
        Err(RuntimeError::CreationOutcomeUnknown { key })
    } else {
        Ok(())
    }
}

pub struct Body {
    path: String,
    content: String,
    version: String,
}

impl Body {
    pub fn capture(operation: &str, params: &Map<String, Value>) -> Option<Self> {
        if operation != operations::write_page_body.name {
            return None;
        }
        Some(Self {
            path: params.get("path")?.as_str()?.into(),
            content: params.get("content")?.as_str()?.into(),
            version: params.get("sourceVersion")?.as_str()?.into(),
        })
    }

    pub fn read(
        &self,
        original: &RequestAddress,
        owner: &ProjectAddress,
    ) -> Result<(Option<String>, &str), RuntimeError> {
        match original {
            RequestAddress::Space { project, space_id } if project == owner => {
                Ok((space_id.clone(), &self.path))
            }
            _ => Err(Unknown),
        }
    }

    pub fn reconcile(&self, current: &Value) -> Result<Value, RuntimeError> {
        let version = current["source_version"].as_str().ok_or(Unknown)?;
        if version.is_empty()
            || version == self.version
            || current["body"].as_str() != Some(&self.content)
        {
            return Err(Unknown);
        }
        // The current body cannot prove a move, repaired links or a nonce.
        Ok(json!({
            "new_path": null, "modified_files": [], "modified_sources": [],
            "source_version": version, "write_nonce": "",
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> OperationKey {
        OperationKey {
            instance_id: Uuid::from_u128(1),
            key: Uuid::from_u128(2),
        }
    }

    #[test]
    fn original_recipients_cannot_claim_ordinary_delivery() {
        for recipient in [Recipient::Source, Recipient::Handle] {
            for op in [
                "read_page",
                "create_page",
                "content_source_issue",
                "terminal_write",
            ] {
                assert!(recipient.admit(op).is_err());
            }
        }
        assert!(Recipient::Source.admit("attachments_import_file").is_ok());
        assert!(Recipient::Source.admit("terminal_spawn_session").is_err());
        assert!(Recipient::Handle.admit("terminal_spawn_session").is_ok());
    }

    #[test]
    fn only_a_recorded_refusal_rejects_the_original_write() {
        assert!(
            Mode::Automatic
                .observe(Some(OperationOutcome::Running))
                .is_none()
        );
        assert!(Mode::Explicit.observe(None).is_none());
        assert!(matches!(recorded(OperationOutcome::Unknown), Err(Unknown)));
        assert!(matches!(
            recorded(OperationOutcome::Failed {
                error: RuntimeError::AddressDenied
            }),
            Err(RuntimeError::AddressDenied)
        ));
        assert!(matches!(
            interrupted(operations::read_page, None, None, true),
            Err(RuntimeError::RuntimeUnavailable)
        ));
        assert!(matches!(
            interrupted(operations::write_page_body, None, None, true),
            Err(Unknown)
        ));
        assert!(matches!(
            lost_host(Some(key()), Kind::Create),
            RuntimeError::CreationOutcomeUnknown { .. }
        ));
        assert_eq!(Check::explicit("project_clone").unwrap(), Check::Home);
        assert!(Check::explicit("terminal_spawn").is_err());
    }

    #[test]
    fn terminal_attempt_and_durable_dispatch_have_different_evidence() {
        let params = json!({"attemptId":key().key});
        let issued = key_for(
            operations::terminal_spawn_session,
            params.as_object().unwrap(),
            || OperationKey {
                key: Uuid::nil(),
                ..key()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(issued, key());
        assert!(attempt(&json!({"attemptId":Uuid::nil()}), issued).is_err());
        assert!(require_attempt("terminal_spawn_session", &params, issued).is_ok());
        assert!(require_attempt("terminal_spawn_session", &Value::Null, issued).is_err());
        assert!(admit_key("terminal_spawn_session", issued, Uuid::nil()).is_err());
        assert!(admit_key("routines_dispatch_manual", issued, Uuid::nil()).is_ok());
    }

    #[test]
    fn a_matching_name_or_unchanged_version_cannot_release_the_draft() {
        let original = json!({"path":"Plan.md","sourceVersion":"old","content":"new"});
        let body = Body::capture("write_page_body", original.as_object().unwrap()).unwrap();
        let owner = ProjectAddress {
            machine_id: Uuid::nil(),
            project_id: "A".into(),
        };
        let address = RequestAddress::Space {
            project: owner.clone(),
            space_id: Some("notes".into()),
        };
        let (space, path) = body.read(&address, &owner).unwrap();
        assert_eq!(space.as_deref(), Some("notes"));
        assert_eq!(path, "Plan.md");
        assert!(
            body.read(
                &address,
                &ProjectAddress {
                    project_id: "B".into(),
                    ..owner
                }
            )
            .is_err()
        );
        for other in [
            json!({"path":"Plan.md"}),
            json!({"body":"new","source_version":"old"}),
            json!({"body":"different","source_version":"next"}),
        ] {
            assert!(matches!(body.reconcile(&other), Err(Unknown)));
        }
        let receipt = body
            .reconcile(&json!({"body":"new","source_version":"next","write_nonce":"foreign"}))
            .unwrap();
        assert_eq!(
            receipt,
            json!({"new_path":null,"modified_files":[],"modified_sources":[],"source_version":"next","write_nonce":""})
        );
    }
}

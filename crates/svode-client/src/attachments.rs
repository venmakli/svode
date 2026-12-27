//! One upload is bound to the channel that admitted its staging request.
//! Only a readback may cross connections. The host owns accepted work.
pub mod attempts;
pub mod chat;

use crate::{
    project::{Keys, Project},
    session::{Delivery, Session},
};
use RuntimeError::{AddressDenied as Denied, OperationOutcomeUnknown as Unknown};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use svode_protocol::{
    Capability, OperationKey, RequestAddress, RuntimeError, ServerHello,
    routing::{OperationRouting, operations as op},
};
use uuid::Uuid;

pub struct Listing(Option<String>);
impl Listing {
    pub fn capture(route: OperationRouting, params: &Map<String, Value>) -> Option<Self> {
        (route.name == op::attachments_list.name).then(|| {
            Self(
                params
                    .get("spaceId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        })
    }
    pub fn project(
        self,
        copy: &Project<'_, impl Keys>,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        let requested_space = self.0.as_deref();
        if !copy.is_external() {
            return Ok(());
        }
        let owner = value.get_mut("owner").ok_or(RuntimeError::AddressDenied)?;
        let project = owner["projectPath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        let space = owner["spacePath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        let repo = owner["repositoryPath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        if owner["spaceId"].as_str() != requested_space
            || (!owner["spaceId"].is_null() && !owner["spaceId"].is_string())
        {
            return Err(RuntimeError::AddressDenied);
        }
        let (space_key, id) = match owner["spaceId"].as_str() {
            None => (copy.0.root(), Value::Null),
            Some(id) => {
                let key = copy.0.issued_path(id).ok_or(RuntimeError::AddressDenied)?;
                (key.clone(), json!(key))
            }
        };
        let repo_key = if repo == project {
            copy.0.root()
        } else if repo == space {
            space_key.clone()
        } else {
            return Err(RuntimeError::AddressDenied);
        };
        owner["repositoryPath"] = json!(repo_key);
        owner["projectPath"] = json!(copy.0.root());
        owner["spacePath"] = json!(space_key);
        owner["spaceId"] = id;
        Ok(())
    }
}
pub fn selected<T: Keys>(
    route: Option<Arc<T>>,
    project: &str,
    session: Option<u64>,
) -> Result<Arc<T>, RuntimeError> {
    let route = route.ok_or(RuntimeError::RuntimeUnavailable)?;
    if route.root() != project || route.session() != session {
        return Err(Denied);
    }
    Ok(route)
}

pub enum Readback<T> {
    Open(Arc<T>),
    Registered,
    Saved,
}
pub fn readback<T: Keys>(
    route: Option<Arc<T>>,
    project: &str,
    external: bool,
    kind: attempts::Kind,
) -> Result<Readback<T>, RuntimeError> {
    if let Some(route) = route.filter(|r| r.root() == project && r.session().is_some() == external)
    {
        return Ok(Readback::Open(route));
    }
    if external {
        return Ok(Readback::Saved);
    }
    match kind {
        attempts::Kind::Import => Ok(Readback::Registered),
        // Checking a chat can establish a negative attempt fence. A detached
        // device path is insufficient evidence of the original session.
        attempts::Kind::Chat => Err(Unknown),
    }
}

pub fn admit(
    session: &Session,
    keys: &impl Keys,
    hello: &ServerHello,
    kind: attempts::Kind,
) -> Result<Delivery, RuntimeError> {
    let route = match kind {
        attempts::Kind::Import => op::attachments_import_prepare,
        attempts::Kind::Chat => op::session_attachments_prepare,
    };
    session
        .begin_call(hello, &address(keys), route)
        .map_err(|error| match error {
            RuntimeError::CapabilityUnavailable
                if kind == attempts::Kind::Chat && keys.session().is_some() =>
            {
                RuntimeError::RemoteCapabilityUnavailable { update_host: true }
            }
            error => error,
        })
}

pub const IMPORT: &str = op::attachments_import_file.name;

/// A lost IPC reply may leave only the original UUID. With a known key,
/// no connection is needed to reconstruct it and no new instance may own it.
#[derive(Clone, Copy)]
pub enum ImportCheck {
    Issued(OperationKey),
    Attempt(Uuid),
}
impl ImportCheck {
    pub fn capture(key: Option<OperationKey>, attempt: Option<Uuid>) -> Result<Self, RuntimeError> {
        match (key, attempt) {
            (Some(key), None) => Ok(Self::Issued(key)),
            (None, Some(attempt)) => Ok(Self::Attempt(attempt)),
            _ => Err(Denied),
        }
    }
    pub fn admit(self, hello: &ServerHello) -> Result<OperationKey, RuntimeError> {
        if !hello.capabilities.contains(&Capability::AttachmentImport) {
            return Err(Unknown);
        }
        match self {
            Self::Issued(key) => {
                crate::outcomes::admit_key(IMPORT, key, hello.instance_id)?;
                Ok(key)
            }
            Self::Attempt(key) => Ok(OperationKey {
                instance_id: hello.instance_id,
                key,
            }),
        }
    }
}

pub struct Source<R> {
    pub name: String,
    pub length: u64,
    pub reader: R,
}

#[derive(Clone)]
pub enum Cancel {
    Import(String),
    Chat(Uuid),
}
impl Cancel {
    pub fn call(&self) -> Call {
        match self {
            Self::Import(token) => {
                Call::new(op::attachments_import_cancel, json!({"uploadToken":token}))
            }
            Self::Chat(attempt) => {
                Call::new(op::session_attachments_cancel, json!({"attempt":attempt}))
            }
        }
    }
}

pub struct Call {
    pub operation: &'static str,
    pub params: Map<String, Value>,
}
impl Call {
    fn new(route: OperationRouting, params: Value) -> Self {
        let Value::Object(params) = params else {
            unreachable!()
        };
        Self {
            operation: route.name,
            params,
        }
    }
}
pub enum Failure {
    Rejected(RuntimeError),
    Interrupted,
    Transport(RuntimeError),
}
impl Failure {
    fn error(self) -> RuntimeError {
        match self {
            Self::Rejected(error) | Self::Transport(error) => error,
            Self::Interrupted => RuntimeError::RuntimeUnavailable,
        }
    }
}

pub struct Upload {
    pub capability: Capability,
    pub token: String,
    pub offset: u64,
    pub total: u64,
}

/// Effects on one physical channel. A cancelled publication must still await
/// the original reply. Release is the non-blocking path for a dropped waiter.
pub trait Transfer: Sync + Sized {
    type Reader: Send;
    fn stopped(&self) -> bool;
    fn current(&self) -> impl Future<Output = bool> + Send;
    fn call(
        &self,
        call: Call,
        key: Option<OperationKey>,
        on_stop: Option<&mut Stage<'_, Self>>,
    ) -> impl Future<Output = Result<Value, Failure>> + Send;
    fn upload(
        &self,
        source: &mut Source<Self::Reader>,
        upload: Upload,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send;
    fn cancel(&self, cancel: Cancel) -> impl Future<Output = bool> + Send;
    fn release(&self, cancel: Cancel);
    fn recover(
        &self,
        operation: &'static str,
        key: OperationKey,
    ) -> impl Future<Output = Result<Value, RuntimeError>> + Send;
}

/// The transport may only request cancellation on the supplied stage.
/// Ownership of the staged resources never transfers to a new channel.
pub struct Stage<'a, T: Transfer> {
    release_on_drop: bool,
    transfer: &'a T,
    cancel: Option<Cancel>,
}
impl<T: Transfer> Stage<'_, T> {
    pub async fn cancel(&mut self) {
        if let Some(cancel) = &self.cancel
            && (self.transfer.cancel(cancel.clone()).await || matches!(cancel, Cancel::Import(_)))
        {
            self.cancel = None;
        }
    }
}
impl<T: Transfer> Drop for Stage<'_, T> {
    fn drop(&mut self) {
        if self.release_on_drop
            && let Some(cancel) = self.cancel.take()
        {
            self.transfer.release(cancel);
        }
    }
}

pub fn address(keys: &impl Keys) -> RequestAddress {
    RequestAddress::Project {
        project: keys.address().clone(),
    }
}

pub struct Import {
    pub space_id: Option<String>,
    pub content_path: String,
    pub file_name: Option<String>,
    pub attempt: Uuid,
}

impl Import {
    pub async fn run<T: Transfer>(
        self,
        copy: Project<'_, impl Keys>,
        hello: &ServerHello,
        transfer: &T,
        mut source: Source<T::Reader>,
        valid: impl Fn(&T::Reader) -> bool,
        normalize: impl FnOnce(&str) -> Result<String, RuntimeError>,
        cancelled: fn() -> RuntimeError,
    ) -> Result<Value, RuntimeError> {
        if transfer.stopped() {
            return Err(cancelled());
        }
        let mut space = json!(self.space_id);
        copy.un_scope_space_id(&mut space)?;
        let path = normalize(&self.content_path)?;
        let prepare = Call::new(
            op::attachments_import_prepare,
            json!({
                "spaceId":space,"contentPath":path,"fileName":self.file_name.as_ref().unwrap_or(&source.name),"sizeBytes":source.length
            }),
        );
        let prepared = transfer
            .call(prepare, None, None)
            .await
            .map_err(Failure::error)?;
        let token = prepared["uploadToken"].as_str().ok_or(Denied)?.to_owned();
        let mut stage = Stage {
            release_on_drop: true,
            transfer,
            cancel: Some(Cancel::Import(token.clone())),
        };
        if transfer.stopped() {
            stage.cancel().await;
            return Err(cancelled());
        }
        let upload = Upload {
            token: token.clone(),
            capability: Capability::AttachmentImport,
            offset: 0,
            total: source.length,
        };
        let result = transfer.upload(&mut source, upload).await;
        if let Err(error) = result {
            stage.cancel().await;
            return Err(if transfer.stopped() {
                cancelled()
            } else {
                error
            });
        }
        if transfer.stopped() {
            stage.cancel().await;
            return Err(cancelled());
        }
        if !valid(&source.reader) || !transfer.current().await {
            stage.cancel().await;
            return Err(Denied);
        }
        let key = OperationKey {
            instance_id: hello.instance_id,
            key: self.attempt,
        };
        let publish = Call::new(
            op::attachments_import_file,
            json!({"spaceId":space,"contentPath":path,"uploadToken":token}),
        );
        match transfer.call(publish, Some(key), Some(&mut stage)).await {
            Ok(value) => {
                stage.cancel = None;
                Ok(value)
            }
            Err(Failure::Rejected(error)) => {
                stage.cancel().await;
                Err(error)
            }
            Err(_) => {
                stage.cancel().await;
                transfer
                    .recover(IMPORT, key)
                    .await
                    .map_err(|error| match error {
                        Unknown => RuntimeError::CreationOutcomeUnknown { key },
                        error => error,
                    })
            }
        }
    }
}

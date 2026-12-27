//! A chat attempt stages every device file before a single prompt or queue
//! mutation. Only check can resolve an uncertain send.
use super::{Call, Cancel, Denied, Failure, Source, Stage, Transfer, Unknown, Upload, op};
use crate::{
    agent_sessions::{Addresses, Agents, Projection},
    project::{Keys, Project},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use svode_protocol::{Capability, OperationKey, RuntimeError};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceIntent<M> {
    target: DeviceTarget,
    parts: Vec<DevicePart>,
    settings: Vec<Value>,
    hold: Option<u64>,
    mark: Option<Value>,
    queue: Option<DeviceQueue<M>>,
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum DeviceQueue<M> {
    Enqueue {
        expected_turn: String,
    },
    Save {
        expected_turn: Option<String>,
        row: Uuid,
        version: u64,
    },
    Send {
        expected_turn: String,
        mode: M,
    },
}

impl<M: Serialize> DeviceQueue<M> {
    fn request(self, attempt: Uuid, parts: Vec<Value>, mark: Option<Value>) -> Value {
        let message = json!({"attempt":attempt,"parts":parts,"mark":mark});
        let (expected, action) = match self {
            Self::Enqueue { expected_turn } => (
                Some(expected_turn),
                json!({"kind":"enqueue","message":message}),
            ),
            Self::Save {
                expected_turn,
                row,
                version,
            } => (
                expected_turn,
                json!({"kind":"save","message":message,"row":row,"version":version}),
            ),
            Self::Send {
                expected_turn,
                mode,
            } => (
                Some(expected_turn),
                json!({"kind":"send","mode":mode,"source":{"kind":"draft","message":message}}),
            ),
        };
        json!({"operation":attempt,"expectedTurn":expected,"action":action})
    }
}
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DeviceTarget {
    New { agent: String, cwd: String },
    Existing { session: Value },
}
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum DevicePart {
    Text { text: String },
    Host { path: String, name: String },
    Device { path: String, name: String },
}
fn not_sent(reason: &str) -> Value {
    json!({"status":"not_sent", "reason":reason})
}
fn unknown() -> Value {
    json!({"status":"unknown"})
}

pub enum Reply {
    Complete(Value),
    Check,
}

pub fn check(hello: &svode_protocol::ServerHello, attempt: Uuid) -> Result<Call, RuntimeError> {
    if !hello.capabilities.contains(&Capability::SessionAttachments) {
        return Err(Unknown);
    }
    Ok(Call::new(
        op::session_attachments_check,
        json!({"attempt":attempt}),
    ))
}

pub fn outcome(
    projection: &Projection<'_, impl Addresses>,
    agents: Option<&mut Agents>,
    mut value: Value,
) -> Result<Value, RuntimeError> {
    if value["status"] == "accepted"
        && let Some(agents) = agents
        && let Ok(origin) = projection.addresses.session_origin(&value["session"])
        && let Some(id) = value["sessionId"].as_str()
    {
        agents.remember(origin, id);
    }
    projection.scope_attachment_outcome(&mut value)?;
    Ok(value)
}

pub fn cancelled() -> Value {
    not_sent("attachment_cancelled")
}

pub trait File {
    fn current(&self) -> bool;
    fn complete(&self) -> bool;
}

impl<M: Serialize> DeviceIntent<M> {
    pub fn hold(&self, agents: &Agents) -> Result<Option<u64>, RuntimeError> {
        self.hold.map(|id| agents.draft(id)).transpose()
    }

    pub async fn run<T: Transfer>(
        self,
        attempt: Uuid,
        hold: Option<u64>,
        projection: Projection<'_, impl Addresses>,
        transfer: &T,
        open: impl Fn(&str) -> Result<Source<T::Reader>, RuntimeError>,
        host_path: impl Fn(&str) -> Result<String, RuntimeError>,
        sending: impl Fn(u64),
    ) -> Result<Reply, RuntimeError>
    where
        T::Reader: File,
    {
        let project = Project(projection.addresses.keys());
        let hello = projection.addresses.hello();
        let target = match self.target {
            DeviceTarget::New { agent, cwd } => {
                json!({"kind":"new","agent":agent,"spaceId":project.0.space_id(&cwd)?})
            }
            DeviceTarget::Existing { mut session } => {
                projection.session_key(&mut session)?;
                json!({"kind":"existing","session":session})
            }
        };
        let mut sources = Vec::new();
        let mut files = Vec::new();
        let mut parts = Vec::new();
        let mut total = 0u64;
        let unavailable = || Reply::Complete(not_sent("attachment_source_unavailable"));
        let failed = || Reply::Complete(not_sent("attachment_transfer_failed"));
        for part in self.parts {
            match part {
                DevicePart::Text { text } => parts.push(json!({"type":"text","text":text})),
                DevicePart::Host { path, name } => {
                    let Ok(path) = host_path(&path) else {
                        return Ok(unavailable());
                    };
                    parts.push(json!({"type":"file","path":path,"name":name}));
                }
                DevicePart::Device { path, name } => {
                    let Ok(source) = open(&path) else {
                        return Ok(unavailable());
                    };
                    total = total.checked_add(source.length).ok_or(Denied)?;
                    parts.push(json!({"type":"device","slot":sources.len(),"name":name}));
                    files.push(json!({"name":source.name,"sizeBytes":source.length}));
                    sources.push(source);
                }
            }
        }
        if transfer.stopped() {
            return Ok(Reply::Complete(cancelled()));
        }
        let mut stage = Stage {
            release_on_drop: true,
            transfer,
            cancel: Some(Cancel::Chat(attempt)),
        };
        let prepare = Call::new(
            op::session_attachments_prepare,
            json!({
                "attempt":attempt,"intent":{"target":target,"parts":parts,"files":files,"settings":self.settings,"hold":hold,"mark":self.mark}
            }),
        );
        let prepared = match transfer.call(prepare, None, None).await {
            Ok(value) => value,
            Err(Failure::Rejected(RuntimeError::OperationKeyMismatch)) => {
                stage.cancel = None;
                return if self.queue.is_some() {
                    Err(Unknown)
                } else {
                    Ok(Reply::Check)
                };
            }
            Err(_) => {
                stage.cancel().await;
                return Ok(failed());
            }
        };
        let tokens = prepared["uploadTokens"].as_array().ok_or(Denied)?;
        if tokens.len() != sources.len() {
            return Ok(failed());
        }
        let mut sent = 0;
        for (source, token) in sources.iter_mut().zip(tokens) {
            if !source.reader.current() {
                stage.cancel().await;
                return Ok(unavailable());
            }
            if transfer.stopped() {
                stage.cancel().await;
                return Ok(Reply::Complete(cancelled()));
            }
            let upload = Upload {
                token: token.as_str().ok_or(Denied)?.to_owned(),
                capability: Capability::SessionAttachments,
                offset: sent,
                total,
            };
            if transfer.upload(source, upload).await.is_err() || !source.reader.complete() {
                stage.cancel().await;
                return Ok(if transfer.stopped() {
                    Reply::Complete(cancelled())
                } else {
                    failed()
                });
            }
            sent += source.length;
        }
        if transfer.stopped()
            || sources.iter().any(|source| !source.reader.complete())
            || !transfer.current().await
        {
            stage.cancel().await;
            return Ok(if transfer.stopped() {
                Reply::Complete(cancelled())
            } else {
                failed()
            });
        }
        sending(total);
        let key = OperationKey {
            instance_id: hello.instance_id,
            key: attempt,
        };
        if let Some(queue) = self.queue {
            if target["kind"] != "existing" {
                return Err(Denied);
            }
            let call = Call::new(
                op::agent_runtime_queue,
                json!({"session":target["session"],"request":queue.request(attempt,parts,self.mark)}),
            );
            let mut value = match transfer.call(call, Some(key), None).await {
                Ok(value) => value,
                Err(Failure::Interrupted) => {
                    transfer.recover(op::agent_runtime_queue.name, key).await?
                }
                Err(error) => return Err(error.error()),
            };
            if value["applied"] == true {
                stage.cancel = None
            }
            project.queue(&mut value["snapshot"])?;
            return Ok(Reply::Complete(value));
        }
        // No drop cancellation past this point. Only explicit stop asks the
        // host to cancel, without changing how its reply is interpreted.
        let send = Call::new(op::session_attachments_send, json!({"attempt":attempt}));
        stage.release_on_drop = false;
        let reply = transfer.call(send, Some(key), Some(&mut stage)).await;
        Ok(Reply::Complete(reply.unwrap_or_else(|_| unknown())))
    }
}

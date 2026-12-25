//! Newline-delimited JSON-RPC 2.0 over an agent's stdio.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

/// A replay can be one large update; anything longer is a broken peer.
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const METHOD_NOT_FOUND: i64 = -32601;
/// ACP `auth_required`.
pub(crate) const AUTH_REQUIRED: i64 = -32000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RpcError {
    /// `reason` is the agent's `data.reason`, a stable code some agents
    /// send next to the message.
    Remote {
        code: i64,
        message: String,
        reason: Option<String>,
    },
    Timeout,
    Closed,
}

#[derive(Debug)]
pub(crate) enum Incoming {
    /// Params stay raw text: a typed parse keeps the agent's key order.
    Request {
        id: Value,
        method: String,
        params: Box<RawValue>,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// Resolved once everything received before it has been handled.
    Barrier(oneshot::Sender<()>),
    /// Wire-order boundary: later notifications can precede the caller
    /// waking up and sending its barrier.
    Loaded(String),
}

/// The ordinary RPC result plus whether its wire envelope is a definitive
/// JSON-RPC response. Malformed envelopes keep their existing presentation
/// behavior but cannot certify a scoped terminal outcome.
pub(crate) struct RpcReply {
    pub(crate) result: Result<Value, RpcError>,
    pub(crate) definitive: bool,
}

impl RpcReply {
    pub(crate) fn unknown(error: RpcError) -> Self {
        Self {
            result: Err(error),
            definitive: false,
        }
    }
}

struct Waiter {
    sender: oneshot::Sender<RpcReply>,
    load: Option<String>,
}

type Waiters = Mutex<Option<HashMap<u64, Waiter>>>;

pub(crate) struct RpcClient {
    outgoing: mpsc::UnboundedSender<String>,
    /// Weak, so the incoming channel still closes when the peer is gone.
    incoming: mpsc::WeakUnboundedSender<Incoming>,
    /// `None` once the peer is gone: new requests fail as closed.
    waiters: Arc<Waiters>,
    next_id: AtomicU64,
    /// The reader and writer tasks, which hold the peer's output and input.
    tasks: [AbortHandle; 2],
}

impl RpcClient {
    /// Starts the reader and writer tasks. The incoming channel closes when
    /// the peer's output ends or the client closes; every in-flight request
    /// then fails as closed.
    pub(crate) fn start<R, W>(
        reader: R,
        writer: W,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<Incoming>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, mut outgoing_rx) = mpsc::unbounded_channel::<String>();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let waiters: Arc<Waiters> = Arc::new(Mutex::new(Some(HashMap::new())));
        let incoming = incoming_tx.downgrade();

        let writer = tokio::spawn(async move {
            let mut writer = writer;
            while let Some(line) = outgoing_rx.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err()
                    || writer.write_all(b"\n").await.is_err()
                    || writer.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let reader = tokio::spawn({
            let waiters = waiters.clone();
            async move {
                let mut reader = BufReader::new(reader);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    let read = (&mut reader)
                        .take(MAX_LINE_BYTES as u64 + 1)
                        .read_until(b'\n', &mut line)
                        .await;
                    match read {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line.len() > MAX_LINE_BYTES => break,
                        Ok(_) => {}
                    }
                    let Ok(message) = serde_json::from_slice::<Message>(&line) else {
                        continue;
                    };
                    route(message, &waiters, &incoming_tx);
                }
                fail_pending(&waiters);
            }
        });

        let client = Arc::new(Self {
            outgoing,
            incoming,
            waiters,
            next_id: AtomicU64::new(1),
            tasks: [reader.abort_handle(), writer.abort_handle()],
        });
        (client, incoming_rx)
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> RpcReply {
        let Some(request) = self.begin_request(method, params) else {
            return RpcReply::unknown(RpcError::Closed);
        };
        self.finish_request(request, timeout).await
    }

    /// Enqueue while a caller holds the session and writer locks, then
    /// release the locks before waiting for a peer.
    pub(crate) fn begin_request(
        &self,
        method: &str,
        params: Value,
    ) -> Option<(u64, oneshot::Receiver<RpcReply>)> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        match self.waiters.lock().unwrap().as_mut() {
            Some(waiters) => waiters.insert(
                id,
                Waiter {
                    sender,
                    load: (method == super::SESSION_LOAD)
                        .then(|| params["sessionId"].as_str().map(String::from))
                        .flatten(),
                },
            ),
            None => return None,
        };
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if self.outgoing.send(line.to_string()).is_err() {
            self.forget(id);
            return None;
        }
        Some((id, receiver))
    }

    pub(crate) async fn finish_request(
        &self,
        (id, receiver): (u64, oneshot::Receiver<RpcReply>),
        timeout: Option<Duration>,
    ) -> RpcReply {
        let response = match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, receiver).await {
                Ok(response) => response,
                Err(_) => {
                    self.forget(id);
                    return RpcReply::unknown(RpcError::Timeout);
                }
            },
            None => receiver.await,
        };
        response.unwrap_or_else(|_| RpcReply::unknown(RpcError::Closed))
    }

    /// Waits until the consumer of incoming messages has handled every
    /// message that arrived before this call. A response is routed as soon
    /// as it is read, while the notifications before it may still wait in
    /// the incoming channel.
    pub(crate) async fn barrier(&self) -> bool {
        let Some(incoming) = self.incoming.upgrade() else {
            return false;
        };
        let (done, handled) = oneshot::channel();
        let sent = incoming.send(Incoming::Barrier(done)).is_ok();
        drop(incoming);
        sent && handled.await.is_ok()
    }

    /// Inspect while the RPC peer has no observed closure. Do not call RPC
    /// from the callback; the waiter-state lock belongs to this observation.
    pub(crate) fn while_open<T>(&self, inspect: impl FnOnce() -> T) -> Option<T> {
        let waiters = self.waiters.lock().ok()?;
        (waiters.is_some() && !self.outgoing.is_closed()).then(inspect)
    }

    pub(crate) fn notify(&self, method: &str, params: Value) -> bool {
        let line = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.outgoing.send(line.to_string()).is_ok()
    }

    pub(crate) fn respond(&self, id: Value, result: Value) {
        let line = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        let _ = self.outgoing.send(line.to_string());
    }

    pub(crate) fn respond_method_not_found(&self, id: Value, method: &str) {
        let line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": METHOD_NOT_FOUND, "message": format!("{method} is not supported") }
        });
        let _ = self.outgoing.send(line.to_string());
    }

    /// Ends the reader and writer tasks, so the peer's input and output are
    /// released and the incoming channel closes; every in-flight request
    /// fails as closed.
    pub(crate) fn close(&self) {
        for task in &self.tasks {
            task.abort();
        }
        fail_pending(&self.waiters);
    }

    /// Whether both tasks have ended and with them the peer's input and
    /// output.
    #[cfg(test)]
    pub(crate) fn released(&self) -> bool {
        self.outgoing.is_closed()
            && self.incoming.upgrade().is_none()
            && Arc::strong_count(&self.waiters) == 1
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn wait_for_writer_exit(&self) {
        self.outgoing.closed().await;
    }

    fn forget(&self, id: u64) {
        if let Some(waiters) = self.waiters.lock().unwrap().as_mut() {
            waiters.remove(&id);
        }
    }
}

/// The peer is gone: new requests fail as closed, and so do those in flight.
fn fail_pending(waiters: &Waiters) {
    let pending = waiters.lock().unwrap().take();
    for (_, waiter) in pending.into_iter().flatten() {
        let _ = waiter.sender.send(RpcReply::unknown(RpcError::Closed));
    }
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    id: Value,
    jsonrpc: Option<Value>,
    method: Option<String>,
    params: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present_value")]
    result: Option<Value>,
    #[serde(default, deserialize_with = "present_value")]
    error: Option<Value>,
}

// Preserve the distinction between absent and present null for strict
// response evidence, without changing the ordinary lenient error mapping.
fn present_value<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

fn route(message: Message, waiters: &Waiters, incoming: &mpsc::UnboundedSender<Incoming>) {
    let id = Some(message.id).filter(|id| !id.is_null());
    match (message.method, id) {
        (Some(method), Some(id)) => {
            let params = message
                .params
                .unwrap_or_else(|| RawValue::from_string("null".into()).expect("valid JSON"));
            let _ = incoming.send(Incoming::Request { id, method, params });
        }
        (Some(method), None) => {
            let params = message
                .params
                .and_then(|params| serde_json::from_str(params.get()).ok())
                .unwrap_or(Value::Null);
            let _ = incoming.send(Incoming::Notification { method, params });
        }
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else {
                return;
            };
            let waiter = waiters
                .lock()
                .unwrap()
                .as_mut()
                .and_then(|waiters| waiters.remove(&id));
            let Some(waiter) = waiter else {
                return;
            };
            let definitive = message.jsonrpc.as_ref().and_then(Value::as_str) == Some("2.0")
                && match (&message.result, &message.error) {
                    (Some(_), None) => true,
                    (None, Some(error)) => {
                        error.get("code").and_then(Value::as_i64).is_some()
                            && error.get("message").and_then(Value::as_str).is_some()
                    }
                    _ => false,
                };
            let result = match message.error.filter(|error| !error.is_null()) {
                Some(error) => Err(RpcError::Remote {
                    code: error
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or_default(),
                    message: remote_message(&error),
                    reason: error
                        .get("data")
                        .and_then(|data| data.get("reason"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                }),
                None => Ok(message.result.unwrap_or(Value::Null)),
            };
            if result.is_ok()
                && let Some(id) = waiter.load
            {
                let _ = incoming.send(Incoming::Loaded(id));
            }
            let _ = waiter.sender.send(RpcReply { result, definitive });
        }
        (None, None) => {}
    }
}

/// The agent's error message with its `data.details` when it sends one,
/// bounded: agents put the actionable reason there.
fn remote_message(error: &Value) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let details = error
        .get("data")
        .and_then(|data| data.get("details").or(Some(data)))
        .and_then(Value::as_str);
    let message = match details {
        Some(details) if !details.is_empty() => format!("{message}: {details}"),
        _ => message.to_string(),
    };
    super::normalize::bounded(&message, 512)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use tokio::io::AsyncWriteExt;

    use super::*;

    #[tokio::test]
    async fn a_barrier_waits_for_the_notifications_read_before_a_response() {
        let (client, agent) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client);
        let (mut agent_read, mut agent_write) = tokio::io::split(agent);
        let (rpc, mut incoming) = RpcClient::start(client_read, client_write);

        let request = tokio::spawn({
            let rpc = rpc.clone();
            async move { rpc.request("session/load", json!({}), None).await }
        });
        let mut sent = vec![0u8; 256];
        let _ = agent_read.read(&mut sent).await.unwrap();
        for update in 0..3 {
            let line =
                json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "n": update } });
            agent_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        agent_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n")
            .await
            .unwrap();
        assert!(request.await.unwrap().result.is_ok());

        // A slow consumer has not handled the notifications yet.
        let handled = Arc::new(AtomicUsize::new(0));
        tokio::spawn({
            let handled = handled.clone();
            async move {
                while let Some(message) = incoming.recv().await {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    match message {
                        Incoming::Barrier(done) => {
                            let _ = done.send(());
                        }
                        _ => {
                            handled.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });
        assert_eq!(handled.load(Ordering::Relaxed), 0);
        rpc.barrier().await;
        assert_eq!(handled.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn a_barrier_after_the_peer_is_gone_returns_at_once() {
        let (client, agent) = tokio::io::duplex(1024);
        let (client_read, client_write) = tokio::io::split(client);
        let (rpc, incoming) = RpcClient::start(client_read, client_write);
        drop(agent);
        drop(incoming);
        tokio::time::timeout(Duration::from_secs(1), rpc.barrier())
            .await
            .expect("no one handles the barrier");
    }
}

use std::collections::HashMap;
use std::future::{Future, pending, ready};
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Map, Value};
use svode_core::runtime::identity::{
    DeviceIdentity, ParticipantProfile, ProfileMutation, ProfileSnapshot,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::framing::FrameError;
use crate::{Capability, RuntimeError};
use svode_protocol::MAX_REQUESTS;
use svode_protocol::framing::{Frame, MAX_PAYLOAD_LEN};
use svode_protocol::stream::MAX_JSON_BYTES;

use super::events::SignalQueue;
use super::flow::ByteStream;
use super::{
    AgentHelloContext, AgentTool, CONFIRM_OWNER_PROFILE, ChannelError, ClientHello, CloseLink,
    GENERATION, Link, OperationKey, OperationOutcome, PositionedStream, READ_OWNER_PROFILE,
    Rejection, RequestAddress, ResumePosition, ServerHello, SignalNotification, StreamQuery,
    UPDATE_OWNER_PROFILE, control_frame, decode, fits_control, read_control, run_link,
    write_control,
};
use svode_protocol::{ClientMessage, Reply, ServerMessage};

enum Response {
    Value(Value),
    Stream(ByteStream),
}

type Outcome = Result<Response, ChannelError>;
type ReplySender = oneshot::Sender<Outcome>;

#[derive(Default)]
struct Pending {
    requests: HashMap<u64, Option<ReplySender>>,
    next_id: u64,
}

/// Concurrent operations, interests and streams on one authenticated channel.
pub struct ChannelClient {
    hello: ServerHello,
    owner_profile: Option<ParticipantProfile>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) installed_peer: Option<Box<crate::local::control::InstalledPeer>>,
    link: Arc<Link>,
    pending: Arc<Mutex<Pending>>,
    events: Arc<SignalQueue>,
    driver: JoinHandle<()>,
}

impl ChannelClient {
    pub async fn connect(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ClientHello,
    ) -> Result<Self, ChannelError> {
        let generations = hello.generations;
        Self::connect_hello(io, ClientMessage::Hello(hello), generations).await
    }

    pub(crate) async fn connect_agent(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ClientHello,
        context: AgentHelloContext,
    ) -> Result<Self, ChannelError> {
        let generations = hello.generations;
        Self::connect_hello(
            io,
            ClientMessage::AgentHello { hello, context },
            generations,
        )
        .await
    }

    async fn connect_hello(
        mut io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        message: ClientMessage,
        generations: super::Generations,
    ) -> Result<Self, ChannelError> {
        write_control(&mut io, &message).await?;
        let hello = match read_control(&mut io).await?.ok_or(ChannelError::Closed)? {
            ServerMessage::Welcome(hello)
                if hello.generation == GENERATION && generations.includes(hello.generation) =>
            {
                hello
            }
            ServerMessage::Rejected { error } => return Err(ChannelError::Rejected(error)),
            _ => return Err(ChannelError::InvalidMessage),
        };
        Ok(Self::start(io, hello, None))
    }

    /// Authenticate an owner device over a channel already protected by the
    /// host OS account. A saved machine must match before the channel is exposed.
    pub async fn connect_owner(
        mut io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ClientHello,
        device: DeviceIdentity,
        expected_machine_id: Option<Uuid>,
    ) -> Result<Self, ChannelError> {
        let generations = hello.generations;
        let device_id = device.id;
        write_control(
            &mut io,
            &ClientMessage::OwnerHello {
                hello,
                device: super::identity::device(device),
                expected_machine_id,
            },
        )
        .await?;
        let (hello, profile) = match read_control(&mut io).await?.ok_or(ChannelError::Closed)? {
            ServerMessage::OwnerWelcome { hello, profile }
                if hello.generation == GENERATION
                    && generations.includes(hello.generation)
                    && hello.projection == crate::Projection::Interface
                    && hello.caller.device_id == device_id
                    && hello.capabilities.contains(&Capability::OwnerIdentity) =>
            {
                (hello, profile)
            }
            ServerMessage::Rejected {
                error: Rejection::InvalidMessage,
            } => {
                // Generation 1 runtimes predating this capability reject the
                // new message explicitly. Never fall back to their local device.
                return Err(ChannelError::Rejected(Rejection::OwnerIdentityUnavailable));
            }
            ServerMessage::Rejected { error } => return Err(ChannelError::Rejected(error)),
            _ => return Err(ChannelError::InvalidMessage),
        };
        if let Some(expected) = expected_machine_id
            && expected != hello.machine.id
        {
            return Err(ChannelError::Rejected(Rejection::MachineChanged {
                expected,
                actual: hello.machine.id,
            }));
        }
        Ok(Self::start(
            io,
            hello,
            profile.map(super::identity::native_profile),
        ))
    }

    fn start(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ServerHello,
        owner_profile: Option<ParticipantProfile>,
    ) -> Self {
        let (link, writer) = Link::new();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let events = Arc::new(SignalQueue::default());
        let driver = tokio::spawn({
            let link = link.clone();
            let pending = pending.clone();
            let events = events.clone();
            let instance_id = hello.instance_id;
            async move {
                let _closed = CloseLink(link.clone());
                let outgoing_signals = SignalQueue::default();
                let result = run_link(io, &link, writer, &outgoing_signals, |inbox| {
                    client_dispatch(inbox, &link, &pending, &events, instance_id)
                })
                .await;
                let requests = std::mem::take(&mut pending.lock().unwrap().requests);
                for sender in requests.into_values().flatten() {
                    let error = if matches!(result, Err(ChannelError::UnexpectedReply)) {
                        ChannelError::UnexpectedReply
                    } else {
                        ChannelError::Closed
                    };
                    let _ = sender.send(Err(error));
                }
            }
        });
        Self {
            hello,
            owner_profile,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            installed_peer: None,
            link,
            pending,
            events,
            driver,
        }
    }

    /// Finish queued control frames and release the connection resources.
    pub async fn close(mut self) -> Result<(), ChannelError> {
        self.link.shutdown().await?;
        (&mut self.driver).await.map_err(|_| ChannelError::Closed)
    }

    pub fn is_closed(&self) -> bool {
        self.link.is_closed()
    }

    pub async fn closed(&self) {
        self.link.until_closed().await;
    }

    pub fn disconnect(&self) {
        self.link.close();
    }

    pub fn hello(&self) -> &ServerHello {
        &self.hello
    }

    pub fn caller_identity(&self) -> svode_core::runtime::identity::CallerIdentity {
        let caller = self.hello.caller;
        svode_core::runtime::identity::CallerIdentity {
            participant_id: caller.participant_id,
            device_id: caller.device_id,
        }
    }

    pub fn machine_identity(&self) -> svode_core::runtime::identity::MachineIdentity {
        let machine = &self.hello.machine;
        svode_core::runtime::identity::MachineIdentity {
            id: machine.id,
            name: machine.name.clone(),
        }
    }

    pub fn owner_profile_at_handshake(&self) -> Option<&ParticipantProfile> {
        self.owner_profile.as_ref()
    }

    pub async fn confirm_owner_profile(
        &self,
        profile: &ParticipantProfile,
    ) -> Result<ParticipantProfile, ChannelError> {
        if !self.hello.capabilities.contains(&Capability::OwnerIdentity) {
            return Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable));
        }
        let params = Map::from_iter([(
            "profile".to_owned(),
            serde_json::json!(super::identity::profile(profile.clone())),
        )]);
        let saved = self
            .call(RequestAddress::Host, CONFIRM_OWNER_PROFILE, params)
            .await?;
        serde_json::from_value(saved)
            .map(super::identity::native_profile)
            .map_err(|_| ChannelError::InvalidMessage)
    }

    pub async fn read_owner_profile(&self) -> Result<ProfileSnapshot, ChannelError> {
        let result = self
            .call(RequestAddress::Host, READ_OWNER_PROFILE, Map::new())
            .await?;
        serde_json::from_value(result)
            .map(super::identity::native_snapshot)
            .map_err(|_| ChannelError::InvalidMessage)
    }

    pub async fn update_owner_profile(
        &self,
        expected_revision: uuid::Uuid,
        profile: &ParticipantProfile,
    ) -> Result<ProfileMutation, ChannelError> {
        let params = Map::from_iter([
            (
                "expectedRevision".to_owned(),
                serde_json::json!(expected_revision),
            ),
            (
                "profile".to_owned(),
                serde_json::json!(super::identity::profile(profile.clone())),
            ),
        ]);
        let result = self
            .call(RequestAddress::Host, UPDATE_OWNER_PROFILE, params)
            .await?;
        serde_json::from_value(result)
            .map(super::identity::native_mutation)
            .map_err(|_| ChannelError::InvalidMessage)
    }

    pub async fn call(
        &self,
        address: RequestAddress,
        operation: impl Into<String>,
        params: Map<String, Value>,
    ) -> Result<Value, ChannelError> {
        self.call_cancellable(address, operation, params, pending())
            .await
    }

    /// Request cancellation without inferring whether the operation stopped.
    /// The runtime's terminal reply determines the outcome.
    pub async fn call_cancellable(
        &self,
        address: RequestAddress,
        operation: impl Into<String>,
        params: Map<String, Value>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Value, ChannelError> {
        self.invoke(address, operation.into(), params, None, cancel)
            .await
    }

    pub fn operation_key(&self) -> OperationKey {
        OperationKey {
            instance_id: self.hello.instance_id,
            key: Uuid::new_v4(),
        }
    }

    /// Submit a keyed mutation once. Recover an interrupted call by querying
    /// its outcome on a new authenticated connection.
    pub async fn call_keyed(
        &self,
        address: RequestAddress,
        operation: impl Into<String>,
        params: Map<String, Value>,
        key: OperationKey,
    ) -> Result<Value, ChannelError> {
        if key.instance_id != self.hello.instance_id {
            return Err(ChannelError::Operation(
                RuntimeError::OperationInstanceChanged,
            ));
        }
        self.invoke(address, operation.into(), params, Some(key), pending())
            .await
    }

    /// Obtain the served tool definitions and their server-issued addresses,
    /// on this same authenticated Agent connection.
    pub async fn agent_catalogue(&self) -> Result<Vec<AgentTool>, ChannelError> {
        let mut request = self.request()?;
        request
            .send(control_frame(&ClientMessage::AgentCatalogue {
                id: request.id,
            })?)
            .await?;
        serde_json::from_value(value(request.wait(ready(()), pending()).await?)?)
            .map_err(|_| ChannelError::InvalidMessage)
    }

    pub async fn operation_outcome(
        &self,
        address: RequestAddress,
        operation: impl Into<String>,
        key: OperationKey,
    ) -> Result<OperationOutcome, ChannelError> {
        let mut request = self.request()?;
        request
            .send(control_frame(&ClientMessage::OperationOutcome {
                id: request.id,
                address,
                operation: operation.into(),
                key,
            })?)
            .await?;
        serde_json::from_value(value(request.wait(ready(()), pending()).await?)?)
            .map_err(|_| ChannelError::InvalidMessage)
    }

    async fn invoke(
        &self,
        address: RequestAddress,
        operation: String,
        params: Map<String, Value>,
        key: Option<OperationKey>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Value, ChannelError> {
        let mut request = self.request()?;
        let encoded = serde_json::to_vec(&params).map_err(FrameError::Json)?;
        let inline = if encoded.len() <= MAX_PAYLOAD_LEN {
            Some(control_frame(&ClientMessage::Request {
                id: request.id,
                address: address.clone(),
                operation: operation.clone(),
                params,
                key,
            })?)
        } else {
            None
        };
        if let Some(frame) = inline.filter(|frame| fits_control(frame).unwrap_or(false)) {
            request.send(frame).await?;
            return value(request.wait(ready(()), cancel).await?);
        }

        if encoded.len() > MAX_JSON_BYTES {
            return Err(ChannelError::TransferLimit);
        }
        let length = encoded.len();
        let transfer = self
            .link
            .offer(|transfer| {
                let frame = control_frame(&ClientMessage::StreamedRequest {
                    id: request.id,
                    address,
                    operation,
                    transfer: transfer.transfer(length),
                    key,
                })?;
                require_control(frame)
            })
            .await?;
        request.sent = true;
        value(
            request
                .wait(
                    transfer.transmit(Cursor::new(encoded), Some(length as u64)),
                    cancel,
                )
                .await?,
        )
    }

    /// Deliver native bytes with receiver-granted credit. The object was
    /// prepared on this connection; the receive operation is not publication.
    pub async fn upload_bytes(
        &self,
        address: RequestAddress,
        capability: Capability,
        object: String,
        reader: impl AsyncRead + Unpin,
        length: u64,
        cancel: impl Future<Output = ()>,
    ) -> Result<(), ChannelError> {
        let mut request = self.request()?;
        let transfer = self
            .link
            .offer(|transfer| {
                require_control(control_frame(&ClientMessage::Upload {
                    id: request.id,
                    address,
                    capability,
                    object,
                    transfer: transfer.byte_transfer(length),
                })?)
            })
            .await?;
        request.sent = true;
        value(
            request
                .wait(transfer.transmit(reader, Some(length)), cancel)
                .await?,
        )?;
        Ok(())
    }

    /// Wait for registration before dispatching a read for the initial snapshot.
    pub async fn set_signal_interest(
        &self,
        address: RequestAddress,
        capability: Capability,
        enabled: bool,
    ) -> Result<(), ChannelError> {
        let mut request = self.request()?;
        request
            .send(control_frame(&ClientMessage::Interest {
                id: request.id,
                address,
                capability,
                enabled,
            })?)
            .await?;
        value(request.wait(ready(()), pending()).await?).map(|_| ())
    }

    pub async fn next_signal(&self) -> Result<SignalNotification, ChannelError> {
        tokio::select! {
            biased;
            () = self.link.until_closed() => Err(ChannelError::Closed),
            event = self.events.next() => Ok(event),
        }
    }

    pub async fn open_bytes(
        &self,
        address: RequestAddress,
        capability: Capability,
        object: String,
    ) -> Result<ByteStream, ChannelError> {
        self.open_stream(address, capability, StreamQuery::Bytes { object })
            .await
    }

    /// A bounded seek within an already issued playback source. Old peers
    /// cannot issue a playback handle, so the new query is never sent to them.
    pub async fn open_range_bytes(
        &self,
        address: RequestAddress,
        capability: Capability,
        object: String,
        offset: u64,
        length: u64,
    ) -> Result<ByteStream, ChannelError> {
        self.open_stream(
            address,
            capability,
            StreamQuery::ByteRange {
                object,
                offset,
                length,
            },
        )
        .await
    }

    /// Consume one prepared exact resource of an issued web root.
    pub async fn open_web_resource(
        &self,
        address: RequestAddress,
        object: String,
        ticket: String,
    ) -> Result<ByteStream, ChannelError> {
        self.open_stream(
            address,
            Capability::ContentSource,
            StreamQuery::WebResource { object, ticket },
        )
        .await
    }

    /// A position already rendered by this consumer, scoped to the current
    /// runtime instance and exact source. The new attachment gets a snapshot
    /// from that boundary (including a gap if history is no longer retained).
    pub fn resume_at(
        &self,
        address: RequestAddress,
        capability: Capability,
        object: String,
        position: u64,
    ) -> ResumePosition {
        ResumePosition {
            instance_id: self.hello().instance_id,
            address,
            capability,
            object,
            position,
        }
    }

    pub async fn follow(
        &self,
        address: RequestAddress,
        capability: Capability,
        object: String,
        resume: Option<ResumePosition>,
    ) -> Result<PositionedStream<'_>, ChannelError> {
        PositionedStream::open(self, address, capability, object, resume).await
    }

    pub(super) async fn open_stream(
        &self,
        address: RequestAddress,
        capability: Capability,
        query: StreamQuery,
    ) -> Result<ByteStream, ChannelError> {
        let mut request = self.request()?;
        request
            .send(control_frame(&ClientMessage::OpenStream {
                id: request.id,
                address,
                capability,
                query,
            })?)
            .await?;
        match request.wait(ready(()), pending()).await? {
            Response::Stream(bytes) => Ok(bytes),
            Response::Value(_) => Err(ChannelError::UnexpectedReply),
        }
    }

    fn request(&self) -> Result<Request<'_>, ChannelError> {
        let mut pending = self.pending.lock().unwrap();
        if self.link.is_closed() {
            return Err(ChannelError::Closed);
        }
        if pending.requests.len() >= MAX_REQUESTS {
            return Err(ChannelError::TransferLimit);
        }
        let id = pending
            .next_id
            .checked_add(1)
            .ok_or(ChannelError::RequestIdsExhausted)?;
        pending.next_id = id;
        let (outcome, reply) = oneshot::channel();
        pending.requests.insert(id, Some(outcome));
        Ok(Request {
            client: self,
            id,
            reply,
            sent: false,
            finished: false,
            cancelled: false,
        })
    }
}

impl Drop for ChannelClient {
    fn drop(&mut self) {
        self.link.close();
        self.driver.abort();
    }
}

fn require_control(frame: Frame) -> Result<Frame, ChannelError> {
    if fits_control(&frame)? {
        Ok(frame)
    } else {
        Err(FrameError::JsonTooLarge.into())
    }
}

fn value(response: Response) -> Result<Value, ChannelError> {
    match response {
        Response::Value(value) => Ok(value),
        Response::Stream(_) => Err(ChannelError::UnexpectedReply),
    }
}

struct Request<'a> {
    client: &'a ChannelClient,
    id: u64,
    reply: oneshot::Receiver<Outcome>,
    sent: bool,
    finished: bool,
    cancelled: bool,
}

impl Request<'_> {
    async fn send(&mut self, frame: Frame) -> Result<(), ChannelError> {
        self.client.link.send(require_control(frame)?).await?;
        self.sent = true;
        Ok(())
    }

    fn cancel(&mut self) {
        if !self.cancelled {
            self.client
                .link
                .try_send(&ClientMessage::Cancel { id: self.id });
            self.cancelled = true;
        }
    }

    async fn wait(
        mut self,
        upload: impl Future<Output = ()>,
        cancel: impl Future<Output = ()>,
    ) -> Outcome {
        tokio::pin!(upload, cancel);
        let mut uploaded = false;
        loop {
            tokio::select! {
                reply = &mut self.reply => {
                    self.finished = true;
                    return reply.unwrap_or(Err(ChannelError::Closed));
                }
                () = &mut upload, if !uploaded => {
                    uploaded = true;
                }
                () = &mut cancel, if !self.cancelled => self.cancel(),
            }
        }
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        if !self.sent {
            self.client
                .pending
                .lock()
                .unwrap()
                .requests
                .remove(&self.id);
        } else if !self.finished {
            self.cancel();
        }
    }
}

async fn client_dispatch(
    mut inbox: mpsc::Receiver<Frame>,
    link: &Arc<Link>,
    pending: &Mutex<Pending>,
    events: &SignalQueue,
    instance: Uuid,
) -> Result<(), ChannelError> {
    let mut bodies = FuturesUnordered::<BoxFuture<'_, (u64, ReplySender, Outcome)>>::new();
    loop {
        tokio::select! {
            Some((id, sender, result)) = bodies.next() => {
                pending.lock().unwrap().requests.remove(&id);
                let _ = sender.send(result);
            }
            message = inbox.recv() => {
                let Some(frame) = message else { return Ok(()) };
                let Some(message) = link.receive(frame)? else { continue };
                match decode::<ServerMessage>(message)? {
                    ServerMessage::Reply { id, instance_id, outcome } => {
                        if instance_id != instance {
                            continue;
                        }
                        let sender = pending.lock().unwrap().requests.get_mut(&id).and_then(Option::take)
                            .ok_or(ChannelError::UnexpectedReply)?;
                        match outcome {
                            Reply::Body { transfer } => {
                                let mut bytes = link.begin_receive(transfer.stream_id, Some(transfer.length))?;
                                bodies.push(Box::pin(async move {
                                    let result = bytes.read_json().await.and_then(operation_reply);
                                    (id, sender, result)
                                }));
                            }
                            other => {
                                pending.lock().unwrap().requests.remove(&id);
                                let result = match other {
                                    Reply::Stream { stream_id, length } => Ok(Response::Stream(link.begin_receive(stream_id, length)?)),
                                    other => operation_reply(other),
                                };
                                let _ = sender.send(result);
                            }
                        }
                    }
                    ServerMessage::Signal { event } => events.push(event),
                    ServerMessage::Rejected { error } => {
                        for sender in pending.lock().unwrap().requests.values_mut().filter_map(Option::take) {
                            let _ = sender.send(Err(ChannelError::Rejected(error.clone())));
                        }
                        return Ok(());
                    }
                    ServerMessage::Welcome(_) | ServerMessage::OwnerWelcome { .. } => {
                        return Err(ChannelError::UnexpectedReply);
                    }
                }
            }
        }
    }
}

fn operation_reply(reply: Reply) -> Outcome {
    match reply {
        Reply::Ok { value } => Ok(Response::Value(value)),
        Reply::Error { error } => Err(ChannelError::Operation(error)),
        Reply::Cancelled => Err(ChannelError::Cancelled),
        _ => Err(ChannelError::UnexpectedReply),
    }
}

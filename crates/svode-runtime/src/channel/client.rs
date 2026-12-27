use std::future::{Future, pending, ready};
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Map, Value};
use svode_client::requests::{Delivery, RequestError, Requests};
use svode_client::{Endpoint, Handshake, HandshakeError, Progress};
use svode_core::runtime::identity::{
    DeviceIdentity, ParticipantProfile, ProfileMutation, ProfileSnapshot,
};
use svode_protocol::{
    AgentTool, Capability, ClientHello, ClientMessage, OperationKey, OperationOutcome, Reply,
    RequestAddress, RuntimeError, ServerHello, ServerMessage, SignalNotification, StreamQuery,
    Transfer,
    framing::{Frame, MAX_PAYLOAD_LEN, control_frame, decode_control as decode, fits_control},
    routing::names::{CONFIRM_OWNER_PROFILE, READ_OWNER_PROFILE, UPDATE_OWNER_PROFILE},
    stream::MAX_JSON_BYTES,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::framing::FrameError;

use super::events::SignalQueue;
use super::flow::ByteStream;
use super::{ChannelError, CloseLink, Link, PositionedStream, ResumePosition, run_link};

enum Response {
    Value(Value),
    Stream(ByteStream),
}

type Outcome = Result<Response, ChannelError>;
type ReplySender = oneshot::Sender<Outcome>;

type Pending = Requests<ReplySender>;

impl From<RequestError> for ChannelError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Closed => Self::Closed,
            RequestError::TransferLimit => Self::TransferLimit,
            RequestError::IdsExhausted => Self::RequestIdsExhausted,
            RequestError::UnexpectedReply => Self::UnexpectedReply,
        }
    }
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

impl From<HandshakeError> for ChannelError {
    fn from(error: HandshakeError) -> Self {
        match error {
            HandshakeError::Frame(error) => Self::Frame(error.into()),
            HandshakeError::InvalidMessage => Self::InvalidMessage,
            HandshakeError::WrongProjection => Self::Operation(RuntimeError::ProjectionDenied),
            HandshakeError::Rejected(error) => Self::Rejected(error),
            HandshakeError::Closed => Self::Closed,
            HandshakeError::Truncated => Self::Frame(FrameError::Truncated),
        }
    }
}

impl ChannelClient {
    pub async fn connect(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ClientHello,
    ) -> Result<Self, ChannelError> {
        Self::connect_endpoint(io, hello, Endpoint::Interface).await
    }

    /// Authenticate an owner device over a channel already protected by the
    /// host OS account. A saved machine must match before the channel is exposed.
    pub async fn connect_owner(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ClientHello,
        device: DeviceIdentity,
        expected_machine_id: Option<Uuid>,
    ) -> Result<Self, ChannelError> {
        Self::connect_endpoint(
            io,
            hello,
            Endpoint::Owner {
                device: super::identity::device(device),
                expected_machine_id,
            },
        )
        .await
    }

    pub(crate) async fn connect_endpoint(
        mut io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ClientHello,
        endpoint: Endpoint,
    ) -> Result<Self, ChannelError> {
        let (mut handshake, greeting) = Handshake::open(hello, endpoint)?;
        io.write_all(&greeting).await.map_err(FrameError::Io)?;
        drop(greeting);
        io.flush().await.map_err(FrameError::Io)?;
        // Keep the scratch buffer out of nested connection futures.
        let mut buffer = vec![0; 4096];
        loop {
            let limit = handshake.read_limit().min(buffer.len());
            let count = io
                .read(&mut buffer[..limit])
                .await
                .map_err(FrameError::Io)?;
            if count == 0 {
                return Err(handshake.closed().into());
            }
            match handshake.receive(&mut &buffer[..count])? {
                Progress::Waiting(next) => handshake = next,
                Progress::Connected { hello, profile } => {
                    return Ok(Self::start(
                        io,
                        hello,
                        profile.map(super::identity::native_profile),
                    ));
                }
            }
        }
    }

    fn start(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        hello: ServerHello,
        owner_profile: Option<ParticipantProfile>,
    ) -> Self {
        let (link, writer) = Link::new();
        let pending = Arc::new(Mutex::new(Pending::new(hello.instance_id)));
        let events = Arc::new(SignalQueue::default());
        let driver = tokio::spawn({
            let link = link.clone();
            let pending = pending.clone();
            let events = events.clone();
            async move {
                let _closed = CloseLink(link.clone());
                let outgoing_signals = SignalQueue::default();
                let result = run_link(io, &link, writer, &outgoing_signals, |inbox| {
                    client_dispatch(inbox, &link, &pending, &events)
                })
                .await;
                let waiters = pending.lock().unwrap().close();
                for sender in waiters {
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
        let request = self.request()?;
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
        let request = self.request()?;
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
        let request = self.request()?;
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
        tokio::pin!(cancel);
        if let Some(frame) = inline.filter(|frame| fits_control(frame).unwrap_or(false)) {
            tokio::select! {
                biased;
                () = &mut cancel => return Err(ChannelError::Cancelled),
                sent = request.send(frame) => sent?,
            }
            return value(request.wait(ready(()), cancel).await?);
        }

        if encoded.len() > MAX_JSON_BYTES {
            return Err(ChannelError::TransferLimit);
        }
        let length = encoded.len();
        let transfer = request
            .offer(length as u64, &mut cancel, |transfer| {
                Ok(control_frame(&ClientMessage::StreamedRequest {
                    id: request.id,
                    address,
                    operation,
                    transfer,
                    key,
                })?)
            })
            .await?;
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
        let request = self.request()?;
        tokio::pin!(cancel);
        let transfer = request
            .offer(length, &mut cancel, |transfer| {
                Ok(control_frame(&ClientMessage::Upload {
                    id: request.id,
                    address,
                    capability,
                    object,
                    transfer,
                })?)
            })
            .await?;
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
        let request = self.request()?;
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
        let request = self.request()?;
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
        let (outcome, reply) = oneshot::channel();
        let id = pending.reserve(outcome)?;
        Ok(Request {
            client: self,
            id,
            reply,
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
}

impl Request<'_> {
    fn commit(&self, frame: Frame, transfer: Option<Transfer>) -> Result<Frame, ChannelError> {
        let frame = require_control(frame)?;
        self.client
            .pending
            .lock()
            .unwrap()
            .sent(self.id, transfer)?;
        Ok(frame)
    }

    async fn send(&self, frame: Frame) -> Result<(), ChannelError> {
        self.client
            .link
            .send_prepared(|| self.commit(frame, None))
            .await
    }

    async fn offer(
        &self,
        length: u64,
        cancel: impl Future<Output = ()>,
        announcement: impl FnOnce(Transfer) -> Result<Frame, ChannelError>,
    ) -> Result<super::flow::Outgoing, ChannelError> {
        tokio::select! {
            biased;
            () = cancel => Err(ChannelError::Cancelled),
            result = self.client.link.offer(|stream| {
                let transfer = stream.byte_transfer(length);
                self.commit(announcement(transfer)?, Some(transfer))
            }) => result,
        }
    }

    fn cancel(&self) {
        let message = self.client.pending.lock().unwrap().cancel(self.id);
        if let Some(message) = message {
            self.client.link.try_send(&message);
        }
    }

    async fn wait(
        mut self,
        upload: impl Future<Output = ()>,
        cancel: impl Future<Output = ()>,
    ) -> Outcome {
        tokio::pin!(upload, cancel);
        let mut uploaded = false;
        let mut listening = true;
        loop {
            tokio::select! {
                reply = &mut self.reply => {
                    return reply.unwrap_or(Err(ChannelError::Closed));
                }
                () = &mut upload, if !uploaded => {
                    uploaded = true;
                }
                () = &mut cancel, if listening => {
                    listening = false;
                    self.cancel();
                }
            }
        }
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn client_dispatch(
    mut inbox: mpsc::Receiver<Frame>,
    link: &Arc<Link>,
    pending: &Mutex<Pending>,
    events: &SignalQueue,
) -> Result<(), ChannelError> {
    let mut bodies = FuturesUnordered::<BoxFuture<'_, (u64, u32, Outcome)>>::new();
    loop {
        tokio::select! {
            Some((id, stream_id, result)) = bodies.next() => {
                let sender = pending.lock().unwrap().finish_body(id, stream_id)?;
                let _ = sender.send(result);
            }
            message = inbox.recv() => {
                let Some(frame) = message else { return Ok(()) };
                let Some(message) = link.receive(frame)? else { continue };
                match decode::<ServerMessage>(message)? {
                    ServerMessage::Reply { id, instance_id, outcome } => {
                        let delivery = pending.lock().unwrap().reply(id, instance_id, outcome)?;
                        match delivery {
                            Delivery::Stale => continue,
                            Delivery::ReceiveBody(transfer) => {
                                let mut bytes = link.begin_receive(transfer.stream_id, Some(transfer.length))?;
                                bodies.push(Box::pin(async move {
                                    let result = bytes.read_json().await.and_then(operation_reply);
                                    (id, transfer.stream_id, result)
                                }));
                            }
                            Delivery::Complete { waiter: sender, reply } => {
                                let result = match reply {
                                    Reply::Stream { stream_id, length } => Ok(Response::Stream(link.begin_receive(stream_id, length)?)),
                                    other => operation_reply(other),
                                };
                                let _ = sender.send(result);
                            }
                        }
                    }
                    ServerMessage::Signal { event } => events.push(event),
                    ServerMessage::Rejected { error } => {
                        let waiters = pending.lock().unwrap().close();
                        for sender in waiters {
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

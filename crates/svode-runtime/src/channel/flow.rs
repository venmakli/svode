//! Receiver-granted byte windows shared by both directions of a connection.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::{future::Future, pin::Pin};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use crate::framing::{Frame, MAX_PAYLOAD_LEN, write_frame};

use super::{ChannelError, control_frame};

pub(super) const MAX_STREAMS: usize = 4;
pub(super) const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;
const WINDOW: u64 = 1024 * 1024;
const CONTROL_QUEUE: usize = 64;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Transfer {
    pub(super) stream_id: u32,
    pub(super) length: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamEnd {
    Complete,
    Cancelled,
    SourceFailed,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum FlowMessage {
    #[serde(rename = "stream_credit")]
    Credit { stream_id: u32, consumed: u64 },
    #[serde(rename = "stream_end")]
    End {
        stream_id: u32,
        offset: u64,
        reason: StreamEnd,
    },
    #[serde(rename = "stream_stop")]
    Stop { stream_id: u32 },
    #[serde(rename = "stream_released")]
    Released { stream_id: u32 },
}

#[derive(Default)]
struct Sending {
    sent: u64,
    consumed: Option<u64>,
    stopped: bool,
    ended: bool,
}

struct SendSlot {
    state: Mutex<Sending>,
    changed: Notify,
}

#[derive(Default)]
struct Receiving {
    received: u64,
    consumed: u64,
    limit: u64,
    granted: Option<u64>,
    data: VecDeque<u8>,
    stopped: bool,
    end: Option<StreamEnd>,
}

struct ReceiveSlot {
    length: Option<u64>,
    state: Mutex<Receiving>,
    changed: Notify,
    terminal: Notify,
}

struct Block {
    id: u32,
    data: Vec<u8>,
    written: oneshot::Sender<()>,
}

#[derive(Default)]
struct Slots {
    next_id: u32,
    last_received_id: u32,
    outgoing: HashMap<u32, Arc<SendSlot>>,
    incoming: HashMap<u32, Arc<ReceiveSlot>>,
}

pub(super) struct Link {
    slots: Mutex<Slots>,
    control: mpsc::Sender<Control>,
    offers: tokio::sync::Mutex<()>,
    blocks: mpsc::Sender<Block>,
    credit: Mutex<BTreeMap<u32, u64>>,
    credit_changed: Notify,
    closed: watch::Sender<bool>,
    pub(super) json_budget: Arc<Semaphore>,
}

enum Control {
    Frame {
        frame: Frame,
        flushed: Option<oneshot::Sender<()>>,
    },
    Shutdown(oneshot::Sender<()>),
}

pub(super) struct Writer {
    control: mpsc::Receiver<Control>,
    blocks: mpsc::Receiver<Block>,
}

impl Link {
    pub(super) fn new() -> (Arc<Self>, Writer) {
        let (control, control_rx) = mpsc::channel(CONTROL_QUEUE);
        let (blocks, blocks_rx) = mpsc::channel(1);
        let (closed, _) = watch::channel(false);
        let link = Arc::new(Self {
            slots: Mutex::default(),
            control,
            offers: tokio::sync::Mutex::new(()),
            blocks,
            credit: Mutex::default(),
            credit_changed: Notify::new(),
            closed,
            json_budget: Arc::new(Semaphore::new(MAX_JSON_BYTES)),
        });
        (
            link,
            Writer {
                control: control_rx,
                blocks: blocks_rx,
            },
        )
    }

    pub(super) fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    pub(super) async fn until_closed(&self) {
        let mut closed = self.closed.subscribe();
        let _ = closed.wait_for(|closed| *closed).await;
    }

    pub(super) fn close(&self) {
        self.closed.send_replace(true);
        self.slots.lock().unwrap().incoming.clear();
        self.slots.lock().unwrap().outgoing.clear();
        self.credit.lock().unwrap().clear();
    }

    pub(super) async fn send(&self, frame: Frame) -> Result<(), ChannelError> {
        tokio::select! {
            () = self.until_closed() => Err(ChannelError::Closed),
            result = self.control.send(Control::Frame { frame, flushed: None }) => result.map_err(|_| ChannelError::Closed),
        }
    }

    pub(super) async fn send_and_flush(&self, frame: Frame) -> Result<(), ChannelError> {
        let (flushed, receipt) = oneshot::channel();
        self.control
            .send(Control::Frame {
                frame,
                flushed: Some(flushed),
            })
            .await
            .map_err(|_| ChannelError::Closed)?;
        receipt.await.map_err(|_| ChannelError::Closed)
    }

    pub(super) async fn shutdown(&self) -> Result<(), ChannelError> {
        let (closed, receipt) = oneshot::channel();
        self.control
            .send(Control::Shutdown(closed))
            .await
            .map_err(|_| ChannelError::Closed)?;
        receipt.await.map_err(|_| ChannelError::Closed)
    }

    pub(super) async fn offer(
        self: &Arc<Self>,
        announcement: impl FnOnce(&Outgoing) -> Result<Frame, ChannelError>,
    ) -> Result<Outgoing, ChannelError> {
        // Allocation and enqueue are ordered. No data transfer holds this lock.
        let _ordered = self.offers.lock().await;
        let mut transfer = self.begin_send()?;
        self.send(announcement(&transfer)?).await?;
        transfer.offered = true;
        Ok(transfer)
    }

    pub(super) fn try_send(&self, message: &impl Serialize) {
        if !self.is_closed()
            && control_frame(message)
                .and_then(|frame| {
                    self.control
                        .try_send(Control::Frame {
                            frame,
                            flushed: None,
                        })
                        .map_err(|_| ChannelError::Closed)
                })
                .is_err()
        {
            self.close();
        }
    }

    fn begin_send(self: &Arc<Self>) -> Result<Outgoing, ChannelError> {
        let mut slots = self.slots.lock().unwrap();
        if slots.outgoing.len() >= MAX_STREAMS {
            return Err(ChannelError::TransferLimit);
        }
        let id = slots
            .next_id
            .checked_add(1)
            .ok_or(ChannelError::TransferLimit)?;
        slots.next_id = id;
        let slot = Arc::new(SendSlot {
            state: Mutex::default(),
            changed: Notify::new(),
        });
        slots.outgoing.insert(id, slot.clone());
        Ok(Outgoing {
            link: self.clone(),
            id,
            slot,
            offered: false,
        })
    }

    pub(super) fn begin_receive(
        self: &Arc<Self>,
        stream_id: u32,
        length: Option<u64>,
    ) -> Result<ByteStream, ChannelError> {
        let mut slots = self.slots.lock().unwrap();
        if slots.incoming.len() >= MAX_STREAMS {
            return Err(ChannelError::TransferLimit);
        }
        if stream_id <= slots.last_received_id {
            return Err(ChannelError::InvalidFlow);
        }
        let slot = Arc::new(ReceiveSlot {
            state: Mutex::default(),
            length,
            changed: Notify::new(),
            terminal: Notify::new(),
        });
        slots.incoming.insert(stream_id, slot.clone());
        slots.last_received_id = stream_id;
        Ok(ByteStream {
            link: self.clone(),
            id: stream_id,
            slot,
            accepted: false,
        })
    }

    fn credit(&self, id: u32, offset: u64) {
        let mut pending = self.credit.lock().unwrap();
        let previous = pending.entry(id).or_insert(0);
        *previous = (*previous).max(offset);
        self.credit_changed.notify_one();
    }

    fn receiving(&self, id: u32) -> Result<Arc<ReceiveSlot>, ChannelError> {
        self.slots
            .lock()
            .unwrap()
            .incoming
            .get(&id)
            .cloned()
            .ok_or(ChannelError::InvalidFlow)
    }

    fn sending(&self, id: u32) -> Result<Arc<SendSlot>, ChannelError> {
        self.slots
            .lock()
            .unwrap()
            .outgoing
            .get(&id)
            .cloned()
            .ok_or(ChannelError::InvalidFlow)
    }

    /// Consume a stream frame and return ordinary control messages unchanged.
    pub(super) fn receive(&self, frame: Frame) -> Result<Option<Map<String, Value>>, ChannelError> {
        match frame {
            Frame::Binary {
                stream_id,
                offset,
                payload,
            } => {
                let slot = self.receiving(stream_id)?;
                let mut state = slot.state.lock().unwrap();
                let end = offset
                    .checked_add(payload.len() as u64)
                    .ok_or(ChannelError::InvalidFlow)?;
                if state.end.is_some() || offset != state.received || end > state.limit {
                    return Err(ChannelError::InvalidFlow);
                }
                state.received = end;
                if !state.stopped {
                    state.data.extend(payload);
                    slot.changed.notify_one();
                }
                Ok(None)
            }
            Frame::Json(value) => match value.get("type").and_then(Value::as_str) {
                Some("stream_credit" | "stream_end" | "stream_stop" | "stream_released") => {
                    let control = serde_json::from_value(Value::Object(value))
                        .map_err(|_| ChannelError::InvalidMessage)?;
                    self.receive_control(control)?;
                    Ok(None)
                }
                _ => Ok(Some(value)),
            },
        }
    }

    fn receive_control(&self, message: FlowMessage) -> Result<(), ChannelError> {
        match message {
            FlowMessage::Credit {
                stream_id,
                consumed,
            } => {
                let slot = self.sending(stream_id)?;
                let mut state = slot.state.lock().unwrap();
                if consumed > state.sent || consumed.checked_add(WINDOW).is_none() {
                    return Err(ChannelError::InvalidFlow);
                }
                if state.consumed.is_none_or(|previous| consumed > previous) {
                    state.consumed = Some(consumed);
                    slot.changed.notify_one();
                }
            }
            FlowMessage::End {
                stream_id,
                offset,
                reason,
            } => {
                let slot = self.receiving(stream_id)?;
                let mut state = slot.state.lock().unwrap();
                if state.end.is_some()
                    || state.received != offset
                    || (reason == StreamEnd::Complete
                        && slot.length.is_some_and(|len| len != offset))
                {
                    return Err(ChannelError::InvalidFlow);
                }
                state.end = Some(reason);
                slot.terminal.notify_waiters();
                if state.stopped {
                    drop(state);
                    self.release(stream_id);
                } else {
                    slot.changed.notify_one();
                }
            }
            FlowMessage::Stop { stream_id } => {
                let slot = self.sending(stream_id)?;
                let mut state = slot.state.lock().unwrap();
                state.stopped = true;
                slot.changed.notify_one();
            }
            FlowMessage::Released { stream_id } => {
                let mut slots = self.slots.lock().unwrap();
                if !slots
                    .outgoing
                    .get(&stream_id)
                    .is_some_and(|slot| slot.state.lock().unwrap().ended)
                {
                    return Err(ChannelError::InvalidFlow);
                }
                slots.outgoing.remove(&stream_id);
            }
        }
        Ok(())
    }

    fn release(&self, id: u32) {
        self.slots.lock().unwrap().incoming.remove(&id);
        self.credit.lock().unwrap().remove(&id);
        self.try_send(&FlowMessage::Released { stream_id: id });
    }

    async fn next_credit(&self) -> (u32, u64) {
        loop {
            if let Some(credit) = self.credit.lock().unwrap().pop_first() {
                return credit;
            }
            self.credit_changed.notified().await;
        }
    }
}

impl Writer {
    pub(super) async fn run(
        mut self,
        mut io: impl AsyncWrite + Unpin,
        link: &Link,
        signals: &super::events::SignalQueue,
    ) -> Result<(), ChannelError> {
        loop {
            tokio::select! {
                biased;
                () = link.until_closed() => return Ok(()),
                frame = self.control.recv() => {
                    match frame {
                        Some(Control::Frame { frame, flushed }) => {
                            write_frame(&mut io, &frame).await?;
                            if let Some(flushed) = flushed {
                                io.flush().await.map_err(crate::framing::FrameError::Io)?;
                                let _ = flushed.send(());
                                continue;
                            }
                        }
                        Some(Control::Shutdown(closed)) => {
                            io.flush().await.map_err(crate::framing::FrameError::Io)?;
                            io.shutdown().await.map_err(crate::framing::FrameError::Io)?;
                            let _ = closed.send(());
                            return Ok(());
                        }
                        None => return Ok(()),
                    }
                }
                (stream_id, consumed) = link.next_credit() => {
                    let Ok(slot) = link.receiving(stream_id) else { continue };
                    {
                        let mut state = slot.state.lock().unwrap();
                        if state.stopped || state.end.is_some()
                            || state.granted.is_some_and(|granted| consumed <= granted)
                        {
                            continue;
                        }
                        state.granted = Some(consumed);
                        let limit = consumed.saturating_add(WINDOW);
                        state.limit = slot.length.map_or(limit, |length| limit.min(length));
                    }
                    let frame = control_frame(&FlowMessage::Credit { stream_id, consumed })?;
                    write_frame(&mut io, &frame).await?;
                }
                event = signals.next() => {
                    let frame = super::events::signal_frame(event)?;
                    write_frame(&mut io, &frame).await?;
                }
                block = self.blocks.recv() => {
                    let Some(block) = block else { return Ok(()) };
                    let Ok(slot) = link.sending(block.id) else { continue };
                    let offset = {
                        let mut state = slot.state.lock().unwrap();
                        if state.ended || state.stopped { continue }
                        let offset = state.sent;
                        state.sent += block.data.len() as u64;
                        offset
                    };
                    write_frame(&mut io, &Frame::Binary {
                        stream_id: block.id,
                        offset,
                        payload: block.data,
                    }).await?;
                    let _ = block.written.send(());
                }
            }
            io.flush().await.map_err(crate::framing::FrameError::Io)?;
        }
    }
}

pub(super) struct Outgoing {
    link: Arc<Link>,
    id: u32,
    slot: Arc<SendSlot>,
    offered: bool,
}

impl Outgoing {
    pub(super) fn id(&self) -> u32 {
        self.id
    }

    pub(super) fn transfer(&self, length: usize) -> Transfer {
        self.byte_transfer(length as u64)
    }

    pub(super) fn byte_transfer(&self, length: u64) -> Transfer {
        Transfer {
            stream_id: self.id,
            length,
        }
    }

    pub(super) async fn transmit(self, reader: impl AsyncRead + Unpin, length: Option<u64>) {
        self.transmit_cancellable(reader, length, None).await
    }
    pub(super) async fn transmit_cancellable(
        mut self,
        reader: impl AsyncRead + Unpin,
        length: Option<u64>,
        cancellation: Option<Pin<Box<dyn Future<Output = StreamEnd> + Send>>>,
    ) {
        let end = tokio::select! {
            biased;
            reason=async{match cancellation{Some(cancel)=>cancel.await,None=>std::future::pending().await}}=>reason,
            result=self.copy(reader,length)=>match result{
                Ok(())=>StreamEnd::Complete,
                Err(ChannelError::StreamClosed(StreamEnd::Cancelled)|ChannelError::Closed)=>StreamEnd::Cancelled,
                Err(error)=>{tracing::debug!(%error,"runtime stream source failed");StreamEnd::SourceFailed}
            }
        };
        self.finish(end);
    }

    async fn ready(&self, length: Option<u64>) -> Result<usize, ChannelError> {
        loop {
            {
                let state = self.slot.state.lock().unwrap();
                if state.stopped {
                    return Err(ChannelError::StreamClosed(StreamEnd::Cancelled));
                }
                let remaining = length.map_or(u64::MAX, |end| end - state.sent);
                if remaining == 0 {
                    return Ok(0);
                }
                if let Some(consumed) = state.consumed {
                    let available = consumed + WINDOW - state.sent;
                    let size = available.min(remaining).min(MAX_PAYLOAD_LEN as u64) as usize;
                    if size > 0 {
                        return Ok(size);
                    }
                }
            }
            tokio::select! {
                () = self.link.until_closed() => return Err(ChannelError::Closed),
                () = self.slot.changed.notified() => {}
            }
        }
    }

    async fn copy(
        &self,
        mut reader: impl AsyncRead + Unpin,
        length: Option<u64>,
    ) -> Result<(), ChannelError> {
        loop {
            let size = self.ready(length).await?;
            if size == 0 {
                return Ok(());
            }
            let mut data = vec![0; size];
            let read = loop {
                tokio::select! {
                    () = self.link.until_closed() => return Err(ChannelError::Closed),
                    () = self.slot.changed.notified() => {
                        if self.slot.state.lock().unwrap().stopped {
                            return Err(ChannelError::StreamClosed(StreamEnd::Cancelled));
                        }
                    }
                    read = reader.read(&mut data) => break read.map_err(crate::framing::FrameError::Io)?,
                }
            };
            if read == 0 {
                return if length.is_some() {
                    Err(ChannelError::InvalidFlow)
                } else {
                    Ok(())
                };
            }
            data.truncate(read);
            let (written, receipt) = oneshot::channel();
            tokio::select! {
                () = self.link.until_closed() => return Err(ChannelError::Closed),
                result = self.link.blocks.send(Block { id: self.id, data, written }) => {
                    result.map_err(|_| ChannelError::Closed)?;
                }
            }
            tokio::select! {
                () = self.link.until_closed() => return Err(ChannelError::Closed),
                result = receipt => result.map_err(|_| ChannelError::Closed)?,
            }
        }
    }

    fn finish(&mut self, reason: StreamEnd) {
        if !self.offered {
            self.link.slots.lock().unwrap().outgoing.remove(&self.id);
            return;
        }
        let mut state = self.slot.state.lock().unwrap();
        if state.ended {
            return;
        }
        state.ended = true;
        let offset = state.sent;
        let reason = if state.stopped {
            StreamEnd::Cancelled
        } else {
            reason
        };
        drop(state);
        self.link.try_send(&FlowMessage::End {
            stream_id: self.id,
            offset,
            reason,
        });
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        self.finish(StreamEnd::Cancelled);
    }
}

/// One cancellable byte stream. A read returns credit only for consumed bytes.
pub struct ByteStream {
    link: Arc<Link>,
    id: u32,
    slot: Arc<ReceiveSlot>,
    accepted: bool,
}

/// A staged upload can be consumed by accepted work while the request
/// waiter is gone. This proof notices connection loss before publication.
#[derive(Clone)]
pub struct TransferLifetime(Arc<Link>);
impl TransferLifetime {
    pub fn disconnected(&self) -> bool {
        self.0.is_closed()
    }
}

impl ByteStream {
    pub fn lifetime(&self) -> TransferLifetime {
        TransferLifetime(self.link.clone())
    }

    pub fn length(&self) -> Option<u64> {
        self.slot.length
    }

    pub(super) fn reserve_json(&self, length: u64) -> Result<OwnedSemaphorePermit, ChannelError> {
        let amount = u32::try_from(length).map_err(|_| ChannelError::TransferLimit)?;
        self.link
            .json_budget
            .clone()
            .try_acquire_many_owned(amount)
            .map_err(|_| ChannelError::TransferLimit)
    }

    pub(super) async fn read_json<T: serde::de::DeserializeOwned + Send + 'static>(
        &mut self,
    ) -> Result<T, ChannelError> {
        let length = self.length().ok_or(ChannelError::InvalidFlow)?;
        let budget = self.reserve_json(length)?;
        let mut data = Vec::with_capacity(length as usize);
        while let Some(chunk) = self.read().await? {
            data.extend(chunk);
        }
        // Keep assembly and its reservation together through decoding.
        tokio::task::spawn_blocking(move || {
            let _budget = budget;
            serde_json::from_slice(&data).map_err(|_| ChannelError::InvalidMessage)
        })
        .await
        .map_err(|_| ChannelError::Closed)?
    }

    /// Observe a failed terminal while a caller is processing an already
    /// delivered block. Completion is not failure; buffered valid bytes may
    /// still be written. This does not compete with the reader's notification.
    pub fn failed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let slot = self.slot.clone();
        let link = self.link.clone();
        async move {
            loop {
                let notified = slot.terminal.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if slot
                    .state
                    .lock()
                    .unwrap()
                    .end
                    .is_some_and(|end| end != StreamEnd::Complete)
                {
                    return;
                }
                tokio::select! { ()=link.until_closed()=>return, _=&mut notified=>{} }
            }
        }
    }

    /// Read and confirm delivery of the next block.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, ChannelError> {
        Ok(self.read_unconfirmed().await?.map(|(bytes, confirmation)| {
            confirmation.confirm();
            bytes
        }))
    }

    /// Read a block whose processing completes later. The caller confirms
    /// it separately. Delaying the first read defers all initial credit.
    pub async fn read_unconfirmed(
        &mut self,
    ) -> Result<Option<(Vec<u8>, ByteConfirmation)>, ChannelError> {
        if self.link.is_closed() {
            return Err(ChannelError::Closed);
        }
        if !self.accepted {
            self.accepted = true;
            self.link.credit(self.id, 0);
        }
        loop {
            {
                let mut state = self.slot.state.lock().unwrap();
                if !state.data.is_empty() {
                    let count = state.data.len().min(MAX_PAYLOAD_LEN);
                    let data = state.data.drain(..count).collect();
                    state.consumed += count as u64;
                    let confirmation = ByteConfirmation {
                        link: Arc::downgrade(&self.link),
                        id: self.id,
                        consumed: state.consumed,
                    };
                    return Ok(Some((data, confirmation)));
                }
                if let Some(end) = state.end {
                    return match end {
                        StreamEnd::Complete => Ok(None),
                        reason => Err(ChannelError::StreamClosed(reason)),
                    };
                }
            }
            tokio::select! {
                () = self.link.until_closed() => return Err(ChannelError::Closed),
                () = self.slot.changed.notified() => {}
            }
        }
    }
}

impl Drop for ByteStream {
    fn drop(&mut self) {
        let mut state = self.slot.state.lock().unwrap();
        if state.end.is_some() {
            drop(state);
            self.link.release(self.id);
        } else if !self.link.is_closed() {
            state.stopped = true;
            state.data.clear();
            drop(state);
            self.link.credit.lock().unwrap().remove(&self.id);
            self.link
                .try_send(&FlowMessage::Stop { stream_id: self.id });
        }
    }
}

/// A cumulative acknowledgement for bytes handed to the receiver.
#[must_use]
pub struct ByteConfirmation {
    link: Weak<Link>,
    id: u32,
    consumed: u64,
}

impl ByteConfirmation {
    pub fn confirm(self) {
        if let Some(link) = self.link.upgrade()
            && !link.is_closed()
            && let Ok(slot) = link.receiving(self.id)
        {
            let state = slot.state.lock().unwrap();
            if !state.stopped && state.end.is_none() {
                link.credit(self.id, self.consumed);
            }
        }
    }
}

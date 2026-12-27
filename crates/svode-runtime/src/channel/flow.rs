//! Receiver-granted byte windows shared by both directions of a connection.

use std::sync::{Arc, Mutex, Weak};
use std::{future::Future, pin::Pin};

use serde::Serialize;
use serde_json::{Map, Value};
use svode_client::flow::{
    Allowance, Confirmation, Effect, FlowError, JsonBudget, Read, Reservation, Windows,
};
use svode_protocol::Transfer;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::framing::write_frame;
use svode_protocol::{
    framing::Frame,
    stream::{FlowMessage, StreamEnd},
};

use super::ChannelError;
use svode_protocol::framing::control_frame;

const CONTROL_QUEUE: usize = 64;

impl From<FlowError> for ChannelError {
    fn from(error: FlowError) -> Self {
        match error {
            FlowError::InvalidMessage => Self::InvalidMessage,
            FlowError::Invalid => Self::InvalidFlow,
            FlowError::Limit => Self::TransferLimit,
            FlowError::Closed => Self::Closed,
            FlowError::End(reason) => Self::StreamClosed(reason),
        }
    }
}

struct Wake {
    changed: Notify,
    failed: watch::Sender<bool>,
}

impl Wake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            changed: Notify::new(),
            failed: watch::channel(false).0,
        })
    }
}

struct Block {
    id: u32,
    data: Vec<u8>,
    written: oneshot::Sender<()>,
}

pub(super) struct Link {
    windows: Mutex<Windows<Arc<Wake>>>,
    control: mpsc::Sender<Control>,
    offers: tokio::sync::Mutex<()>,
    blocks: mpsc::Sender<Block>,
    credit_changed: Notify,
    closed: watch::Sender<bool>,
    json_budget: JsonBudget,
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
            windows: Mutex::default(),
            control,
            offers: tokio::sync::Mutex::new(()),
            blocks,
            credit_changed: Notify::new(),
            closed,
            json_budget: JsonBudget::default(),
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
        self.windows.lock().unwrap().close();
    }

    pub(super) async fn send(&self, frame: Frame) -> Result<(), ChannelError> {
        tokio::select! {
            () = self.until_closed() => Err(ChannelError::Closed),
            result = self.control.send(Control::Frame { frame, flushed: None }) => result.map_err(|_| ChannelError::Closed),
        }
    }

    /// Reserve queue space before committing a request to the driver. Dropping
    /// the future while blocked leaves no announcement or cancellation to send.
    pub(super) async fn send_prepared(
        &self,
        prepare: impl FnOnce() -> Result<Frame, ChannelError>,
    ) -> Result<(), ChannelError> {
        let permit = tokio::select! {
            biased;
            () = self.until_closed() => return Err(ChannelError::Closed),
            result = self.control.reserve() => result.map_err(|_| ChannelError::Closed)?,
        };
        permit.send(Control::Frame {
            frame: prepare()?,
            flushed: None,
        });
        Ok(())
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
        length: Option<u64>,
        announcement: impl FnOnce(&Outgoing) -> Result<Frame, ChannelError>,
    ) -> Result<Outgoing, ChannelError> {
        // Allocation and enqueue are ordered. No data transfer holds this lock.
        let _ordered = self.offers.lock().await;
        let slot = Wake::new();
        let id = self.windows.lock().unwrap().offer(length, slot.clone())?;
        let mut transfer = Outgoing {
            link: self.clone(),
            id,
            slot,
            offered: false,
        };
        self.send_prepared(|| announcement(&transfer)).await?;
        transfer.offered = true;
        Ok(transfer)
    }

    pub(super) fn try_send(&self, message: &impl Serialize) {
        if !self.is_closed() && self.enqueue(message).is_err() {
            self.close();
        }
    }

    fn enqueue(&self, message: &impl Serialize) -> Result<(), ChannelError> {
        self.control
            .try_send(Control::Frame {
                frame: control_frame(message)?,
                flushed: None,
            })
            .map_err(|_| ChannelError::Closed)
    }

    pub(super) fn begin_receive(
        self: &Arc<Self>,
        stream_id: u32,
        length: Option<u64>,
    ) -> Result<ByteStream, ChannelError> {
        let slot = Wake::new();
        self.windows
            .lock()
            .unwrap()
            .accept(stream_id, length, slot.clone())?;
        Ok(ByteStream {
            link: self.clone(),
            id: stream_id,
            slot,
            length,
        })
    }

    /// Keep the native event loop and writer shared by the two peers. Each
    /// endpoint has independent windows and its own control queue.
    pub(super) fn receive(&self, frame: Frame) -> Result<Option<Map<String, Value>>, ChannelError> {
        let effect = self.windows.lock().unwrap().receive(frame)?;
        match effect {
            Effect::Control(value) => return Ok(Some(value)),
            Effect::None => {}
            Effect::Wake(slot) => slot.changed.notify_one(),
            Effect::Failed(slot) => {
                slot.failed.send_replace(true);
                slot.changed.notify_one();
            }
            Effect::Send(message) => self.try_send(&message),
        }
        Ok(None)
    }

    async fn next_credit(&self) -> FlowMessage {
        loop {
            if let Some(credit) = self.windows.lock().unwrap().next_credit() {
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
                credit = link.next_credit() => {
                    let frame = control_frame(&credit)?;
                    write_frame(&mut io, &frame).await?;
                }
                event = signals.next() => {
                    let frame = super::events::signal_frame(event)?;
                    write_frame(&mut io, &frame).await?;
                }
                block = self.blocks.recv() => {
                    let Some(block) = block else { return Ok(()) };
                    let frame = link.windows.lock().unwrap().block(block.id, block.data)?;
                    let Some(frame) = frame else { continue };
                    write_frame(&mut io, &frame).await?;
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
    slot: Arc<Wake>,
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

    pub(super) async fn transmit(self, reader: impl AsyncRead + Unpin) {
        self.transmit_cancellable(reader, None).await
    }
    pub(super) async fn transmit_cancellable(
        mut self,
        reader: impl AsyncRead + Unpin,
        cancellation: Option<Pin<Box<dyn Future<Output = StreamEnd> + Send>>>,
    ) {
        let end = tokio::select! {
            biased;
            reason=async{match cancellation{Some(cancel)=>cancel.await,None=>std::future::pending().await}}=>reason,
            result=self.copy(reader)=>match result{
                Ok(())=>StreamEnd::Complete,
                Err(ChannelError::StreamClosed(StreamEnd::Cancelled)|ChannelError::Closed)=>StreamEnd::Cancelled,
                Err(error)=>{tracing::debug!(%error,"runtime stream source failed");StreamEnd::SourceFailed}
            }
        };
        self.finish(end);
    }

    async fn ready(&self) -> Result<usize, ChannelError> {
        loop {
            match self.link.windows.lock().unwrap().allowance(self.id)? {
                Allowance::Complete => return Ok(0),
                Allowance::Read(size) => return Ok(size),
                Allowance::Wait => {}
            }
            tokio::select! {
                () = self.link.until_closed() => return Err(ChannelError::Closed),
                () = self.slot.changed.notified() => {}
            }
        }
    }

    async fn copy(&self, mut reader: impl AsyncRead + Unpin) -> Result<(), ChannelError> {
        loop {
            let size = self.ready().await?;
            if size == 0 {
                return Ok(());
            }
            let mut data = vec![0; size];
            let read = loop {
                tokio::select! {
                    () = self.link.until_closed() => return Err(ChannelError::Closed),
                    () = self.slot.changed.notified() => {
                        self.link.windows.lock().unwrap().allowance(self.id)?;
                    }
                    read = reader.read(&mut data) => break read.map_err(crate::framing::FrameError::Io)?,
                }
            };
            if read == 0 {
                // The window turns premature EOF into a failed terminal.
                return Ok(());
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
        let end = {
            let mut windows = self.link.windows.lock().unwrap();
            if !self.offered {
                windows.withdraw(self.id);
                return;
            }
            windows.finish(self.id, reason)
        };
        if let Some(end) = end {
            self.link.try_send(&end);
        }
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
    slot: Arc<Wake>,
    length: Option<u64>,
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
        self.length
    }

    pub(super) fn reserve_json(&self, length: u64) -> Result<Reservation, ChannelError> {
        Ok(self.link.json_budget.reserve(length)?)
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
            let mut failed = slot.failed.subscribe();
            tokio::select! {
                () = link.until_closed() => {}
                _ = failed.wait_for(|failed| *failed) => {}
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
        loop {
            match self.link.windows.lock().unwrap().read(self.id)? {
                Read::Grant => self.link.credit_changed.notify_one(),
                Read::Wait => {}
                Read::Data(bytes, confirmation) => {
                    return Ok(Some((
                        bytes,
                        ByteConfirmation {
                            link: Arc::downgrade(&self.link),
                            confirmation,
                        },
                    )));
                }
                Read::Complete => return Ok(None),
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
        // A concurrent End must not enqueue Released ahead of Stop.
        let result = {
            let mut windows = self.link.windows.lock().unwrap();
            windows
                .stop(self.id)
                .map(|message| self.link.enqueue(&message))
        };
        if let Some(Err(_)) = result {
            self.link.close();
        }
    }
}

/// A cumulative acknowledgement for bytes handed to the receiver.
#[must_use]
pub struct ByteConfirmation {
    link: Weak<Link>,
    confirmation: Confirmation,
}

impl ByteConfirmation {
    pub fn confirm(self) {
        if let Some(link) = self.link.upgrade()
            && link.windows.lock().unwrap().confirm(self.confirmation)
        {
            link.credit_changed.notify_one();
        }
    }
}

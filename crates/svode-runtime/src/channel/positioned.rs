use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Cursor};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::Stream;
use svode_protocol::{
    StreamQuery,
    framing::Decode,
    stream::{
        PositionedItem, RECORD_PREFIX_LEN, RecordError, StreamEnd, decode_record, encode_record,
    },
};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::Connection;
use svode_protocol::{Capability, RuntimeError};

use super::flow::ByteStream;
use super::{ChannelClient, ChannelError, ResolvedAddress};
use svode_protocol::RequestAddress;

/// The registered capability opens a source for this already authorized scope.
/// The placement applies resource authorization and owns the source lifetime.
pub trait ChannelStreamProvider: Sync {
    fn open<'a>(
        &'a self,
        caller: &'a Connection,
        target: &'a ResolvedAddress,
        capability: Capability,
        query: &'a StreamQuery,
    ) -> Pin<Box<dyn Future<Output = Result<StreamSource, RuntimeError>> + Send + 'a>>;
}

/// Purpose-scoped receiver on the authenticated placement. It validates an
/// already issued upload object before consuming (and granting) byte credit.
pub trait ChannelUploadProvider: Sync {
    fn receive<'a>(
        &'a self,
        caller: &'a Connection,
        target: &'a ResolvedAddress,
        capability: Capability,
        object: &'a str,
        bytes: ByteStream,
    ) -> Pin<Box<dyn Future<Output = Result<(), RuntimeError>> + Send + 'a>>;
}

pub struct StreamSource {
    pub(super) length: Option<u64>,
    pub(super) reader: Pin<Box<dyn AsyncRead + Send>>,
    pub(super) cancellation: Option<Pin<Box<dyn Future<Output = StreamEnd> + Send>>>,
}

impl StreamSource {
    pub fn bytes(reader: impl AsyncRead + Send + 'static, length: Option<u64>) -> Self {
        Self {
            length,
            reader: Box::pin(reader),
            cancellation: None,
        }
    }

    /// A source-specific cancellation can interrupt delivery even while its
    /// receiver has withheld all byte credit. Other streams are unchanged.
    pub fn with_cancellation(
        mut self,
        cancellation: impl Future<Output = StreamEnd> + Send + 'static,
    ) -> Self {
        self.cancellation = Some(Box::pin(cancellation));
        self
    }

    /// Domain positions stay with the source. Binary frame offsets belong
    /// solely to the byte channel.
    pub fn positioned(items: impl Stream<Item = PositionedItem> + Send + 'static) -> Self {
        Self::bytes(
            Records {
                items: Box::pin(items),
                record: Cursor::new(Vec::new()),
            },
            None,
        )
    }
}

struct Records {
    items: Pin<Box<dyn Stream<Item = PositionedItem> + Send>>,
    record: Cursor<Vec<u8>>,
}

impl AsyncRead for Records {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.record.position() == self.record.get_ref().len() as u64 {
            let item = match self.items.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(item)) => item,
            };
            let bytes = encode_record(&item).map_err(|error| match error {
                RecordError::Json(error) => io::Error::other(error),
                RecordError::TooLarge => io::Error::new(
                    io::ErrorKind::InvalidData,
                    "runtime item exceeds buffer budget",
                ),
            })?;
            self.record = Cursor::new(bytes);
        }
        Pin::new(&mut self.record).poll_read(cx, buffer)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResumePosition {
    pub instance_id: Uuid,
    pub position: u64,
    pub(super) address: RequestAddress,
    pub(super) capability: Capability,
    pub(super) object: String,
}

pub struct PositionedStream<'a> {
    client: &'a ChannelClient,
    address: RequestAddress,
    capability: Capability,
    object: String,
    source: Option<RecordReader>,
    position: Option<u64>,
    recovering: bool,
}

impl<'a> PositionedStream<'a> {
    pub(super) async fn open(
        client: &'a ChannelClient,
        address: RequestAddress,
        capability: Capability,
        object: String,
        resume: Option<ResumePosition>,
    ) -> Result<Self, ChannelError> {
        let position = resume
            .filter(|resume| {
                resume.instance_id == client.hello().instance_id
                    && resume.address == address
                    && resume.capability == capability
                    && resume.object == object
            })
            .map(|resume| resume.position);
        let mut stream = Self {
            client,
            address,
            capability,
            object,
            source: None,
            position,
            recovering: false,
        };
        stream.reopen(position).await?;
        Ok(stream)
    }

    pub fn resume_position(&self) -> Option<ResumePosition> {
        self.position.map(|position| ResumePosition {
            instance_id: self.client.hello().instance_id,
            position,
            address: self.address.clone(),
            capability: self.capability,
            object: self.object.clone(),
        })
    }

    async fn reopen(&mut self, after: Option<u64>) -> Result<(), ChannelError> {
        self.source.take();
        let bytes = self
            .client
            .open_stream(
                self.address.clone(),
                self.capability,
                StreamQuery::Positioned {
                    object: self.object.clone(),
                    after,
                },
            )
            .await?;
        self.source = Some(RecordReader {
            bytes,
            chunk: VecDeque::new(),
            record: Vec::new(),
            budget: None,
        });
        Ok(())
    }

    /// After a gap, discard the old transfer and request a fresh snapshot.
    pub async fn next(&mut self) -> Result<Option<PositionedItem>, ChannelError> {
        loop {
            if self.source.is_none() && self.recovering {
                self.reopen(None).await?;
            }
            let item = match self.source.as_mut() {
                Some(source) => source.read().await?,
                None => return Ok(None),
            };
            match item {
                Some(item @ PositionedItem::Snapshot { position, .. }) => {
                    self.position = Some(position);
                    self.recovering = false;
                    return Ok(Some(item));
                }
                Some(item @ PositionedItem::Delta { position, .. })
                    if self.position.and_then(|last| last.checked_add(1)) == Some(position) =>
                {
                    self.position = Some(position);
                    return Ok(Some(item));
                }
                Some(_) if !self.recovering => {
                    self.position = None;
                    self.recovering = true;
                    self.source.take();
                }
                Some(_) | None if self.recovering => return Err(ChannelError::PositionGap),
                None => {
                    self.source.take();
                    return Ok(None);
                }
                Some(_) => unreachable!(),
            }
        }
    }
}

struct RecordReader {
    bytes: ByteStream,
    chunk: VecDeque<u8>,
    record: Vec<u8>,
    budget: Option<OwnedSemaphorePermit>,
}

impl RecordReader {
    async fn read(&mut self) -> Result<Option<PositionedItem>, ChannelError> {
        loop {
            let needed = match decode_record(&self.record) {
                Ok(Decode::Complete { value, .. }) => {
                    self.record = Vec::new();
                    self.budget.take();
                    return Ok(Some(value));
                }
                Ok(Decode::Incomplete { needed }) => needed,
                Err(RecordError::TooLarge) => return Err(ChannelError::TransferLimit),
                Err(RecordError::Json(_)) => {
                    self.record = Vec::new();
                    self.budget.take();
                    return Err(ChannelError::InvalidMessage);
                }
            };
            if needed > RECORD_PREFIX_LEN && self.budget.is_none() {
                let length = needed - RECORD_PREFIX_LEN;
                self.budget = Some(self.bytes.reserve_json(length as u64)?);
                self.record.reserve_exact(length);
            }
            if self.chunk.is_empty() {
                let Some(bytes) = self.bytes.read().await? else {
                    return if self.record.is_empty() {
                        Ok(None)
                    } else {
                        Err(ChannelError::InvalidFlow)
                    };
                };
                self.chunk.extend(bytes);
            }
            let size = (needed - self.record.len()).min(self.chunk.len());
            self.record.extend(self.chunk.drain(..size));
        }
    }
}

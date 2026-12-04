use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Cursor};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::{Capability, Connection, RuntimeError};

use super::flow::{ByteStream, MAX_JSON_BYTES, StreamEnd};
use super::{ChannelClient, ChannelError, RequestAddress, ResolvedAddress};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StreamQuery {
    Bytes {
        object: String,
    },
    ByteRange {
        object: String,
        offset: u64,
        length: u64,
    },
    WebResource {
        object: String,
        ticket: String,
    },
    Positioned {
        object: String,
        after: Option<u64>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PositionedItem {
    Snapshot { position: u64, value: Value },
    Delta { position: u64, value: Value },
    Gap,
}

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
            let mut bytes = vec![0; 4];
            serde_json::to_writer(&mut bytes, &item).map_err(io::Error::other)?;
            let length = bytes.len() - 4;
            if length > MAX_JSON_BYTES {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "runtime item exceeds buffer budget",
                )));
            }
            bytes[..4].copy_from_slice(&(length as u32).to_be_bytes());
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
            record: None,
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
    record: Option<PendingRecord>,
}

struct PendingRecord {
    length: usize,
    data: Vec<u8>,
    _budget: OwnedSemaphorePermit,
}

impl RecordReader {
    async fn read(&mut self) -> Result<Option<PositionedItem>, ChannelError> {
        loop {
            if self.record.is_none() && self.chunk.len() >= 4 {
                let mut length = [0; 4];
                for (byte, value) in length.iter_mut().zip(self.chunk.iter().take(4).copied()) {
                    *byte = value;
                }
                let length = u32::from_be_bytes(length);
                let budget = self.bytes.reserve_json(u64::from(length))?;
                self.chunk.drain(..4);
                self.record = Some(PendingRecord {
                    length: length as usize,
                    data: Vec::with_capacity(length as usize),
                    _budget: budget,
                });
            }
            if let Some(record) = &mut self.record {
                let size = (record.length - record.data.len()).min(self.chunk.len());
                record.data.extend(self.chunk.drain(..size));
                if record.data.len() == record.length {
                    let record = self.record.take().expect("complete record");
                    return serde_json::from_slice(&record.data)
                        .map(Some)
                        .map_err(|_| ChannelError::InvalidMessage);
                }
            }
            let Some(bytes) = self.bytes.read().await? else {
                return if self.record.is_none() && self.chunk.is_empty() {
                    Ok(None)
                } else {
                    Err(ChannelError::InvalidFlow)
                };
            };
            self.chunk.extend(bytes);
        }
    }
}

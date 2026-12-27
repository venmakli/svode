use std::future::Future;
use std::io::{self, Cursor};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::Stream;
use svode_client::positioned::{Follow, Record, ResumePosition, Step};
use svode_protocol::{
    StreamQuery,
    stream::{PositionedItem, RecordError, StreamEnd, encode_record},
};
use tokio::io::{AsyncRead, ReadBuf};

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

pub struct PositionedStream<'a> {
    client: &'a ChannelClient,
    follow: Follow<RecordReader>,
}

impl<'a> PositionedStream<'a> {
    pub(super) async fn open(
        client: &'a ChannelClient,
        address: RequestAddress,
        capability: Capability,
        object: String,
        resume: Option<ResumePosition>,
    ) -> Result<Self, ChannelError> {
        let mut stream = Self {
            client,
            follow: Follow::new(
                client.hello().instance_id,
                address,
                capability,
                object,
                resume,
            ),
        };
        stream.ensure_open().await?;
        Ok(stream)
    }

    pub fn resume_position(&self) -> Option<ResumePosition> {
        self.follow.resume_position()
    }

    async fn ensure_open(&mut self) -> Result<(), ChannelError> {
        if let Step::Open(request) = self.follow.step() {
            let bytes = self
                .client
                .open_stream(request.address, request.capability, request.query)
                .await?;
            self.follow.attach(RecordReader {
                bytes,
                chunk: Vec::new(),
                offset: 0,
                record: Record::default(),
            });
        }
        Ok(())
    }

    pub async fn next(&mut self) -> Result<Option<PositionedItem>, ChannelError> {
        loop {
            self.ensure_open().await?;
            let Step::Read(source) = self.follow.step() else {
                return Ok(None);
            };
            let item = source.read().await?;
            if let Some(item) = self
                .follow
                .receive(item)
                .map_err(|_| ChannelError::PositionGap)?
            {
                return Ok(Some(item));
            }
        }
    }
}

struct RecordReader {
    bytes: ByteStream,
    chunk: Vec<u8>,
    offset: usize,
    record: Record,
}

impl RecordReader {
    async fn read(&mut self) -> Result<Option<PositionedItem>, ChannelError> {
        loop {
            let mut input = &self.chunk[self.offset..];
            let item = self.record.receive(&mut input, self.bytes.json_budget());
            self.offset = self.chunk.len() - input.len();
            if let Some(item) = item? {
                return Ok(Some(item));
            }
            let Some(bytes) = self.bytes.read().await? else {
                self.record.finish()?;
                return Ok(None);
            };
            self.chunk = bytes;
            self.offset = 0;
        }
    }
}

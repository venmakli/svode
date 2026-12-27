//! Symmetric byte windows. Each endpoint owns its own windows and supplies
//! opaque wake handles. No session, transport, or task runs in this layer.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use serde_json::{Map, Value};

use svode_protocol::{
    framing::{Frame, MAX_PAYLOAD_LEN, decode_control},
    stream::{FlowMessage, MAX_JSON_BYTES, MAX_STREAMS_PER_DIRECTION, StreamEnd, WINDOW},
};

#[derive(Debug, PartialEq, Eq)]
pub enum FlowError {
    InvalidMessage,
    Invalid,
    Limit,
    Closed,
    End(StreamEnd),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Allowance {
    Wait,
    Read(usize),
    Complete,
}

/// The consumer returns this cumulative position after processing the bytes.
#[derive(Debug)]
pub struct Confirmation {
    connection: Arc<()>,
    id: u32,
    consumed: u64,
}

#[derive(Debug)]
pub enum Read {
    Grant,
    Wait,
    Data(Vec<u8>, Confirmation),
    Complete,
}

pub enum Effect<T> {
    Control(Map<String, Value>),
    None,
    Wake(T),
    Failed(T),
    Send(FlowMessage),
}

struct Sending<T> {
    notify: T,
    length: Option<u64>,
    sent: u64,
    consumed: Option<u64>,
    stopped: bool,
    ended: bool,
}

struct Receiving<T> {
    notify: T,
    length: Option<u64>,
    received: u64,
    consumed: u64,
    limit: u64,
    granted: Option<u64>,
    pending: Option<u64>,
    data: VecDeque<u8>,
    stopped: bool,
    end: Option<StreamEnd>,
}

pub struct Windows<T> {
    connection: Arc<()>,
    next_id: u32,
    last_received_id: u32,
    outgoing: BTreeMap<u32, Sending<T>>,
    incoming: BTreeMap<u32, Receiving<T>>,
    closed: bool,
}

impl<T> Default for Windows<T> {
    fn default() -> Self {
        Self {
            connection: Arc::new(()),
            next_id: 0,
            last_received_id: 0,
            outgoing: BTreeMap::new(),
            incoming: BTreeMap::new(),
            closed: false,
        }
    }
}

impl<T: Clone> Windows<T> {
    pub fn close(&mut self) {
        self.closed = true;
        self.incoming.clear();
        self.outgoing.clear();
    }

    pub fn offer(&mut self, length: Option<u64>, notify: T) -> Result<u32, FlowError> {
        if self.closed {
            return Err(FlowError::Closed);
        }
        if self.outgoing.len() >= MAX_STREAMS_PER_DIRECTION {
            return Err(FlowError::Limit);
        }
        self.next_id = self.next_id.checked_add(1).ok_or(FlowError::Limit)?;
        self.outgoing.insert(
            self.next_id,
            Sending {
                notify,
                length,
                sent: 0,
                consumed: None,
                stopped: false,
                ended: false,
            },
        );
        Ok(self.next_id)
    }

    /// Withdraw an offer that never reached the transport queue.
    pub fn withdraw(&mut self, id: u32) {
        self.outgoing.remove(&id);
    }

    pub fn accept(&mut self, id: u32, length: Option<u64>, notify: T) -> Result<(), FlowError> {
        if self.closed {
            return Err(FlowError::Closed);
        }
        if self.incoming.len() >= MAX_STREAMS_PER_DIRECTION {
            return Err(FlowError::Limit);
        }
        if id <= self.last_received_id {
            return Err(FlowError::Invalid);
        }
        self.last_received_id = id;
        self.incoming.insert(
            id,
            Receiving {
                notify,
                length,
                received: 0,
                consumed: 0,
                limit: 0,
                granted: None,
                pending: None,
                data: VecDeque::new(),
                stopped: false,
                end: None,
            },
        );
        Ok(())
    }

    /// Forward non-stream controls to the endpoint's message dispatcher.
    pub fn receive(&mut self, frame: Frame) -> Result<Effect<T>, FlowError> {
        match frame {
            Frame::Binary {
                stream_id,
                offset,
                payload,
            } => self.push(stream_id, offset, payload),
            Frame::Json(value) if FlowMessage::recognizes(&value) => {
                self.control(decode_control(value).map_err(|_| FlowError::InvalidMessage)?)
            }
            Frame::Json(value) => Ok(Effect::Control(value)),
        }
    }

    pub fn control(&mut self, message: FlowMessage) -> Result<Effect<T>, FlowError> {
        match message {
            FlowMessage::Credit {
                stream_id,
                consumed,
            } => {
                let state = self
                    .outgoing
                    .get_mut(&stream_id)
                    .ok_or(FlowError::Invalid)?;
                if consumed > state.sent || consumed.checked_add(WINDOW).is_none() {
                    return Err(FlowError::Invalid);
                }
                if state.consumed.is_none_or(|previous| consumed > previous) {
                    state.consumed = Some(consumed);
                    return Ok(Effect::Wake(state.notify.clone()));
                }
            }
            FlowMessage::End {
                stream_id,
                offset,
                reason,
            } => {
                let state = self
                    .incoming
                    .get_mut(&stream_id)
                    .ok_or(FlowError::Invalid)?;
                if state.end.is_some()
                    || state.received != offset
                    || (reason == StreamEnd::Complete
                        && state.length.is_some_and(|len| len != offset))
                {
                    return Err(FlowError::Invalid);
                }
                if state.stopped {
                    self.incoming.remove(&stream_id);
                    return Ok(Effect::Send(FlowMessage::Released { stream_id }));
                }
                state.end = Some(reason);
                state.pending = None;
                return Ok(if reason == StreamEnd::Complete {
                    Effect::Wake(state.notify.clone())
                } else {
                    Effect::Failed(state.notify.clone())
                });
            }
            FlowMessage::Stop { stream_id } => {
                let state = self
                    .outgoing
                    .get_mut(&stream_id)
                    .ok_or(FlowError::Invalid)?;
                state.stopped = true;
                return Ok(Effect::Wake(state.notify.clone()));
            }
            FlowMessage::Released { stream_id } => {
                if !self
                    .outgoing
                    .get(&stream_id)
                    .is_some_and(|state| state.ended)
                {
                    return Err(FlowError::Invalid);
                }
                self.outgoing.remove(&stream_id);
            }
        }
        Ok(Effect::None)
    }

    pub fn allowance(&self, id: u32) -> Result<Allowance, FlowError> {
        let state = self.outgoing.get(&id).ok_or(FlowError::Closed)?;
        if state.stopped || state.ended {
            return Err(FlowError::End(StreamEnd::Cancelled));
        }
        let remaining = state
            .length
            .unwrap_or(u64::MAX)
            .checked_sub(state.sent)
            .ok_or(FlowError::Invalid)?;
        if remaining == 0 {
            return Ok(Allowance::Complete);
        }
        if let Some(consumed) = state.consumed {
            let available = consumed + WINDOW - state.sent;
            let size = available.min(remaining).min(MAX_PAYLOAD_LEN as u64) as usize;
            if size > 0 {
                return Ok(Allowance::Read(size));
            }
        }
        Ok(Allowance::Wait)
    }

    /// Commit only when the writer takes the block. A stopped stream can
    /// still have one pending block, which must never overtake its end.
    pub fn block(&mut self, id: u32, data: Vec<u8>) -> Result<Option<Frame>, FlowError> {
        let Some(state) = self.outgoing.get_mut(&id) else {
            return Ok(None);
        };
        if state.stopped || state.ended {
            return Ok(None);
        }
        let offset = state.sent;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(FlowError::Invalid)?;
        if state.length.is_some_and(|len| end > len)
            || data.is_empty()
            || data.len() > MAX_PAYLOAD_LEN
            || state
                .consumed
                .is_none_or(|consumed| end > consumed + WINDOW)
        {
            return Err(FlowError::Invalid);
        }
        state.sent = end;
        Ok(Some(Frame::Binary {
            stream_id: id,
            offset,
            payload: data,
        }))
    }

    pub fn finish(&mut self, id: u32, reason: StreamEnd) -> Option<FlowMessage> {
        let state = self.outgoing.get_mut(&id)?;
        if state.ended {
            return None;
        }
        state.ended = true;
        Some(FlowMessage::End {
            stream_id: id,
            offset: state.sent,
            reason: if state.stopped {
                StreamEnd::Cancelled
            } else if reason == StreamEnd::Complete
                && state.length.is_some_and(|len| len != state.sent)
            {
                StreamEnd::SourceFailed
            } else {
                reason
            },
        })
    }

    pub fn push(&mut self, id: u32, offset: u64, payload: Vec<u8>) -> Result<Effect<T>, FlowError> {
        let state = self.incoming.get_mut(&id).ok_or(FlowError::Invalid)?;
        let end = offset
            .checked_add(payload.len() as u64)
            .ok_or(FlowError::Invalid)?;
        if state.end.is_some()
            || offset != state.received
            || end > state.limit
            || payload.is_empty()
            || payload.len() > MAX_PAYLOAD_LEN
        {
            return Err(FlowError::Invalid);
        }
        state.received = end;
        if state.stopped {
            return Ok(Effect::None);
        }
        state.data.extend(payload);
        Ok(Effect::Wake(state.notify.clone()))
    }

    pub fn read(&mut self, id: u32) -> Result<Read, FlowError> {
        let state = self.incoming.get_mut(&id).ok_or(FlowError::Closed)?;
        if state.stopped {
            return Err(FlowError::End(StreamEnd::Cancelled));
        }
        if !state.data.is_empty() {
            let count = state.data.len().min(MAX_PAYLOAD_LEN);
            state.consumed += count as u64;
            return Ok(Read::Data(
                state.data.drain(..count).collect(),
                Confirmation {
                    connection: self.connection.clone(),
                    id,
                    consumed: state.consumed,
                },
            ));
        }
        match state.end {
            Some(StreamEnd::Complete) => Ok(Read::Complete),
            Some(reason) => Err(FlowError::End(reason)),
            None if state.granted.is_none() && state.pending.is_none() => {
                state.pending = Some(0);
                Ok(Read::Grant)
            }
            None => Ok(Read::Wait),
        }
    }

    pub fn confirm(&mut self, confirmation: Confirmation) -> bool {
        let Confirmation {
            connection,
            id,
            consumed,
        } = confirmation;
        if !Arc::ptr_eq(&self.connection, &connection) {
            return false;
        }
        let Some(state) = self.incoming.get_mut(&id) else {
            return false;
        };
        if state.stopped
            || state.end.is_some()
            || consumed > state.consumed
            || state
                .pending
                .or(state.granted)
                .is_some_and(|previous| consumed <= previous)
        {
            return false;
        }
        state.pending = Some(consumed);
        true
    }

    pub fn next_credit(&mut self) -> Option<FlowMessage> {
        for (&stream_id, state) in &mut self.incoming {
            if let Some(consumed) = state.pending.take() {
                state.granted = Some(consumed);
                let limit = consumed.saturating_add(WINDOW);
                state.limit = state.length.map_or(limit, |length| limit.min(length));
                return Some(FlowMessage::Credit {
                    stream_id,
                    consumed,
                });
            }
        }
        None
    }

    pub fn stop(&mut self, stream_id: u32) -> Option<FlowMessage> {
        let state = self.incoming.get_mut(&stream_id)?;
        if state.end.is_some() {
            self.incoming.remove(&stream_id);
            return Some(FlowMessage::Released { stream_id });
        }
        if state.stopped {
            return None;
        }
        state.stopped = true;
        state.data.clear();
        state.pending = None;
        Some(FlowMessage::Stop { stream_id })
    }
}

/// Shared by ordinary JSON bodies and positioned records for one connection.
/// A reservation follows its buffer through decoding, including cancellation.
#[derive(Default)]
pub struct JsonBudget(Arc<AtomicUsize>);

pub struct Reservation {
    used: Arc<AtomicUsize>,
    length: usize,
}

impl JsonBudget {
    pub fn reserve(&self, length: u64) -> Result<Reservation, FlowError> {
        let length = usize::try_from(length).map_err(|_| FlowError::Limit)?;
        self.0
            .fetch_update(Relaxed, Relaxed, |used| {
                used.checked_add(length)
                    .filter(|total| *total <= MAX_JSON_BYTES)
            })
            .map_err(|_| FlowError::Limit)?;
        Ok(Reservation {
            used: self.0.clone(),
            length,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.used.fetch_sub(self.length, Relaxed);
    }
}

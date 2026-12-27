//! A position is valid for one server instance and exact stream. Event
//! positions are unrelated to the byte offsets of the current transfer.

use crate::flow::{FlowError, JsonBudget, Reservation};
use svode_protocol::{
    Capability, RequestAddress, StreamQuery,
    framing::Decode,
    stream::{PositionedItem, RECORD_PREFIX_LEN, RecordError, decode_record},
};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResumePosition {
    pub instance_id: Uuid,
    pub position: u64,
    address: RequestAddress,
    capability: Capability,
    object: String,
}

impl ResumePosition {
    pub fn new(
        instance_id: Uuid,
        address: RequestAddress,
        capability: Capability,
        object: String,
        position: u64,
    ) -> Self {
        Self {
            instance_id,
            position,
            address,
            capability,
            object,
        }
    }
}

pub struct Open {
    pub address: RequestAddress,
    pub capability: Capability,
    pub query: StreamQuery,
}

pub enum Step<'a, T> {
    Open(Open),
    Read(&'a mut T),
    End,
}

enum State<T> {
    Opening,
    Reading(T),
    Ended,
}

#[derive(Debug)]
pub struct PositionGap;

/// T owns the transfer and any unread bytes. A discontinuity drops it before
/// the adapter can open a replacement. A cancelled open leaves the request
/// pending for the next poll, without restoring a rejected position.
pub struct Follow<T> {
    instance_id: Uuid,
    address: RequestAddress,
    capability: Capability,
    object: String,
    position: Option<u64>,
    recovering: bool,
    state: State<T>,
}

impl<T> Follow<T> {
    pub fn new(
        instance_id: Uuid,
        address: RequestAddress,
        capability: Capability,
        object: String,
        resume: Option<ResumePosition>,
    ) -> Self {
        let position = resume
            .filter(|resume| {
                resume.instance_id == instance_id
                    && resume.address == address
                    && resume.capability == capability
                    && resume.object == object
            })
            .map(|resume| resume.position);
        Self {
            instance_id,
            address,
            capability,
            object,
            position,
            recovering: false,
            state: State::Opening,
        }
    }

    pub fn resume_position(&self) -> Option<ResumePosition> {
        self.position.map(|position| {
            ResumePosition::new(
                self.instance_id,
                self.address.clone(),
                self.capability,
                self.object.clone(),
                position,
            )
        })
    }

    pub fn step(&mut self) -> Step<'_, T> {
        match &mut self.state {
            State::Opening => Step::Open(Open {
                address: self.address.clone(),
                capability: self.capability,
                query: StreamQuery::Positioned {
                    object: self.object.clone(),
                    after: self.position,
                },
            }),
            State::Reading(source) => Step::Read(source),
            State::Ended => Step::End,
        }
    }

    pub fn attach(&mut self, source: T) {
        assert!(matches!(self.state, State::Opening));
        self.state = State::Reading(source);
    }

    /// An empty result asks the adapter to follow the next step. A replacement
    /// must begin with a snapshot; never loop reopening a broken source.
    pub fn receive(
        &mut self,
        item: Option<PositionedItem>,
    ) -> Result<Option<PositionedItem>, PositionGap> {
        assert!(matches!(self.state, State::Reading(_)));
        match item {
            Some(item @ PositionedItem::Snapshot { position, .. }) => {
                self.position = Some(position);
                self.recovering = false;
                Ok(Some(item))
            }
            Some(item @ PositionedItem::Delta { position, .. })
                if self.position.and_then(|last| last.checked_add(1)) == Some(position) =>
            {
                self.position = Some(position);
                Ok(Some(item))
            }
            _ if self.recovering => {
                self.state = State::Ended;
                Err(PositionGap)
            }
            Some(_) => {
                self.position = None;
                self.recovering = true;
                self.state = State::Opening;
                Ok(None)
            }
            None => {
                self.state = State::Ended;
                Ok(None)
            }
        }
    }
}

/// A partial record retains its reservation across reads. Extra bytes remain
/// in the caller's slice for the next record, including after a coalesced read.
#[derive(Default)]
pub struct Record {
    bytes: Vec<u8>,
    budget: Option<Reservation>,
}

impl Record {
    pub fn receive(
        &mut self,
        input: &mut &[u8],
        budget: &JsonBudget,
    ) -> Result<Option<PositionedItem>, FlowError> {
        loop {
            let needed = match decode_record(&self.bytes) {
                Ok(Decode::Complete { value, .. }) => {
                    *self = Self::default();
                    return Ok(Some(value));
                }
                Ok(Decode::Incomplete { needed }) => needed,
                Err(RecordError::TooLarge) => return Err(FlowError::Limit),
                Err(RecordError::Json(_)) => {
                    *self = Self::default();
                    return Err(FlowError::InvalidMessage);
                }
            };
            if needed > RECORD_PREFIX_LEN && self.budget.is_none() {
                let length = needed - RECORD_PREFIX_LEN;
                self.budget = Some(budget.reserve(length as u64)?);
                self.bytes.reserve_exact(length);
            }
            if input.is_empty() {
                return Ok(None);
            }
            let count = (needed - self.bytes.len()).min(input.len());
            self.bytes.extend_from_slice(&input[..count]);
            *input = &input[count..];
        }
    }

    pub fn finish(&self) -> Result<(), FlowError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(FlowError::Invalid)
        }
    }
}

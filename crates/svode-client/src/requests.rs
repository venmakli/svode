//! Request lifetimes on a single authenticated connection. The adapter supplies
//! opaque waiters and performs the ordered writes and body transfers.

use std::collections::BTreeMap;

use svode_protocol::{
    ClientMessage, MAX_REQUESTS, Rejection, Reply, ServerMessage, SignalNotification, Transfer,
};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum RequestError {
    Closed,
    TransferLimit,
    IdsExhausted,
    UnexpectedReply,
}

#[derive(Debug)]
pub enum Delivery<T> {
    Stale,
    ReceiveBody { id: u64, transfer: Transfer },
    Signal(SignalNotification),
    Rejected { error: Rejection, waiters: Vec<T> },
    Complete { waiter: T, reply: Reply },
}

enum Phase {
    Reserved,
    Sent { upload: Option<Transfer> },
    Receiving(Transfer),
}

struct Call<T> {
    waiter: T,
    phase: Phase,
    cancel_requested: bool,
}

pub struct Requests<T> {
    instance: Uuid,
    next_id: u64,
    closed: bool,
    calls: BTreeMap<u64, Call<T>>,
}

impl<T> Requests<T> {
    pub fn new(instance: Uuid) -> Self {
        Self {
            instance,
            next_id: 0,
            closed: false,
            calls: BTreeMap::new(),
        }
    }

    pub fn reserve(&mut self, waiter: T) -> Result<u64, RequestError> {
        if self.closed {
            return Err(RequestError::Closed);
        }
        if self.calls.len() >= MAX_REQUESTS {
            return Err(RequestError::TransferLimit);
        }
        let id = self
            .next_id
            .checked_add(1)
            .ok_or(RequestError::IdsExhausted)?;
        self.next_id = id;
        self.calls.insert(
            id,
            Call {
                waiter,
                phase: Phase::Reserved,
                cancel_requested: false,
            },
        );
        Ok(id)
    }

    /// Commit only when the transport has room to enqueue the announcement.
    /// From here on, cancellation cannot rule out a server-side effect.
    pub fn sent(&mut self, id: u64, upload: Option<Transfer>) -> Result<(), RequestError> {
        if self.closed {
            return Err(RequestError::Closed);
        }
        if let Some(transfer) = upload
            && self.calls.values().any(|call| matches!(
                call.phase, Phase::Sent { upload: Some(other) } if other.stream_id == transfer.stream_id
            ))
        {
            return Err(RequestError::UnexpectedReply);
        }
        let call = self
            .calls
            .get_mut(&id)
            .ok_or(RequestError::UnexpectedReply)?;
        if !matches!(call.phase, Phase::Reserved) {
            return Err(RequestError::UnexpectedReply);
        }
        call.phase = Phase::Sent { upload };
        Ok(())
    }

    /// A sent call retains its slot until the terminal reply or channel close,
    /// even when the recipient no longer waits for it.
    pub fn cancel(&mut self, id: u64) -> Option<ClientMessage> {
        let call = self.calls.get_mut(&id)?;
        if matches!(call.phase, Phase::Reserved) {
            self.calls.remove(&id);
            return None;
        }
        if call.cancel_requested {
            return None;
        }
        call.cancel_requested = true;
        Some(ClientMessage::Cancel { id })
    }

    /// Route every post-handshake control message exactly once. Rejection
    /// terminates the channel even when there are no outstanding calls.
    pub fn receive(&mut self, message: ServerMessage) -> Result<Delivery<T>, RequestError> {
        if self.closed {
            return Err(RequestError::Closed);
        }
        match message {
            ServerMessage::Reply {
                id,
                instance_id,
                outcome,
            } => self.reply(id, instance_id, outcome),
            ServerMessage::Signal { event } => Ok(Delivery::Signal(event)),
            ServerMessage::Rejected { error } => Ok(Delivery::Rejected {
                error,
                waiters: self.close().collect(),
            }),
            ServerMessage::Welcome(_) | ServerMessage::OwnerWelcome { .. } => {
                Err(RequestError::UnexpectedReply)
            }
        }
    }

    fn reply(
        &mut self,
        id: u64,
        instance: Uuid,
        reply: Reply,
    ) -> Result<Delivery<T>, RequestError> {
        if instance != self.instance {
            return Ok(Delivery::Stale);
        }
        let call = self
            .calls
            .get_mut(&id)
            .ok_or(RequestError::UnexpectedReply)?;
        if !matches!(call.phase, Phase::Sent { .. }) {
            return Err(RequestError::UnexpectedReply);
        }
        if let Reply::Body { transfer } = reply {
            call.phase = Phase::Receiving(transfer);
            return Ok(Delivery::ReceiveBody { id, transfer });
        }
        let waiter = self.calls.remove(&id).unwrap().waiter;
        Ok(Delivery::Complete { waiter, reply })
    }

    /// Claim the original waiter only after the body succeeds or fails. An
    /// interrupted body therefore participates in the same close as other calls.
    pub fn finish_body(&mut self, id: u64, stream_id: u32) -> Result<T, RequestError> {
        let call = self.calls.get(&id).ok_or(RequestError::UnexpectedReply)?;
        if !matches!(call.phase, Phase::Receiving(body) if body.stream_id == stream_id) {
            return Err(RequestError::UnexpectedReply);
        }
        Ok(self.calls.remove(&id).unwrap().waiter)
    }

    pub fn close(&mut self) -> impl Iterator<Item = T> + use<T> {
        self.closed = true;
        std::mem::take(&mut self.calls)
            .into_values()
            .map(|call| call.waiter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_rejection_terminates_waiters_once_even_after_refresh() {
        let mut channel = Requests::new(Uuid::nil());
        let id = channel.reserve("subscriber").unwrap();
        channel.sent(id, None).unwrap();
        let refresh = || ServerMessage::Signal {
            event: SignalNotification::Refresh,
        };
        assert!(matches!(
            channel.receive(refresh()),
            Ok(Delivery::Signal(SignalNotification::Refresh))
        ));
        let Delivery::Rejected { error, waiters } = channel
            .receive(ServerMessage::Rejected {
                error: Rejection::InvalidMessage,
            })
            .unwrap()
        else {
            panic!("rejection expected")
        };
        assert_eq!(error, Rejection::InvalidMessage);
        assert_eq!(waiters, ["subscriber"]);
        assert_eq!(channel.close().count(), 0);
        assert_eq!(
            channel.receive(refresh()).unwrap_err(),
            RequestError::Closed
        );
    }

    #[test]
    fn replies_are_bound_to_one_instance_and_one_waiter() {
        let instance = Uuid::from_u128(1);
        let mut requests = Requests::new(instance);
        let one = requests.reserve("one").unwrap();
        let two = requests.reserve("two").unwrap();
        requests.sent(one, None).unwrap();
        requests.sent(two, None).unwrap();
        let ok = || Reply::Ok { value: json!(42) };
        assert!(matches!(
            requests.reply(one, Uuid::nil(), ok()),
            Ok(Delivery::Stale)
        ));
        assert!(matches!(
            requests.reply(two, instance, ok()),
            Ok(Delivery::Complete { waiter: "two", .. })
        ));
        assert_eq!(
            requests.reply(two, instance, ok()).unwrap_err(),
            RequestError::UnexpectedReply
        );
        assert_eq!(
            requests.reply(99, instance, ok()).unwrap_err(),
            RequestError::UnexpectedReply
        );
        assert!(matches!(
            requests.reply(one, instance, ok()),
            Ok(Delivery::Complete { waiter: "one", .. })
        ));
        assert_eq!(requests.close().count(), 0);
    }

    #[test]
    fn cancellation_and_disconnect_settle_each_waiter_once() {
        let mut requests = Requests::new(Uuid::nil());
        let unsent = requests.reserve(0).unwrap();
        assert!(requests.cancel(unsent).is_none());
        assert!(requests.sent(unsent, None).is_err());
        let sent = requests.reserve(1).unwrap();
        assert_ne!(unsent, sent);
        requests.sent(sent, None).unwrap();
        assert!(matches!(requests.cancel(sent), Some(ClientMessage::Cancel { id }) if id == sent));
        assert!(requests.cancel(sent).is_none());
        assert!(matches!(
            requests.reply(sent, Uuid::nil(), Reply::Ok { value: json!(true) }),
            Ok(Delivery::Complete {
                waiter: 1,
                reply: Reply::Ok { .. }
            })
        ));
        assert!(requests.cancel(sent).is_none());

        let pending = requests.reserve(2).unwrap();
        requests.sent(pending, None).unwrap();
        let transfer = Transfer {
            stream_id: 4,
            length: 10,
        };
        requests
            .reply(pending, Uuid::nil(), Reply::Body { transfer })
            .unwrap();
        requests.reserve(3).unwrap();
        assert_eq!(requests.close().collect::<Vec<_>>(), [2, 3]);
        assert!(requests.finish_body(pending, 4).is_err());
        assert_eq!(requests.close().count(), 0);
        assert_eq!(requests.reserve(4), Err(RequestError::Closed));
    }

    #[test]
    fn a_streamed_reply_retains_a_unique_request_until_consumed() {
        let mut requests = Requests::new(Uuid::nil());
        let one = requests.reserve("one").unwrap();
        let two = requests.reserve("two").unwrap();
        let transfer = Transfer {
            stream_id: 5,
            length: 8,
        };
        requests.sent(one, Some(transfer)).unwrap();
        assert!(requests.sent(two, Some(transfer)).is_err());
        let reply = || Reply::Body { transfer };
        assert!(matches!(
            requests.reply(one, Uuid::nil(), reply()),
            Ok(Delivery::ReceiveBody { .. })
        ));
        assert!(requests.reply(one, Uuid::nil(), reply()).is_err());
        assert!(requests.finish_body(one, 6).is_err());
        assert_eq!(requests.finish_body(one, 5), Ok("one"));
        assert!(requests.finish_body(one, 5).is_err());
    }

    #[test]
    fn capacity_is_reusable_but_ids_never_wrap() {
        let mut requests = Requests::new(Uuid::nil());
        for _ in 0..MAX_REQUESTS {
            requests.reserve(()).unwrap();
        }
        assert_eq!(requests.reserve(()), Err(RequestError::TransferLimit));
        requests.cancel(1);
        requests.cancel(2);
        requests.next_id = u64::MAX - 1;
        assert_eq!(requests.reserve(()), Ok(u64::MAX));
        assert_eq!(requests.reserve(()), Err(RequestError::IdsExhausted));
    }
}

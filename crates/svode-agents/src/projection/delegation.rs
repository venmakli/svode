//! Native delegations share their root's lock, sequence of summaries and
//! retention budget. Only the root is a runtime Session. Descendants are
//! flat, separately addressable feeds, never recursively routed sessions.
use super::*;
use crate::acp::normalize::delegation::{Block, Child, Event, Patch, State};
use crate::activity::{Assignment, ChildCancellation, DelegateState};

pub(super) struct Delegate {
    pub(super) feed: Projection,
    cancel: bool,
    stopped: bool,
}

impl Assignment {
    // Reserve identity even if all history is evicted. Local assignment and
    // group ids occupy at most 36 bytes each, including a decimal u64.
    fn identity_budget(&self) -> usize {
        std::mem::size_of::<Self>() + 72 + self.parent.len() + self.child.len()
    }
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.id.len()
            + self.group.len()
            + self.parent.len()
            + self.child.len()
            + [
                &self.parent_turn,
                &self.after_item,
                &self.title,
                &self.description,
                &self.last_action,
                &self.preview,
            ]
            .into_iter()
            .flatten()
            .map(String::len)
            .sum::<usize>()
    }
}

fn patch(value: &mut Option<String>, change: Patch<String>) {
    match change {
        Patch::Keep => (),
        Patch::Clear => *value = None,
        Patch::Set(text) => *value = Some(normalize::bounded(&text, SUMMARY_LIMIT)),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Projection {
    pub(crate) fn child(&self, id: &str) -> Option<&Self> {
        self.delegates.get(id).map(|child| &child.feed)
    }

    /// An assignment id is minted once, even when the provider reuses a
    /// child id after reconnect. Historical rows still open the same feed.
    pub(crate) fn assigned_feed(&self, assignment: &str) -> Option<&Self> {
        let row = self
            .snapshot
            .assignments
            .iter()
            .find(|row| row.id == assignment)?;
        self.child(&row.child)
    }

    pub(crate) fn busy(&self) -> bool {
        self.turn_active()
            || self.pending().is_some()
            || self.snapshot.assignments.iter().any(|row| {
                row.current
                    && matches!(
                        row.state,
                        DelegateState::Running | DelegateState::RequiresAction
                    )
            })
    }

    fn latest(&self, child: &str) -> Option<&Assignment> {
        self.snapshot
            .assignments
            .iter()
            .rev()
            .find(|row| row.child == child)
    }

    fn publish(&mut self, row: Assignment) {
        if self.latest(&row.child) != Some(&row) {
            self.emit(Change::Assignment(Box::new(row)));
        }
    }

    pub(super) fn delegate_connection(&mut self, connection: ConnectionState) {
        for child in self.delegates.values_mut() {
            child.feed.set_connection(connection);
            if connection == ConnectionState::Closed {
                child.cancel = false;
            }
        }
        if connection == ConnectionState::Closed {
            for mut row in self.snapshot.assignments.clone() {
                if row.current {
                    row.current = false;
                    row.can_cancel = false;
                    if row.cancellation.is_some() {
                        row.cancellation = Some(ChildCancellation::Unconfirmed);
                    }
                    if !matches!(row.state, DelegateState::Idle(_)) {
                        row.state = DelegateState::Unknown;
                    }
                    self.publish(row);
                }
            }
        }
    }

    pub(crate) fn delegated(&mut self, address: &str, event: Event) {
        if self.snapshot.connection == ConnectionState::Closed {
            return;
        }
        if let Event::Child(child) = event {
            self.announce(address, child);
        } else if let Some(mut row) = self.latest(address).cloned() {
            let Some(delegate) = self.delegates.get_mut(address) else {
                return;
            };
            let feed = &mut delegate.feed;
            let call = match &event {
                Event::Activity {
                    change: Normalized::Tool(tool),
                    tool_start,
                    ..
                } => Some((
                    tool.id.clone(),
                    *tool_start && !feed.snapshot.items.iter().any(|item| item.id == tool.id),
                )),
                _ => None,
            };
            feed.apply_feed(event);
            if let Some((id, new)) = call
                && let Some(item) = feed
                    .snapshot
                    .items
                    .iter()
                    .find(|i| i.id == id && i.turn_id.as_ref() == Some(&row.id))
            {
                if new {
                    row.actions += 1;
                }
                row.last_action = Some(normalize::bounded(&item.summary, 512));
            }
            if matches!(row.state, DelegateState::Idle(Some(StopReason::EndTurn))) {
                row.preview = feed.answer();
            }
            self.publish(row);
        } else if address == self.snapshot.session.session_id {
            self.apply_feed(event);
        }
        self.bound_tree();
    }

    fn answer(&self) -> Option<String> {
        self.snapshot
            .items
            .iter()
            .rev()
            .find(|i| {
                i.turn_id == self.assignment && matches!(i.kind, ItemKind::AgentMessage { .. })
            })
            .filter(|item| !item.summary.is_empty())
            .map(|item| normalize::bounded(&item.summary, 512))
    }

    fn announce(&mut self, parent: &str, change: Child) {
        let old = self.latest(&change.id).cloned();
        if old.as_ref().is_some_and(|row| row.parent != parent)
            || (old.is_none() && !change.can_announce)
        {
            return;
        }
        let active = matches!(
            change.state,
            Patch::Set(State::Running | State::RequiresAction)
        );
        let next = self
            .delegates
            .get(&change.id)
            .is_none_or(|d| d.stopped && active);
        let live = self.replay.is_none();
        let mut row = if next {
            let Some(owner) = self
                .child(parent)
                .or_else(|| (self.snapshot.session.session_id == parent).then_some(self))
            else {
                return;
            };
            let turn = owner.current_turn();
            let after = owner.snapshot.items.iter().rev().find(|item| {
                !matches!(&item.kind, ItemKind::ToolCall { sessions, .. } if !sessions.is_empty())
            }).map(|i| i.id.clone());
            let id = format!("work:{}", ulid::Ulid::new());
            let group = self
                .snapshot
                .assignments
                .iter()
                .rev()
                .find(|r| r.parent == parent)
                .filter(|r| r.parent_turn == turn && r.after_item == after)
                .map_or_else(|| id.clone(), |r| r.group.clone());
            if let Some(mut previous) = old.clone() {
                previous.current = false;
                previous.can_cancel = false;
                self.publish(previous);
            }
            Assignment {
                id,
                group,
                parent: parent.into(),
                child: change.id.clone(),
                parent_turn: turn,
                after_item: after,
                number: old
                    .as_ref()
                    .map_or(self.delegates.len() as u64 + 1, |r| r.number),
                title: old.as_ref().and_then(|r| r.title.clone()),
                description: old.as_ref().and_then(|r| r.description.clone()),
                state: DelegateState::Unknown,
                current: false,
                can_cancel: false,
                waiting: false,
                cancellation: None,
                started_ms: None,
                ended_ms: None,
                actions: 0,
                last_action: None,
                preview: None,
            }
        } else {
            old.unwrap()
        };
        patch(&mut row.title, change.title);
        patch(&mut row.description, change.description);
        if !self.delegates.contains_key(&change.id) {
            if self.delegates.len() >= self.retention.session_items
                || self
                    .snapshot
                    .assignments
                    .iter()
                    .filter(|r| {
                        self.delegates
                            .get(&r.child)
                            .is_some_and(|d| d.feed.assignment.as_ref() == Some(&r.id))
                    })
                    .map(Assignment::identity_budget)
                    .sum::<usize>()
                    + row.identity_budget()
                    > self.retention.session_bytes
            {
                self.mark_gap();
                return;
            }
            let history = HistoryState {
                source: self.snapshot.history.source,
                available: self.snapshot.history.source == HistorySource::Live,
                truncated_items: None,
                truncated_turns: None,
            };
            let mut feed = Projection::new(
                self.snapshot.session.clone(),
                self.cwd.clone(),
                self.snapshot.connection,
                history,
                !live,
                WriterState::None,
                self.retention,
                self.process_detail.clone(),
            );
            // Detail feeds are pulled on demand. A slow reader resubscribes.
            feed.sender = broadcast::channel(16).0;
            self.delegates.insert(
                change.id.clone(),
                Delegate {
                    feed,
                    cancel: false,
                    stopped: false,
                },
            );
        }
        let delegate = self.delegates.get_mut(&change.id).unwrap();
        if next {
            delegate.feed.assignment = Some(row.id.clone());
            delegate.feed.open_message = None;
            delegate.stopped = false;
        }
        if let Some(cancel) = change.cancel {
            delegate.cancel = live && cancel;
        }
        if !matches!(change.state, Patch::Keep) {
            row.current = live;
            row.state = match change.state {
                Patch::Set(State::Idle(reason)) => {
                    delegate.stopped = true;
                    if live {
                        row.ended_ms.get_or_insert_with(now_ms);
                    }
                    DelegateState::Idle(reason)
                }
                Patch::Set(State::Running) if live => DelegateState::Running,
                Patch::Set(State::RequiresAction) if live => DelegateState::RequiresAction,
                Patch::Set(State::Disconnected) => {
                    delegate.cancel = false;
                    row.current = false;
                    DelegateState::Unknown
                }
                _ => DelegateState::Unknown,
            };
        }
        if active && live {
            row.started_ms.get_or_insert_with(now_ms);
        }
        if matches!(row.state, DelegateState::Idle(_)) {
            row.cancellation = None;
        } else if row.cancellation.is_some()
            && (!delegate.cancel || row.state == DelegateState::Unknown)
        {
            row.cancellation = Some(ChildCancellation::Unconfirmed);
        }
        row.can_cancel = row.cancellation.is_none()
            && delegate.cancel
            && row.current
            && matches!(
                row.state,
                DelegateState::Running | DelegateState::RequiresAction
            );
        row.preview = if row.state == DelegateState::Idle(Some(StopReason::EndTurn)) {
            delegate.feed.answer()
        } else {
            None
        };
        self.publish(row);
    }

    pub(crate) fn request_child_cancel(&mut self, child: &str, assignment: &str) -> bool {
        let Some(mut row) = self
            .latest(child)
            .filter(|r| r.id == assignment && r.can_cancel)
            .cloned()
        else {
            return false;
        };
        row.can_cancel = false;
        row.cancellation = Some(ChildCancellation::Requested);
        self.publish(row);
        true
    }

    pub(crate) fn child_cancel_unconfirmed(&mut self, child: &str) {
        if let Some(mut row) = self.latest(child).cloned() {
            row.cancellation = Some(ChildCancellation::Unconfirmed);
            self.publish(row);
        }
    }

    pub(crate) fn child_of(&self, parent: &str, id: &str) -> bool {
        self.latest(id).is_some_and(|r| r.parent == parent)
    }

    pub(crate) fn accepts_request(&self, child: Option<&str>) -> bool {
        self.snapshot.connection != ConnectionState::Closed
            && child.is_none_or(|id| {
                self.replay.is_none()
                    && self.latest(id).is_some_and(|r| {
                        !matches!(r.state, DelegateState::Idle(_)) && r.cancellation.is_none()
                    })
            })
    }

    pub(crate) fn open_request(&mut self, request: &PendingInteraction, tool: Option<ToolUpdate>) {
        if let Some(id) = &request.child {
            let mut row = self.latest(id).unwrap().clone();
            let feed = &mut self.delegates.get_mut(id).unwrap().feed;
            if let Some(tool) = tool {
                feed.merge_tool_call(tool);
            }
            feed.set_pending(request.clone());
            row.waiting = true;
            self.publish(row);
            self.bound_tree();
        } else if let Some(tool) = tool {
            self.merge_tool_call(tool);
        }
    }

    pub(crate) fn close_request(
        &mut self,
        request: PendingInteraction,
        answer: Option<&InteractionAnswer>,
    ) {
        if let Some(id) = &request.child {
            let mut row = self.latest(id).unwrap().clone();
            let feed = &mut self.delegates.get_mut(id).unwrap().feed;
            feed.set_pending(request.clone());
            feed.record_interaction(&request, answer);
            row.waiting = false;
            self.publish(row);
            self.bound_tree();
        } else {
            self.record_interaction(&request, answer);
        }
        if self.pending().is_some_and(|front| front.id == request.id) {
            self.set_pending(request);
        }
    }

    fn apply_feed(&mut self, event: Event) {
        match event {
            Event::Activity {
                change: Normalized::Tool(tool),
                links,
                ..
            } => self.linked_tool(tool, links),
            Event::Activity { change, .. } => self.apply(change),
            Event::Message {
                id,
                sender,
                recipient,
                sender_message,
                recipient_message,
                content,
            } => self.directed(
                id,
                [sender, recipient, sender_message, recipient_message],
                content,
                None,
            ),
            Event::Append { id, content } => self.directed(
                id,
                std::array::from_fn(|_| Patch::Keep),
                Patch::Keep,
                Some(content),
            ),
            Event::Child(_) => unreachable!(),
        }
    }

    fn directed(
        &mut self,
        id: String,
        fields: [Patch<String>; 4],
        content: Patch<Vec<Block>>,
        append: Option<Block>,
    ) {
        let known = self
            .snapshot
            .items
            .iter()
            .find(|item| item.id == id)
            .cloned();
        let (mut addresses, mut media) = match known.as_ref().map(|i| &i.kind) {
            Some(ItemKind::Directed {
                sender,
                recipient,
                sender_message,
                recipient_message,
                media,
            }) => (
                [
                    sender.clone(),
                    recipient.clone(),
                    sender_message.clone(),
                    recipient_message.clone(),
                ],
                media.clone(),
            ),
            None => (Default::default(), Vec::new()),
            _ => return,
        };
        for (field, change) in addresses.iter_mut().zip(fields) {
            patch(field, change);
        }
        let [sender, recipient, sender_message, recipient_message] = addresses;
        let mut text = DetailBlock::Text {
            text: String::new(),
        };
        let mut data = self.take_media(&id);
        let blocks = match content {
            Patch::Keep => {
                if let Some(Detail::Blocks(blocks, _)) = self.details.get(&id) {
                    text = blocks[0].clone();
                } else if let Some(item) = known {
                    let mut item = item.clone();
                    item.kind = ItemKind::Directed {
                        sender,
                        recipient,
                        sender_message,
                        recipient_message,
                        media,
                    };
                    self.put_media(&id, data);
                    self.upsert(item);
                    return;
                }
                append.into_iter().collect()
            }
            other => {
                data.clear();
                media.clear();
                if let Patch::Set(parts) = other {
                    parts
                } else {
                    Vec::new()
                }
            }
        };
        for block in blocks {
            text = extend_text(text, &block.text, self.retention.item_detail);
            for part in block.media {
                let (part, datum) = self.hold(part);
                media.push(segment(
                    media.len(),
                    part,
                    !matches!(datum, MediaData::None),
                    Some(utf16_len(&text)),
                ));
                data.push(datum);
            }
        }
        self.put_media(&id, data);
        self.put_text_block(
            id,
            ItemKind::Directed {
                sender,
                recipient,
                sender_message,
                recipient_message,
                media,
            },
            text,
            None,
        );
    }

    fn mark_gap(&mut self) {
        let mut history = self.snapshot.history;
        history.truncated_items = Some(history.truncated_items.unwrap_or_default() + 1);
        self.emit(Change::History(history));
    }

    /// The root's active turn keeps its existing C4 protection. Additional
    /// feeds share the remaining history budget, including their summaries.
    pub(super) fn bound_tree(&mut self) {
        while !self.delegates.is_empty() {
            let mut items = self.snapshot.items.len() + self.snapshot.assignments.len();
            let mut bytes = self.compact_bytes
                + self
                    .snapshot
                    .assignments
                    .iter()
                    .map(Assignment::size)
                    .sum::<usize>();
            for child in self.delegates.values() {
                items += child.feed.snapshot.items.len();
                bytes += child.feed.compact_bytes;
            }
            if items <= self.retention.session_items && bytes <= self.retention.session_bytes {
                break;
            }
            if let Some(row) = self.snapshot.assignments.iter().find(|row| {
                self.delegates
                    .get(&row.child)
                    .is_some_and(|d| d.feed.assignment.as_ref() != Some(&row.id))
            }) {
                self.emit(Change::ForgetAssignment(row.id.clone()));
            } else if let Some(delegate) = self
                .delegates
                .values_mut()
                .filter(|d| !d.feed.snapshot.items.is_empty())
                .max_by_key(|d| d.feed.compact_bytes)
            {
                delegate
                    .feed
                    .evict(vec![delegate.feed.snapshot.items[0].id.clone()]);
            } else if self.evict_oldest_turn() {
                continue;
            } else if bytes > self.retention.session_bytes
                && let Some(mut row) = self
                    .snapshot
                    .assignments
                    .iter()
                    .find(|r| {
                        r.size()
                            > std::mem::size_of::<Assignment>()
                                + r.id.len()
                                + r.group.len()
                                + r.parent.len()
                                + r.child.len()
                    })
                    .cloned()
            {
                row.title = None;
                row.description = None;
                row.parent_turn = None;
                row.after_item = None;
                row.last_action = None;
                row.preview = None;
                self.publish(row);
            } else {
                break;
            }
            self.mark_gap();
        }
    }
}

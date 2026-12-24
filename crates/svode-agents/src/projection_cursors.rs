//! ACP cursor identities and grants live only in their session projection.
//! A position relative to an adjacent item is not proof of the same boundary.
use std::collections::HashMap;

use super::Projection;
use crate::acp::normalize::{CursorAnchor, CursorUpdate, MessageRole};
use crate::activity::{ActivityItem, Change, ItemKind};

struct Point {
    message: String,
    fork: bool,
    invalid: bool,
}

#[derive(Default)]
pub(super) struct ForkCursors {
    // Only IDs actually seen on message chunks, never synthetic prompt IDs.
    native: HashMap<String, Option<MessageRole>>,
    points: HashMap<String, Point>,
    bytes: usize,
}

impl ForkCursors {
    pub(super) fn evict(&mut self, ids: &[String]) {
        for id in ids {
            if self.native.remove(id).is_some() {
                self.bytes -= id.len();
            }
        }
        self.points.retain(|cursor, point| {
            if ids.contains(&point.message) {
                self.bytes -= cursor.len() + point.message.len();
                return false;
            }
            true
        });
    }

    fn update(
        &mut self,
        update: CursorUpdate,
        max_items: usize,
        max_bytes: usize,
    ) -> Option<String> {
        if let Some(point) = self.points.get_mut(&update.id) {
            // The first anchor is immutable. A contradictory update cannot
            // transfer this grant to another message.
            point.invalid |= match update.anchor {
                CursorAnchor::Unchanged => false,
                CursorAnchor::Message(role, id) => {
                    id != point.message || self.native.get(&id) != Some(&Some(role))
                }
                CursorAnchor::Unsupported => true,
            };
            if let Some(fork) = update.fork {
                point.fork = fork;
            }
            return Some(point.message.clone());
        }
        let CursorAnchor::Message(role, message) = update.anchor else {
            return None;
        };
        if self.native.get(&message) != Some(&Some(role)) {
            return None;
        }
        let bytes = update.id.len() + message.len();
        if self.points.len() >= max_items || self.bytes + bytes > max_bytes {
            // Dropping a competing point must not leave the first one unique.
            self.native.insert(message.clone(), None);
            return Some(message);
        }
        self.bytes += bytes;
        self.points.insert(
            update.id,
            Point {
                message: message.clone(),
                fork: update.fork.unwrap_or(false),
                invalid: false,
            },
        );
        Some(message)
    }
}

impl Projection {
    pub(crate) fn with_fork_cursors(mut self, enabled: bool) -> Self {
        self.snapshot.fork_epoch = enabled.then(|| ulid::Ulid::new().to_string());
        self.cursors = enabled.then(ForkCursors::default);
        self
    }

    pub(super) fn note_native_message(&mut self, id: &str, role: MessageRole) {
        if id.is_empty() || role == MessageRole::Reasoning {
            return;
        }
        let known = self
            .snapshot
            .items
            .iter()
            .chain(&self.held_user)
            .find(|item| item.id == id);
        let turn = self.current_turn();
        let Some(cursors) = &mut self.cursors else {
            return;
        };
        if let Some(known) = known {
            if known.turn_id != turn || cursors.native.get(id) != Some(&Some(role)) {
                // A reused ID or collision with a locally generated item.
                if let Some(previous) = cursors.native.get_mut(id) {
                    *previous = None;
                }
            }
        } else if cursors.native.len() < self.retention.session_items
            && cursors.bytes + id.len() <= self.retention.session_bytes
            && !cursors.native.contains_key(id)
        {
            cursors.bytes += id.len();
            cursors.native.insert(id.to_owned(), Some(role));
        }
    }

    pub(super) fn update_cursor(&mut self, update: CursorUpdate) {
        let Some(cursors) = &mut self.cursors else {
            return;
        };
        let Some(id) = cursors.update(
            update,
            self.retention.session_items,
            self.retention.session_bytes,
        ) else {
            return;
        };
        if let Some(item) = self.snapshot.items.iter().find(|item| item.id == id) {
            let available = self.fork_cursor(item).is_some();
            if item.fork_available != available {
                let mut changed = item.clone();
                changed.fork_available = available;
                self.emit(Change::Item(changed));
            }
        }
    }

    pub(crate) fn fork_cursor(&self, item: &ActivityItem) -> Option<&str> {
        let cursors = self.cursors.as_ref()?;
        let role = match item.kind {
            ItemKind::UserMessage { .. } => MessageRole::User,
            ItemKind::AgentMessage { .. } => MessageRole::Agent,
            _ => return None,
        };
        if cursors.native.get(&item.id) != Some(&Some(role)) {
            return None;
        }
        let mut granted = cursors
            .points
            .iter()
            .filter(|(_, point)| point.message == item.id && point.fork && !point.invalid);
        let (id, _) = granted.next()?;
        granted.next().is_none().then_some(id)
    }
}

impl Projection {
    pub(crate) fn fork_point(&self, id: &str, seq: u64, epoch: &str) -> Option<(String, [u8; 32])> {
        use crate::{activity::WriterState, status::SessionState};
        let snapshot = &self.snapshot;
        if snapshot.seq != seq
            || snapshot.fork_epoch.as_deref() != Some(epoch)
            || snapshot.writer != WriterState::Acp
            || snapshot.pending.is_some()
            || !matches!(self.status().state, SessionState::Idle { .. })
        {
            return None;
        }
        let index = snapshot.items.iter().position(|item| item.id == id)?;
        let item = &snapshot.items[index];
        let cursor = self.fork_cursor(item)?;
        let end = index + usize::from(matches!(item.kind, ItemKind::AgentMessage { .. }));
        Some((cursor.to_owned(), self.fork_history(Some(end))?))
    }

    /// Compare the ordered conversation, independently of IDs, timestamps,
    /// chunk boundaries, cursor grants and ephemeral activity. Keep no copy.
    pub(crate) fn fork_history(&self, end: Option<usize>) -> Option<[u8; 32]> {
        use crate::activity::{DetailBlock, DetailOutcome};
        use sha2::{Digest, Sha256};
        if self.snapshot.history.truncated_items.is_some() {
            return None;
        }
        // A live send immediately projects a local user item. If ACP also
        // supplied that turn's user message, compare the agent's history
        // only. Replay never contains the optimistic item. This never
        // creates or moves an anchor, including before the first user.
        let native_turns: std::collections::HashSet<_> = self
            .snapshot
            .items
            .iter()
            .filter_map(|item| {
                let turn = item.turn_id.as_deref()?;
                (self.cursors.as_ref()?.native.get(&item.id) == Some(&Some(MessageRole::User)))
                    .then_some(turn)
            })
            .collect();
        let mut digest = Sha256::new();
        for item in self.snapshot.items.iter().take(end.unwrap_or(usize::MAX)) {
            let mut kind = item.kind.clone();
            match &mut kind {
                ItemKind::AgentMessage { media } => {
                    for segment in media {
                        segment.id.clear()
                    }
                }
                ItemKind::UserMessage { .. } => {
                    if let Some(turn) = item.turn_id.as_deref()
                        && item.id.strip_prefix("user:") == Some(turn)
                        && native_turns.contains(turn)
                        && !self.cursors.as_ref()?.native.contains_key(&item.id)
                    {
                        continue;
                    }
                }
                ItemKind::ToolCall { tool, .. } => {
                    digest.update(serde_json::to_vec(tool).ok()?);
                    continue;
                }
                _ => continue,
            }
            let text = if item.has_detail {
                let DetailOutcome::Available { blocks } = self.detail(&item.id) else {
                    return None;
                };
                let DetailBlock::Text { text } = blocks.into_iter().next()? else {
                    return None;
                };
                text
            } else {
                item.summary.clone()
            };
            digest.update(serde_json::to_vec(&(kind, text)).ok()?);
        }
        Some(digest.finalize().into())
    }

    pub(crate) fn refresh_fork_item(&mut self, id: &str, invalid_cursor: Option<&str>) {
        if let Some(point) =
            invalid_cursor.and_then(|cursor| self.cursors.as_mut()?.points.get_mut(cursor))
        {
            point.fork = false;
        }
        if let Some(mut item) = self
            .snapshot
            .items
            .iter()
            .find(|item| item.id == id)
            .cloned()
        {
            item.fork_available = self.fork_cursor(&item).is_some();
            self.emit(Change::Item(item));
        }
    }
}

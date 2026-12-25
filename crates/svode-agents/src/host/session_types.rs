use serde::Serialize;

use crate::AgentCheck;
use crate::activity::{SessionDelta, SessionSnapshot};
use crate::adapters::LaunchUnavailable;
use crate::identity::SessionKey;
use crate::native_settings::SessionValues;
use crate::writer::ExternalLiveness;

/// What a draft shows for its agent: a new session draft, an Actor binding
/// or the device's default agent (Stage 11 `03`).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftAgent {
    /// Present while a ready agent's connection is held for the draft.
    pub hold: Option<u64>,
    pub check: AgentCheck,
    /// The session the draft created without a prompt, for an agent whose
    /// recorded evidence allows it: its settings and commands show in the
    /// draft, and the first send of a new session goes to it.
    pub session: Option<SessionKey>,
    /// The draft session keeps its values until the first prompt: values
    /// chosen before it apply with the first send (Qwen Code, E6).
    pub keeps_values_until_send: bool,
}

/// What opening an existing session in the chat is for (Stage 10 `04`,
/// opening and continuing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenIntent {
    /// Show the history: read it without a writer where the agent has
    /// evidence for it, else attach it once the user confirms.
    Read,
    /// Attach the session for its first send, which is itself the user's
    /// explicit action, unless the native status tells a turn open that
    /// another process may run (DF-231 R1, R2).
    Send,
    /// Attach the session: the user confirmed this one attempt.
    Confirmed,
}

/// What opening an existing session in the chat did (Stage 10 `04`,
/// opening and continuing).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionOpening {
    /// The chat follows the session: the runtime drives it, attached it or
    /// read its history; the snapshot's writer tells which. `liveness` is
    /// what Svode knows about other writers before the chat continues it.
    Opened {
        session: SessionKey,
        liveness: ExternalLiveness,
        /// A session read without a writer: the values its own last turn
        /// gives attaching it where the user chose none (DF-171 R2).
        #[serde(skip_serializing_if = "Option::is_none")]
        session_values: Option<SessionValues>,
    },
    /// Attaching the session needs the user's confirmation of this attempt:
    /// nothing tells whether another process writes to it. `turn_open`:
    /// the agent's native status tells a turn open, which attaching may
    /// interrupt if another process still runs it (DF-177 R2).
    ConfirmationRequired {
        turn_open: bool,
    },
    /// Another process writes to the session; manual fallback only.
    ExternalActive,
    /// A managed terminal of Svode drives the session.
    TerminalActive,
    /// The agent opens neither this session nor existing sessions at all.
    Unsupported,
    Unavailable {
        reason: LaunchUnavailable,
    },
    AuthRequired {
        message: String,
    },
}

/// One message of a subscription channel: the snapshot first, then the
/// deltas after it in seq order.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum ActivityMessage {
    Snapshot(Box<SessionSnapshot>),
    Delta(Box<SessionDelta>),
}

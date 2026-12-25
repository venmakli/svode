//! Agent Activity projection contract (Stage 10 `02` C5): what the runtime
//! hands to consumers as a session snapshot and ordered deltas. Svode owns
//! this model; ACP wire types stay inside the ACP client.

use serde::{Deserialize, Serialize};

use crate::identity::SessionKey;
use crate::status::{InteractionKind, SessionStatus, StopReason};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// The user has not connected the agent.
    NotConnected,
    /// The agent process is starting and `initialize` is in flight.
    Starting,
    /// Capabilities are known.
    Ready,
    /// The last call failed or timed out; sessions keep their state and the
    /// next explicit lifecycle boundary retries.
    Degraded,
    /// The agent process exited or the app is shutting down.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriterState {
    None,
    Acp,
    Pty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    Live,
    Replay,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryState {
    pub source: HistorySource,
    pub available: bool,
    /// Number of evicted items when the retained history is truncated.
    pub truncated_items: Option<u64>,
    /// Number of whole turns among them; items outside a turn do not count.
    #[serde(default)]
    pub truncated_turns: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    None,
    Running,
    /// Cancel was requested; the turn runs until the agent answers the prompt.
    Cancelling,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnState {
    /// The current turn, or the last one once it ended.
    pub turn_id: Option<String>,
    pub phase: TurnPhase,
    pub last_outcome: Option<StopReason>,
    pub status: SessionStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ItemKind {
    /// The summary and detail are the message text; `segments` is the
    /// whole message in order once it holds a link or an image, and empty
    /// for a text-only message.
    UserMessage {
        segments: Vec<MessageSegment>,
    },
    /// `media` holds the files and media the agent sent in the message, in
    /// order, each at its place in the text.
    AgentMessage {
        #[serde(default)]
        media: Vec<MediaSegment>,
    },
    Reasoning,
    /// One side of a session-directed message. No implied echo at its peer.
    Directed {
        sender: Option<String>,
        recipient: Option<String>,
        sender_message: Option<String>,
        recipient_message: Option<String>,
        media: Vec<MediaSegment>,
    },
    /// `media` holds the files and media the call produced or showed, in
    /// order.
    ToolCall {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sessions: Vec<String>,
        tool: ToolKind,
        #[serde(default)]
        media: Vec<MediaSegment>,
        /// Files the call works with, without repeats, in order of first
        /// appearance: the paths of its diffs, the agent's locations and,
        /// for a call of the Svode MCP server that changes the project, the
        /// objects its arguments and result name.
        locations: Vec<ToolLocation>,
        /// The MCP calls the tool call is, in order, when the runtime
        /// recognized it as one by the form of its agent.
        mcp_calls: Vec<McpCallRef>,
    },
    ModeChange,
    ConfigChange,
    /// The agent's plan as it stands in this turn; later plans of the turn
    /// replace it in place.
    Plan {
        entries: Vec<PlanEntry>,
    },
    /// A resolved pending interaction. A permission is shown in the row of
    /// its tool call; the summary is the request title.
    Interaction {
        request: InteractionKind,
        state: InteractionState,
        tool_call_id: Option<String>,
        /// Label of the chosen permission option.
        option: Option<String>,
        /// The user declined to answer the question.
        declined: bool,
    },
    TurnOutcome {
        reason: StopReason,
        /// From the accepted prompt to the turn result; unknown for a turn
        /// this process did not run.
        duration_ms: Option<u64>,
    },
    Error,
    /// A warning the agent reported for the session; it does not make the
    /// turn fail. The summary and detail are its text.
    Warning,
    Interrupted {
        duration_ms: Option<u64>,
    },
    /// An update or extension this runtime does not model.
    Generic {
        label: String,
    },
}

/// A file a tool call works with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolLocation {
    /// Absolute path.
    pub path: String,
    /// How the call changes the file, when that is known.
    pub change: Option<FileChange>,
    /// Lines the call's diffs of the file add and remove; none without a
    /// diff.
    pub lines: Option<LineChanges>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    Created,
    Modified,
    Deleted,
    Moved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineChanges {
    pub added: u64,
    pub removed: u64,
}

/// One MCP call of a tool call; its arguments and result stay in the
/// agent's raw input and output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCallRef {
    pub server: String,
    pub tool: String,
    /// A call of the Svode MCP server whose tool changes the project.
    pub changes_project: bool,
}

/// One part of a user message in the order it was written. Image data is
/// never kept, only its name and URI when the agent sent them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum MessageSegment {
    Text {
        text: String,
    },
    /// A link to a file the agent reads with its own tools.
    Link {
        uri: String,
        name: String,
    },
    Image {
        uri: Option<String>,
        name: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    File,
}

/// A file or media of an agent message or a tool call (Stage 10 `08` R1).
/// Its data is never in the snapshot: a segment with `has_data` is read by
/// item and segment id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSegment {
    /// Unique within the item.
    pub id: String,
    /// From the agent's MIME type, else from the file extension.
    pub kind: MediaKind,
    pub name: Option<String>,
    pub mime_type: Option<String>,
    /// Absolute path of the local file.
    pub path: Option<String>,
    /// Size in bytes the agent reported, or that of the data.
    pub size: Option<u64>,
    /// The agent sent the data without a file; the runtime holds it in
    /// memory as the segment's detail.
    pub has_data: bool,
    /// In an agent message, the place in its text in UTF-16 code units;
    /// none in a tool call.
    pub offset: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityItem {
    /// The agent's id (`messageId`, `toolCallId`) when it has one, else
    /// assigned by the runtime.
    pub id: String,
    pub turn_id: Option<String>,
    #[serde(flatten)]
    pub kind: ItemKind,
    /// First agent-reported Unix timestamp of a user or agent message, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_timestamp_ms: Option<u64>,
    /// A unique direct fork point exists. Turn and writer availability are separate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fork_available: bool,
    pub status: Option<ItemStatus>,
    /// Bounded compact text; the full content is the detail.
    pub summary: String,
    pub has_detail: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryPriority {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanEntryPriority,
    pub status: PlanEntryStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionState {
    Pending,
    Answered,
    Cancelled,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InteractionOption {
    pub id: String,
    pub label: String,
    pub kind: InteractionOptionKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceOption {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
}

/// Input of one question field with the defaults and bounds the agent
/// declared.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum FieldInput {
    /// Free text; `format` and `pattern` are the agent's hints, checked by
    /// the agent itself.
    Text {
        default: Option<String>,
        min_length: Option<u32>,
        max_length: Option<u32>,
        format: Option<String>,
        pattern: Option<String>,
    },
    Number {
        default: Option<f64>,
        minimum: Option<f64>,
        maximum: Option<f64>,
    },
    Integer {
        default: Option<i64>,
        minimum: Option<i64>,
        maximum: Option<i64>,
    },
    Boolean {
        default: Option<bool>,
    },
    /// One of the options.
    SingleChoice {
        options: Vec<ChoiceOption>,
        default: Option<String>,
    },
    /// Any number of the options within the bounds.
    MultipleChoice {
        options: Vec<ChoiceOption>,
        default: Vec<String>,
        min_items: Option<u64>,
        max_items: Option<u64>,
    },
}

// `f64` fields rule out a derived `Eq`; the agent never sends NaN in JSON.
impl Eq for FieldInput {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionField {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub required: bool,
    pub input: FieldInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingInteraction {
    /// The owning feed. None denotes the parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<String>,
    #[serde(default)]
    pub remaining: usize,
    /// Unique across session generations.
    pub id: String,
    pub kind: InteractionKind,
    /// The tool call a permission is for, or the question message.
    pub title: String,
    /// The agent's tool call a permission is for; its item and detail carry
    /// the subject of the request. None for a question.
    pub tool_call_id: Option<String>,
    /// Permission options; empty for a question.
    pub options: Vec<InteractionOption>,
    /// Question fields in the agent's order; empty for a permission.
    pub fields: Vec<QuestionField>,
    pub state: InteractionState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingCategory {
    Mode,
    Model,
    ThoughtLevel,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingOption {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

/// A session setting the agent declared, in its order. Legacy session modes
/// of an agent without config options are one setting of category `mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSetting {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub category: SettingCategory,
    /// Confirmed by the agent; a requested value is not applied before.
    pub current_value: String,
    pub options: Vec<SettingOption>,
}

/// A slash command the agent declared; it goes to the agent as prompt text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCommand {
    pub name: String,
    pub description: String,
    /// The agent's hint for the input after the command.
    pub hint: Option<String>,
}

/// Cumulative cost of the session as the agent reported it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    pub amount: f64,
    /// ISO 4217 code.
    pub currency: String,
}

/// The agent's last report of its context window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsage {
    /// Tokens currently in the context.
    pub used: u64,
    /// Size of the context window.
    pub size: u64,
    pub cost: Option<UsageCost>,
}

// `f64` rules out a derived `Eq`; the agent never sends NaN in JSON.
impl Eq for SessionUsage {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegateState {
    Unknown,
    Running,
    RequiresAction,
    Idle(Option<StopReason>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildCancellation {
    Requested,
    Unconfirmed,
}

/// A single assignment, in declaration order. The group is anchored in
/// the immediate parent's timeline. All descendant summaries live at the
/// root so a closed child view need not subscribe to find active work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assignment {
    pub id: String,
    pub group: String,
    pub parent: String,
    pub child: String,
    pub number: u64,
    pub parent_turn: Option<String>,
    pub after_item: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub state: DelegateState,
    pub current: bool,
    pub can_cancel: bool,
    #[serde(default)]
    pub waiting: bool,
    #[serde(default)]
    pub cancellation: Option<ChildCancellation>,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub actions: u64,
    pub last_action: Option<String>,
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    /// Distinguishes replays of the same session even if their sequences match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_epoch: Option<String>,
    pub seq: u64,
    pub session: SessionKey,
    pub connection: ConnectionState,
    pub turn: TurnState,
    pub items: Vec<ActivityItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<Assignment>,
    pub pending: Option<PendingInteraction>,
    pub history: HistoryState,
    pub writer: WriterState,
    pub settings: Vec<SessionSetting>,
    /// The slash commands the agent offers now.
    pub commands: Vec<SessionCommand>,
    pub usage: Option<SessionUsage>,
    /// The session title the agent reported.
    pub title: Option<String>,
    /// Only the current live turn's completed suggestion, never a history item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_suggestion: Option<String>,
}

/// Exactly one change; applying deltas with consecutive `seq` to the
/// snapshot reproduces the runtime state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", content = "value", rename_all = "snake_case")]
pub enum Change {
    /// Insert or replace the item with this id.
    Item(ActivityItem),
    Assignment(Box<Assignment>),
    ForgetAssignment(String),
    Turn(TurnState),
    /// Set the pending interaction; a non-`pending` state clears it with
    /// that outcome.
    Pending(PendingInteraction),
    History(HistoryState),
    /// Retention evicted these items; the history carries the truncation
    /// marker.
    Truncated(Truncation),
    Connection(ConnectionState),
    Writer(WriterState),
    /// Replaces the whole set of session settings.
    Settings(Vec<SessionSetting>),
    /// Replaces the whole set of slash commands.
    Commands(Vec<SessionCommand>),
    Usage(SessionUsage),
    Title(String),
    PromptSuggestion(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Truncation {
    pub item_ids: Vec<String>,
    pub history: HistoryState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDelta {
    pub seq: u64,
    #[serde(flatten)]
    pub change: Change,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DetailBlock {
    Text {
        text: String,
    },
    /// Text beyond the per-item bound: its head and tail within the bound
    /// and the number of characters omitted between them.
    Excerpt {
        head: String,
        omitted_chars: u64,
        tail: String,
    },
    Diff {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
    /// An agent-side terminal; display only.
    Terminal {
        terminal_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    TooLarge,
    NotProvided,
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DetailOutcome {
    Available { blocks: Vec<DetailBlock> },
    Unavailable { reason: UnavailableReason },
    Error { message: String },
}

/// The data of one media segment, read by item and segment id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum MediaOutcome {
    /// `data` is base64, as the agent sent it.
    Available {
        mime_type: String,
        data: String,
    },
    Unavailable {
        reason: UnavailableReason,
    },
    Error {
        message: String,
    },
}

impl SessionSnapshot {
    /// Applies a delta. Returns false on a seq gap: the consumer drops its
    /// state and resubscribes.
    pub fn apply(&mut self, delta: &SessionDelta) -> bool {
        if delta.seq != self.seq + 1 {
            return false;
        }
        self.seq = delta.seq;
        match &delta.change {
            Change::Item(item) => match self.items.iter_mut().find(|known| known.id == item.id) {
                Some(known) => *known = item.clone(),
                None => self.items.push(item.clone()),
            },
            Change::Assignment(row) => {
                match self.assignments.iter_mut().find(|known| known.id == row.id) {
                    Some(known) => *known = *row.clone(),
                    None => self.assignments.push(*row.clone()),
                }
            }
            Change::ForgetAssignment(id) => self.assignments.retain(|row| row.id != *id),
            Change::Turn(turn) => self.turn = turn.clone(),
            Change::Pending(pending) => {
                self.pending = (pending.state == InteractionState::Pending).then(|| pending.clone())
            }
            Change::History(history) => self.history = *history,
            Change::Truncated(truncation) => {
                self.items
                    .retain(|item| !truncation.item_ids.contains(&item.id));
                self.history = truncation.history;
            }
            Change::Connection(connection) => self.connection = *connection,
            Change::Writer(writer) => self.writer = *writer,
            Change::Settings(settings) => self.settings = settings.clone(),
            Change::Commands(commands) => self.commands = commands.clone(),
            Change::Usage(usage) => self.usage = Some(usage.clone()),
            Change::Title(title) => self.title = Some(title.clone()),
            Change::PromptSuggestion(text) => self.prompt_suggestion = text.clone(),
        }
        true
    }
}

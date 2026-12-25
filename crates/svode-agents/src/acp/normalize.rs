//! ACP v1 wire messages → Svode activity changes. The only place that reads
//! ACP session updates; historical replay and live turns share it.

// DF-419B enables this path for controlled connections before live negotiation.
#[cfg(test)]
pub(crate) mod delegation;

use serde_json::Value;
use svode_core::agent_adapters::AgentAdapterKind;

use super::mcp::{self, CallFacts};
use super::media::{self, MediaPart};
use super::wire;

use crate::activity::{
    ChoiceOption, DetailBlock, FieldInput, InteractionOption, InteractionOptionKind, ItemStatus,
    MessageSegment, PlanEntry, PlanEntryPriority, PlanEntryStatus, QuestionField, SessionCommand,
    SessionSetting, SessionUsage, SettingCategory, SettingOption, ToolKind, UsageCost,
};
use crate::status::StopReason;

/// Upper bound for labels taken from unknown agent payloads.
const LABEL_LIMIT: usize = 80;
/// A longer URI in a user message is not kept as a link.
pub(crate) const URI_LIMIT: usize = 4 * 1024;
/// Bounds of a pending interaction the runtime hands to consumers.
pub(crate) const TITLE_LIMIT: usize = 512;
const QUESTION_LIMIT: usize = 4 * 1024;
const MAX_FIELDS: usize = 64;
const MAX_CHOICES: usize = 256;
const MAX_SETTINGS: usize = 64;
const SETTING_NAME_LIMIT: usize = 256;
const SETTING_DESCRIPTION_LIMIT: usize = 1024;
const MAX_COMMANDS: usize = 256;
const COMMAND_NAME_LIMIT: usize = 128;
const COMMAND_DESCRIPTION_LIMIT: usize = 1024;
const CURRENCY_LIMIT: usize = 16;
/// Id of the one setting legacy session modes become.
pub(crate) const LEGACY_MODE_SETTING: &str = "mode";
/// The id the unstable session models show under; normative (Stage 11 `03`).
pub(crate) const UNSTABLE_MODEL_SETTING: &str = "model";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageRole {
    User,
    Agent,
    Reasoning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolUpdate {
    pub id: String,
    pub title: Option<String>,
    pub tool: Option<ToolKind>,
    pub status: Option<ItemStatus>,
    /// Replaces the collected content when present.
    pub blocks: Option<Vec<DetailBlock>>,
    /// Media of the content and raw output; replaces the collected media
    /// when present.
    pub media: Option<Vec<MediaPart>>,
    /// Paths of the call's `locations`; replace the known ones when present.
    pub locations: Option<Vec<String>>,
    /// What an agent's form of an MCP call may be made of.
    pub facts: CallFacts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CursorAnchor {
    Unchanged,
    Message(MessageRole, String),
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorUpdate {
    pub id: String,
    pub anchor: CursorAnchor,
    /// Absent capabilities preserve the last grant. Null clears it.
    pub fork: Option<bool>,
}

fn cursor_update(update: Value) -> Normalized {
    let Some(id) = update["cursorId"].as_str().filter(|id| !id.is_empty()) else {
        return Normalized::None;
    };
    let anchor = &update["anchor"];
    let role = match (anchor["type"].as_str(), anchor["position"].as_str()) {
        (Some("user_message"), Some("before")) => Some(MessageRole::User),
        (Some("agent_message"), Some("after")) => Some(MessageRole::Agent),
        _ => None,
    };
    let anchor = if anchor.is_null() {
        CursorAnchor::Unchanged
    } else if let (Some(role), Some(message)) = (role, anchor["messageId"].as_str()) {
        CursorAnchor::Message(role, message.to_owned())
    } else {
        CursorAnchor::Unsupported
    };
    Normalized::Cursor(CursorUpdate {
        id: id.to_owned(),
        anchor,
        fork: update
            .get("capabilities")
            .map(|capabilities| capabilities["fork"].is_object()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Normalized {
    Cursor(CursorUpdate),
    Message {
        role: MessageRole,
        message_id: Option<String>,
        timestamp_ms: Option<u64>,
        text: String,
        /// A user message chunk with a link or an image, as its segments in
        /// order; empty for plain text. `text` is how the summary reads it.
        segments: Vec<MessageSegment>,
        /// Media of an agent message chunk, after its text.
        media: Vec<MediaPart>,
    },
    Tool(ToolUpdate),
    /// The whole plan; it replaces the previous one.
    Plan(Vec<PlanEntry>),
    ModeChange(String),
    /// The full set of config options with their current values.
    ConfigChange(Vec<SessionSetting>),
    /// The whole set of slash commands the agent offers now.
    Commands(Vec<SessionCommand>),
    Usage(SessionUsage),
    /// Air can send all three in one update. An absent list leaves the
    /// previous suggestion alone; an empty list withdraws it.
    SessionInfo {
        title: Option<String>,
        failure: Option<SessionFailure>,
        suggestions: Option<Vec<String>>,
    },
    /// A known update that carries no activity (a session info update
    /// without a title, a reminder Kimi Code replays as user text).
    None,
    /// An update or extension the runtime does not model.
    Generic(String),
}

/// Session id and normalized change of a `session/update` notification
/// from `agent`, a built-in agent or none for a custom one.
pub(crate) fn session_update(
    params: Value,
    agent: Option<AgentAdapterKind>,
) -> Option<(String, Normalized)> {
    let session_id = params.get("sessionId")?.as_str()?.to_string();
    let label = params
        .get("update")
        .and_then(|update| update.get("sessionUpdate"))
        .and_then(Value::as_str)
        .map(|tag| bounded(tag, LABEL_LIMIT))
        .unwrap_or_else(|| "unknown".to_string());
    let normalized = match serde_json::from_value::<wire::SessionNotification>(params) {
        Ok(notification) => normalize(notification, agent),
        Err(_) => Normalized::Generic(label),
    };
    Some((session_id, normalized))
}

fn normalize(
    notification: wire::SessionNotification,
    agent: Option<AgentAdapterKind>,
) -> Normalized {
    let timestamp = |chunk: &wire::ContentChunk| {
        // ACP v1 has no common message clock. Accept only the observed adapter extension.
        const LAST_MILLISECOND_OF_9999: u64 = 253_402_300_799_999;
        let value = match agent? {
            AgentAdapterKind::GrokBuild => notification.meta.as_ref()?.get("agentTimestampMs")?,
            AgentAdapterKind::QwenCode => chunk.meta.as_ref()?.get("timestamp")?,
            _ => return None,
        };
        value
            .as_u64()
            .filter(|ms| (1..=LAST_MILLISECOND_OF_9999).contains(ms))
    };
    match notification.update {
        wire::SessionUpdate::CursorUpdate(update) => cursor_update(update),
        wire::SessionUpdate::UserMessageChunk(chunk)
            if agent == Some(AgentAdapterKind::KimiCode) && kimi_reminder(&chunk.content) =>
        {
            Normalized::None
        }
        wire::SessionUpdate::UserMessageChunk(chunk) => {
            message(MessageRole::User, timestamp(&chunk), chunk)
        }
        wire::SessionUpdate::AgentMessageChunk(chunk) => {
            message(MessageRole::Agent, timestamp(&chunk), chunk)
        }
        wire::SessionUpdate::AgentThoughtChunk(chunk) => {
            message(MessageRole::Reasoning, None, chunk)
        }
        wire::SessionUpdate::ToolCall(call) => {
            let output = media::tool_output(agent, &call.content, call.raw_output.as_ref());
            Normalized::Tool(ToolUpdate {
                id: call.tool_call_id,
                tool: Some(tool_kind(call.kind.as_deref())),
                status: Some(item_status(call.status.as_deref())),
                blocks: Some(output.blocks),
                media: Some(output.media),
                locations: call.locations.map(location_paths),
                facts: CallFacts {
                    title: Some(call.title.clone()),
                    raw_input: call.raw_input,
                    raw_output: call.raw_output,
                    meta: call.meta,
                    text: mcp::result_text(agent, &call.content),
                },
                title: Some(call.title),
            })
        }
        wire::SessionUpdate::ToolCallUpdate(update) => Normalized::Tool(tool_update(update, agent)),
        wire::SessionUpdate::Plan(plan) => Normalized::Plan(
            plan.entries
                .into_iter()
                .map(|entry| PlanEntry {
                    content: entry.content,
                    priority: match entry.priority.as_str() {
                        "high" => PlanEntryPriority::High,
                        "low" => PlanEntryPriority::Low,
                        _ => PlanEntryPriority::Medium,
                    },
                    status: match entry.status.as_str() {
                        "in_progress" => PlanEntryStatus::InProgress,
                        "completed" => PlanEntryStatus::Completed,
                        _ => PlanEntryStatus::Pending,
                    },
                })
                .collect(),
        ),
        wire::SessionUpdate::CurrentModeUpdate { current_mode_id } => {
            Normalized::ModeChange(bounded(&current_mode_id, LABEL_LIMIT))
        }
        wire::SessionUpdate::ConfigOptionUpdate { config_options } => {
            Normalized::ConfigChange(config_settings(config_options))
        }
        wire::SessionUpdate::AvailableCommandsUpdate { available_commands } => {
            Normalized::Commands(commands(available_commands))
        }
        wire::SessionUpdate::UsageUpdate { used, size, cost } => Normalized::Usage(SessionUsage {
            used,
            size,
            cost: cost
                .and_then(|cost| serde_json::from_value::<wire::UsageCost>(cost).ok())
                .filter(|cost| cost.amount.is_finite())
                .map(|cost| UsageCost {
                    amount: cost.amount,
                    currency: bounded(&cost.currency, CURRENCY_LIMIT),
                }),
        }),
        wire::SessionUpdate::PromptSuggestionsUpdate { suggestions } => Normalized::SessionInfo {
            title: None,
            failure: None,
            suggestions: Some(suggestion_texts(&suggestions, text_prompt)),
        },
        wire::SessionUpdate::SessionInfoUpdate { title, meta } => {
            let title = title
                .filter(|title| !title.trim().is_empty())
                .map(|title| bounded(title.trim(), TITLE_LIMIT));
            let failure = session_failure(meta.as_ref());
            let suggestions = meta
                .as_ref()
                .filter(|_| agent == Some(AgentAdapterKind::Codex))
                .and_then(|meta| meta.get("promptSuggestions"))
                .map(|list| {
                    suggestion_texts(&list["suggestions"], |entry| {
                        entry.get("text")?.as_str().map(str::to_owned)
                    })
                });
            if title.is_none() && failure.is_none() && suggestions.is_none() {
                Normalized::None
            } else {
                Normalized::SessionInfo {
                    title,
                    failure,
                    suggestions,
                }
            }
        }
    }
}

/// Only a wholly textual option is safe to put into a plain-text draft.
fn text_prompt(entry: &Value) -> Option<String> {
    let mut text = String::new();
    for block in entry.get("prompt")?.as_array()? {
        if block.get("type")?.as_str()? != "text" {
            return None;
        }
        text.push_str(block.get("text")?.as_str()?);
    }
    Some(text)
}

fn suggestion_texts(list: &Value, read: fn(&Value) -> Option<String>) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(read)
        .filter(|text| !text.trim().is_empty())
        .collect()
}

/// Commands with a name, in the agent's order; a name is what the user
/// types after `/`, so it never holds whitespace.
fn commands(available: Vec<Value>) -> Vec<SessionCommand> {
    available
        .into_iter()
        .filter_map(|command| serde_json::from_value::<wire::AvailableCommand>(command).ok())
        .filter(|command| {
            let name = command.name.trim_start_matches('/');
            !name.is_empty()
                && name.len() <= COMMAND_NAME_LIMIT
                && !name.chars().any(char::is_whitespace)
        })
        .take(MAX_COMMANDS)
        .map(|command| SessionCommand {
            name: command.name.trim_start_matches('/').to_string(),
            description: bounded(&command.description, COMMAND_DESCRIPTION_LIMIT),
            hint: command
                .input
                .and_then(|input| input.hint)
                .filter(|hint| !hint.trim().is_empty())
                .map(|hint| bounded(&hint, COMMAND_DESCRIPTION_LIMIT)),
        })
        .collect()
}

fn tool_update(update: wire::ToolCallUpdate, agent: Option<AgentAdapterKind>) -> ToolUpdate {
    let output = match (&update.content, &update.raw_output) {
        (None, None) => None,
        (content, raw_output) => Some(media::tool_output(
            agent,
            content.as_deref().unwrap_or_default(),
            raw_output.as_ref(),
        )),
    };
    let (blocks, media) = match output {
        Some(output) => (Some(output.blocks), Some(output.media)),
        None => (None, None),
    };
    ToolUpdate {
        id: update.tool_call_id,
        tool: update.kind.as_deref().map(|kind| tool_kind(Some(kind))),
        status: update
            .status
            .as_deref()
            .map(|status| item_status(Some(status))),
        blocks,
        media,
        locations: update.locations.map(location_paths),
        facts: CallFacts {
            title: update.title.clone(),
            raw_input: update.raw_input,
            raw_output: update.raw_output,
            meta: update.meta,
            text: update
                .content
                .as_deref()
                .and_then(|content| mcp::result_text(agent, content)),
        },
        title: update.title,
    }
}

/// Local paths of a tool call's `locations`, in order.
fn location_paths(locations: Vec<Value>) -> Vec<String> {
    locations
        .iter()
        .filter_map(|location| location.get("path")?.as_str())
        .filter_map(media::local_path)
        .collect()
}

/// Settings a session declared, and whether they are legacy session modes,
/// which are changed by `session/set_mode` instead of a config option.
#[derive(Default)]
pub(crate) struct DeclaredSettings {
    pub settings: Vec<SessionSetting>,
    pub legacy_modes: bool,
    /// The setting `model` stands for the unstable session models and
    /// changes through `session/set_model`.
    pub unstable_models: bool,
}

/// Config options win over legacy modes when an agent declares both. The
/// unstable session models of an agent whose config options declare no
/// model show as the setting `model` of category `model` (Stage 11 `03`).
pub(crate) fn declared_settings(declared: wire::DeclaredSettings) -> DeclaredSettings {
    let mut settings = if let Some(options) = declared.config_options {
        DeclaredSettings {
            settings: config_settings(options),
            ..DeclaredSettings::default()
        }
    } else if let Some(modes) = declared.modes {
        let options = modes
            .available_modes
            .into_iter()
            .filter_map(|mode| serde_json::from_value::<wire::SessionMode>(mode).ok())
            .take(MAX_CHOICES)
            .map(|mode| setting_option(mode.id, mode.name, mode.description))
            .collect();
        DeclaredSettings {
            settings: vec![SessionSetting {
                id: LEGACY_MODE_SETTING.into(),
                name: "Mode".into(),
                description: None,
                category: SettingCategory::Mode,
                current_value: modes.current_mode_id,
                options,
            }],
            legacy_modes: true,
            unstable_models: false,
        }
    } else {
        DeclaredSettings::default()
    };
    if let Some(model) = declared.models.and_then(models_setting)
        && !settings.settings.iter().any(|setting| {
            setting.category == SettingCategory::Model || setting.id == UNSTABLE_MODEL_SETTING
        })
    {
        settings.settings.insert(0, model);
        settings.unstable_models = true;
    }
    settings
}

/// The unstable session models as the setting `model`; none without models.
fn models_setting(models: wire::SessionModelState) -> Option<SessionSetting> {
    let options: Vec<SettingOption> = models
        .available_models
        .into_iter()
        .filter_map(|model| serde_json::from_value::<wire::ModelInfo>(model).ok())
        .take(MAX_CHOICES)
        .map(|model| setting_option(model.model_id, model.name, model.description))
        .collect();
    if options.is_empty() {
        return None;
    }
    Some(SessionSetting {
        id: UNSTABLE_MODEL_SETTING.into(),
        name: "Model".into(),
        description: None,
        category: SettingCategory::Model,
        current_value: models.current_model_id,
        options,
    })
}

/// Select options with a string value, in the agent's order; groups are
/// flattened, other option types are left to the agent's defaults.
pub(crate) fn config_settings(options: Vec<Value>) -> Vec<SessionSetting> {
    options
        .into_iter()
        .filter_map(|option| serde_json::from_value::<wire::ConfigOption>(option).ok())
        .filter(|option| option.option_type == "select")
        .filter_map(|option| {
            let current_value = option.current_value.as_str()?.to_string();
            Some(SessionSetting {
                id: option.id,
                name: bounded(&option.name, SETTING_NAME_LIMIT),
                description: option
                    .description
                    .map(|text| bounded(&text, SETTING_DESCRIPTION_LIMIT)),
                category: match option.category.as_deref() {
                    Some("mode") => SettingCategory::Mode,
                    Some("model") => SettingCategory::Model,
                    Some("thought_level") => SettingCategory::ThoughtLevel,
                    _ => SettingCategory::Other,
                },
                current_value,
                options: select_options(option.options),
            })
        })
        .take(MAX_SETTINGS)
        .collect()
}

fn select_options(entries: Vec<Value>) -> Vec<SettingOption> {
    let mut options = Vec::new();
    for entry in entries {
        match serde_json::from_value::<wire::ConfigSelectEntry>(entry) {
            Ok(wire::ConfigSelectEntry::Value {
                value,
                name,
                description,
            }) => options.push(setting_option(value, name, description)),
            Ok(wire::ConfigSelectEntry::Group { options: grouped }) => {
                options.extend(select_options(grouped))
            }
            Err(_) => {}
        }
    }
    options.truncate(MAX_CHOICES);
    options
}

fn setting_option(value: String, name: String, description: Option<String>) -> SettingOption {
    SettingOption {
        value,
        name: bounded(&name, SETTING_NAME_LIMIT),
        description: description.map(|text| bounded(&text, SETTING_DESCRIPTION_LIMIT)),
    }
}

fn message(role: MessageRole, timestamp_ms: Option<u64>, chunk: wire::ContentChunk) -> Normalized {
    let (text, segments, media) = match role {
        MessageRole::User => {
            let (text, segments) = user_content(&chunk.content);
            (text, segments, Vec::new())
        }
        MessageRole::Agent => {
            let (text, media) = media::message_content(&chunk.content);
            (text, Vec::new(), media)
        }
        MessageRole::Reasoning => (content_text(&chunk.content), Vec::new(), Vec::new()),
    };
    Normalized::Message {
        role,
        message_id: chunk.message_id,
        timestamp_ms,
        text,
        segments,
        media,
    }
}

/// Kimi Code replays the reminders it added to a prompt, such as the current
/// date, as user text chunks of their own (slice 3.5 live on Kimi Code
/// 2.1.1); the user did not write them.
fn kimi_reminder(content: &Value) -> bool {
    content.get("type").and_then(Value::as_str) == Some("text")
        && content
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|text| {
                text.starts_with("<system-reminder>") && text.ends_with("</system-reminder>")
            })
}

/// A block of a user message: text, or a link or an image kept as a
/// segment. An embedded resource is kept as its link; image data is never
/// kept, also when an adapter inlines it into the text.
fn user_content(content: &Value) -> (String, Vec<MessageSegment>) {
    let field =
        |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    match content.get("type").and_then(Value::as_str) {
        Some("text") => {
            let text = content_text(content);
            let segments = inline_images(&text);
            let plain = segments
                .iter()
                .filter_map(|segment| match segment {
                    MessageSegment::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            match segments.is_empty() {
                true => (text, segments),
                false => (plain, segments),
            }
        }
        Some("resource_link") => link(field(content, "uri"), field(content, "name")),
        Some("resource") => match content.get("resource") {
            Some(resource) => link(field(resource, "uri"), None),
            None => (content_text(content), Vec::new()),
        },
        Some("image") => (
            String::new(),
            vec![MessageSegment::Image {
                uri: field(content, "uri")
                    .filter(|uri| uri.len() <= URI_LIMIT && !uri.starts_with("data:")),
                name: None,
            }],
        ),
        _ => (content_text(content), Vec::new()),
    }
}

/// The segments of a user message text in which an adapter inlined images
/// as `[@name](data:…)` links (Codex replays them so): text around them and
/// an image segment for each, without its data. Empty when there is none.
fn inline_images(text: &str) -> Vec<MessageSegment> {
    let mut segments = Vec::new();
    let mut pending = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("[@") {
        let tail = &rest[start + 2..];
        let image = tail
            .find(']')
            .filter(|end| !tail[..*end].contains('\n') && tail[end + 1..].starts_with("(data:"))
            .and_then(|end| {
                tail[end + 1..]
                    .find(')')
                    .map(|close| (end, end + 1 + close))
            });
        let Some((name_end, close)) = image else {
            pending.push_str(&rest[..start + 2]);
            rest = tail;
            continue;
        };
        pending.push_str(&rest[..start]);
        if !pending.is_empty() {
            segments.push(MessageSegment::Text {
                text: std::mem::take(&mut pending),
            });
        }
        segments.push(MessageSegment::Image {
            uri: None,
            name: Some(bounded(&tail[..name_end], LABEL_LIMIT)),
        });
        rest = &tail[close + 1..];
    }
    if segments.is_empty() {
        return segments;
    }
    pending.push_str(rest);
    if !pending.is_empty() {
        segments.push(MessageSegment::Text { text: pending });
    }
    segments
}

/// A link segment named `@name`; without a name the last part of the URI
/// names it.
fn link(uri: Option<String>, name: Option<String>) -> (String, Vec<MessageSegment>) {
    let Some(uri) = uri.filter(|uri| !uri.is_empty() && uri.len() <= URI_LIMIT) else {
        return ("[resource_link]".to_string(), Vec::new());
    };
    let name = bounded(
        &name.unwrap_or_else(|| {
            uri.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(&uri)
                .to_string()
        }),
        LABEL_LIMIT,
    );
    (format!("@{name}"), vec![MessageSegment::Link { uri, name }])
}

/// Text of an ACP content block; non-text content is named, not inlined.
pub(crate) fn content_text(content: &Value) -> String {
    match content.get("type").and_then(Value::as_str) {
        Some("text") => content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        Some("resource_link") => content
            .get("uri")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        Some(kind) => format!("[{}]", bounded(kind, LABEL_LIMIT)),
        None => "[content]".to_string(),
    }
}

fn tool_kind(kind: Option<&str>) -> ToolKind {
    match kind {
        Some("read") => ToolKind::Read,
        Some("edit") => ToolKind::Edit,
        Some("delete") => ToolKind::Delete,
        Some("move") => ToolKind::Move,
        Some("search") => ToolKind::Search,
        Some("execute") => ToolKind::Execute,
        Some("think") => ToolKind::Think,
        Some("fetch") => ToolKind::Fetch,
        Some("switch_mode") => ToolKind::SwitchMode,
        _ => ToolKind::Other,
    }
}

fn item_status(status: Option<&str>) -> ItemStatus {
    match status {
        Some("in_progress") => ItemStatus::InProgress,
        Some("completed") => ItemStatus::Completed,
        Some("failed") => ItemStatus::Failed,
        _ => ItemStatus::Pending,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureSeverity {
    Warning,
    Error,
}

/// A warning or error the agent typed in the JetBrains AIR extension
/// (`_meta.jetbrains.air.sessionFailure`, DF-226 R2a). Updates with the same
/// `id` and a greater `revision` replace it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionFailure {
    pub id: String,
    pub revision: u64,
    pub severity: FailureSeverity,
    /// The title, and after an empty line the details when there are any.
    pub text: String,
}

/// The typed failure of a session info update's `_meta`; none for another
/// severity, an empty title or a failure without an id.
fn session_failure(meta: Option<&Value>) -> Option<SessionFailure> {
    let failure = meta?.pointer("/jetbrains/air/sessionFailure")?;
    let id = failure.get("id")?.as_str().filter(|id| !id.is_empty())?;
    let severity = match failure.get("severity")?.as_str()? {
        "warning" => FailureSeverity::Warning,
        "error" => FailureSeverity::Error,
        _ => return None,
    };
    let title = failure.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let details = failure
        .get("details")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|details| !details.is_empty());
    Some(SessionFailure {
        id: id.to_string(),
        revision: failure.get("revision").and_then(Value::as_u64).unwrap_or(0),
        severity,
        text: match details {
            Some(details) => format!("{title}\n\n{details}"),
            None => title.to_string(),
        },
    })
}

/// The error a turn ends with: its text, and the id of the typed failure
/// whose item it replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnError {
    pub failure_id: Option<String>,
    pub text: String,
}

impl From<String> for TurnError {
    fn from(text: String) -> Self {
        TurnError {
            failure_id: None,
            text,
        }
    }
}

/// How the prompt answer ends the turn, with the error it shows. A terminal
/// error the agent typed (JetBrains AIR `sessionFailure` of severity
/// `error`) ends it `error` with its title, whatever the stop reason; a
/// warning leaves the stop reason in charge.
pub(crate) fn prompt_outcome(response: Value) -> Result<(StopReason, Option<TurnError>), String> {
    let response: wire::PromptResponse =
        serde_json::from_value(response).map_err(|error| error.to_string())?;
    let failure = response
        .meta
        .as_ref()
        .and_then(|meta| meta.pointer("/jetbrains/air/sessionFailure"))
        .filter(|failure| failure["severity"] == "error");
    if let Some(failure) = failure {
        let error = failure["title"]
            .as_str()
            .filter(|title| !title.trim().is_empty())
            .map(|title| TurnError {
                failure_id: failure["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_string),
                text: title.to_string(),
            });
        return Ok((StopReason::Error, error));
    }
    Ok((stop_reason(&response.stop_reason)?, None))
}

fn stop_reason(reason: &str) -> Result<StopReason, String> {
    Ok(match reason {
        "end_turn" => StopReason::EndTurn,
        "max_tokens" => StopReason::MaxTokens,
        "max_turn_requests" => StopReason::MaxTurnRequests,
        "refusal" => StopReason::Refusal,
        "cancelled" => StopReason::Cancelled,
        other => {
            return Err(format!(
                "unknown stop reason {}",
                bounded(other, LABEL_LIMIT)
            ));
        }
    })
}

/// A `session/request_permission` in Svode terms: the request and the
/// update its tool call fields make to the timeline item of that call.
pub(crate) struct PermissionRequest {
    pub session_id: String,
    pub title: String,
    pub tool_call: ToolUpdate,
    pub options: Vec<InteractionOption>,
}

pub(crate) fn permission_request(
    params: &str,
    agent: Option<AgentAdapterKind>,
) -> Result<PermissionRequest, String> {
    let request: wire::RequestPermission =
        serde_json::from_str(params).map_err(|error| error.to_string())?;
    let mut tool_call = tool_update(request.tool_call, agent);
    if let Some(command) = codex_command(agent, &tool_call.facts) {
        tool_call.title = Some(command);
    }
    Ok(PermissionRequest {
        session_id: request.session_id,
        title: bounded(
            tool_call.title.as_deref().unwrap_or(&tool_call.id),
            TITLE_LIMIT,
        ),
        tool_call,
        options: request
            .options
            .into_iter()
            .map(|option| InteractionOption {
                id: option.option_id,
                label: bounded(&option.name, TITLE_LIMIT),
                kind: match option.kind.as_str() {
                    "allow_once" => InteractionOptionKind::AllowOnce,
                    "allow_always" => InteractionOptionKind::AllowAlways,
                    "reject_once" => InteractionOptionKind::RejectOnce,
                    "reject_always" => InteractionOptionKind::RejectAlways,
                    _ => InteractionOptionKind::Other,
                },
            })
            .collect(),
    })
}

/// The command a Codex request asks to run. `codex-acp` titles such a
/// request after the kind of command (`Run command`, `Read file`, network
/// access) and sends the command itself only in `rawInput`.
fn codex_command(agent: Option<AgentAdapterKind>, facts: &CallFacts) -> Option<String> {
    if agent != Some(AgentAdapterKind::Codex) {
        return None;
    }
    let command = facts.raw_input.as_ref()?.get("command")?.as_str()?.trim();
    (!command.is_empty()).then(|| command.to_string())
}

/// An `elicitation/create` form in Svode terms.
#[derive(Debug)]
pub(crate) struct QuestionRequest {
    pub session_id: String,
    pub title: String,
    pub fields: Vec<QuestionField>,
}

/// An elicitation the model does not express; the runtime answers it
/// `cancel` and names the reason in the session when it knows the session.
#[derive(Debug)]
pub(crate) struct UnsupportedQuestion {
    pub session_id: Option<String>,
    pub reason: String,
}

pub(crate) fn question_request(params: &str) -> Result<QuestionRequest, UnsupportedQuestion> {
    let request: wire::CreateElicitation =
        serde_json::from_str(params).map_err(|_| UnsupportedQuestion {
            session_id: None,
            reason: "malformed question".into(),
        })?;
    let unsupported = |reason: String| UnsupportedQuestion {
        session_id: request.session_id.clone(),
        reason: bounded(&reason, LABEL_LIMIT),
    };
    let Some(session_id) = request.session_id.clone() else {
        return Err(unsupported("question outside a session".into()));
    };
    if request.mode != "form" {
        return Err(unsupported(format!("{} question", request.mode)));
    }
    let schema = request
        .requested_schema
        .ok_or_else(|| unsupported("question without a form".into()))?;
    if schema.properties.len() > MAX_FIELDS {
        return Err(unsupported("question with too many fields".into()));
    }
    let required = schema.required.unwrap_or_default();
    let fields = schema
        .properties
        .into_iter()
        .map(|(id, property)| {
            let required = required.contains(&id);
            question_field(id, required, property)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(unsupported)?;
    Ok(QuestionRequest {
        session_id,
        title: bounded(&request.message, QUESTION_LIMIT),
        fields,
    })
}

fn question_field(id: String, required: bool, property: Value) -> Result<QuestionField, String> {
    let kind = property
        .get("type")
        .and_then(Value::as_str)
        .map(|kind| bounded(kind, LABEL_LIMIT))
        .unwrap_or_default();
    let property: wire::ElicitationProperty =
        serde_json::from_value(property).map_err(|_| format!("question field of type {kind}"))?;
    let (title, description, input) = match property {
        wire::ElicitationProperty::String(text) => {
            let options = match (text.one_of, text.values) {
                (Some(options), _) => Some(choices(options)?),
                (None, Some(values)) => Some(plain_choices(values)?),
                (None, None) => None,
            };
            let input = match options {
                Some(options) => FieldInput::SingleChoice {
                    options,
                    default: text.default,
                },
                None => FieldInput::Text {
                    default: text.default,
                    min_length: text.min_length,
                    max_length: text.max_length,
                    format: text.format,
                    pattern: text.pattern,
                },
            };
            (text.title, text.description, input)
        }
        wire::ElicitationProperty::Number(number) => (
            number.title,
            number.description,
            FieldInput::Number {
                default: number.default,
                minimum: number.minimum,
                maximum: number.maximum,
            },
        ),
        wire::ElicitationProperty::Integer(number) => (
            number.title,
            number.description,
            FieldInput::Integer {
                default: number.default,
                minimum: number.minimum,
                maximum: number.maximum,
            },
        ),
        wire::ElicitationProperty::Boolean(flag) => (
            flag.title,
            flag.description,
            FieldInput::Boolean {
                default: flag.default,
            },
        ),
        wire::ElicitationProperty::Array(select) => {
            let options = match (select.items.any_of, select.items.values) {
                (Some(options), _) => choices(options)?,
                (None, Some(values)) if select.items.item_type.as_deref() == Some("string") => {
                    plain_choices(values)?
                }
                _ => return Err("question field with unknown choices".into()),
            };
            (
                select.title,
                select.description,
                FieldInput::MultipleChoice {
                    options,
                    default: select.default,
                    min_items: select.min_items,
                    max_items: select.max_items,
                },
            )
        }
    };
    Ok(QuestionField {
        title: bounded(title.as_deref().unwrap_or(&id), TITLE_LIMIT),
        description: description.map(|text| bounded(&text, QUESTION_LIMIT)),
        id,
        required,
        input,
    })
}

fn choices(options: Vec<wire::EnumOption>) -> Result<Vec<ChoiceOption>, String> {
    if options.len() > MAX_CHOICES {
        return Err("question field with too many choices".into());
    }
    Ok(options
        .into_iter()
        .map(|option| ChoiceOption {
            label: bounded(&option.title, TITLE_LIMIT),
            description: option.description.map(|text| bounded(&text, TITLE_LIMIT)),
            id: option.value,
        })
        .collect())
}

fn plain_choices(values: Vec<String>) -> Result<Vec<ChoiceOption>, String> {
    if values.len() > MAX_CHOICES {
        return Err("question field with too many choices".into());
    }
    Ok(values
        .into_iter()
        .map(|value| ChoiceOption {
            label: bounded(&value, TITLE_LIMIT),
            description: None,
            id: value,
        })
        .collect())
}

pub(crate) fn bounded(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_reminder_kimi_code_replays_as_user_text_is_not_a_user_message() {
        let user = |agent: AgentAdapterKind, text: &str| {
            session_update(
                json!({
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "user_message_chunk",
                        "content": { "type": "text", "text": text }
                    }
                }),
                Some(agent),
            )
            .map(|(_, normalized)| normalized)
        };
        let reminder = "<system-reminder>\nToday's date is 2026-10-19.\n</system-reminder><system-reminder>\nAuto permission mode is active.\n</system-reminder>";
        assert_eq!(
            user(AgentAdapterKind::KimiCode, reminder),
            Some(Normalized::None)
        );
        for (agent, text) in [
            (AgentAdapterKind::KimiCode, "Explain <system-reminder> tags"),
            (AgentAdapterKind::ClaudeCode, reminder),
        ] {
            assert!(matches!(
                user(agent, text),
                Some(Normalized::Message { role: MessageRole::User, text: kept, .. }) if kept == text
            ));
        }
    }

    #[test]
    fn links_and_images_of_a_user_message_become_segments() {
        let user = |content: Value| match session_update(
            json!({
                "sessionId": "s1",
                "update": { "sessionUpdate": "user_message_chunk", "content": content }
            }),
            None,
        ) {
            Some((_, Normalized::Message { text, segments, .. })) => (text, segments),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(
            user(json!({ "type": "resource_link", "uri": "file:///p/a.md", "name": "a.md" })),
            (
                "@a.md".into(),
                vec![MessageSegment::Link {
                    uri: "file:///p/a.md".into(),
                    name: "a.md".into()
                }]
            )
        );
        assert_eq!(
            user(
                json!({ "type": "resource", "resource": { "uri": "file:///p/b.txt", "text": "body" } })
            ),
            (
                "@b.txt".into(),
                vec![MessageSegment::Link {
                    uri: "file:///p/b.txt".into(),
                    name: "b.txt".into()
                }]
            )
        );
        assert_eq!(
            user(json!({ "type": "image", "mimeType": "image/png", "data": "iVBORw==" })),
            (
                String::new(),
                vec![MessageSegment::Image {
                    uri: None,
                    name: None
                }]
            )
        );
        assert_eq!(
            user(json!({ "type": "text", "text": "[@a.md](file:///p/a.md)" })),
            ("[@a.md](file:///p/a.md)".into(), Vec::new())
        );
        assert_eq!(
            user(
                json!({ "type": "text", "text": "See [@a.md](file:///a.md)[@image](data:image/png;base64,iVBO) then [@x] (data:y)" })
            ),
            (
                "See [@a.md](file:///a.md) then [@x] (data:y)".into(),
                vec![
                    MessageSegment::Text {
                        text: "See [@a.md](file:///a.md)".into()
                    },
                    MessageSegment::Image {
                        uri: None,
                        name: Some("image".into())
                    },
                    MessageSegment::Text {
                        text: " then [@x] (data:y)".into()
                    },
                ]
            ),
            "Codex inlines the image data into the replayed text; it is not kept"
        );
    }

    #[test]
    fn chunks_tools_and_plans_normalize_without_wire_types() {
        let (session, chunk) = session_update(
            json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Hello" },
                    "messageId": "m1"
                }
            }),
            None,
        )
        .unwrap();
        assert_eq!(session, "s1");
        assert_eq!(
            chunk,
            Normalized::Message {
                role: MessageRole::Agent,
                message_id: Some("m1".into()),
                timestamp_ms: None,
                text: "Hello".into(),
                segments: Vec::new(),
                media: Vec::new()
            }
        );

        let (_, tool) = session_update(
            json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "t1",
                    "status": "completed",
                    "content": [{ "type": "diff", "path": "/a.md", "oldText": "a", "newText": "b" }]
                }
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            tool,
            Normalized::Tool(ToolUpdate {
                id: "t1".into(),
                title: None,
                tool: None,
                status: Some(ItemStatus::Completed),
                blocks: Some(vec![DetailBlock::Diff {
                    path: "/a.md".into(),
                    old_text: Some("a".into()),
                    new_text: "b".into()
                }]),
                media: Some(Vec::new()),
                locations: None,
                facts: CallFacts::default(),
            })
        );

        let (_, plan) = session_update(
            json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "plan",
                    "entries": [{ "content": "Step", "priority": "high", "status": "in_progress" }]
                }
            }),
            None,
        )
        .unwrap();
        assert!(matches!(plan, Normalized::Plan(entries) if entries.len() == 1));
    }

    #[test]
    fn unknown_updates_become_bounded_generic_items() {
        let (_, update) = session_update(
            json!({
                "sessionId": "s1",
                "update": { "sessionUpdate": "x".repeat(500), "payload": "secret transcript" }
            }),
            None,
        )
        .unwrap();
        let Normalized::Generic(label) = update else {
            panic!("expected a generic item");
        };
        assert_eq!(label.len(), LABEL_LIMIT);
        assert!(!label.contains("secret"));
    }

    #[test]
    fn only_a_codex_request_with_a_command_is_titled_by_the_command() {
        let title = |agent: Option<AgentAdapterKind>, tool_call: Value| {
            let request = permission_request(
                &json!({ "sessionId": "s1", "toolCall": tool_call }).to_string(),
                agent,
            )
            .unwrap();
            assert_eq!(
                request.tool_call.title.as_deref(),
                Some(request.title.as_str())
            );
            request.title
        };
        let call = |title: &str, raw_input: Value| json!({ "toolCallId": "call_1", "kind": "execute", "status": "pending", "title": title, "rawInput": raw_input });
        let codex = Some(AgentAdapterKind::Codex);
        assert_eq!(
            title(
                codex,
                call(
                    "Read file",
                    json!({ "command": " cat README.md\n", "cwd": "/project" })
                )
            ),
            "cat README.md"
        );
        assert_eq!(
            title(
                codex,
                call("Run command", json!({ "command": "  ", "cwd": "/project" }))
            ),
            "Run command"
        );
        assert_eq!(
            title(
                codex,
                call("Implement this plan?", json!({ "plan": "1. Add the test" }))
            ),
            "Implement this plan?"
        );
        assert_eq!(
            title(
                codex,
                json!({ "toolCallId": "call_1", "kind": "edit", "title": "Edit a.md" })
            ),
            "Edit a.md"
        );
        for agent in [Some(AgentAdapterKind::ClaudeCode), None] {
            assert_eq!(
                title(
                    agent,
                    call("Run the tests", json!({ "command": "bun test" }))
                ),
                "Run the tests"
            );
        }
    }

    #[test]
    fn a_typed_terminal_error_ends_the_turn_whatever_its_stop_reason() {
        let answer = |failure: Value| {
            prompt_outcome(json!({
                "stopReason": "end_turn",
                "_meta": { "jetbrains": { "air": { "version": 1, "sessionFailure": failure } } }
            }))
        };
        assert_eq!(
            answer(
                json!({ "severity": "error", "title": "model not supported", "actions": ["retry"] })
            ),
            Ok((
                StopReason::Error,
                Some(String::from("model not supported").into())
            ))
        );
        assert_eq!(
            answer(
                json!({ "id": "t1:error", "revision": 3, "severity": "error", "title": "boom" })
            ),
            Ok((
                StopReason::Error,
                Some(TurnError {
                    failure_id: Some("t1:error".into()),
                    text: "boom".into()
                })
            )),
            "the id names the failure the error replaces"
        );
        assert_eq!(
            answer(json!({ "severity": "error", "title": " " })),
            Ok((StopReason::Error, None)),
            "an error without text still ends the turn"
        );
        for kept in [
            json!({ "severity": "warning", "title": "Reconnecting... 1/5", "willRetry": true }),
            json!({ "severity": "info", "title": "note" }),
            json!("error"),
            json!(null),
        ] {
            assert_eq!(
                answer(kept.clone()),
                Ok((StopReason::EndTurn, None)),
                "{kept}"
            );
        }
        assert_eq!(
            prompt_outcome(json!({ "stopReason": "cancelled", "_meta": { "quota": {} } })),
            Ok((StopReason::Cancelled, None))
        );
        assert!(prompt_outcome(json!({ "stopReason": "later" })).is_err());
    }

    #[test]
    fn a_typed_failure_of_a_session_info_update_is_read_with_its_title() {
        let update = |failure: Value, title: Option<&str>| {
            let mut update = json!({
                "sessionUpdate": "session_info_update",
                "_meta": { "jetbrains": { "air": { "version": 1, "sessionFailure": failure } } }
            });
            if let Some(title) = title {
                update["title"] = json!(title);
            }
            session_update(json!({ "sessionId": "s1", "update": update }), None)
                .unwrap()
                .1
        };
        let failure = |severity, revision, text: &str| SessionFailure {
            id: "s1:notice:1".into(),
            revision,
            severity,
            text: text.into(),
        };
        assert_eq!(
            update(
                json!({ "id": "s1:notice:1", "revision": 2, "category": "unknown",
                    "severity": "warning", "title": " Model metadata not found ", "actions": [] }),
                None
            ),
            Normalized::SessionInfo {
                failure: Some(failure(
                    FailureSeverity::Warning,
                    2,
                    "Model metadata not found"
                )),
                suggestions: None,
                title: None
            }
        );
        assert_eq!(
            update(
                json!({ "id": "s1:notice:1", "revision": 1, "severity": "error",
                    "title": "Config warning", "details": "line 3: unknown key" }),
                Some("Renamed")
            ),
            Normalized::SessionInfo {
                suggestions: None,
                failure: Some(failure(
                    FailureSeverity::Error,
                    1,
                    "Config warning\n\nline 3: unknown key"
                )),
                title: Some("Renamed".into())
            },
            "details follow the title and the title of the update stays"
        );
        for dropped in [
            json!({ "id": "s1:notice:1", "severity": "info", "title": "note" }),
            json!({ "id": "s1:notice:1", "severity": "warning", "title": " " }),
            json!({ "severity": "warning", "title": "no id" }),
            json!({ "id": "", "severity": "warning", "title": "empty id" }),
        ] {
            assert_eq!(update(dropped.clone(), None), Normalized::None, "{dropped}");
        }
        assert_eq!(
            update(
                json!({ "severity": "warning", "title": "no id" }),
                Some("Title")
            ),
            Normalized::SessionInfo {
                title: Some("Title".into()),
                failure: None,
                suggestions: None
            }
        );
    }

    #[test]
    fn bounded_text_respects_char_boundaries() {
        assert_eq!(bounded("привет", 3), "п");
        assert_eq!(bounded("ok", 10), "ok");
    }
}

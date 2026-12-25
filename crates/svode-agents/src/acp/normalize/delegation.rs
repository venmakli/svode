//! ACP v1 delegation. Keep the enclosing address separate from any id inside
//! the update. Ownership, current work and replay are runtime decisions.

use super::{Normalized, StopReason, media, session_update, stop_reason};
use serde_json::Value;
use svode_core::agent_adapters::AgentAdapterKind;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Patch<T> {
    Keep,
    Clear,
    Set(T),
}

fn text(update: &Value, key: &str) -> Patch<String> {
    match update.get(key) {
        Some(Value::String(value)) => Patch::Set(value.clone()),
        Some(Value::Null) => Patch::Clear,
        _ => Patch::Keep,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum State {
    Running,
    RequiresAction,
    Unknown,
    Idle(Option<StopReason>),
    Disconnected,
}

fn state(snapshot: &Value) -> State {
    match snapshot["state"].as_str() {
        Some("running") => State::Running,
        Some("requires_action") => State::RequiresAction,
        Some("idle") => State::Idle(match snapshot["stopReason"].as_str() {
            Some("error") => Some(StopReason::Error),
            Some(reason) => stop_reason(reason).ok(),
            None => None,
        }),
        _ => State::Unknown,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Child {
    pub id: String,
    /// AIR terminal updates alone cannot establish ownership.
    pub can_announce: bool,
    pub title: Patch<String>,
    pub description: Patch<String>,
    pub state: Patch<State>,
    /// None preserves the grant. A supplied capability object replaces it.
    pub cancel: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pub text: String,
    pub media: Vec<media::MediaPart>,
}

fn block(content: &Value) -> Block {
    let (text, media) = media::message_content(content);
    Block { text, media }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Child(Child),
    Message {
        id: String,
        sender: Patch<String>,
        recipient: Patch<String>,
        sender_message: Patch<String>,
        recipient_message: Patch<String>,
        content: Patch<Vec<Block>>,
    },
    Append {
        id: String,
        content: Block,
    },
    Activity {
        change: Normalized,
        tool_start: bool,
        /// Only a supplied tool content array replaces existing links.
        links: Option<Vec<String>>,
    },
}

fn id(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(crate) fn decode(params: Value, agent: Option<AgentAdapterKind>) -> Option<(String, Event)> {
    let update = &params["update"];
    let tag = update["sessionUpdate"].as_str();
    let event = match tag {
        Some("subagent_update") => Event::Child(Child {
            id: id(&update["sessionId"])?,
            can_announce: true,
            title: text(update, "title"),
            description: text(update, "description"),
            state: match update.get("state") {
                None => Patch::Keep,
                Some(Value::Null) => Patch::Clear,
                Some(snapshot) => Patch::Set(state(snapshot)),
            },
            cancel: update.get("capabilities").map(|c| c["cancel"].is_object()),
        }),
        Some("subagent_spawned") if agent == Some(AgentAdapterKind::Codex) => Event::Child(Child {
            id: id(&update["subagentSessionId"])?,
            can_announce: true,
            title: text(update, "name"),
            description: text(update, "task"),
            state: Patch::Set(State::Running),
            cancel: Some(update["capabilities"]["cancel"].is_object()),
        }),
        Some("subagent_state_update") if agent == Some(AgentAdapterKind::Codex) => {
            Event::Child(Child {
                id: id(&update["subagentSessionId"])?,
                can_announce: false,
                title: Patch::Keep,
                description: Patch::Keep,
                state: Patch::Set(match update["state"].as_str() {
                    Some("completed") => State::Idle(Some(StopReason::EndTurn)),
                    Some("failed") => State::Idle(Some(StopReason::Error)),
                    Some("cancelled") => State::Idle(Some(StopReason::Cancelled)),
                    Some("disconnected") => State::Disconnected,
                    _ => State::Unknown,
                }),
                cancel: None,
            })
        }
        Some("session_message") => Event::Message {
            id: id(&update["messageId"])?,
            sender: text(update, "senderSessionId"),
            recipient: text(update, "recipientSessionId"),
            sender_message: text(update, "senderMessageId"),
            recipient_message: text(update, "recipientMessageId"),
            content: match update.get("content") {
                Some(Value::Null) => Patch::Clear,
                Some(Value::Array(blocks)) => Patch::Set(blocks.iter().map(block).collect()),
                _ => Patch::Keep,
            },
        },
        Some("session_message_chunk") => Event::Append {
            id: id(&update["messageId"])?,
            content: block(update.get("content").filter(|c| c["type"].is_string())?),
        },
        _ => {
            let links = match tag {
                Some("tool_call" | "tool_call_update") => {
                    update["content"].as_array().map(|items| {
                        items
                            .iter()
                            .filter(|item| item["type"] == "session")
                            .filter_map(|item| id(&item["sessionId"]))
                            .collect()
                    })
                }
                _ => None,
            };
            let tool_start = tag == Some("tool_call");
            let (owner, change) = session_update(params, agent)?;
            return Some((
                owner,
                Event::Activity {
                    change,
                    links,
                    tool_start,
                },
            ));
        }
    };
    Some((id(&params["sessionId"])?, event))
}

#[cfg(test)]
mod tests;

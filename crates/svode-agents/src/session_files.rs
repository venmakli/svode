//! References actually present in the authoritative projection of a session.
//! The selector names an observation, not a filesystem read permission.
use markdown::mdast::Node;
use serde::{Deserialize, Serialize};

use crate::activity::{ActivityItem, DetailBlock, DetailOutcome, ItemKind, MessageSegment};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextReference {
    Link,
    Image,
    InlineCode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum FileSelector {
    UserLink {
        uri: String,
    },
    ToolLocation {
        path: String,
    },
    Media {
        segment_id: String,
        path: String,
    },
    Text {
        literal: String,
        syntax: TextReference,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ItemFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment: Option<String>,
    pub item_id: String,
    pub selector: FileSelector,
}

fn text_matches(text: &str, literal: &str, syntax: TextReference) -> bool {
    if literal.is_empty() || literal.len() > 16 * 1024 {
        return false;
    }
    let Ok(tree) = markdown::to_mdast(text, &markdown::ParseOptions::default()) else {
        return false;
    };
    let mut stack = vec![&tree];
    let mut definitions = std::collections::HashMap::new();
    let mut used = Vec::new();
    while let Some(node) = stack.pop() {
        match node {
            Node::Link(link) if syntax == TextReference::Link && link.url == literal => {
                return true;
            }
            Node::Image(image) if syntax == TextReference::Image && image.url == literal => {
                return true;
            }
            Node::InlineCode(code)
                if syntax == TextReference::InlineCode && code.value == literal =>
            {
                return true;
            }
            Node::Definition(def) => {
                definitions.insert(def.identifier.as_str(), def.url.as_str());
            }
            Node::LinkReference(link) if syntax == TextReference::Link => {
                used.push(link.identifier.as_str())
            }
            Node::ImageReference(image) if syntax == TextReference::Image => {
                used.push(image.identifier.as_str())
            }
            _ => {}
        }
        if let Some(children) = node.children() {
            stack.extend(children.iter());
        }
    }
    if used
        .into_iter()
        .any(|id| definitions.get(id).copied() == Some(literal))
    {
        return true;
    }
    // The runtime already owns the MEDIA: grammar, including quoted paths
    // and code-block exclusion. Client rendering encodes its destination.
    if syntax == TextReference::Image {
        let decoded = percent_encoding::percent_decode_str(literal)
            .decode_utf8()
            .ok();
        if let Some(path) = decoded.as_deref().and_then(crate::acp::media::expand_path) {
            return crate::acp::media::media_lines(text).1.contains(&path);
        }
    }
    false
}

fn displayed_text_matches(
    item: &ActivityItem,
    detail: &DetailOutcome,
    literal: &str,
    syntax: TextReference,
) -> bool {
    if let ItemKind::UserMessage { segments } = &item.kind
        && segments.iter().any(|segment| matches!(segment, MessageSegment::Text { text } if text_matches(text, literal, syntax)))
    {
        return true;
    }
    // The compact summary is actually rendered until detail is loaded.
    // Detail covers the full text and explicit excerpts, without interpreting
    // diff contents as Markdown links.
    if text_matches(&item.summary, literal, syntax) {
        return true;
    }
    if let DetailOutcome::Available { blocks } = detail {
        return blocks.iter().any(|block| match block {
            DetailBlock::Text { text } => text_matches(text, literal, syntax),
            DetailBlock::Excerpt { head, tail, .. } => {
                text_matches(head, literal, syntax) || text_matches(tail, literal, syntax)
            }
            _ => false,
        });
    }
    false
}

pub(crate) fn observed_file(
    item: &ActivityItem,
    detail: &DetailOutcome,
    selector: &FileSelector,
) -> Option<String> {
    let value = match selector {
        FileSelector::UserLink { uri } => {
            let ItemKind::UserMessage { segments } = &item.kind else {
                return None;
            };
            if !segments.iter().any(|segment| match segment {
                MessageSegment::Link { uri: actual, .. } => actual == uri,
                MessageSegment::Image {
                    uri: Some(actual), ..
                } => actual == uri,
                _ => false,
            }) && !displayed_text_matches(item, detail, uri, TextReference::Link)
            {
                return None;
            }
            uri
        }
        FileSelector::ToolLocation { path } => {
            let ItemKind::ToolCall { locations, .. } = &item.kind else {
                return None;
            };
            &locations
                .iter()
                .find(|location| &location.path == path)?
                .path
        }
        FileSelector::Media { segment_id, path } => {
            let media = match &item.kind {
                ItemKind::AgentMessage { media }
                | ItemKind::Directed { media, .. }
                | ItemKind::ToolCall { media, .. } => media,
                _ => return None,
            };
            media
                .iter()
                .find(|segment| &segment.id == segment_id && segment.path.as_ref() == Some(path))?
                .path
                .as_ref()?
        }
        FileSelector::Text { literal, syntax } => {
            if !displayed_text_matches(item, detail, literal, *syntax) {
                return None;
            }
            literal
        }
    };
    (!value.is_empty() && value.len() <= 16 * 1024 && !value.contains('\0')).then(|| value.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_actual_markdown_and_media_observations_match() {
        let text = "[Report](../folder/Doc.pdf#page=2) and `~/photo.png:42`\n![plot](./plot.png)\nMEDIA:\"/tmp/two words.wav\"\n```\n[hidden](/tmp/hidden.pdf)\nMEDIA:/tmp/hidden.png\n```";
        assert!(text_matches(
            text,
            "../folder/Doc.pdf#page=2",
            TextReference::Link
        ));
        assert!(text_matches(
            text,
            "~/photo.png:42",
            TextReference::InlineCode
        ));
        assert!(text_matches(text, "./plot.png", TextReference::Image));
        assert!(text_matches(
            text,
            "/tmp/two%20words.wav",
            TextReference::Image
        ));
        assert!(!text_matches(text, "/tmp/hidden.pdf", TextReference::Link));
        assert!(!text_matches(text, "/tmp/hidden.png", TextReference::Image));
        assert!(!text_matches(
            text,
            "../folder/Doc.pdf",
            TextReference::Link
        ));
        assert!(!text_matches(text, "./plot.png", TextReference::Link));
    }
}

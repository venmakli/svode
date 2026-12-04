//! Persisted Page frontmatter model, parser/serializer and field rules.

use std::path::Path;

use indexmap::IndexMap;

use serde::{
    Deserialize,
    ser::{Serialize, SerializeStruct, Serializer},
};

use super::source::{
    ColorName, Cover, PageSource, PageSourceError, PageSourceMeta, ParsedMarkdown, parse_markdown,
    read_page_source, resolve_page_target,
};

#[derive(Debug, thiserror::Error)]
pub enum FrontmatterError {
    #[error("{0}")]
    Parse(String),
    #[error("invalid entry field: {0}")]
    InvalidField(String),
}

/// User-defined frontmatter fields in the order of the source file.
pub type FrontmatterFields = IndexMap<String, serde_norway::Value>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FrontmatterKeys {
    pub title: bool,
    pub icon: bool,
    pub description: bool,
    pub cover: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PageMeta {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<Cover>,
    pub created: String,
    pub updated: String,
    /// User-defined custom fields from frontmatter YAML.
    #[serde(flatten)]
    pub extra: FrontmatterFields,
    #[serde(skip)]
    pub frontmatter_keys: FrontmatterKeys,
}

impl PageMeta {
    pub fn from_source_meta(source: PageSourceMeta) -> Self {
        Self::from_frontmatter(
            source.title,
            source.icon,
            source.description,
            source.cover,
            source.extra,
            FrontmatterKeys {
                title: source.title_present,
                icon: source.icon_present,
                description: source.description_present,
                cover: source.cover_present,
            },
        )
    }

    /// Frontmatter model of a read source, including its runtime dates.
    pub fn from_page_source(source: &PageSource) -> Self {
        let mut meta = Self::from_source_meta(source.meta.clone());
        meta.created = source.created.clone();
        meta.updated = source.updated.clone();
        meta
    }

    pub fn new_persisted(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            icon: None,
            description: None,
            cover: None,
            created: String::new(),
            updated: String::new(),
            extra: FrontmatterFields::new(),
            frontmatter_keys: FrontmatterKeys {
                title: true,
                ..FrontmatterKeys::default()
            },
        }
    }

    pub fn synthesized(
        title: impl Into<String>,
        created: impl Into<String>,
        updated: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            icon: None,
            description: None,
            cover: None,
            created: created.into(),
            updated: updated.into(),
            extra: FrontmatterFields::new(),
            frontmatter_keys: FrontmatterKeys::default(),
        }
    }

    pub fn from_frontmatter(
        title: String,
        icon: Option<String>,
        description: Option<String>,
        cover: Option<Cover>,
        extra: FrontmatterFields,
        frontmatter_keys: FrontmatterKeys,
    ) -> Self {
        Self {
            title,
            icon,
            description,
            cover,
            created: String::new(),
            updated: String::new(),
            extra,
            frontmatter_keys,
        }
    }

    pub fn mark_title_present(&mut self) {
        self.frontmatter_keys.title = true;
    }

    pub fn mark_icon_present(&mut self) {
        self.frontmatter_keys.icon = true;
    }

    pub fn mark_description_present(&mut self) {
        self.frontmatter_keys.description = true;
    }

    pub fn mark_cover_present(&mut self) {
        self.frontmatter_keys.cover = true;
    }
}

impl Serialize for PageMeta {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("PageMeta", 7)?;
        state.serialize_field("title", &self.title)?;
        state.serialize_field("icon", &self.icon)?;
        state.serialize_field("description", &self.description)?;
        state.serialize_field("cover", &self.cover)?;
        state.serialize_field("created", &self.created)?;
        state.serialize_field("updated", &self.updated)?;
        state.serialize_field("extra", &self.extra)?;
        state.end()
    }
}

/// Reads the persisted frontmatter model of an existing Markdown source.
pub fn read_page_meta(space: &Path, path: &str) -> Result<PageMeta, PageSourceError> {
    let target = resolve_page_target(space, path)?;
    let source = read_page_source(target)?;
    Ok(PageMeta::from_page_source(&source))
}

/// Generate a title from a filename stem: "my-notes" → "My notes".
pub fn title_from_stem(stem: &str) -> String {
    let s = stem.replace('-', " ").replace('_', " ");
    let mut chars = s.chars();
    match chars.next() {
        None => "Untitled".to_string(),
        Some(c) => c.to_uppercase().to_string() + chars.as_str(),
    }
}

const FRONTMATTER_DELIMITER: &str = "---";

// A transient parse result that callers destructure at once.
#[allow(clippy::large_enum_variant)]
pub enum ParseStatus {
    Missing { body: String },
    Valid { meta: PageMeta, body: String },
    Malformed { message: String, body: String },
}

struct FrontmatterParts {
    yaml_start: usize,
    closing_start: usize,
    body_start: usize,
}

/// Parse a markdown file's content into (frontmatter, body).
/// Returns `Ok(Some((meta, body)))` on success, `Ok(None)` if no frontmatter found,
/// or `Err` if frontmatter is present but malformed.
pub fn try_parse(content: &str) -> Result<Option<(PageMeta, String)>, FrontmatterError> {
    match parse_status(content) {
        ParseStatus::Missing { .. } => Ok(None),
        ParseStatus::Valid { meta, body } => Ok(Some((meta, body))),
        ParseStatus::Malformed { message, .. } => Err(FrontmatterError::Parse(message)),
    }
}

pub fn parse(content: &str) -> Result<(PageMeta, String), FrontmatterError> {
    match parse_status(content) {
        ParseStatus::Valid { meta, body } => Ok((meta, body)),
        ParseStatus::Missing { .. } => Err(FrontmatterError::Parse(
            "file does not start with frontmatter delimiter '---'".into(),
        )),
        ParseStatus::Malformed { message, .. } => Err(FrontmatterError::Parse(message)),
    }
}

pub fn parse_status(content: &str) -> ParseStatus {
    match parse_markdown(content, "") {
        ParsedMarkdown::Missing(body) => ParseStatus::Missing { body },
        ParsedMarkdown::Valid(meta, body) => ParseStatus::Valid {
            meta: PageMeta::from_source_meta(meta),
            body,
        },
        ParsedMarkdown::Malformed(message, body) => ParseStatus::Malformed { message, body },
    }
}

/// A cover path is relative to the selected Space, not to the Markdown
/// file. When its owner tree moves, only targets in that tree follow it.
/// This is part of the existing structural transaction over moved sources.
pub(crate) fn rebase_cover_in_moved_tree(
    content: &str,
    space: &Path,
    old_root: &Path,
    new_root: &Path,
) -> Result<String, FrontmatterError> {
    use crate::git::path::{RootMode, normalize_repo_relative, path_to_repo_path};
    use serde_norway::Value;
    let Ok((meta, _)) = parse(content) else {
        // A Markdown document without valid Page metadata has no cover.
        return Ok(content.to_owned());
    };
    let Some(Cover::Image { path, .. }) = meta.cover.as_ref() else {
        return Ok(content.to_owned());
    };
    let Ok(relative) = normalize_repo_relative(path, RootMode::Reject) else {
        // External and inherited legacy covers remain as authored.
        return Ok(content.to_owned());
    };
    let target = space.join(relative);
    let Ok(tail) = target.strip_prefix(old_root) else {
        return Ok(content.to_owned());
    };
    let moved = new_root.join(tail);
    let Ok(moved) = moved.strip_prefix(space) else {
        return Ok(content.to_owned());
    };
    let Ok(moved) = path_to_repo_path(moved, RootMode::Reject) else {
        return Ok(content.to_owned());
    };
    if moved == *path {
        return Ok(content.to_owned());
    }
    // Only this typed path changes. Keep every other raw YAML value (even
    // explicit nulls and unknown cover-map keys) and the exact Markdown body.
    let parts = split_frontmatter(content)?;
    let mut yaml: serde_norway::Mapping =
        serde_norway::from_str(&content[parts.yaml_start..parts.closing_start])
            .map_err(|error| FrontmatterError::Parse(error.to_string()))?;
    let Some(Value::Mapping(cover)) = yaml.get_mut(&Value::String("cover".into())) else {
        return Err(FrontmatterError::Parse(
            "invalid image cover mapping".into(),
        ));
    };
    cover.insert(Value::String("path".into()), Value::String(moved));
    let mut yaml = serde_norway::to_string(&yaml)
        .map_err(|error| FrontmatterError::Parse(error.to_string()))?;
    if content[..parts.yaml_start].ends_with("\r\n") {
        yaml = yaml.replace('\n', "\r\n");
    }
    Ok(format!(
        "{}{yaml}{}",
        &content[..parts.yaml_start],
        &content[parts.closing_start..]
    ))
}

pub fn replace_body_preserving_frontmatter(
    content: &str,
    body: &str,
) -> Result<String, FrontmatterError> {
    let parts = split_frontmatter(content)?;
    let prefix = &content[..parts.body_start];
    let separator =
        if parts.body_start == content.len() && !prefix.ends_with('\n') && !body.is_empty() {
            "\n"
        } else {
            ""
        };
    Ok(format!("{prefix}{separator}{body}"))
}

/// Byte offset where the body of a Markdown file starts: after its
/// frontmatter block, or 0 without one.
pub(crate) fn body_start(content: &str) -> usize {
    split_frontmatter(content).map_or(0, |parts| parts.body_start)
}

fn split_frontmatter(content: &str) -> Result<FrontmatterParts, FrontmatterError> {
    let leading_len = content.len() - content.trim_start().len();
    let trimmed = &content[leading_len..];
    if !trimmed.starts_with(FRONTMATTER_DELIMITER) {
        return Err(FrontmatterError::Parse(
            "file does not start with frontmatter delimiter '---'".into(),
        ));
    }

    let after_first = &trimmed[FRONTMATTER_DELIMITER.len()..];
    let skip = if after_first.starts_with("\r\n") {
        2
    } else if after_first.starts_with('\n') {
        1
    } else {
        0
    };
    let after_first = &after_first[skip..];
    let yaml_start = leading_len + FRONTMATTER_DELIMITER.len() + skip;

    let end_pos = after_first
        .find(&format!("\n{FRONTMATTER_DELIMITER}"))
        .ok_or_else(|| {
            FrontmatterError::Parse("missing closing frontmatter delimiter '---'".into())
        })?;

    let closing_start = yaml_start + end_pos + 1;
    let closing_end = closing_start + FRONTMATTER_DELIMITER.len();
    let body_start = if content[closing_end..].starts_with("\r\n") {
        closing_end + 2
    } else if content[closing_end..].starts_with('\n') {
        closing_end + 1
    } else {
        closing_end
    };

    Ok(FrontmatterParts {
        yaml_start,
        closing_start,
        body_start,
    })
}

/// Serialize frontmatter + body into a full markdown string.
pub fn serialize(meta: &PageMeta, body: &str) -> String {
    let yaml = serialize_yaml(meta);
    // serde_norway adds a trailing newline, so we don't need an extra one
    format!("---\n{yaml}---\n{body}")
}

fn serialize_yaml(meta: &PageMeta) -> String {
    let mut mapping = serde_norway::Mapping::new();
    if meta.frontmatter_keys.title {
        mapping.insert(
            serde_norway::Value::String("title".into()),
            serde_norway::Value::String(meta.title.clone()),
        );
    }
    if meta.frontmatter_keys.icon {
        if let Some(icon) = meta.icon.clone() {
            mapping.insert(
                serde_norway::Value::String("icon".into()),
                serde_norway::Value::String(icon),
            );
        }
    }
    if meta.frontmatter_keys.description {
        if let Some(description) = meta.description.clone() {
            mapping.insert(
                serde_norway::Value::String("description".into()),
                serde_norway::Value::String(description),
            );
        }
    }
    if meta.frontmatter_keys.cover {
        if let Some(cover) = meta.cover.as_ref() {
            if let Ok(value) = serde_norway::to_value(cover) {
                mapping.insert(serde_norway::Value::String("cover".into()), value);
            }
        }
    }
    for (key, value) in &meta.extra {
        mapping.insert(serde_norway::Value::String(key.clone()), value.clone());
    }
    if mapping.is_empty() {
        String::new()
    } else {
        serde_norway::to_string(&mapping).unwrap_or_default()
    }
}

/// Orders the next field set against the fields of the source file: a key
/// the file already has keeps its position, new keys follow in `columns`
/// order and then by name.
pub fn order_fields(
    previous: &FrontmatterFields,
    mut next: FrontmatterFields,
    columns: &[String],
) -> FrontmatterFields {
    let mut ordered = FrontmatterFields::with_capacity(next.len());
    for key in previous.keys() {
        if let Some(value) = next.swap_remove(key) {
            ordered.insert(key.clone(), value);
        }
    }
    let rank = |key: &str| {
        columns
            .iter()
            .position(|column| column == key)
            .unwrap_or(columns.len())
    };
    next.sort_by(|a, _, b, _| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    ordered.extend(next);
    ordered
}

fn invalid_item_field(message: impl Into<String>) -> FrontmatterError {
    FrontmatterError::InvalidField(message.into())
}

fn expect_string(value: serde_json::Value, field: &str) -> Result<String, FrontmatterError> {
    match value {
        serde_json::Value::String(s) => Ok(s),
        _ => Err(invalid_item_field(format!("{field} must be a string"))),
    }
}

fn cover_from_json(value: serde_json::Value) -> Result<Cover, FrontmatterError> {
    let serde_json::Value::Object(mut object) = value else {
        return Err(invalid_item_field("cover must be an object or null"));
    };

    let cover_type = object
        .remove("type")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .ok_or_else(|| invalid_item_field("cover.type must be 'color' or 'image'"))?;

    match cover_type.as_str() {
        "color" => {
            let value = object
                .remove("value")
                .and_then(|v| v.as_str().map(ToOwned::to_owned))
                .ok_or_else(|| invalid_item_field("cover.value must be a color name"))?;
            let value = ColorName::from_name(&value).ok_or_else(|| {
                invalid_item_field(
                    "cover.value must be one of neutral, gray, red, orange, yellow, green, blue, purple, pink, brown",
                )
            })?;
            Ok(Cover::Color { value })
        }
        "image" => {
            let path = object
                .remove("path")
                .and_then(|v| v.as_str().map(ToOwned::to_owned))
                .ok_or_else(|| invalid_item_field("cover.path must be a string"))?;
            let position = match object.remove("position") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::Number(n)) => {
                    let pos = n
                        .as_u64()
                        .ok_or_else(|| invalid_item_field("cover.position must be 0..=100"))?;
                    if pos > 100 {
                        return Err(invalid_item_field("cover.position must be 0..=100"));
                    }
                    Some(pos as u8)
                }
                Some(_) => return Err(invalid_item_field("cover.position must be 0..=100")),
            };
            Ok(Cover::Image { path, position })
        }
        _ => Err(invalid_item_field(
            "cover.type must be either 'color' or 'image'",
        )),
    }
}

/// Applies one system or custom frontmatter field value to the model.
pub fn apply_item_field_update(
    meta: &mut PageMeta,
    field: &str,
    value: serde_json::Value,
) -> Result<(), FrontmatterError> {
    match field {
        "created" | "updated" => Err(invalid_item_field(format!("{field} is read-only"))),
        "title" => {
            meta.title = expect_string(value, "title")?;
            meta.mark_title_present();
            Ok(())
        }
        "icon" => {
            meta.icon = match value {
                serde_json::Value::Null => None,
                v => Some(expect_string(v, "icon")?),
            };
            if meta.icon.is_some() {
                meta.mark_icon_present();
            }
            Ok(())
        }
        "description" => {
            meta.description = match value {
                serde_json::Value::Null => None,
                serde_json::Value::String(s) => {
                    if s.chars().count() > 500 {
                        return Err(invalid_item_field(
                            "description must be at most 500 characters",
                        ));
                    }
                    if s.is_empty() { None } else { Some(s) }
                }
                _ => return Err(invalid_item_field("description must be a string or null")),
            };
            if meta.description.is_some() {
                meta.mark_description_present();
            }
            Ok(())
        }
        "cover" => {
            meta.cover = match value {
                serde_json::Value::Null => None,
                v => Some(cover_from_json(v)?),
            };
            if meta.cover.is_some() {
                meta.mark_cover_present();
            }
            Ok(())
        }
        custom => {
            if value.is_null() {
                meta.extra.shift_remove(custom);
            } else {
                let yaml_value = serde_norway::to_value(value)
                    .map_err(|e| invalid_item_field(format!("{custom}: {e}")))?;
                meta.extra.insert(custom.to_string(), yaml_value);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut meta = PageMeta::new_persisted("Hello World");
        meta.description = Some("A short summary".into());
        meta.mark_description_present();
        meta.cover = Some(super::Cover::Color {
            value: super::ColorName::Blue,
        });
        meta.mark_cover_present();
        let body = "Some content here.\n";
        let raw = serialize(&meta, body);
        let (parsed_meta, parsed_body) = parse(&raw).unwrap();
        assert_eq!(parsed_meta.title, meta.title);
        assert_eq!(parsed_meta.description, meta.description);
        assert_eq!(parsed_meta.cover, meta.cover);
        assert_eq!(parsed_body, body);
        assert!(!raw.contains("\nid:"));
        assert!(!raw.contains("\ncreated:"));
        assert!(!raw.contains("\nupdated:"));
    }

    #[test]
    fn image_cover_roundtrip() {
        let raw = r#"---
title: With Cover
cover:
  type: image
  path: .assets/a1b2c3d4-cover.jpg
  position: 50
---
Body
"#;

        let (parsed_meta, parsed_body) = parse(raw).unwrap();
        assert_eq!(
            parsed_meta.cover,
            Some(super::Cover::Image {
                path: ".assets/a1b2c3d4-cover.jpg".into(),
                position: Some(50),
            })
        );
        assert_eq!(parsed_body, "Body\n");
    }

    #[test]
    fn extra_fields_stay_flat_in_frontmatter() {
        let mut meta = PageMeta::new_persisted("With Extra");
        meta.extra.insert(
            "Статус".into(),
            serde_norway::Value::String("В работе".into()),
        );

        let raw = serialize(&meta, "Body\n");
        let (parsed_meta, _) = parse(&raw).unwrap();

        assert!(!raw.contains("\nextra:"));
        assert_eq!(parsed_meta.extra.get("Статус"), meta.extra.get("Статус"));
    }

    #[test]
    fn page_meta_json_serialization_nests_extra_fields() {
        let mut meta = PageMeta::new_persisted("With Extra");
        meta.created = "2026-03-17T00:00:00Z".into();
        meta.updated = "2026-03-17T00:00:00Z".into();
        meta.extra.insert(
            "Статус".into(),
            serde_norway::Value::String("В работе".into()),
        );

        let json = serde_json::to_value(&meta).unwrap();

        assert_eq!(json["extra"]["Статус"], "В работе");
        assert!(json.get("Статус").is_none());
        assert!(json.get("id").is_none());
        assert_eq!(json["created"], "2026-03-17T00:00:00Z");
        assert_eq!(json["updated"], "2026-03-17T00:00:00Z");
    }

    #[test]
    fn title_only_frontmatter_is_valid() {
        let raw = "---\ntitle: Only Title\n---\nBody\n";
        let (meta, body) = parse(raw).unwrap();

        assert_eq!(meta.title, "Only Title");
        assert_eq!(body, "Body\n");
        assert!(meta.extra.is_empty());
    }

    #[test]
    fn legacy_system_keys_are_custom_extra_fields() {
        let raw = r#"---
title: Imported
id: old-id
created: 2026-01-01T00:00:00Z
updated: 2026-01-02T00:00:00Z
---
Body
"#;

        let (meta, _) = parse(raw).unwrap();

        assert_eq!(meta.title, "Imported");
        assert_eq!(
            meta.extra.get("id").and_then(serde_norway::Value::as_str),
            Some("old-id")
        );
        assert_eq!(
            meta.extra
                .get("created")
                .and_then(serde_norway::Value::as_str),
            Some("2026-01-01T00:00:00Z")
        );
        assert_eq!(
            meta.extra
                .get("updated")
                .and_then(serde_norway::Value::as_str),
            Some("2026-01-02T00:00:00Z")
        );

        let serialized = serialize(&meta, "Body\n");
        assert!(serialized.contains("\nid: old-id\n"));
        let (reserialized, _) = parse(&serialized).unwrap();
        assert_eq!(
            reserialized
                .extra
                .get("created")
                .and_then(serde_norway::Value::as_str),
            Some("2026-01-01T00:00:00Z")
        );
        assert_eq!(
            reserialized
                .extra
                .get("updated")
                .and_then(serde_norway::Value::as_str),
            Some("2026-01-02T00:00:00Z")
        );
    }

    #[test]
    fn reads_yaml_values_with_unchanged_semantics() {
        use serde_norway::Value;
        use serde_norway::value::{Tag, TaggedValue};

        let raw = r#"---
title: Values
yes_word: yes
no_word: no
on_word: on
off_word: off
y_word: y
n_word: n
date: 2026-04-20
datetime: 2026-04-20T10:00:00Z
quoted_number: '42'
quoted_float: "1.5"
number: 42
negative: -7
float: 1.5
flag: true
tilde: ~
null_word: null
empty:
unicode: Привет, 世界 ✓
multiline: |
  first line
  second line
folded: >
  folded
  text
list: [a, 1, null]
nested:
  1: one
  key: value
anchored: &shared reused
aliased: *shared
tagged: !custom value
---
Body
"#;
        let (meta, _) = parse(raw).unwrap();
        let string = |value: &str| Value::String(value.into());
        let mut nested = serde_norway::Mapping::new();
        nested.insert(Value::Number(1.into()), string("one"));
        nested.insert(string("key"), string("value"));
        let expected = [
            ("yes_word", string("yes")),
            ("no_word", string("no")),
            ("on_word", string("on")),
            ("off_word", string("off")),
            ("y_word", string("y")),
            ("n_word", string("n")),
            ("date", string("2026-04-20")),
            ("datetime", string("2026-04-20T10:00:00Z")),
            ("quoted_number", string("42")),
            ("quoted_float", string("1.5")),
            ("number", Value::Number(42.into())),
            ("negative", Value::Number((-7).into())),
            ("float", Value::Number(1.5.into())),
            ("flag", Value::Bool(true)),
            ("tilde", Value::Null),
            ("null_word", Value::Null),
            ("empty", Value::Null),
            ("unicode", string("Привет, 世界 ✓")),
            ("multiline", string("first line\nsecond line\n")),
            ("folded", string("folded text\n")),
            (
                "list",
                Value::Sequence(vec![string("a"), Value::Number(1.into()), Value::Null]),
            ),
            ("nested", Value::Mapping(nested)),
            ("anchored", string("reused")),
            ("aliased", string("reused")),
            (
                "tagged",
                Value::Tagged(Box::new(TaggedValue {
                    tag: Tag::new("custom"),
                    value: string("value"),
                })),
            ),
        ];

        assert_eq!(meta.extra.len(), expected.len());
        for (key, value) in expected {
            assert_eq!(meta.extra.get(key), Some(&value), "{key}");
        }
        assert!(matches!(
            parse_status("---\ntitle: One\ntitle: Two\n---\nBody\n"),
            ParseStatus::Malformed { .. }
        ));
        assert!(matches!(
            parse_status("---\ntitle: One\nnested:\n  key: a\n  key: b\n---\nBody\n"),
            ParseStatus::Malformed { .. }
        ));
    }

    #[test]
    fn written_frontmatter_reads_back_into_the_same_values() {
        let source = r#"---
title: 'yes'
description: '2026-04-20'
yes_word: 'yes'
off_word: 'off'
date: '2026-04-20'
datetime: '2026-04-20T10:00:00Z'
quoted_number: '42'
quoted_null: 'null'
unicode: Привет, 世界 ✓
multiline: "first line\nsecond line\n"
empty: null
list: ['no', 42, 'on', null]
nested:
  'true': 'y'
  inner: [a, '1.5']
---
Body
"#;
        let (meta, body) = parse(source).unwrap();
        let written = serialize(&meta, &body);
        let (reread, reread_body) = parse(&written).unwrap();

        assert_eq!(reread.title, "yes");
        assert_eq!(reread.description.as_deref(), Some("2026-04-20"));
        assert_eq!(reread.extra, meta.extra);
        assert_eq!(reread_body, body);
    }

    #[test]
    fn malformed_frontmatter_status_preserves_raw_content_as_body() {
        let raw = "---\ntitle: [broken\n---\nBody\n";

        match parse_status(raw) {
            ParseStatus::Malformed { body, .. } => assert_eq!(body, raw),
            _ => panic!("expected malformed status"),
        }
    }

    #[test]
    fn body_boundary_roundtrips_lf_crlf_and_eof() {
        let bodies = [
            "",
            "## Контекст\n",
            "Paragraph\n",
            "- Item\n",
            "```rust\nlet x = 1;\n```\n",
        ];
        for eol in ["\n", "\r\n"] {
            let metadata =
                format!("---{eol}title: 'Note'{eol}# Keep comment{eol}custom: [a, b]{eol}---");
            for closing_eol in ["", eol] {
                let prefix = format!("{metadata}{closing_eol}");
                assert_eq!(parse(&prefix).unwrap().1, "");
                for body in bodies {
                    let separator = if closing_eol.is_empty() && !body.is_empty() {
                        "\n"
                    } else {
                        ""
                    };
                    let expected = format!("{prefix}{separator}{body}");
                    let mut raw = prefix.clone();
                    for _ in 0..2 {
                        raw = replace_body_preserving_frontmatter(&raw, body).unwrap();
                        assert_eq!(raw, expected);
                        assert_eq!(parse(&raw).unwrap().1, body);
                    }
                }
            }
            let raw = format!("{metadata}{eol}{eol}## Old{eol}");
            assert_eq!(parse(&raw).unwrap().1, format!("{eol}## Old{eol}"));
            assert_eq!(
                replace_body_preserving_frontmatter(&raw, "").unwrap(),
                format!("{metadata}{eol}")
            );
        }
    }

    #[test]
    fn replace_body_preserves_original_frontmatter_bytes() {
        let raw = "---\nid: old-id\ntitle: Old\n---\nOld body";
        let replaced = replace_body_preserving_frontmatter(raw, "New body").unwrap();

        assert_eq!(replaced, "---\nid: old-id\ntitle: Old\n---\nNew body");
    }
}

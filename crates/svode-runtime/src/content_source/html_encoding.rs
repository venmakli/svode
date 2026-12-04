//! The shared encoding of HTML source text (viewport delivery is separate).
use super::document::{DocumentSourceError, map_io_error};
use std::{fs::File, io::Read, path::Path};
pub const HTML_DOCUMENT_LIMIT: u64 = 16 * 1024 * 1024;
pub const CHARSET_PRESCAN_BYTES: usize = 1024;
pub const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
/// The encoding of an HTML file as its entry is served (Stage 11 `06` H2):
/// a BOM, else the charset a `<meta>` of the first kilobyte declares, else
/// UTF-8.
pub enum EntryEncoding {
    Utf16 { little_endian: bool },
    Utf8Bom,
    Declared(String),
}

impl EntryEncoding {
    pub fn of(bytes: &[u8]) -> Self {
        match bytes {
            [0xFF, 0xFE, ..] => Self::Utf16 {
                little_endian: true,
            },
            [0xFE, 0xFF, ..] => Self::Utf16 {
                little_endian: false,
            },
            _ if bytes.starts_with(UTF8_BOM) => Self::Utf8Bom,
            _ => Self::Declared(declared_charset(bytes).unwrap_or_else(|| "utf-8".to_string())),
        }
    }

    /// The label of the encoding, as the Encoding Standard names it.
    fn label(self) -> String {
        match self {
            Self::Utf16 {
                little_endian: true,
            } => "utf-16le".to_string(),
            Self::Utf16 {
                little_endian: false,
            } => "utf-16be".to_string(),
            Self::Utf8Bom => "utf-8".to_string(),
            Self::Declared(charset) => charset,
        }
    }
}

/// The encoding of the HTML file at `path`, by its first kilobyte, for the
/// text of «Исходник»: the one its page is served with.
pub fn html_source_encoding(path: &Path) -> Result<String, DocumentSourceError> {
    let mut prefix = Vec::with_capacity(CHARSET_PRESCAN_BYTES);
    File::open(path)
        .and_then(|file| {
            file.take(CHARSET_PRESCAN_BYTES as u64)
                .read_to_end(&mut prefix)
        })
        .map_err(map_io_error)?;
    Ok(EntryEncoding::of(&prefix).label())
}

fn find_ignore_case(content: &[u8], needle: &[u8]) -> Option<usize> {
    content
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

/// The charset a `<meta>` in the first kilobyte declares, as browsers
/// prescan it; a UTF-16 label there means UTF-8.
fn declared_charset(content: &[u8]) -> Option<String> {
    let mut rest = &content[..content.len().min(CHARSET_PRESCAN_BYTES)];
    while let Some(start) = find_ignore_case(rest, b"<meta") {
        let tag_start = &rest[start + "<meta".len()..];
        let tag = &tag_start[..tag_start
            .iter()
            .position(|byte| *byte == b'>')
            .unwrap_or(tag_start.len())];
        if let Some(label) = charset_in_tag(tag) {
            return Some(if label.starts_with("utf-16") {
                "utf-8".to_string()
            } else {
                label
            });
        }
        rest = tag_start;
    }
    None
}

fn charset_in_tag(tag: &[u8]) -> Option<String> {
    let mut rest = tag;
    while let Some(start) = find_ignore_case(rest, b"charset") {
        rest = &rest[start + "charset".len()..];
        let mut index = 0;
        while rest.get(index).is_some_and(u8::is_ascii_whitespace) {
            index += 1;
        }
        if rest.get(index) != Some(&b'=') {
            continue;
        }
        index += 1;
        while rest
            .get(index)
            .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\''))
        {
            index += 1;
        }
        let label: String = rest[index..]
            .iter()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            })
            .map(|byte| byte.to_ascii_lowercase() as char)
            .collect();
        if !label.is_empty() {
            return Some(label);
        }
    }
    None
}

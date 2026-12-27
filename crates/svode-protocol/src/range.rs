//! One bounded playback response window. The HTTP adapter and the host byte
//! stream use the same limits; byte offsets do not change R2 frame credit.
pub const FULL_RESPONSE_LIMIT: u64 = 64 * 1024 * 1024;
pub const RANGE_RESPONSE_LIMIT: u64 = 8 * 1024 * 1024;

use crate::RuntimeError;
use serde_json::json;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadWindow {
    pub offset: u64,
    pub length: u64,
    pub total: u64,
    pub partial: bool,
    pub playback: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeFailure {
    Unsatisfiable(u64),
    FullResponseTooLarge(u64),
}

impl RangeFailure {
    pub fn runtime_error(self) -> RuntimeError {
        let (reason, total) = match self {
            Self::Unsatisfiable(total) => ("range_not_satisfiable", total),
            Self::FullResponseTooLarge(total) => ("full_response_too_large", total),
        };
        RuntimeError::operation(
            "content_source",
            json!({
                "kind": "unusable_range", "reason": reason, "sizeBytes": total,
                "message": "The requested playback range is unavailable",
            }),
        )
    }
}

// Preserve the existing single-range semantics (including bounded open-ended
// and suffix ranges) without HTTP types in the source owner.
pub fn response_window(
    total: u64,
    head: bool,
    range: Option<&str>,
    playback: bool,
) -> Result<ReadWindow, RangeFailure> {
    if playback && let Some(range) = range {
        let (offset, end) = parse_single_range(range, total)?;
        return Ok(ReadWindow {
            offset,
            length: end - offset + 1,
            total,
            partial: true,
            playback: true,
        });
    }
    if playback && !head && total > FULL_RESPONSE_LIMIT {
        return Err(RangeFailure::FullResponseTooLarge(total));
    }
    Ok(ReadWindow {
        offset: 0,
        length: total,
        total,
        partial: false,
        playback,
    })
}

pub fn parse_single_range(value: &str, len: u64) -> Result<(u64, u64), RangeFailure> {
    let invalid = || RangeFailure::Unsatisfiable(len);
    if len == 0 {
        return Err(invalid());
    }
    let value = value
        .strip_prefix("bytes=")
        .filter(|value| !value.contains(','))
        .ok_or_else(invalid)?;
    let (start, end) = value.split_once('-').ok_or_else(invalid)?;
    let (start, requested_end) = if start.is_empty() {
        let suffix = end
            .parse::<u64>()
            .ok()
            .filter(|suffix| *suffix > 0)
            .ok_or_else(invalid)?;
        (len.saturating_sub(suffix.min(len)), len - 1)
    } else {
        let start = start.parse::<u64>().map_err(|_| invalid())?;
        if start >= len {
            return Err(invalid());
        }
        let end = if end.is_empty() {
            len - 1
        } else {
            end.parse::<u64>().map_err(|_| invalid())?.min(len - 1)
        };
        if end < start {
            return Err(invalid());
        }
        (start, end)
    };
    Ok((
        start,
        requested_end.min(start.saturating_add(RANGE_RESPONSE_LIMIT - 1)),
    ))
}

/// The host repeats the exact offset/length admission. A client must not
/// bypass the response limit by sending an arbitrary byte-channel query.
pub fn admit_range(total: u64, offset: u64, length: u64) -> Result<ReadWindow, RangeFailure> {
    if length == 0
        || length > RANGE_RESPONSE_LIMIT
        || offset.checked_add(length).is_none_or(|end| end > total)
    {
        return Err(RangeFailure::Unsatisfiable(total));
    }
    Ok(ReadWindow {
        offset,
        length,
        total,
        partial: true,
        playback: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn response_windows_keep_old_semantics_and_overflow_limits() {
        let total = FULL_RESPONSE_LIMIT + 91;
        assert_eq!(
            response_window(total, true, None, true).unwrap().length,
            total
        );
        assert_eq!(
            response_window(total, false, None, true),
            Err(RangeFailure::FullResponseTooLarge(total))
        );
        assert_eq!(
            response_window(total, false, Some("bytes=12-"), true)
                .unwrap()
                .length,
            RANGE_RESPONSE_LIMIT
        );
        assert_eq!(
            response_window(total, false, Some("bytes=-3"), true)
                .unwrap()
                .offset,
            total - 3
        );
        assert_eq!(
            response_window(total, false, Some("bytes=0-1,2-3"), true),
            Err(RangeFailure::Unsatisfiable(total))
        );
        assert!(admit_range(u64::MAX, u64::MAX - 1, 2).is_err());
        assert!(admit_range(total, total, 1).is_err());
        assert!(admit_range(total, 0, RANGE_RESPONSE_LIMIT + 1).is_err());
        assert_eq!(admit_range(total, total - 1, 1).unwrap().length, 1);
        assert_eq!(
            parse_single_range("bytes=0-", 0),
            Err(RangeFailure::Unsatisfiable(0))
        );
        assert_eq!(parse_single_range("bytes=-1", 1).unwrap(), (0, 0));
        // Existing ordinary source responses are not promoted to playback.
        assert!(
            !response_window(10, false, Some("bytes=1-2"), false)
                .unwrap()
                .partial
        );
    }
}

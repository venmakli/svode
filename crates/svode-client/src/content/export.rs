use svode_protocol::range::{FULL_RESPONSE_LIMIT, RANGE_RESPONSE_LIMIT, ReadWindow};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportExtent {
    pub length: u64,
    pub playback: bool,
}

/// All bytes, in order. Playback uses the same bounded windows the host
/// already admits, but a copy does not have the viewer's full-response cap.
pub fn export_windows(extent: ExportExtent) -> impl Iterator<Item = ReadWindow> {
    let mut offset = 0;
    let mut first = true;
    let partial = extent.playback && extent.length > FULL_RESPONSE_LIMIT;
    std::iter::from_fn(move || {
        if !first && offset == extent.length {
            return None;
        }
        first = false;
        let length = if partial {
            (extent.length - offset).min(RANGE_RESPONSE_LIMIT)
        } else {
            extent.length
        };
        let window = ReadWindow {
            offset,
            length,
            total: extent.length,
            partial,
            playback: extent.playback,
        };
        offset += length;
        Some(window)
    })
}

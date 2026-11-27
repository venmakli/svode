use std::sync::Arc;

use serde::Serialize;

/// Delivery to the caller of one runtime operation. The producer owns the
/// stream's snapshot, positions and lifetime. The transport carries them in
/// order and reports when the caller can no longer receive messages.
#[derive(Clone)]
pub struct Stream {
    deliver: Arc<dyn Fn(String) -> bool + Send + Sync>,
}

impl Stream {
    pub fn new(deliver: impl Fn(String) -> bool + Send + Sync + 'static) -> Self {
        Self {
            deliver: Arc::new(deliver),
        }
    }

    pub fn send(&self, item: impl Serialize) -> bool {
        serde_json::to_string(&item).is_ok_and(|json| (self.deliver)(json))
    }
}

use std::collections::HashMap;
use std::sync::Mutex;

use svode_runtime::mcp::context::ActiveProjectContext;

#[derive(Default)]
pub struct ActiveProjectState {
    inner: Mutex<ActiveProjectStateInner>,
}

#[derive(Default)]
struct ActiveProjectStateInner {
    contexts_by_window: HashMap<String, ActiveProjectContext>,
    last_focused_window: Option<String>,
    fallback_context: Option<ActiveProjectContext>,
}

impl ActiveProjectState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, context: ActiveProjectContext) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner.fallback_context = Some(context);
    }

    pub fn set_for_window(&self, window_label: impl Into<String>, context: ActiveProjectContext) {
        let window_label = window_label.into();
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner
            .contexts_by_window
            .insert(window_label.clone(), context.clone());
        inner.last_focused_window = Some(window_label);
        inner.fallback_context = Some(context);
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner.fallback_context = None;
        if let Some(window_label) = inner.last_focused_window.clone() {
            inner.contexts_by_window.remove(&window_label);
        }
    }

    pub fn clear_window(&self, window_label: &str) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner.contexts_by_window.remove(window_label);
        if inner.last_focused_window.as_deref() == Some(window_label) {
            inner.last_focused_window = None;
        }
        inner.fallback_context = inner.contexts_by_window.values().next().cloned();
    }

    pub fn focus_window(&self, window_label: impl Into<String>) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner.last_focused_window = Some(window_label.into());
    }

    pub fn remove_window(&self, window_label: &str) {
        self.clear_window(window_label);
    }

    pub fn get(&self) -> Option<ActiveProjectContext> {
        let inner = self.inner.lock().expect("active project mutex poisoned");
        if let Some(window_label) = inner.last_focused_window.as_deref() {
            return inner.contexts_by_window.get(window_label).cloned();
        }
        inner
            .contexts_by_window
            .values()
            .next()
            .cloned()
            .or_else(|| inner.fallback_context.clone())
    }
}

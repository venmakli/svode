use std::collections::HashMap;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::Weak;
use std::sync::{Arc, Mutex};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::runtime::remote::RemoteProject;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use svode_runtime::identity::ProjectAddress;

use svode_runtime::mcp::context::ActiveProjectContext;

#[derive(Clone, Default)]
pub struct ActiveProjectState {
    inner: Arc<Mutex<ActiveProjectStateInner>>,
}

struct ActiveProjectStateInner {
    contexts_by_window: HashMap<String, WindowContext>,
    last_focused_window: Option<String>,
    fallback_context: Option<ActiveProjectContext>,
    revision: u64,
}

impl Default for ActiveProjectStateInner {
    fn default() -> Self {
        Self {
            contexts_by_window: HashMap::new(),
            last_focused_window: None,
            fallback_context: None,
            revision: 1,
        }
    }
}

struct WindowContext {
    context: ActiveProjectContext,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    prepared: Option<PreparedContext>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct PreparedContext {
    project: ProjectAddress,
    route: Weak<RemoteProject>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) struct PreparedWindowContext {
    pub label: String,
    pub project: ProjectAddress,
    pub route: Weak<RemoteProject>,
    pub context: ActiveProjectContext,
}

impl ActiveProjectStateInner {
    fn advance(&mut self) {
        self.revision = self
            .revision
            .checked_add(1)
            .expect("active context revision exhausted");
    }

    fn selected(&self) -> Option<(&String, &WindowContext)> {
        match self.last_focused_window.as_ref() {
            Some(label) => self.contexts_by_window.get_key_value(label),
            None => self.contexts_by_window.iter().next(),
        }
    }

    fn set_window(&mut self, label: String, entry: WindowContext) {
        self.fallback_context = Some(entry.context.clone());
        self.contexts_by_window.insert(label.clone(), entry);
        self.last_focused_window = Some(label);
        self.advance();
    }

    fn remove_entry(&mut self, label: &str) {
        self.contexts_by_window.remove(label);
        self.fallback_context = self
            .contexts_by_window
            .values()
            .next()
            .map(|entry| entry.context.clone());
        self.advance();
    }
}

impl ActiveProjectState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, context: ActiveProjectContext) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner.fallback_context = Some(context);
        inner.advance();
    }

    pub fn set_for_window(&self, window_label: impl Into<String>, context: ActiveProjectContext) {
        self.inner
            .lock()
            .expect("active project mutex poisoned")
            .set_window(
                window_label.into(),
                WindowContext {
                    context,
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    prepared: None,
                },
            );
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner.fallback_context = None;
        if let Some(window_label) = inner.last_focused_window.clone() {
            inner.contexts_by_window.remove(&window_label);
        }
        inner.advance();
    }

    pub fn clear_window(&self, window_label: &str) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        if inner.last_focused_window.as_deref() == Some(window_label) {
            inner.last_focused_window = None;
        }
        inner.remove_entry(window_label);
    }

    pub fn focus_window(&self, window_label: impl Into<String>) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        inner.last_focused_window = Some(window_label.into());
        inner.advance();
    }

    pub fn remove_window(&self, window_label: &str) {
        self.clear_window(window_label);
    }

    pub fn get(&self) -> Option<ActiveProjectContext> {
        let inner = self.inner.lock().expect("active project mutex poisoned");
        inner
            .selected()
            .map(|(_, entry)| entry.context.clone())
            .or_else(|| {
                inner
                    .last_focused_window
                    .is_none()
                    .then(|| inner.fallback_context.clone())
                    .flatten()
            })
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn set_prepared_window(
        &self,
        label: &str,
        context: ActiveProjectContext,
        project: ProjectAddress,
        route: &Arc<RemoteProject>,
    ) {
        self.inner
            .lock()
            .expect("active project mutex poisoned")
            .set_window(
                label.to_owned(),
                WindowContext {
                    context,
                    prepared: Some(PreparedContext {
                        project,
                        route: Arc::downgrade(route),
                    }),
                },
            );
    }

    /// A focused window which is changing source, degraded or external
    /// must not silently fall back to a different local window.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn invalidate_window(&self, label: &str, native_focused: bool) {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        // An earlier local clear may have intentionally left the aggregate
        // in fallback mode. On source loss the *native* focused window is
        // unmapped, not an invitation to republish an unrelated fallback.
        // Never overwrite a newer explicit focus in this owner.
        if native_focused && inner.last_focused_window.is_none() {
            inner.last_focused_window = Some(label.to_owned());
        }
        inner.remove_entry(label);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn refresh_prepared_route(&self, label: &str, route: &Arc<RemoteProject>) -> bool {
        let mut inner = self.inner.lock().expect("active project mutex poisoned");
        if inner.selected().is_some_and(|(selected, entry)| {
            selected == label
                && entry
                    .prepared
                    .as_ref()
                    .is_some_and(|prepared| prepared.route.ptr_eq(&Arc::downgrade(route)))
        }) {
            inner.advance();
            true
        } else {
            false
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn prepared_selection(&self) -> (u64, Option<PreparedWindowContext>) {
        let inner = self.inner.lock().expect("active project mutex poisoned");
        let current = inner.selected().and_then(|(label, entry)| {
            let prepared = entry.prepared.as_ref()?;
            Some(PreparedWindowContext {
                label: label.clone(),
                project: prepared.project.clone(),
                route: prepared.route.clone(),
                context: entry.context.clone(),
            })
        });
        // The initial unselected state also has a non-zero wire revision.
        (inner.revision, current)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn prepared_revision(&self) -> u64 {
        self.inner
            .lock()
            .expect("active project mutex poisoned")
            .revision
    }
}

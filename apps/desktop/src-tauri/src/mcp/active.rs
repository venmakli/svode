#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::sync::Weak;
use std::sync::{Arc, Mutex};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::runtime::remote::RemoteProject;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use svode_protocol::ProjectAddress;

use svode_protocol::ActiveProjectContext;

#[derive(Clone, Default)]
pub struct ActiveProjectState {
    inner: Arc<Mutex<svode_client::active::ActiveContexts<Route>>>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
type Route = Weak<RemoteProject>;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
type Route = ();
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) type PreparedWindowContext = svode_client::active::Selection<Route>;

impl ActiveProjectState {
    pub fn new() -> Self {
        Self::default()
    }

    fn contexts(&self) -> std::sync::MutexGuard<'_, svode_client::active::ActiveContexts<Route>> {
        self.inner.lock().expect("active project mutex poisoned")
    }

    pub fn set(&self, context: ActiveProjectContext) {
        self.contexts().set(context);
    }
    pub fn set_for_window(&self, window_label: impl Into<String>, context: ActiveProjectContext) {
        self.contexts().bind(window_label.into(), context, None);
    }

    pub fn clear(&self) {
        self.contexts().clear();
    }
    pub fn clear_window(&self, window_label: &str) {
        self.contexts().remove(window_label);
    }
    pub fn focus_window(&self, window_label: impl Into<String>) {
        self.contexts().focus(window_label.into());
    }
    pub fn remove_window(&self, window_label: &str) {
        self.clear_window(window_label);
    }
    pub fn get(&self) -> Option<ActiveProjectContext> {
        self.contexts().current()
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn set_prepared_window(
        &self,
        label: &str,
        context: ActiveProjectContext,
        project: ProjectAddress,
        route: &Arc<RemoteProject>,
    ) {
        self.contexts().bind(
            label.to_owned(),
            context,
            Some((project, Arc::downgrade(route))),
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn invalidate_window(&self, label: &str, native_focused: bool) {
        self.contexts().invalidate(label, native_focused);
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn refresh_prepared_route(&self, label: &str, route: &Arc<RemoteProject>) -> bool {
        self.contexts()
            .refresh(label, |current| current.ptr_eq(&Arc::downgrade(route)))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn prepared_selection(&self) -> (u64, Option<PreparedWindowContext>) {
        self.contexts().selection()
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn prepared_revision(&self) -> u64 {
        self.contexts().revision()
    }
}

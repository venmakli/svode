//! The open Desktop follows the list of Projects of the device on disk
//! (Stage 11 05 «Открытый Desktop следует `spaces` на диске», last
//! paragraph): when another process (CLI, headless MCP) or another Desktop
//! window changes `spaces.json`, Home and the recent projects menu read it
//! again and the Routine schedulers follow it, without a restart. Repeated
//! observations of the same contents change nothing.

use std::sync::Mutex;

use notify::RecommendedWatcher;
use svode_runtime::project_catalogue::follow_registry;
use svode_runtime::signals::{ProjectSignal, Signal};
use tauri::{AppHandle, Manager};

use crate::routines::RoutineSchedulerState;
use crate::runtime::RuntimeSignals;

/// Keeps the watcher of the list for the life of the app.
#[derive(Default)]
pub struct ProjectListState {
    watcher: Mutex<Option<RecommendedWatcher>>,
}

impl ProjectListState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start following the list in the config directory of the app.
    pub fn follow(&self, app: &AppHandle) {
        let dir = match app.path().app_config_dir() {
            Ok(dir) => dir,
            Err(error) => {
                tracing::warn!("the project list cannot be followed: {error}");
                return;
            }
        };
        let handle = app.clone();
        match follow_registry(dir, move || changed(&handle)) {
            Ok(watcher) => {
                *self
                    .watcher
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(watcher);
            }
            Err(error) => tracing::warn!("the project list cannot be followed: {error}"),
        }
    }
}

/// What the app does after the list changed: the same as after its own
/// project operations, and Home reads the list again.
fn changed(app: &AppHandle) {
    if let Err(error) = crate::app_windows::rebuild_app_menu(app) {
        tracing::warn!("failed to rebuild recent projects menu: {error}");
    }
    app.state::<RoutineSchedulerState>().sync(app);
    app.state::<RuntimeSignals>()
        .publish(&Signal::Project(ProjectSignal::RegistryChanged(())));
}

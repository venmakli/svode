pub(crate) mod commands;
pub(crate) mod launch;
pub(crate) mod static_server;

pub(crate) use static_server::{
    APP_SOURCE_CHANGED_EVENT, AppSourceState, DOCUMENT_SOURCE_CHANGED_EVENT, DocumentProfile,
};

/// Deliver process changes only to the window of the exact owning project.
/// A retained App of another project has no viewer to refresh.
pub(crate) fn process_notifier(
    app: &tauri::AppHandle,
) -> svode_runtime::apps::process::AppProcessNotification {
    let app = app.clone();
    std::sync::Arc::new(move |project, owner| {
        crate::app_windows::publish_app_process_changed(&app, project, owner);
    })
}

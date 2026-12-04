pub(crate) mod commands;
pub(crate) mod launch;
pub(crate) mod static_server;

pub(crate) use static_server::{
    APP_SOURCE_CHANGED_EVENT, AppSourceState, DOCUMENT_SOURCE_CHANGED_EVENT, DocumentProfile,
};

/// Project-scoped invalidations use the same runtime signal in both placements.
pub(crate) fn process_notifier(
    app: &tauri::AppHandle,
) -> svode_runtime::apps::process::AppProcessNotification {
    let app = app.clone();
    std::sync::Arc::new(move |project, owner| {
        use tauri::Manager;
        if let Some(signal) = svode_runtime::signals::Signal::app_process(project, owner) {
            app.state::<crate::runtime::RuntimeSignals>()
                .publish(&signal);
        }
    })
}

use std::path::Path;

use serde::Serialize;
use tauri::{AppHandle, Emitter, State, ipc::Response};

use super::html::{
    HtmlDocumentInput, HtmlTheme, device_wide_roots, html_app_directory, observe_outside,
    resolve_html_document, resolve_local_html,
};
use crate::apps::{AppSourceState, DOCUMENT_SOURCE_CHANGED_EVENT, DocumentProfile};
use crate::external_apps::{self, ExternalAppDto};
use svode_core::system_path;
use svode_runtime::content_source::document::{
    DocumentSourceDescriptor, DocumentSourceError, inspect_local_document_source,
    read_local_document_source, resolve_document_source_for_external,
};

#[tauri::command]
pub(crate) fn document_list_external_apps(
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<Vec<ExternalAppDto>, DocumentSourceError> {
    let resolved = resolve_document_source_for_external(
        Path::new(&project_path),
        space_id.as_deref(),
        &target_path,
    )?;
    Ok(external_apps::file_apps(&resolved.path))
}

/// Opens the Document in `app_id`, or in the OS default application when absent.
#[tauri::command]
pub(crate) fn document_open_external(
    app: AppHandle,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    app_id: Option<String>,
) -> Result<(), DocumentSourceError> {
    let resolved = resolve_document_source_for_external(
        Path::new(&project_path),
        space_id.as_deref(),
        &target_path,
    )?;
    external_apps::open_file(&app, &resolved.path, app_id.as_deref())
        .map_err(|_| DocumentSourceError::ExternalOpenFailed)
}

#[tauri::command]
pub(crate) fn document_reveal_external(
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<(), DocumentSourceError> {
    let resolved = resolve_document_source_for_external(
        Path::new(&project_path),
        space_id.as_deref(),
        &target_path,
    )?;
    external_apps::reveal_file(Path::new(&system_path::user_facing_path(&resolved.path)))
        .map_err(|_| DocumentSourceError::ExternalOpenFailed)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HtmlDocumentServing {
    pub capability_token: String,
    pub viewport_url: String,
    pub size_bytes: u64,
    /// RFC 3339 UTC modification time of the file.
    pub modified_at: String,
}

/// Serves an HTML Document on its own loopback origin until it is revoked.
#[tauri::command]
pub(crate) async fn html_document_serve(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, AppSourceState>,
    source: HtmlDocumentInput,
    theme: HtmlTheme,
) -> Result<HtmlDocumentServing, DocumentSourceError> {
    let document = resolve_html_document(&source, &device_wide_roots(&app))?;
    let (capability_token, viewport_url) = state
        .issue_document(
            document.root.clone(),
            DocumentProfile::new(document.entry.clone(), document.single_file, theme),
            webview.label(),
        )
        .await
        .map_err(|_| DocumentSourceError::SourceInaccessible)?;
    if document.outside_project {
        let token = capability_token.clone();
        let emitter = app.clone();
        match observe_outside(
            document.root,
            document.entry,
            document.single_file,
            move || {
                let _ = emitter.emit(
                    DOCUMENT_SOURCE_CHANGED_EVENT,
                    serde_json::json!({ "capabilityToken": token }),
                );
            },
        ) {
            Ok(observer) => state.observe_document(&capability_token, observer),
            Err(error) => {
                tracing::warn!(%error, "an HTML Document outside the project is not observed")
            }
        }
    }
    Ok(HtmlDocumentServing {
        capability_token,
        viewport_url,
        size_bytes: document.size_bytes,
        modified_at: document.modified_at,
    })
}

/// The theme the next load of the Document entry gets.
#[tauri::command]
pub(crate) fn html_document_set_theme(
    state: State<'_, AppSourceState>,
    capability_token: String,
    theme: HtmlTheme,
) {
    state.set_document_theme(&capability_token, theme);
}

#[tauri::command]
pub(crate) fn html_document_revoke(state: State<'_, AppSourceState>, capability_token: String) {
    state.revoke(&capability_token);
}

/// The App directory whose files include the HTML file, relative to its
/// Space; none outside Apps.
#[tauri::command]
pub(crate) fn html_document_app_directory(
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<Option<String>, DocumentSourceError> {
    html_app_directory(Path::new(&project_path), space_id.as_deref(), &target_path)
}

/// The facts of a local HTML file outside the project.
#[tauri::command]
pub(crate) fn html_document_local_inspect(
    path: String,
) -> Result<DocumentSourceDescriptor, DocumentSourceError> {
    let path = resolve_local_html(Path::new(&path))?;
    inspect_local_document_source(&path).map(|resolved| resolved.descriptor)
}

/// The text of a local HTML file outside the project, for its source view.
#[tauri::command]
pub(crate) fn html_document_local_read(
    path: String,
    expected_generation: String,
) -> Result<Response, DocumentSourceError> {
    let path = resolve_local_html(Path::new(&path))?;
    read_local_document_source(&path, &expected_generation).map(Response::new)
}

#[tauri::command]
pub(crate) fn html_document_local_list_external_apps(
    path: String,
) -> Result<Vec<ExternalAppDto>, DocumentSourceError> {
    let path = resolve_local_html(Path::new(&path))?;
    Ok(external_apps::file_apps(&path))
}

/// Opens a local HTML file in `app_id`, or in the OS default application
/// when absent; the path is checked again before the launch.
#[tauri::command]
pub(crate) fn html_document_local_open_external(
    app: AppHandle,
    path: String,
    app_id: Option<String>,
) -> Result<(), DocumentSourceError> {
    let path = resolve_local_html(Path::new(&path))?;
    external_apps::open_file(&app, &path, app_id.as_deref())
        .map_err(|_| DocumentSourceError::ExternalOpenFailed)
}

#[tauri::command]
pub(crate) fn html_document_local_reveal_external(path: String) -> Result<(), DocumentSourceError> {
    let path = resolve_local_html(Path::new(&path))?;
    external_apps::reveal_file(Path::new(&system_path::user_facing_path(&path)))
        .map_err(|_| DocumentSourceError::ExternalOpenFailed)
}

#[cfg(test)]
mod external_app_tests {
    use super::*;
    use std::fs;
    #[test]
    fn external_apps_are_listed_only_for_a_resolved_document() {
        use super::document_list_external_apps;
        let temp = tempfile::tempdir().unwrap();
        svode_core::space_config::write(
            temp.path(),
            &svode_core::space_config::SpaceConfig {
                name: "Project".into(),
                description: String::new(),
                icon: "folder".into(),
                spaces: None,
                agent: None,
                defaults: None,
                git: None,
                assets: None,
                tree: None,
                extensions: Default::default(),
            },
        )
        .unwrap();
        fs::write(temp.path().join("guide.pdf"), b"%PDF fixture").unwrap();
        let project = temp.path().to_string_lossy().into_owned();

        assert!(matches!(
            document_list_external_apps(project.clone(), None, "../outside.pdf".into()),
            Err(DocumentSourceError::SourceInaccessible)
        ));
        assert!(matches!(
            document_list_external_apps(project.clone(), None, "missing.pdf".into()),
            Err(DocumentSourceError::SourceMissing)
        ));
        let apps = document_list_external_apps(project, None, "guide.pdf".into()).unwrap();
        assert!(apps.iter().filter(|app| app.is_default).count() <= 1);
        #[cfg(target_os = "macos")]
        assert!(apps.first().is_some_and(|app| app.is_default));
    }
}

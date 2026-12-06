use std::path::Path;

use tauri::{AppHandle, WebviewWindow, ipc::Response};

use crate::external_apps::{self, ExternalAppDto};
use crate::runtime::remote::native_intents;
use svode_core::system_path;
use svode_runtime::{RuntimeError, content_source::native::NativeSource};

use svode_runtime::content_source::document::{
    DocumentSourceDescriptor, DocumentSourceError, inspect_local_document_source,
    read_local_document_source, resolve_document_source_for_external,
};
use svode_runtime::content_source::web_html::resolve_local_html;

fn document_native_error(error: RuntimeError) -> DocumentSourceError {
    if let RuntimeError::Operation { evidence, .. } = &error {
        match evidence["kind"].as_str() {
            Some("source_missing") => return DocumentSourceError::SourceMissing,
            Some("source_changed") => return DocumentSourceError::SourceChanged,
            Some("unsupported_format") => return DocumentSourceError::UnsupportedFormat,
            Some("external_open_failed") => return DocumentSourceError::ExternalOpenFailed,
            _ => {}
        }
    }
    DocumentSourceError::SourceInaccessible
}

fn resolve_external_path(
    project_path: &str,
    space_id: Option<&str>,
    target_path: &str,
) -> Result<std::path::PathBuf, DocumentSourceError> {
    resolve_document_source_for_external(Path::new(project_path), space_id, target_path)
        .map(|source| source.path)
}

async fn with_external_path<T>(
    window: &WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    effect: impl FnOnce(&Path) -> Result<T, DocumentSourceError>,
) -> Result<T, DocumentSourceError> {
    if native_intents::prepared(window) {
        return native_intents::source_effect(
            window,
            Some(&project_path),
            NativeSource::Document {
                space_id,
                target_path,
            },
            |path| {
                effect(path).map_err(|error| RuntimeError::Operation {
                    code: "content_source".into(),
                    evidence: serde_json::to_value(error).unwrap_or_default(),
                })
            },
        )
        .await
        .map_err(document_native_error);
    }
    native_intents::require_legacy(window, &[&project_path, &target_path])
        .map_err(document_native_error)?;
    effect(&resolve_external_path(
        &project_path,
        space_id.as_deref(),
        &target_path,
    )?)
}

#[tauri::command]
pub(crate) async fn document_list_external_apps(
    window: WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<Vec<ExternalAppDto>, DocumentSourceError> {
    with_external_path(&window, project_path, space_id, target_path, |path| {
        Ok(external_apps::file_apps(path))
    })
    .await
}

#[tauri::command]
pub(crate) async fn document_open_external(
    app: AppHandle,
    window: WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    app_id: Option<String>,
) -> Result<(), DocumentSourceError> {
    with_external_path(&window, project_path, space_id, target_path, |path| {
        external_apps::open_file(&app, path, app_id.as_deref())
            .map_err(|_| DocumentSourceError::ExternalOpenFailed)
    })
    .await
}

#[tauri::command]
pub(crate) async fn document_reveal_external(
    window: WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<(), DocumentSourceError> {
    with_external_path(&window, project_path, space_id, target_path, |path| {
        external_apps::reveal_file(Path::new(&system_path::user_facing_path(path)))
            .map_err(|_| DocumentSourceError::ExternalOpenFailed)
    })
    .await
}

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
            resolve_external_path(&project, None, "../outside.pdf"),
            Err(DocumentSourceError::SourceInaccessible)
        ));
        assert!(matches!(
            resolve_external_path(&project, None, "missing.pdf"),
            Err(DocumentSourceError::SourceMissing)
        ));
        let apps =
            external_apps::file_apps(&resolve_external_path(&project, None, "guide.pdf").unwrap());
        assert!(apps.iter().filter(|app| app.is_default).count() <= 1);
        #[cfg(target_os = "macos")]
        assert!(apps.first().is_some_and(|app| app.is_default));
    }
}

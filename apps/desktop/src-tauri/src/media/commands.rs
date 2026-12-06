use std::path::Path;

use serde::Serialize;
use tauri::{AppHandle, State, WebviewWindow};

use super::MediaSourceState;
use crate::external_apps::{self, ExternalAppDto};
use crate::runtime::remote::native_intents;
use svode_core::system_path;
use svode_runtime::{RuntimeError, content_source::native::NativeSource};

use svode_runtime::content_source::media::{
    MediaSourceDescriptor, MediaSourceError, inspect_local_media_source,
    resolve_local_media_for_external, resolve_media_source_for_external,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaSourceSessionDescriptor {
    #[serde(flatten)]
    source: MediaSourceDescriptor,
    capability_token: String,
}

/// A local file by its absolute path, in or outside the project: media an
/// agent session shows (Stage 10 `08` R2).
#[tauri::command]
pub(crate) fn media_create_local_source(
    state: State<'_, MediaSourceState>,
    path: String,
) -> Result<MediaSourceSessionDescriptor, MediaSourceError> {
    issue_local_media_source(&state, Path::new(&path))
}

/// A capability for a local file by its absolute path; a caller that owns a
/// narrower boundary resolves the path inside it first.
pub(crate) fn issue_local_media_source(
    state: &MediaSourceState,
    path: &Path,
) -> Result<MediaSourceSessionDescriptor, MediaSourceError> {
    let source = inspect_local_media_source(path)?;
    let capability_token = state.issue(&source)?;
    Ok(MediaSourceSessionDescriptor {
        source: source.descriptor,
        capability_token,
    })
}

#[tauri::command]
pub(crate) fn media_revoke_source(state: State<'_, MediaSourceState>, capability_token: String) {
    state.revoke(&capability_token);
}

fn media_native_error(error: RuntimeError) -> MediaSourceError {
    if let RuntimeError::Operation { evidence, .. } = &error {
        match evidence["kind"].as_str() {
            Some("source_missing") => return MediaSourceError::SourceMissing,
            Some("source_changed") => return MediaSourceError::SourceChanged,
            Some("unsupported_format") => return MediaSourceError::UnsupportedFormat,
            Some("external_open_failed") => return MediaSourceError::ExternalOpenFailed,
            _ => {}
        }
    }
    MediaSourceError::SourceUnavailable
}

fn resolve_external_path(
    project_path: &str,
    space_id: Option<&str>,
    target_path: &str,
) -> Result<std::path::PathBuf, MediaSourceError> {
    resolve_media_source_for_external(Path::new(project_path), space_id, target_path)
}

async fn with_external_path<T>(
    window: &WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    effect: impl FnOnce(&Path) -> Result<T, MediaSourceError>,
) -> Result<T, MediaSourceError> {
    if native_intents::prepared(window) {
        return native_intents::source_effect(
            window,
            Some(&project_path),
            NativeSource::Media {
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
        .map_err(media_native_error);
    }
    native_intents::require_legacy(window, &[&project_path, &target_path])
        .map_err(media_native_error)?;
    effect(&resolve_external_path(
        &project_path,
        space_id.as_deref(),
        &target_path,
    )?)
}

#[tauri::command]
pub(crate) async fn media_list_external_apps(
    window: WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<Vec<ExternalAppDto>, MediaSourceError> {
    with_external_path(&window, project_path, space_id, target_path, |path| {
        Ok(external_apps::file_apps(path))
    })
    .await
}

#[tauri::command]
pub(crate) async fn media_open_external(
    app: AppHandle,
    window: WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    app_id: Option<String>,
) -> Result<(), MediaSourceError> {
    with_external_path(&window, project_path, space_id, target_path, |path| {
        external_apps::open_file(&app, path, app_id.as_deref())
            .map_err(|_| MediaSourceError::ExternalOpenFailed)
    })
    .await
}

#[tauri::command]
pub(crate) async fn media_reveal_external(
    window: WebviewWindow,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<(), MediaSourceError> {
    with_external_path(&window, project_path, space_id, target_path, |path| {
        external_apps::reveal_file(Path::new(&system_path::user_facing_path(path)))
            .map_err(|_| MediaSourceError::ExternalOpenFailed)
    })
    .await
}

#[tauri::command]
pub(crate) fn media_local_list_external_apps(
    path: String,
) -> Result<Vec<ExternalAppDto>, MediaSourceError> {
    let path = resolve_local_media_for_external(Path::new(&path))?;
    Ok(external_apps::file_apps(&path))
}

/// Opens a local media file in `app_id`, or in the OS default application
/// when absent; the path is checked again before the launch.
#[tauri::command]
pub(crate) fn media_local_open_external(
    app: AppHandle,
    path: String,
    app_id: Option<String>,
) -> Result<(), MediaSourceError> {
    let path = resolve_local_media_for_external(Path::new(&path))?;
    external_apps::open_file(&app, &path, app_id.as_deref())
        .map_err(|_| MediaSourceError::ExternalOpenFailed)
}

#[tauri::command]
pub(crate) fn media_local_reveal_external(path: String) -> Result<(), MediaSourceError> {
    let path = resolve_local_media_for_external(Path::new(&path))?;
    external_apps::reveal_file(Path::new(&system_path::user_facing_path(&path)))
        .map_err(|_| MediaSourceError::ExternalOpenFailed)
}

#[cfg(test)]
mod external_app_tests {
    use super::*;
    use std::{fs, path::PathBuf};
    #[test]
    fn a_local_media_file_opens_outside_svode_only_as_an_existing_local_file() {
        use super::media_local_list_external_apps;
        let temp = tempfile::tempdir().unwrap();
        let photo = temp.path().join("generated.png");
        // Not shown by the viewer, still opened in its app.
        fs::write(&photo, b"not a png").unwrap();
        fs::create_dir(temp.path().join("folder.png")).unwrap();
        fs::write(temp.path().join("notes.txt"), b"text").unwrap();

        let canonical = fs::canonicalize(&photo).unwrap();
        assert_eq!(resolve_local_media_for_external(&photo).unwrap(), canonical);
        let apps = media_local_list_external_apps(photo.to_string_lossy().into_owned()).unwrap();
        assert!(apps.iter().filter(|app| app.is_default).count() <= 1);

        assert!(matches!(
            resolve_local_media_for_external(&temp.path().join("missing.png")),
            Err(MediaSourceError::SourceMissing)
        ));
        let mut refused = vec![
            temp.path().join("folder.png"),
            temp.path().join("notes.txt"),
            PathBuf::from("generated.png"),
            PathBuf::from(r"\\server\share\a.png"),
            PathBuf::from("//server/share/a.png"),
        ];
        // On Unix the same file through two separators: refused unread.
        if cfg!(unix) {
            refused.push(PathBuf::from(format!("/{}", photo.display())));
        }
        for path in refused {
            assert!(
                matches!(
                    resolve_local_media_for_external(&path),
                    Err(MediaSourceError::SourceUnavailable | MediaSourceError::UnsupportedFormat)
                ),
                "{}",
                path.display()
            );
            assert!(media_local_list_external_apps(path.to_string_lossy().into_owned()).is_err());
        }
    }

    #[test]
    fn external_apps_are_listed_only_for_resolved_local_media() {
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
        fs::write(temp.path().join("photo.png"), b"\x89PNG fixture").unwrap();
        fs::write(
            temp.path().join("pointer.png"),
            b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\n",
        )
        .unwrap();
        let project = temp.path().to_string_lossy().into_owned();

        assert!(matches!(
            resolve_external_path(&project, None, "../outside.png"),
            Err(MediaSourceError::SourceUnavailable)
        ));
        assert!(matches!(
            resolve_external_path(&project, None, "pointer.png"),
            Err(MediaSourceError::SourceUnavailable)
        ));
        let apps =
            external_apps::file_apps(&resolve_external_path(&project, None, "photo.png").unwrap());
        assert!(apps.iter().filter(|app| app.is_default).count() <= 1);
        #[cfg(target_os = "macos")]
        assert!(apps.first().is_some_and(|app| app.is_default));
    }
}

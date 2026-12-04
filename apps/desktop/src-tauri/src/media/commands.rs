use std::path::Path;

use serde::Serialize;
use tauri::{AppHandle, State};

use super::MediaSourceState;
use crate::external_apps::{self, ExternalAppDto};
use svode_core::system_path;
use svode_runtime::content_source::media::{
    MediaSourceDescriptor, MediaSourceError, inspect_local_media_source, inspect_media_source,
    resolve_local_media_for_external, resolve_media_source_for_external,
    validate_media_source_generation,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaSourceSessionDescriptor {
    #[serde(flatten)]
    source: MediaSourceDescriptor,
    capability_token: String,
}

#[tauri::command]
pub(crate) fn media_create_source(
    state: State<'_, MediaSourceState>,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<MediaSourceSessionDescriptor, MediaSourceError> {
    let source = inspect_media_source(Path::new(&project_path), space_id.as_deref(), &target_path)?;
    if source.descriptor.family == svode_runtime::content_source::media::MediaFamily::Image {
        return Err(MediaSourceError::UnsupportedFormat);
    }
    let capability_token = state.issue(&source);
    Ok(MediaSourceSessionDescriptor {
        source: source.descriptor,
        capability_token,
    })
}

/// Existing local playback for embedded audio/video; the same asset owner
/// resolution is shared with images. Remote range delivery is 3.9b.
#[tauri::command]
pub(crate) async fn create_asset_playback_source(
    state: State<'_, MediaSourceState>,
    index: State<'_, crate::index::IndexState>,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    document_path: Option<String>,
) -> Result<MediaSourceSessionDescriptor, MediaSourceError> {
    let (space_id, path) = svode_runtime::content_source::resolve_asset(
        &index.core,
        &project_path,
        space_id,
        document_path.as_deref(),
        &target_path,
    )
    .await
    .map_err(|_| MediaSourceError::SourceUnavailable)?;
    let source = inspect_media_source(Path::new(&project_path), space_id.as_deref(), &path)?;
    if source.descriptor.family == svode_runtime::content_source::media::MediaFamily::Image {
        return Err(MediaSourceError::UnsupportedFormat);
    }
    let capability_token = state.issue(&source);
    Ok(MediaSourceSessionDescriptor {
        source: source.descriptor,
        capability_token,
    })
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
    let capability_token = state.issue(&source);
    Ok(MediaSourceSessionDescriptor {
        source: source.descriptor,
        capability_token,
    })
}

#[tauri::command]
pub(crate) fn media_validate_source(
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    expected_generation: String,
) -> Result<(), MediaSourceError> {
    if svode_runtime::content_source::media::MediaFormat::from_path(Path::new(&target_path))
        .is_some_and(|format| {
            format.family() == svode_runtime::content_source::media::MediaFamily::Image
        })
    {
        return Err(MediaSourceError::UnsupportedFormat);
    }
    validate_media_source_generation(
        Path::new(&project_path),
        space_id.as_deref(),
        &target_path,
        &expected_generation,
    )
}

#[tauri::command]
pub(crate) fn media_revoke_source(state: State<'_, MediaSourceState>, capability_token: String) {
    state.revoke(&capability_token);
}

#[tauri::command]
pub(crate) fn media_list_external_apps(
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<Vec<ExternalAppDto>, MediaSourceError> {
    let path = resolve_media_source_for_external(
        Path::new(&project_path),
        space_id.as_deref(),
        &target_path,
    )?;
    Ok(external_apps::file_apps(&path))
}

/// Opens the Media in `app_id`, or in the OS default application when absent.
#[tauri::command]
pub(crate) fn media_open_external(
    app: AppHandle,
    project_path: String,
    space_id: Option<String>,
    target_path: String,
    app_id: Option<String>,
) -> Result<(), MediaSourceError> {
    let path = resolve_media_source_for_external(
        Path::new(&project_path),
        space_id.as_deref(),
        &target_path,
    )?;
    external_apps::open_file(&app, &path, app_id.as_deref())
        .map_err(|_| MediaSourceError::ExternalOpenFailed)
}

#[tauri::command]
pub(crate) fn media_reveal_external(
    project_path: String,
    space_id: Option<String>,
    target_path: String,
) -> Result<(), MediaSourceError> {
    let path = resolve_media_source_for_external(
        Path::new(&project_path),
        space_id.as_deref(),
        &target_path,
    )?;
    external_apps::reveal_file(Path::new(&system_path::user_facing_path(&path)))
        .map_err(|_| MediaSourceError::ExternalOpenFailed)
}

/// Applications the OS offers for a local media file by its absolute path:
/// media of an agent session outside the project (DF-233 R3).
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
        use super::media_list_external_apps;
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
            media_list_external_apps(project.clone(), None, "../outside.png".into()),
            Err(MediaSourceError::SourceUnavailable)
        ));
        assert!(matches!(
            media_list_external_apps(project.clone(), None, "pointer.png".into()),
            Err(MediaSourceError::SourceUnavailable)
        ));
        let apps = media_list_external_apps(project, None, "photo.png".into()).unwrap();
        assert!(apps.iter().filter(|app| app.is_default).count() <= 1);
        #[cfg(target_os = "macos")]
        assert!(apps.first().is_some_and(|app| app.is_default));
    }
}

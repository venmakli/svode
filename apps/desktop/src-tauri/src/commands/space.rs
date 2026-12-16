use std::future::Future;
use std::path::{Path, PathBuf};

use tauri::ipc::Invoke;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::commands::ordered;
use crate::error::AppError;
use crate::space::{settings, types::*};
use svode_runtime::projects::LocalPath;
use svode_runtime::spaces::local_path_kind;

// --- App Settings ---

const APP_PREFERENCES_CHANGED_EVENT: &str = "app-settings:preferences-changed";

/// Reads without a lock: `settings.json` is replaced by an atomic rename,
/// so the read is a short local one that may stay on the main thread
/// (DF-365 R2).
#[tauri::command]
pub fn get_app_preferences(app: AppHandle) -> Result<AppPreferences, AppError> {
    settings::read_app_preferences(&app_config_dir(&app)?)
}

/// The commands that [`ordered`] dispatches itself.
pub(crate) const SET_APP_LOCALE: &str = "set_app_locale";
pub(crate) const SET_APP_THEME: &str = "set_app_theme";

/// `set_app_locale`, dispatched by [`ordered`]: the write is queued on the
/// main thread in call order to the settings executor, which alone waits for
/// the settings lock a Variables operation may hold across a Keychain prompt,
/// and the call is answered once it is written (DF-365 R2). Its name,
/// argument, result, errors and change event are those of the former
/// `#[tauri::command]`.
pub(crate) fn set_app_locale<R: Runtime>(invoke: Invoke<R>) {
    ordered::answer(invoke, SET_APP_LOCALE, |call| {
        let locale: String = call.arg("locale")?;
        let app = call.webview().app_handle().clone();
        let written = app
            .state::<settings::AppSettingsState>()
            .set_app_locale(app_config_dir(&app)?, locale)?;
        Ok(announce_preference(app, written))
    });
}

/// `set_app_theme`, dispatched by [`ordered`] as [`set_app_locale`] is.
pub(crate) fn set_app_theme<R: Runtime>(invoke: Invoke<R>) {
    ordered::answer(invoke, SET_APP_THEME, |call| {
        let theme: String = call.arg("theme")?;
        let app = call.webview().app_handle().clone();
        let written = app
            .state::<settings::AppSettingsState>()
            .set_app_theme(app_config_dir(&app)?, theme)?;
        Ok(announce_preference(app, written))
    });
}

/// The value of a written preference; a change is announced to the windows
/// after the write.
async fn announce_preference<R: Runtime>(
    app: AppHandle<R>,
    written: impl Future<Output = Result<settings::PreferenceMutation, AppError>>,
) -> Result<String, AppError> {
    let mutation = written.await?;
    if mutation.changed {
        let _ = app.emit(APP_PREFERENCES_CHANGED_EVENT, ());
    }
    Ok(mutation.value)
}

fn app_config_dir<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, AppError> {
    app.path()
        .app_config_dir()
        .map_err(|e| AppError::General(e.to_string()))
}

#[tauri::command]
pub fn path_exists(path: String) -> Result<bool, AppError> {
    // Device intent only; project existence is the host registry operation.
    Ok(Path::new(&path).is_absolute()
        && !svode_core::system_path::is_network_path(&path)
        && Path::new(&path).exists())
}

/// Whether `path` names a file or a folder and can be read; none when
/// nothing is there.
#[tauri::command]
pub fn path_kind(path: String) -> Result<Option<LocalPath>, AppError> {
    if !Path::new(&path).is_absolute() {
        return Ok(None);
    }
    Ok(local_path_kind(Path::new(&path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_core::project::registry::RegistryEntry;
    use svode_runtime::project_provisioning;
    use svode_runtime::projects::{EnterProjectResult, PathKind};
    use svode_runtime::spaces::project_probe_path;

    #[test]
    fn a_project_probe_accepts_prospective_paths_inside_that_project() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let child = root.join("prospective");
        let outside = temp.path().join("another-project");
        let probe =
            |path: &Path| project_probe_path(root.to_str().unwrap(), path.to_str().unwrap());

        assert_eq!(probe(&root).unwrap(), root);
        assert_eq!(probe(&child).unwrap(), child);
        assert!(probe(&outside).is_err());
        assert!(probe(&root.join("../escape")).is_err());
    }

    #[test]
    fn path_kind_tells_a_file_from_a_folder_and_nothing() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("notes.md");
        std::fs::write(&file, "notes").expect("write file");
        let readable = |kind| {
            Some(LocalPath {
                kind,
                readable: true,
            })
        };
        assert_eq!(local_path_kind(&file), readable(PathKind::File));
        assert_eq!(local_path_kind(temp.path()), readable(PathKind::Directory));
        assert_eq!(local_path_kind(&temp.path().join("gone.md")), None);
    }

    #[test]
    fn path_kind_looks_at_no_path_of_a_network_share() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("notes.md");
        std::fs::write(&file, "notes").expect("write file");
        // On Unix the same file through two separators: refused unread.
        #[cfg(unix)]
        assert_eq!(
            local_path_kind(Path::new(&format!("/{}", file.display()))),
            None
        );
        for path in [r"\\server\share\a.md", "//server/share/a.md"] {
            assert_eq!(local_path_kind(Path::new(path)), None, "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn path_kind_takes_windows_drive_paths_but_no_share_of_this_machine() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("notes.md");
        std::fs::write(&file, "notes").expect("write file");
        let readable = Some(LocalPath {
            kind: PathKind::File,
            readable: true,
        });
        let drive = file.to_string_lossy().to_string();
        assert_eq!(local_path_kind(Path::new(&drive)), readable);
        assert_eq!(
            local_path_kind(Path::new(&drive.replace('\\', "/"))),
            readable
        );
        assert_eq!(
            local_path_kind(&std::fs::canonicalize(&file).expect("canonical")),
            readable
        );
        let (letter, rest) = drive.split_once(":\\").expect("drive path");
        for share in [
            format!(r"\\localhost\{letter}$\{rest}"),
            format!("//localhost/{letter}$/{}", rest.replace('\\', "/")),
            format!(r"\\?\UNC\localhost\{letter}$\{rest}"),
        ] {
            assert_eq!(local_path_kind(Path::new(&share)), None, "{share}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_kind_tells_an_unreadable_file_or_folder_from_a_missing_one() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("secret.md");
        let folder = temp.path().join("private");
        std::fs::write(&file, "secret").expect("write file");
        std::fs::create_dir(&folder).expect("create folder");
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(&file, closed.clone()).expect("close file");
        std::fs::set_permissions(&folder, closed).expect("close folder");
        let file_kind = local_path_kind(&file);
        let folder_kind = local_path_kind(&folder);
        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&file, open.clone()).expect("open file");
        std::fs::set_permissions(&folder, open).expect("open folder");
        let unreadable = |kind| {
            Some(LocalPath {
                kind,
                readable: false,
            })
        };
        assert_eq!(file_kind, unreadable(PathKind::File));
        assert_eq!(folder_kind, unreadable(PathKind::Directory));
    }

    #[test]
    fn unavailable_projects_stay_in_the_list_as_missing_or_broken() {
        let temp = tempfile::tempdir().expect("temp dir");
        let ready = temp.path().join("ready");
        std::fs::create_dir_all(ready.join(".svode")).expect("svode dir");
        std::fs::write(
            ready.join(".svode/config.json"),
            r#"{"name":"Ready","icon":"🚀"}"#,
        )
        .expect("config");
        let broken = temp.path().join("broken");
        std::fs::create_dir_all(&broken).expect("broken dir");
        let unreadable_path = temp.path().join("unreadable");
        std::fs::create_dir_all(unreadable_path.join(".svode")).expect("svode dir");
        std::fs::write(unreadable_path.join(".svode/config.json"), "{").expect("config");
        let entry = |id: &str, path: &Path| RegistryEntry {
            last_opened: Some("2026-10-01T00:00:00Z".to_string()),
            ..RegistryEntry::new(id, &path.to_string_lossy())
        };

        let ready = project_provisioning::listed_project_info(&entry("ready", &ready));
        let broken = project_provisioning::listed_project_info(&entry("broken", &broken));
        let missing =
            project_provisioning::listed_project_info(&entry("missing", &temp.path().join("gone")));
        let unreadable =
            project_provisioning::listed_project_info(&entry("unreadable", &unreadable_path));

        assert_eq!(
            (ready.name.as_str(), ready.status),
            ("Ready", SpaceStatus::Ready)
        );
        assert!(ready.config_unreadable.is_none());
        assert_eq!(
            (unreadable.name.as_str(), unreadable.status),
            ("unreadable", SpaceStatus::Ready)
        );
        assert_eq!(unreadable.config_unreadable, Some(Unreadable::NotJson));
        assert!(!unreadable.has_spaces);
        assert_eq!(
            (broken.name.as_str(), broken.status),
            ("broken", SpaceStatus::Broken)
        );
        assert_eq!(
            (missing.name.as_str(), missing.status),
            ("gone", SpaceStatus::Missing)
        );
        assert_eq!(missing.last_opened.as_deref(), Some("2026-10-01T00:00:00Z"));
    }

    #[test]
    fn entry_results_tell_the_window_whether_it_serves_the_project() {
        assert_eq!(
            serde_json::to_value(EnterProjectResult::OtherWindow).expect("encode"),
            serde_json::json!({ "kind": "otherWindow" })
        );
    }
}

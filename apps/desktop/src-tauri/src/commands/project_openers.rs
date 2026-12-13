use std::{path::Path, path::PathBuf, process::Command};

use crate::runtime::remote::native_intents;
use serde::Deserialize;
use svode_runtime::{RuntimeError, content_source::native::NativeSource};
use tauri::{AppHandle, WebviewWindow};

use crate::{
    AppError,
    external_apps::{self, AppPresentation, ExternalAppDto, ExternalAppKind},
};
use svode_core::system_path;

#[cfg(any(target_os = "windows", test))]
const VSCODE_PATH_ENV: &str = "SVODE_VSCODE_PATH";

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowsProgramCandidate {
    path: PathBuf,
    source: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectOpenerId {
    Vscode,
    Cursor,
    FileManager,
    Terminal,
    Iterm2,
}

/// The OS default application for a directory target.
const DEFAULT_DIRECTORY_OPENER: ProjectOpenerId = ProjectOpenerId::FileManager;

/// Terminal emulators `open_terminal` tries in order, with the flag that sets
/// their working directory (otherwise they start in the current directory).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
const LINUX_TERMINALS: [(&str, Option<&str>); 5] = [
    ("gnome-terminal", Some("--working-directory")),
    ("konsole", Some("--workdir")),
    ("xfce4-terminal", Some("--working-directory")),
    ("x-terminal-emulator", None),
    ("xterm", None),
];

/// Windows Terminal is a packaged application behind the `wt` alias.
#[cfg(target_os = "windows")]
const WINDOWS_TERMINAL_APP: &str = r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App";

impl ProjectOpenerId {
    const ALL: [Self; 5] = [
        Self::Vscode,
        Self::Cursor,
        Self::FileManager,
        Self::Terminal,
        Self::Iterm2,
    ];

    /// Opaque id delivered to the frontend and re-resolved before every launch.
    fn as_str(self) -> &'static str {
        match self {
            Self::Vscode => "vscode",
            Self::Cursor => "cursor",
            Self::FileManager => "file_manager",
            Self::Terminal => "terminal",
            Self::Iterm2 => "iterm2",
        }
    }

    fn kind(self) -> ExternalAppKind {
        match self {
            Self::Vscode | Self::Cursor => ExternalAppKind::Editor,
            Self::FileManager => ExternalAppKind::FileManager,
            Self::Terminal | Self::Iterm2 => ExternalAppKind::Terminal,
        }
    }

    fn fallback_label(self) -> &'static str {
        match self {
            Self::Vscode => "VS Code",
            Self::Cursor => "Cursor",
            Self::FileManager => file_manager_label(),
            Self::Terminal => terminal_label(),
            Self::Iterm2 => "iTerm2",
        }
    }

    /// Bundle names in the launch order of `open -a`, then the bundle identifier.
    #[cfg(target_os = "macos")]
    fn macos_bundle(self) -> (&'static [&'static str], &'static str) {
        match self {
            Self::Vscode => (&["Visual Studio Code"], "com.microsoft.VSCode"),
            Self::Cursor => (&["Cursor"], "com.todesktop.230313mzl4w4u92"),
            Self::FileManager => (&[], "com.apple.finder"),
            Self::Terminal => (&["Terminal"], "com.apple.Terminal"),
            Self::Iterm2 => (&["iTerm", "iTerm2"], "com.googlecode.iterm2"),
        }
    }

    /// Shell parsing names of what is launched for this id, most specific
    /// first: an executable path or a packaged application.
    #[cfg(target_os = "windows")]
    fn windows_launch_targets(self) -> Vec<String> {
        let executable = match self {
            Self::Vscode => {
                select_existing_windows_candidate(&windows_vscode_candidates(), |path| {
                    path.is_file()
                })
                .and_then(|candidate| {
                    windows_gui_executable(&candidate.path, "Code.exe", |path| path.is_file())
                })
            }
            Self::Cursor => which::which("cursor").ok().and_then(|launched| {
                windows_gui_executable(&launched, "Cursor.exe", |path| path.is_file())
            }),
            Self::FileManager => {
                std::env::var_os("WINDIR").map(|windir| PathBuf::from(windir).join("explorer.exe"))
            }
            Self::Terminal => return windows_terminal_targets(),
            Self::Iterm2 => None,
        };
        executable
            .map(|path| path.to_string_lossy().into_owned())
            .into_iter()
            .collect()
    }
}

/// An artifact file that must stay inside its owner root when it is opened.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactOpenerTarget {
    pub owner_root: String,
    pub canonical_artifact_path: String,
}

/// Installed applications for the project directory, in catalog order.
#[tauri::command]
pub fn list_project_openers() -> Vec<ExternalAppDto> {
    available_openers()
        .into_iter()
        .map(|id| external_app(id, id == DEFAULT_DIRECTORY_OPENER))
        .collect()
}

/// Opens the selected directory in `app`, or in the OS default application.
#[tauri::command]
pub async fn open_project_in_tool(
    window: WebviewWindow,
    project_path: String,
    app: Option<String>,
    registered_id: Option<String>,
    source_project_path: Option<String>,
    session_id: Option<String>,
) -> Result<(), AppError> {
    if native_intents::prepared(&window) {
        let effect =
            |path: &Path| open_project_dir(path, app.as_deref()).map_err(RuntimeError::from);
        return match (source_project_path.as_deref(), session_id) {
            (Some(project), Some(session_id)) if registered_id.is_none() => {
                native_intents::source_effect(
                    &window,
                    Some(project),
                    NativeSource::SessionCwd {
                        session_id,
                        cwd: project_path,
                    },
                    effect,
                )
                .await
            }
            (None, None) => {
                native_intents::project_effect(
                    &window,
                    &project_path,
                    registered_id.as_deref(),
                    effect,
                )
                .await
            }
            _ => Err(RuntimeError::AddressDenied),
        }
        .map_err(native_intents::native_app_error);
    }
    native_intents::require_legacy(&window, &[&project_path])
        .map_err(native_intents::native_app_error)?;
    open_project_dir(&resolve_project_dir(&project_path)?, app.as_deref())
}

fn open_project_dir(project_dir: &Path, app: Option<&str>) -> Result<(), AppError> {
    let tool = match app {
        Some(app) => resolve_available_opener(app, &available_openers())?,
        None => DEFAULT_DIRECTORY_OPENER,
    };
    let project_dir = PathBuf::from(system_path::user_facing_path(project_dir));
    match tool {
        ProjectOpenerId::Vscode => open_vscode(&project_dir),
        ProjectOpenerId::Cursor => open_cursor(&project_dir),
        ProjectOpenerId::FileManager => open_file_manager(&project_dir),
        ProjectOpenerId::Terminal => open_terminal(&project_dir),
        ProjectOpenerId::Iterm2 => open_iterm2(&project_dir),
    }
}

async fn with_artifact_path<T>(
    window: &WebviewWindow,
    target: &ArtifactOpenerTarget,
    project_path: Option<String>,
    source: Option<NativeSource>,
    effect: impl FnOnce(&Path) -> Result<T, AppError>,
) -> Result<T, AppError> {
    if native_intents::prepared(window) {
        // A Context item supplies its catalogue identity instead of trusting
        // its rendered owner path; Changes supplies a registered Space file.
        let source = source.unwrap_or_else(|| NativeSource::Artifact {
            owner_root: target.owner_root.clone(),
            canonical_artifact_path: target.canonical_artifact_path.clone(),
        });
        if !matches!(
            &source,
            NativeSource::Artifact { .. } | NativeSource::Context { .. }
        ) {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        return native_intents::source_effect(window, project_path.as_deref(), source, |path| {
            effect(path).map_err(RuntimeError::from)
        })
        .await
        .map_err(native_intents::native_app_error);
    }
    native_intents::require_legacy(
        window,
        &[&target.owner_root, &target.canonical_artifact_path],
    )
    .map_err(native_intents::native_app_error)?;
    let (_, path) = resolve_artifact_target(target)?;
    effect(&path)
}

/// Applications the OS offers for an artifact file, its default first.
#[tauri::command]
pub async fn list_artifact_apps(
    window: WebviewWindow,
    target: ArtifactOpenerTarget,
    project_path: Option<String>,
    source: Option<NativeSource>,
) -> Result<Vec<ExternalAppDto>, AppError> {
    with_artifact_path(&window, &target, project_path, source, |path| {
        Ok(external_apps::file_apps(path))
    })
    .await
}

/// Opens an artifact file in `app_id`, or in the OS default application when absent.
#[tauri::command]
pub async fn open_artifact_in_app(
    app: AppHandle,
    window: WebviewWindow,
    target: ArtifactOpenerTarget,
    project_path: Option<String>,
    source: Option<NativeSource>,
    app_id: Option<String>,
) -> Result<(), AppError> {
    with_artifact_path(&window, &target, project_path, source, |path| {
        external_apps::open_file(&app, path, app_id.as_deref()).map_err(|err| {
            AppError::General(format!(
                "Failed to open {}: {err:?}",
                target.canonical_artifact_path
            ))
        })
    })
    .await
}

/// Shows the exact artifact selected in the file manager.
#[tauri::command]
pub async fn open_artifact_in_tool(
    window: WebviewWindow,
    target: ArtifactOpenerTarget,
    project_path: Option<String>,
    source: Option<NativeSource>,
    tool: String,
) -> Result<(), AppError> {
    require_artifact_tool(&tool)?;
    with_artifact_path(&window, &target, project_path, source, |path| {
        external_apps::reveal_file(path).map_err(|err| {
            AppError::General(format!("Failed to open {}: {err}", file_manager_label()))
        })
    })
    .await
}

fn require_artifact_tool(tool: &str) -> Result<(), AppError> {
    if tool != ProjectOpenerId::FileManager.as_str() {
        return Err(AppError::General(format!(
            "External app is not available for an artifact: {tool}"
        )));
    }
    Ok(())
}

fn available_openers() -> Vec<ProjectOpenerId> {
    openers_with_availability(
        is_vscode_available(),
        is_cursor_available(),
        is_terminal_available(),
        is_iterm2_available(),
    )
}

fn openers_with_availability(
    vscode_available: bool,
    cursor_available: bool,
    terminal_available: bool,
    iterm2_available: bool,
) -> Vec<ProjectOpenerId> {
    ProjectOpenerId::ALL
        .into_iter()
        .filter(|id| match id {
            ProjectOpenerId::Vscode => vscode_available,
            ProjectOpenerId::Cursor => cursor_available,
            ProjectOpenerId::FileManager => true,
            ProjectOpenerId::Terminal => terminal_available,
            ProjectOpenerId::Iterm2 => iterm2_available,
        })
        .collect()
}

/// Accepts only an id that is still installed for this target; unknown ids never spawn.
fn resolve_available_opener(
    requested: &str,
    available: &[ProjectOpenerId],
) -> Result<ProjectOpenerId, AppError> {
    available
        .iter()
        .copied()
        .find(|id| id.as_str() == requested)
        .ok_or_else(|| AppError::General(format!("External app is not available: {requested}")))
}

fn external_app(id: ProjectOpenerId, is_default: bool) -> ExternalAppDto {
    let presentation = app_presentation(id);
    ExternalAppDto {
        id: id.as_str().to_string(),
        label: presentation
            .label
            .unwrap_or_else(|| id.fallback_label().to_string()),
        kind: id.kind(),
        is_default,
        icon: presentation.icon,
    }
}

#[cfg(target_os = "macos")]
fn app_presentation(id: ProjectOpenerId) -> AppPresentation {
    let (bundle_names, bundle_id) = id.macos_bundle();
    external_apps::macos_app_presentation(bundle_names, bundle_id)
}

#[cfg(target_os = "windows")]
fn app_presentation(id: ProjectOpenerId) -> AppPresentation {
    external_apps::windows_app_presentation(id.windows_launch_targets())
}

#[cfg(target_os = "linux")]
fn app_presentation(id: ProjectOpenerId) -> AppPresentation {
    match id {
        ProjectOpenerId::Vscode => external_apps::linux_command_presentation("code"),
        ProjectOpenerId::Cursor => external_apps::linux_command_presentation("cursor"),
        ProjectOpenerId::FileManager => external_apps::linux_directory_app_presentation(),
        ProjectOpenerId::Terminal => linux_terminal(command_available)
            .map(|(command, _)| external_apps::linux_command_presentation(command))
            .unwrap_or_default(),
        ProjectOpenerId::Iterm2 => AppPresentation::default(),
    }
}

/// Other platforms keep the symbolic fallback.
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn app_presentation(_id: ProjectOpenerId) -> AppPresentation {
    AppPresentation::default()
}

/// The first installed terminal of `LINUX_TERMINALS`.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn linux_terminal(
    installed: impl Fn(&str) -> bool,
) -> Option<(&'static str, Option<&'static str>)> {
    LINUX_TERMINALS
        .into_iter()
        .find(|(command, _)| installed(command))
}

/// The terminal `open_terminal` launches: Windows Terminal, otherwise PowerShell.
#[cfg(target_os = "windows")]
fn windows_terminal_targets() -> Vec<String> {
    let path = |command: &str| {
        which::which(command)
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    };
    if command_available("wt") {
        return std::iter::once(WINDOWS_TERMINAL_APP.to_string())
            .chain(path("wt"))
            .collect();
    }
    ["pwsh", "powershell"]
        .into_iter()
        .find_map(path)
        .into_iter()
        .collect()
}

fn resolve_project_dir(project_path: &str) -> Result<PathBuf, AppError> {
    let path = PathBuf::from(project_path);
    let canonical = path
        .canonicalize()
        .map_err(|err| AppError::PathNotAccessible(format!("{project_path}: {err}")))?;

    if !canonical.is_dir() {
        return Err(AppError::PathNotAccessible(project_path.to_string()));
    }

    Ok(PathBuf::from(system_path::user_facing_path(&canonical)))
}

fn resolve_artifact_target(target: &ArtifactOpenerTarget) -> Result<(PathBuf, PathBuf), AppError> {
    let owner_root = canonicalize_accessible_path(&target.owner_root)?;
    if !owner_root.is_dir() {
        return Err(AppError::PathNotAccessible(target.owner_root.clone()));
    }

    let artifact_path = canonicalize_accessible_path(&target.canonical_artifact_path)?;
    if !artifact_path.is_file() {
        return Err(AppError::PathNotAccessible(
            target.canonical_artifact_path.clone(),
        ));
    }

    if !artifact_path.starts_with(&owner_root) {
        return Err(AppError::PathNotAccessible(format!(
            "artifact is outside its owner root: {}",
            target.canonical_artifact_path
        )));
    }

    Ok((owner_root, artifact_path))
}

fn canonicalize_accessible_path(path: &str) -> Result<PathBuf, AppError> {
    PathBuf::from(path)
        .canonicalize()
        .map_err(|err| AppError::PathNotAccessible(format!("{path}: {err}")))
}

fn spawn(command: Command, label: &str) -> Result<(), AppError> {
    external_apps::spawn_opener(command)
        .map_err(|err| AppError::General(format!("Failed to open {label}: {err}")))
}

fn command_available(command: &str) -> bool {
    which::which(command).is_ok()
}

#[cfg(any(target_os = "windows", test))]
fn push_windows_candidate(
    candidates: &mut Vec<WindowsProgramCandidate>,
    path: PathBuf,
    source: &'static str,
) {
    if path.as_os_str().is_empty() || candidates.iter().any(|candidate| candidate.path == path) {
        return;
    }

    candidates.push(WindowsProgramCandidate { path, source });
}

#[cfg(any(target_os = "windows", test))]
fn env_path(raw: std::ffi::OsString) -> PathBuf {
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        return PathBuf::from(&trimmed[1..trimmed.len() - 1]);
    }

    PathBuf::from(raw)
}

#[cfg(any(target_os = "windows", test))]
fn push_windows_vscode_install_candidates(
    candidates: &mut Vec<WindowsProgramCandidate>,
    root: PathBuf,
    source: &'static str,
) {
    let install_dir = root.join("Microsoft VS Code");
    push_windows_candidate(candidates, install_dir.join("Code.exe"), source);
    push_windows_candidate(candidates, install_dir.join("bin").join("code.cmd"), source);
}

#[cfg(any(target_os = "windows", test))]
fn windows_vscode_candidates_from(
    mut lookup_path: impl FnMut(&str) -> Option<PathBuf>,
    mut lookup_env: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> Vec<WindowsProgramCandidate> {
    let mut candidates = Vec::new();

    if let Some(configured) = lookup_env(VSCODE_PATH_ENV) {
        push_windows_candidate(&mut candidates, env_path(configured), "SVODE_VSCODE_PATH");
    }

    if let Some(local_app_data) = lookup_env("LOCALAPPDATA") {
        push_windows_vscode_install_candidates(
            &mut candidates,
            PathBuf::from(local_app_data).join("Programs"),
            "%LOCALAPPDATA%\\Programs",
        );
    }

    for (env_key, source) in [
        ("ProgramFiles", "%ProgramFiles%"),
        ("ProgramW6432", "%ProgramW6432%"),
        ("ProgramFiles(x86)", "%ProgramFiles(x86)%"),
    ] {
        if let Some(program_files) = lookup_env(env_key) {
            push_windows_vscode_install_candidates(
                &mut candidates,
                PathBuf::from(program_files),
                source,
            );
        }
    }

    for command in ["code.cmd", "code.exe", "code"] {
        if let Some(path) = lookup_path(command) {
            push_windows_candidate(&mut candidates, path, "PATH");
        }
    }

    candidates
}

#[cfg(target_os = "windows")]
fn windows_vscode_candidates() -> Vec<WindowsProgramCandidate> {
    windows_vscode_candidates_from(
        |command| which::which(command).ok(),
        |key| std::env::var_os(key),
    )
}

/// The application executable behind a launched command: the command itself,
/// or the executable its `bin` script shim is installed under.
#[cfg(any(target_os = "windows", test))]
fn windows_gui_executable(
    launched: &Path,
    executable: &str,
    mut is_file: impl FnMut(&Path) -> bool,
) -> Option<PathBuf> {
    if launched
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(executable))
    {
        return Some(launched.to_path_buf());
    }
    launched
        .ancestors()
        .skip(1)
        .take(4)
        .map(|dir| dir.join(executable))
        .find(|candidate| is_file(candidate))
}

#[cfg(any(target_os = "windows", test))]
fn select_existing_windows_candidate(
    candidates: &[WindowsProgramCandidate],
    mut is_file: impl FnMut(&Path) -> bool,
) -> Option<WindowsProgramCandidate> {
    candidates
        .iter()
        .find(|candidate| is_file(&candidate.path))
        .cloned()
}

#[cfg(any(target_os = "windows", test))]
fn describe_windows_candidates(candidates: &[WindowsProgramCandidate]) -> String {
    if candidates.is_empty() {
        return "standard VS Code install paths and PATH commands code.cmd, code.exe, code".into();
    }

    candidates
        .iter()
        .map(|candidate| format!("{} ({})", candidate.path.display(), candidate.source))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(any(target_os = "windows", test))]
fn windows_vscode_help() -> String {
    format!(
        "Install VS Code, add its bin folder to PATH so code.cmd is available, or set {VSCODE_PATH_ENV} to the full Code.exe/code.cmd path."
    )
}

#[cfg(any(target_os = "windows", test))]
fn windows_vscode_not_found_error(candidates: &[WindowsProgramCandidate]) -> AppError {
    AppError::General(format!(
        "VS Code was not found. Tried: {}. {}",
        describe_windows_candidates(candidates),
        windows_vscode_help(),
    ))
}

#[cfg(target_os = "macos")]
fn macos_app_exists(app_name: &str) -> bool {
    external_apps::find_macos_app_bundle(app_name).is_some()
}

#[cfg(not(target_os = "macos"))]
fn macos_app_exists(_app_name: &str) -> bool {
    false
}

#[cfg(target_os = "windows")]
fn is_vscode_available() -> bool {
    let candidates = windows_vscode_candidates();
    select_existing_windows_candidate(&candidates, |path| path.is_file()).is_some()
}

#[cfg(not(target_os = "windows"))]
fn is_vscode_available() -> bool {
    command_available("code") || macos_app_exists("Visual Studio Code")
}

fn is_cursor_available() -> bool {
    command_available("cursor") || macos_app_exists("Cursor")
}

fn is_iterm2_available() -> bool {
    cfg!(target_os = "macos") && (macos_app_exists("iTerm") || macos_app_exists("iTerm2"))
}

fn is_terminal_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        return macos_app_exists("Terminal") || command_available("open");
    }

    #[cfg(target_os = "windows")]
    {
        return command_available("wt")
            || command_available("pwsh")
            || command_available("powershell");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        return linux_terminal(command_available).is_some();
    }

    #[allow(unreachable_code)]
    false
}

fn file_manager_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        return "Finder";
    }

    #[cfg(target_os = "windows")]
    {
        return "Explorer";
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        return "Files";
    }

    #[allow(unreachable_code)]
    "File manager"
}

fn terminal_label() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        if command_available("wt") {
            return "Windows Terminal";
        }
        return "PowerShell";
    }

    #[cfg(not(target_os = "windows"))]
    {
        "Terminal"
    }
}

#[cfg(target_os = "macos")]
fn open_macos_app(app_name: &str, path: &Path, label: &str) -> Result<(), AppError> {
    let mut command = Command::new("open");
    command.arg("-a").arg(app_name).arg(path);
    spawn(command, label)
}

#[cfg(target_os = "windows")]
fn open_vscode(path: &Path) -> Result<(), AppError> {
    let candidates = windows_vscode_candidates();
    let candidate = select_existing_windows_candidate(&candidates, |path| path.is_file())
        .ok_or_else(|| windows_vscode_not_found_error(&candidates))?;

    let mut command = Command::new(&candidate.path);
    command.arg(path);
    crate::process::hide_window(&mut command);
    external_apps::spawn_opener(command).map_err(|err| {
        AppError::General(format!(
            "Failed to open VS Code using {}: {err}. Tried: {}. {}",
            candidate.path.display(),
            describe_windows_candidates(&candidates),
            windows_vscode_help(),
        ))
    })
}

#[cfg(not(target_os = "windows"))]
fn open_vscode(path: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        if macos_app_exists("Visual Studio Code") {
            return open_macos_app("Visual Studio Code", path, "VS Code");
        }
    }

    let mut command = Command::new("code");
    command.arg(path);
    spawn(command, "VS Code")
}

fn open_cursor(path: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        if macos_app_exists("Cursor") {
            return open_macos_app("Cursor", path, "Cursor");
        }
    }

    let mut command = Command::new("cursor");
    command.arg(path);
    spawn(command, "Cursor")
}

fn open_file_manager(path: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("open");
        command.arg(path);
        return spawn(command, "Finder");
    }

    #[cfg(target_os = "windows")]
    {
        let mut command = Command::new("explorer");
        command.arg(path);
        return spawn(command, "Explorer");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        return spawn(command, "Files");
    }

    #[allow(unreachable_code)]
    Err(AppError::General("No supported file manager found".into()))
}

fn open_terminal(path: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        return open_macos_app("Terminal", path, "Terminal");
    }

    #[cfg(target_os = "windows")]
    {
        if command_available("wt") {
            let mut command = Command::new("wt");
            command.arg("-d").arg(path);
            return spawn(command, "Windows Terminal");
        }

        let shell = if command_available("pwsh") {
            "pwsh"
        } else {
            "powershell"
        };
        let escaped_path = path.display().to_string().replace('\'', "''");
        let mut command = Command::new(shell);
        command
            .arg("-NoExit")
            .arg("-Command")
            .arg(format!("Set-Location -LiteralPath '{escaped_path}'"));
        return spawn(command, "PowerShell");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some((terminal, workdir_flag)) = linux_terminal(command_available) {
            let mut command = Command::new(terminal);
            match workdir_flag {
                Some(flag) => command.arg(flag).arg(path),
                None => command.current_dir(path),
            };
            return spawn(command, "Terminal");
        }
    }

    #[allow(unreachable_code)]
    Err(AppError::General("No supported terminal found".into()))
}

fn open_iterm2(path: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        if macos_app_exists("iTerm") {
            return open_macos_app("iTerm", path, "iTerm2");
        }
        return open_macos_app("iTerm2", path, "iTerm2");
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Err(AppError::General(
            "iTerm2 is only available on macOS".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[tokio::test]
    async fn opener_reaps_immediate_and_delayed_exits_without_blocking_the_caller() {
        use std::{
            io::{self, BufRead, Write},
            sync::mpsc,
            time::Duration,
        };
        use svode_core::process::probes;

        let (gate, mut release) = io::pipe().unwrap();
        let (output, writer) = io::pipe().unwrap();
        let mut delayed = Command::new("/bin/sh");
        delayed
            .env_clear()
            .env("SVODE_SECRET_OPENER", "must-not-leak")
            .args([
                "-c",
                r#"echo $$; test -z "$SVODE_SECRET_OPENER" && read go && echo done"#,
            ])
            .stdin(gate)
            .stdout(writer);

        // A synchronous Tauri command need not have an entered Tokio runtime.
        let (sent, received) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sent.send(spawn(delayed, "Files"));
        });
        received
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let mut lines = io::BufReader::new(output).lines();
        let delayed_pid = lines.next().unwrap().unwrap().parse().unwrap();

        let (output, writer) = io::pipe().unwrap();
        let mut immediate = Command::new("/bin/sh");
        immediate
            .env_clear()
            .args(["-c", "echo $$; exit 17"])
            .stdout(writer);
        spawn(immediate, "Files").expect("launch success is independent of exit status");
        let pid = io::read_to_string(output).unwrap().trim().parse().unwrap();
        assert!(probes::ends(pid).await, "immediate exit left a zombie");

        assert!(probes::exists(delayed_pid));
        writeln!(release, "go").unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), "done");
        assert!(
            probes::ends(delayed_pid).await,
            "delayed exit left a zombie"
        );
    }

    #[cfg(unix)]
    #[test]
    fn opener_reports_spawn_failure_immediately() {
        let temp = tempdir().unwrap();
        let missing = Command::new(temp.path().join("missing-opener"));
        let error = spawn(missing, "Files").unwrap_err();
        assert!(error.to_string().contains("Failed to open Files:"));
    }

    #[test]
    fn artifact_target_requires_canonical_file_inside_canonical_owner_root() {
        let temp = tempdir().expect("temporary directory");
        let owner = temp.path().join("owner");
        let nested = owner.join("nested");
        std::fs::create_dir_all(&nested).expect("owner directory");
        let artifact = nested.join("AGENTS.md");
        std::fs::write(&artifact, "instructions").expect("artifact");

        let (resolved_owner, resolved_artifact) = resolve_artifact_target(&ArtifactOpenerTarget {
            owner_root: owner.to_string_lossy().into_owned(),
            canonical_artifact_path: artifact.to_string_lossy().into_owned(),
        })
        .expect("valid artifact target");

        assert_eq!(
            resolved_owner,
            owner.canonicalize().expect("canonical owner")
        );
        assert_eq!(
            resolved_artifact,
            artifact.canonicalize().expect("canonical artifact")
        );
    }

    #[cfg(unix)]
    #[test]
    fn artifact_target_revalidates_symlink_alias_against_canonical_owner() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().expect("temporary directory");
        let owner = temp.path().join("owner-source");
        std::fs::create_dir_all(&owner).expect("owner directory");
        let artifact = owner.join("AGENTS.md");
        std::fs::write(&artifact, "instructions").expect("artifact");

        let owner_alias = temp.path().join("owner-alias");
        symlink(&owner, &owner_alias).expect("owner alias");
        let artifact_alias = owner_alias.join("AGENTS.md");

        let (resolved_owner, resolved_artifact) = resolve_artifact_target(&ArtifactOpenerTarget {
            owner_root: owner_alias.to_string_lossy().into_owned(),
            canonical_artifact_path: artifact_alias.to_string_lossy().into_owned(),
        })
        .expect("aliased target remains inside its canonical owner");

        assert_eq!(
            resolved_owner,
            owner.canonicalize().expect("canonical owner")
        );
        assert_eq!(
            resolved_artifact,
            artifact.canonicalize().expect("canonical artifact")
        );
        assert!(resolved_artifact.starts_with(&resolved_owner));
    }

    #[test]
    fn artifact_target_rejects_file_outside_owner_root() {
        let temp = tempdir().expect("temporary directory");
        let owner = temp.path().join("owner");
        std::fs::create_dir_all(&owner).expect("owner directory");
        let outside = temp.path().join("outside.md");
        std::fs::write(&outside, "outside").expect("outside artifact");

        let error = resolve_artifact_target(&ArtifactOpenerTarget {
            owner_root: owner.to_string_lossy().into_owned(),
            canonical_artifact_path: outside.to_string_lossy().into_owned(),
        })
        .expect_err("outside artifact must be rejected");

        assert!(error.to_string().contains("outside its owner root"));
    }

    #[test]
    fn artifact_target_rejects_stale_path_before_spawn() {
        let temp = tempdir().expect("temporary directory");
        let owner = temp.path().join("owner");
        std::fs::create_dir_all(&owner).expect("owner directory");
        let stale = owner.join("removed.md");

        let error = resolve_artifact_target(&ArtifactOpenerTarget {
            owner_root: owner.to_string_lossy().into_owned(),
            canonical_artifact_path: stale.to_string_lossy().into_owned(),
        })
        .expect_err("stale path must be rejected");

        assert!(matches!(error, AppError::PathNotAccessible(_)));
    }

    #[test]
    fn artifact_opens_only_in_the_file_manager() {
        assert!(require_artifact_tool(ProjectOpenerId::Vscode.as_str()).is_err());
        assert!(require_artifact_tool(ProjectOpenerId::FileManager.as_str()).is_ok());
    }

    #[test]
    fn catalog_keeps_order_and_lists_only_installed_apps() {
        assert_eq!(
            openers_with_availability(false, false, false, false),
            vec![ProjectOpenerId::FileManager]
        );
        assert_eq!(
            openers_with_availability(true, true, true, true),
            ProjectOpenerId::ALL.to_vec()
        );
        assert_eq!(
            openers_with_availability(false, true, true, false),
            vec![
                ProjectOpenerId::Cursor,
                ProjectOpenerId::FileManager,
                ProjectOpenerId::Terminal,
            ]
        );
    }

    #[test]
    fn launch_accepts_only_an_installed_catalog_id() {
        let available = openers_with_availability(false, true, true, false);

        assert_eq!(
            resolve_available_opener("cursor", &available).expect("installed app"),
            ProjectOpenerId::Cursor
        );
        for rejected in ["vscode", "iterm2", "/Applications/Cursor.app", "", "Cursor"] {
            let error = resolve_available_opener(rejected, &available)
                .expect_err("unknown or uninstalled app must be rejected");
            assert!(error.to_string().contains("not available"));
        }
    }

    #[test]
    fn external_app_dto_carries_opaque_id_default_flag_and_fallback_without_icon() {
        let dto = ExternalAppDto {
            id: ProjectOpenerId::FileManager.as_str().to_string(),
            label: ProjectOpenerId::FileManager.fallback_label().to_string(),
            kind: ProjectOpenerId::FileManager.kind(),
            is_default: true,
            icon: None,
        };

        assert_eq!(
            serde_json::to_value(&dto).expect("dto"),
            serde_json::json!({
                "id": "file_manager",
                "label": file_manager_label(),
                "kind": "file_manager",
                "isDefault": true,
                "icon": null,
            })
        );
    }

    #[test]
    fn linux_terminal_is_the_first_installed_in_launch_order() {
        assert_eq!(
            linux_terminal(|command| ["konsole", "xterm"].contains(&command)),
            Some(("konsole", Some("--workdir")))
        );
        assert_eq!(
            linux_terminal(|command| command == "x-terminal-emulator"),
            Some(("x-terminal-emulator", None))
        );
        assert_eq!(linux_terminal(|_| false), None);
        assert_eq!(
            linux_terminal(|_| true).map(|(command, _)| command),
            Some("gnome-terminal")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_presentation_comes_from_its_installed_bundle() {
        let presentation = app_presentation(ProjectOpenerId::FileManager);

        assert!(presentation.label.is_some_and(|label| !label.is_empty()));
        let icon = presentation.icon.expect("Finder icon");
        assert!(icon.starts_with("data:image/png;base64,"));
        // A menu-sized raster, not the full-resolution bundle artwork.
        assert!(icon.len() < 64 * 1024, "icon is {} bytes", icon.len());
    }

    fn user_code_exe(local_app_data: &str) -> PathBuf {
        PathBuf::from(local_app_data)
            .join("Programs")
            .join("Microsoft VS Code")
            .join("Code.exe")
    }

    fn system_code_exe(program_files: &str) -> PathBuf {
        PathBuf::from(program_files)
            .join("Microsoft VS Code")
            .join("Code.exe")
    }

    #[test]
    fn windows_vscode_candidates_include_user_system_and_path_installs() {
        let local_app_data = r"C:\Users\me\AppData\Local";
        let program_files = r"C:\Program Files";
        let path_code_cmd =
            PathBuf::from(r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\bin\code.cmd");

        let candidates = windows_vscode_candidates_from(
            |command| {
                if command == "code.cmd" {
                    Some(path_code_cmd.clone())
                } else {
                    None
                }
            },
            |key| match key {
                "LOCALAPPDATA" => Some(OsString::from(local_app_data)),
                "ProgramFiles" => Some(OsString::from(program_files)),
                _ => None,
            },
        );

        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.path == user_code_exe(local_app_data))
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.path == system_code_exe(program_files))
        );
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.path == path_code_cmd)
        );
    }

    #[test]
    fn windows_vscode_selection_prefers_configured_existing_path() {
        let configured = PathBuf::from(r"D:\Tools\VS Code\Code.exe");
        let local_app_data = r"C:\Users\me\AppData\Local";
        let user_install = user_code_exe(local_app_data);

        let candidates = windows_vscode_candidates_from(
            |_| None,
            |key| match key {
                VSCODE_PATH_ENV => Some(OsString::from(format!("\"{}\"", configured.display()))),
                "LOCALAPPDATA" => Some(OsString::from(local_app_data)),
                _ => None,
            },
        );

        let selected = select_existing_windows_candidate(&candidates, |path| {
            path == configured.as_path() || path == user_install.as_path()
        })
        .expect("expected a VS Code candidate");

        assert_eq!(selected.path, configured);
    }

    #[test]
    fn windows_vscode_selection_falls_back_when_configured_path_is_missing() {
        let configured = PathBuf::from(r"D:\Missing\Code.exe");
        let local_app_data = r"C:\Users\me\AppData\Local";
        let user_install = user_code_exe(local_app_data);

        let candidates = windows_vscode_candidates_from(
            |_| None,
            |key| match key {
                VSCODE_PATH_ENV => Some(OsString::from(configured.as_os_str())),
                "LOCALAPPDATA" => Some(OsString::from(local_app_data)),
                _ => None,
            },
        );

        let selected =
            select_existing_windows_candidate(&candidates, |path| path == user_install.as_path())
                .expect("expected a VS Code candidate");

        assert_eq!(selected.path, user_install);
    }

    #[test]
    fn windows_icons_come_from_the_app_executable_behind_a_script_shim() {
        let programs = Path::new("C:/Users/me/AppData/Local/Programs");
        let cursor_exe = programs.join("cursor/Cursor.exe");
        let code_exe = programs.join("Microsoft VS Code/Code.exe");
        let installed = |path: &Path| path == cursor_exe || path == code_exe;

        assert_eq!(
            windows_gui_executable(
                &programs.join("cursor/resources/app/bin/cursor.cmd"),
                "Cursor.exe",
                installed,
            ),
            Some(cursor_exe.clone())
        );
        assert_eq!(
            windows_gui_executable(
                &programs.join("Microsoft VS Code/bin/code.cmd"),
                "Code.exe",
                installed,
            ),
            Some(code_exe.clone())
        );
        assert_eq!(
            windows_gui_executable(
                &programs.join("Microsoft VS Code/code.exe"),
                "Code.exe",
                |_| { false }
            ),
            Some(programs.join("Microsoft VS Code/code.exe"))
        );
        assert_eq!(
            windows_gui_executable(
                &programs.join("tools/bin/cursor.cmd"),
                "Cursor.exe",
                installed
            ),
            None
        );
    }

    #[test]
    fn windows_vscode_not_found_error_is_actionable() {
        let candidates = vec![WindowsProgramCandidate {
            path: PathBuf::from(r"C:\Program Files\Microsoft VS Code\Code.exe"),
            source: "%ProgramFiles%",
        }];

        let message = windows_vscode_not_found_error(&candidates).to_string();

        assert!(message.contains("VS Code was not found"));
        assert!(message.contains(r"C:\Program Files\Microsoft VS Code\Code.exe"));
        assert!(message.contains("code.cmd"));
        assert!(message.contains(VSCODE_PATH_ENV));
    }
}

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use serde::Serialize;
use tauri::menu::{Menu, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu};
use tauri::{
    AppHandle, Emitter, EventTarget, Manager, Runtime, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, Window, WindowEvent,
};

use tauri_plugin_opener::OpenerExt;

use crate::error::AppError;
use svode_core::project::registry::LastView;
use svode_runtime::navigation::NavigationItem;

#[cfg(any(target_os = "linux", all(test, target_os = "macos")))]
mod linux_webview;

const MENU_NEW_WINDOW: &str = "app:new-window";
const MENU_OPEN_FOLDER: &str = "app:open-folder";
const MENU_OPEN_RECENT_PREFIX: &str = "app:open-recent:";
const EVENT_OPEN_FOLDER: &str = "app-menu:open-folder";
const EVENT_SERVER_SETTINGS: &str = "app-windows:server-settings";
const EVENT_PROJECT_WINDOWS_CHANGED: &str = "app-windows:projects-changed";
const EVENT_PROJECT_REQUEST: &str = "app-windows:project-request";
const EVENT_CLOSE_GUARD: &str = "app-windows:close-guard";
const DEFAULT_WINDOW_WIDTH: f64 = 1200.0;
const DEFAULT_WINDOW_HEIGHT: f64 = 800.0;
const MIN_WINDOW_WIDTH: f64 = 800.0;
const MIN_WINDOW_HEIGHT: f64 = 600.0;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WindowOpenIntent {
    Home,
    Project {
        #[serde(rename = "projectId")]
        project_id: String,
    },
}

type ProjectWindowRequest = svode_runtime::projects::ProjectWindowRequest<NavigationItem>;

/// The view a window keeps after it takes a project: the Space of the project,
/// or Home working with it as the active project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowView {
    Home,
    Project,
}

/// How a window stands to a project it is about to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowBinding {
    /// Another window has the project; the action goes to that window.
    OtherWindow(String),
    /// The window already serves the project; its runtime keeps running.
    Unchanged,
    /// The window takes the project; the runtime of its previous project stops.
    Bound { previous: Option<String> },
}

#[derive(Default)]
pub struct AppWindowState {
    inner: Mutex<AppWindowStateInner>,
    activation: tokio::sync::Mutex<()>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    project_window_open: tokio::sync::Mutex<()>,
}

/// `project_windows` holds the window of each project, including a project
/// window still loading; `window_projects` holds the project each window
/// serves with a running project runtime.
#[derive(Default)]
struct AppWindowStateInner {
    project_windows: HashMap<String, String>,
    window_projects: HashMap<String, String>,
    window_intents: HashMap<String, WindowOpenIntent>,
    server_settings: HashSet<String>,
    main_built: bool,
    last_focused_window: Option<String>,
    remembered_view: Option<LastView>,
    next_home_window: u64,
    close_guard_windows: HashSet<String>,
    close_guard_attempts: HashMap<String, u64>,
    next_close_guard: u64,
}

impl AppWindowStateInner {
    fn binding_for(&self, label: &str, project_id: &str) -> WindowBinding {
        if self.window_projects.get(label).map(String::as_str) == Some(project_id) {
            return WindowBinding::Unchanged;
        }
        match self.project_windows.get(project_id) {
            Some(owner) if owner != label => WindowBinding::OtherWindow(owner.clone()),
            _ => WindowBinding::Bound {
                previous: self.window_projects.get(label).cloned(),
            },
        }
    }

    fn set_view(&mut self, label: &str, project_id: &str, view: WindowView) {
        let intent = match view {
            WindowView::Home => WindowOpenIntent::Home,
            WindowView::Project => WindowOpenIntent::Project {
                project_id: project_id.to_string(),
            },
        };
        self.window_intents.insert(label.to_string(), intent);
    }

    fn release_window(&mut self, label: &str) -> Option<String> {
        self.project_windows.retain(|_, owner| owner != label);
        self.window_projects.remove(label)
    }
}

impl AppWindowState {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AppWindowStateInner> {
        self.inner.lock().expect("app window mutex poisoned")
    }

    fn next_home_label(&self) -> String {
        let mut inner = self.lock();
        inner.next_home_window += 1;
        format!("launcher-{}", inner.next_home_window)
    }

    fn register_home_window(&self, label: &str) {
        let mut inner = self.lock();
        inner
            .window_intents
            .insert(label.to_string(), WindowOpenIntent::Home);
        inner.window_projects.remove(label);
    }

    fn prepare_indicator_launch(&self, label: &str, action: IndicatorAction) {
        self.register_home_window(label);
        if action == IndicatorAction::ServerSettings {
            self.lock().server_settings.insert(label.into());
        }
    }

    fn take_server_settings(&self, label: &str) -> bool {
        self.lock().server_settings.remove(label)
    }

    /// Reserves the project for a project window that is still loading; the
    /// window takes it with its runtime when its webview opens the project.
    fn reserve_project_window(&self, project_id: &str, label: &str) {
        let mut inner = self.lock();
        inner
            .project_windows
            .insert(project_id.to_string(), label.to_string());
        inner.set_view(label, project_id, WindowView::Project);
    }

    /// How the window stands to the project, without changing anything.
    fn binding_for(&self, label: &str, project_id: &str) -> WindowBinding {
        self.lock().binding_for(label, project_id)
    }

    /// Binds the project to the window and sets the window view, unless another
    /// window has the project: then nothing changes.
    fn bind_project(&self, label: &str, project_id: &str, view: WindowView) -> WindowBinding {
        let mut inner = self.lock();
        let binding = inner.binding_for(label, project_id);
        if matches!(binding, WindowBinding::OtherWindow(_)) {
            return binding;
        }
        if matches!(binding, WindowBinding::Bound { .. }) {
            inner.close_guard_attempts.remove(label);
        }
        if let WindowBinding::Bound {
            previous: Some(previous),
        } = &binding
            && inner.project_windows.get(previous).map(String::as_str) == Some(label)
        {
            inner.project_windows.remove(previous);
        }
        inner
            .project_windows
            .insert(project_id.to_string(), label.to_string());
        inner
            .window_projects
            .insert(label.to_string(), project_id.to_string());
        inner.set_view(label, project_id, view);
        binding
    }

    /// Shows Home in the window; its project stays bound as the active project.
    fn show_home(&self, label: &str) {
        self.lock()
            .window_intents
            .insert(label.to_string(), WindowOpenIntent::Home);
    }

    pub(crate) fn quit_binding_snapshot(
        &self,
        labels: &BTreeSet<String>,
    ) -> BTreeMap<String, Option<String>> {
        let inner = self.lock();
        labels
            .iter()
            .map(|label| (label.clone(), inner.window_projects.get(label).cloned()))
            .collect()
    }

    pub(crate) fn bound_project_id(&self, label: &str) -> Option<String> {
        self.lock().window_projects.get(label).cloned()
    }

    /// Hold the exact physical artifact binding through a synchronous
    /// session-source delivery, without selecting or opening a project.
    pub(crate) fn with_bound_project<T>(
        &self,
        label: &str,
        id: &str,
        action: impl FnOnce() -> Result<T, svode_protocol::RuntimeError>,
    ) -> Result<T, svode_protocol::RuntimeError> {
        let state = self.lock();
        if state.window_projects.get(label).map(String::as_str) != Some(id) {
            return Err(svode_protocol::RuntimeError::AddressDenied);
        }
        action()
    }

    fn project_window_label(&self, project_id: &str) -> Option<String> {
        self.lock().project_windows.get(project_id).cloned()
    }

    fn projects_in_other_windows(&self, label: &str) -> Vec<String> {
        let mut projects = self
            .lock()
            .project_windows
            .iter()
            .filter(|(_, owner)| owner.as_str() != label)
            .map(|(project_id, _)| project_id.clone())
            .collect::<Vec<_>>();
        projects.sort();
        projects
    }

    fn focus_window(&self, label: &str) {
        self.lock().last_focused_window = Some(label.to_string());
    }

    pub(crate) fn last_focused_window(&self) -> Option<String> {
        self.lock().last_focused_window.clone()
    }

    /// The view of the focused window when it is not the remembered last view
    /// yet; the caller stores it in the registry.
    /// Close is a window-local guard, not a server lifecycle request.
    /// A loading unbound window has no admitted editable source; once the
    /// renderer or a bound source exists, do not destroy on a lost reply.
    fn begin_close_guard(&self, label: &str) -> Option<Option<u64>> {
        let mut inner = self.lock();
        let ready = inner.close_guard_windows.contains(label);
        if !ready && !inner.window_projects.contains_key(label) {
            return None;
        }
        if let Some(attempt) = inner.close_guard_attempts.get(label).copied() {
            return Some(ready.then_some(attempt));
        }
        inner.next_close_guard += 1;
        let attempt = inner.next_close_guard;
        inner.close_guard_attempts.insert(label.into(), attempt);
        Some(ready.then_some(attempt))
    }

    pub(crate) fn invalidate_close_guard(&self, label: &str) {
        let mut inner = self.lock();
        inner.close_guard_windows.remove(label);
        inner.close_guard_attempts.remove(label);
    }

    fn register_close_guard(&self, label: &str) -> Option<u64> {
        let mut inner = self.lock();
        inner.close_guard_windows.insert(label.into());
        inner.close_guard_attempts.get(label).copied()
    }

    fn complete_close_guard(&self, label: &str, attempt: u64) -> bool {
        let mut inner = self.lock();
        if inner.close_guard_attempts.get(label) != Some(&attempt) {
            return false;
        }
        inner.close_guard_attempts.remove(label);
        true
    }

    #[cfg(test)]
    fn finish_close_guard(&self, label: &str, attempt: u64, allowed: bool) -> bool {
        self.complete_close_guard(label, attempt) && allowed
    }

    pub(crate) fn remembered_view(&self) -> Option<LastView> {
        self.lock().remembered_view.clone()
    }

    pub(crate) fn is_remembered_view(&self, view: &LastView) -> bool {
        self.lock().remembered_view.as_ref() == Some(view)
    }

    pub(crate) fn bound_view(&self, label: &str, id: &str) -> Option<WindowView> {
        let inner = self.lock();
        if inner.window_projects.get(label).map(String::as_str) != Some(id) {
            return None;
        }
        match inner.window_intents.get(label)? {
            WindowOpenIntent::Home => Some(WindowView::Home),
            WindowOpenIntent::Project { project_id } if project_id == id => {
                Some(WindowView::Project)
            }
            _ => None,
        }
    }

    fn view_to_remember(&self) -> Option<LastView> {
        let mut inner = self.lock();
        let label = inner.last_focused_window.as_ref()?;
        let view = match inner.window_intents.get(label)? {
            WindowOpenIntent::Home => LastView::Home,
            WindowOpenIntent::Project { project_id } => LastView::Project {
                project_id: project_id.clone(),
            },
        };
        if inner.remembered_view.as_ref() == Some(&view) {
            return None;
        }
        inner.remembered_view = Some(view.clone());
        Some(view)
    }

    fn intent_for_window(&self, label: &str) -> Option<WindowOpenIntent> {
        self.lock().window_intents.get(label).cloned()
    }

    /// Frees the window of a project removed from the list; a window showing
    /// its Space falls back to Home.
    fn release_project(&self, project_id: &str) -> bool {
        let mut inner = self.lock();
        let Some(label) = inner.project_windows.remove(project_id) else {
            return false;
        };
        if inner.window_projects.get(&label).map(String::as_str) == Some(project_id) {
            inner.window_projects.remove(&label);
        }
        if matches!(
            inner.window_intents.get(&label),
            Some(WindowOpenIntent::Project { project_id: id }) if id == project_id
        ) {
            inner.window_intents.insert(label, WindowOpenIntent::Home);
        }
        true
    }

    fn release_stale_window(&self, label: &str) -> Option<String> {
        let mut inner = self.lock();
        inner
            .window_intents
            .insert(label.to_string(), WindowOpenIntent::Home);
        inner.release_window(label)
    }

    /// Forgets a closed window and returns the project whose runtime it served.
    fn remove_window(&self, label: &str) -> (Option<String>, bool) {
        let mut inner = self.lock();
        inner.close_guard_windows.remove(label);
        inner.close_guard_attempts.remove(label);
        let had_projects = inner.project_windows.values().any(|owner| owner == label);
        inner.server_settings.remove(label);
        let released = inner.release_window(label);
        inner.window_intents.remove(label);
        if inner.last_focused_window.as_deref() == Some(label) {
            inner.last_focused_window = None;
        }
        (released, had_projects)
    }
}

#[tauri::command]
pub fn new_project_window(app: AppHandle) -> Result<(), AppError> {
    open_home_window(&app).map(|_| ())
}

#[tauri::command]
pub async fn open_project_window(app: AppHandle, project_id: String) -> Result<(), AppError> {
    let _topology = crate::native_quit::topology_change(&app)?;
    if crate::runtime::copy_address::is_remote_key(&project_id) {
        // A saved remote project must authenticate in its caller's dialog.
        // This entrypoint only focuses an already bound remote window.
        let label = app
            .state::<AppWindowState>()
            .project_window_label(&project_id)
            .ok_or_else(|| AppError::General("Connect to the saved machine first.".into()))?;
        return app
            .get_webview_window(&label)
            .ok_or_else(|| AppError::General("The project window closed.".into()))
            .and_then(|window| focus_window(&window));
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    return open_prepared_project_window(&app, &project_id)
        .await
        .map(|_| ());
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Err(AppError::RuntimeCapabilityUnavailable)
}

#[tauri::command]
pub(crate) fn register_window_close_guard(app: AppHandle, window: Window) {
    if let Some(attempt) = app
        .state::<AppWindowState>()
        .register_close_guard(window.label())
    {
        emit_close_guard(&app, window.label(), attempt);
    }
}

#[tauri::command]
pub(crate) fn complete_window_close_guard(
    app: AppHandle,
    window: Window,
    attempt: u64,
    allowed: bool,
) -> Result<(), AppError> {
    if app
        .state::<AppWindowState>()
        .complete_close_guard(window.label(), attempt)
    {
        if !allowed {
            crate::native_quit::cancel_close(&app, window.label());
        } else if let Err(error) = window.destroy() {
            crate::native_quit::cancel_close(&app, window.label());
            return Err(AppError::General(error.to_string()));
        }
    }
    Ok(())
}

fn emit_close_guard(app: &AppHandle, label: &str, attempt: u64) {
    if let Err(error) = app.emit_to(EventTarget::window(label), EVENT_CLOSE_GUARD, attempt) {
        if app
            .state::<AppWindowState>()
            .complete_close_guard(label, attempt)
        {
            crate::native_quit::cancel_close(app, label);
        }
        tracing::warn!(%error, "failed to ask the window's draft guard");
    }
}

/// The view of the window; the first window of a launch, opened without one,
/// takes the last view: Home stays its view, a project is opened by its webview.
#[tauri::command]
pub async fn get_window_open_intent(app: AppHandle, window: Window) -> WindowOpenIntent {
    let Ok(_topology) = crate::native_quit::topology_change(&app) else {
        return app
            .state::<AppWindowState>()
            .intent_for_window(window.label())
            .unwrap_or(WindowOpenIntent::Home);
    };
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        // Startup is explicit even if this window was reserved for Home.
        let state = app.state::<AppWindowState>();
        if let Err(error) = crate::runtime::remote::local::windows::ensure_home(&app).await {
            tracing::warn!(?error, "local runtime startup failed");
            if let Some(WindowOpenIntent::Project { project_id }) =
                state.intent_for_window(window.label())
                && crate::runtime::copy_address::is_remote_key(&project_id)
            {
                return WindowOpenIntent::Project { project_id };
            }
            state.show_home(window.label());
            return WindowOpenIntent::Home;
        }
        if let Some(intent) = state.intent_for_window(window.label()) {
            if let WindowOpenIntent::Project { project_id } = &intent
                && !crate::runtime::copy_address::is_remote_key(project_id)
                && crate::runtime::remote::local::windows::verified_window_project(
                    &app,
                    project_id.clone(),
                )
                .await
                .is_err()
            {
                state.show_home(window.label());
                return WindowOpenIntent::Home;
            }
            return intent;
        }
        let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
        let intent = async {
            let host = routes
                .retained_local_home()
                .await
                .ok_or(svode_protocol::RuntimeError::RuntimeUnavailable)?;
            let last = host.last_view().await?;
            let projects = host.list_registered_projects().await?;
            let project_id = match last.last_view {
                Some(LastView::Home) => None,
                Some(LastView::Project { project_id }) => Some(project_id),
                Some(LastView::Unknown(_)) | None => last.last_active,
            };
            Ok::<_, svode_protocol::RuntimeError>(
                project_id
                    .filter(|id| {
                        projects.iter().any(|row| {
                            &row.id == id
                                && row.status == svode_core::index::resolver::SpaceStatus::Ready
                        })
                    })
                    .map_or(WindowOpenIntent::Home, |project_id| {
                        WindowOpenIntent::Project { project_id }
                    }),
            )
        }
        .await
        .unwrap_or(WindowOpenIntent::Home);
        if matches!(intent, WindowOpenIntent::Home) {
            state.show_home(window.label());
            remember_last_view(&app);
        }
        refresh_prepared_recent_projects(&app);
        return intent;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    WindowOpenIntent::Home
}

#[tauri::command]
pub fn show_home_in_current_window(app: AppHandle, window: Window) -> Result<(), AppError> {
    let _topology = crate::native_quit::topology_change(&app)?;
    app.state::<AppWindowState>().show_home(window.label());
    remember_last_view(&app);
    Ok(())
}

/// Stores the view of the focused window as the last view when it changed.
fn remember_last_view(app: &AppHandle) {
    let Some(view) = app.state::<AppWindowState>().view_to_remember() else {
        return;
    };
    if matches!(&view, LastView::Project { project_id } if crate::runtime::copy_address::is_remote_key(project_id))
    {
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) =
                crate::runtime::remote::local::windows::remember_view(&app, view).await
            {
                tracing::warn!(?error, "failed to remember the server's last view");
            }
        });
    }
}

/// Hands `request` to the window of a project bound to another window than the
/// calling one; false when no other window has the project. The calling window
/// is not bound to the project either way.
#[tauri::command]
pub async fn send_project_window_request(
    app: AppHandle,
    window: Window,
    project_id: String,
    request: ProjectWindowRequest,
) -> Result<bool, AppError> {
    let _topology = crate::native_quit::topology_change(&app)?;
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if !crate::runtime::copy_address::is_remote_key(&project_id) {
        crate::runtime::remote::local::windows::verified_window_project(&app, project_id.clone())
            .await
            .map_err(crate::runtime::remote::remote_open_error)?;
    }
    match window_binding(&app, window.label(), &project_id) {
        WindowBinding::OtherWindow(owner) => {
            hand_off_to_project_window(&app, &owner, &request)?;
            Ok(true)
        }
        WindowBinding::Unchanged | WindowBinding::Bound { .. } => Ok(false),
    }
}

/// Projects bound to windows other than the calling one; the set changes with
/// `app-windows:projects-changed`.
#[tauri::command]
pub fn list_projects_in_other_windows(
    state: tauri::State<'_, AppWindowState>,
    window: Window,
) -> Vec<String> {
    state.projects_in_other_windows(window.label())
}

#[tauri::command]
pub fn set_current_window_title(window: WebviewWindow, title: String) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        return set_macos_window_title(window, title);
    }

    #[cfg(not(target_os = "macos"))]
    window
        .set_title(&title)
        .map_err(|error| AppError::General(error.to_string()))
}

pub(crate) fn rebuild_prepared_initial_menu(app: &AppHandle) -> tauri::Result<()> {
    app.set_menu(build_initial_app_menu(app)?)?;
    Ok(())
}

pub fn build_initial_app_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    build_app_menu(app, RecentProjectsMode::Skip)
}

fn build_app_menu(
    app: &AppHandle,
    recent_projects_mode: RecentProjectsMode,
) -> tauri::Result<Menu<tauri::Wry>> {
    let default_menu = Menu::default(app)?;
    let menu = Menu::new(app)?;
    let file = build_file_menu(app, recent_projects_mode)?;
    let mut file_inserted = false;

    for (index, item) in default_menu.items()?.into_iter().enumerate() {
        #[cfg(target_os = "macos")]
        if index == 0 {
            let submenu = item
                .as_submenu()
                .ok_or_else(|| std::io::Error::other("Tao application menu changed"))?;
            let items = submenu.items()?;
            // Tauri 2.12.5 default: the app submenu's last predefined item
            // is Quit, whose direct terminate: bypasses ExitRequested.
            let quit = items
                .last()
                .and_then(MenuItemKind::as_predefined_menuitem)
                .ok_or_else(|| std::io::Error::other("Tao Quit menu changed"))?;
            let title = quit.text()?;
            if items.len() != 8 || !title.starts_with("Quit") {
                return Err(
                    std::io::Error::other("Could not identify native Quit menu item").into(),
                );
            }
            submenu.remove(quit)?;
            submenu.append(&MenuItem::with_id(
                app,
                crate::native_quit::MENU_QUIT,
                title,
                true,
                Some("CmdOrCtrl+Q"),
            )?)?;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = index;
        if is_file_submenu(&item) {
            menu.append(&file)?;
            file_inserted = true;
        } else {
            menu.append(&item)?;
        }
    }

    if !file_inserted {
        menu.prepend(&file)?;
    }

    Ok(menu)
}

enum RecentProjectsMode {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Prepared(Vec<RecentProject>),
    Skip,
}

fn build_file_menu(
    app: &AppHandle,
    recent_projects_mode: RecentProjectsMode,
) -> tauri::Result<Submenu<tauri::Wry>> {
    let file = Submenu::new(app, "File", true)?;

    file.append(&MenuItem::with_id(
        app,
        MENU_NEW_WINDOW,
        "New Window",
        true,
        None::<&str>,
    )?)?;
    file.append(&MenuItem::with_id(
        app,
        MENU_OPEN_FOLDER,
        "Open Folder...",
        true,
        Some("CmdOrCtrl+O"),
    )?)?;
    file.append(&PredefinedMenuItem::separator(app)?)?;

    let open_recent = Submenu::new(app, "Open Recent", true)?;
    let recent_projects = match recent_projects_mode {
        RecentProjectsMode::Skip => Vec::new(),
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        RecentProjectsMode::Prepared(projects) => projects,
    };
    if recent_projects.is_empty() {
        open_recent.append(&MenuItem::with_id(
            app,
            format!("{MENU_OPEN_RECENT_PREFIX}empty"),
            "No Recent Projects",
            false,
            None::<&str>,
        )?)?;
    } else {
        for project in recent_projects {
            open_recent.append(&MenuItem::with_id(
                app,
                format!("{MENU_OPEN_RECENT_PREFIX}{}", project.id),
                project.label,
                true,
                None::<&str>,
            )?)?;
        }
    }
    file.append(&open_recent)?;
    file.append(&PredefinedMenuItem::separator(app)?)?;
    file.append(&PredefinedMenuItem::close_window(
        app,
        Some("Close Window"),
    )?)?;

    #[cfg(not(target_os = "macos"))]
    file.append(&MenuItem::with_id(
        app,
        crate::native_quit::MENU_QUIT,
        "Quit Svode",
        true,
        Some("CmdOrCtrl+Q"),
    )?)?;

    Ok(file)
}

fn is_file_submenu(item: &MenuItemKind<tauri::Wry>) -> bool {
    item.as_submenu()
        .and_then(|submenu| submenu.text().ok())
        .is_some_and(|text| text == "File")
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn refresh_prepared_recent_projects(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
        let projects = match routes.refresh_local_catalogue().await {
            Ok(projects) => projects,
            Err(error) => {
                tracing::debug!(?error, "recent projects unavailable");
                return;
            }
        };
        let mut recent = projects
            .into_iter()
            .filter(|row| row.status == svode_core::index::resolver::SpaceStatus::Ready)
            .map(|row| RecentProject {
                id: row.id,
                label: format!("{} {}", row.icon, row.name).trim_start().into(),
                last_opened: row.last_opened,
            })
            .collect::<Vec<_>>();
        sort_recent_projects(&mut recent);
        if let Err(error) = build_app_menu(&app, RecentProjectsMode::Prepared(recent))
            .and_then(|menu| app.set_menu(menu).map(|_| ()))
        {
            tracing::warn!(%error, "failed to rebuild prepared recent projects menu");
        }
    });
}

pub fn rebuild_app_menu(app: &AppHandle) -> Result<(), AppError> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        refresh_prepared_recent_projects(app);
        return Ok(());
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let menu = build_app_menu(app, RecentProjectsMode::Skip)
            .map_err(|error| AppError::General(error.to_string()))?;
        app.set_menu(menu)
            .map(|_| ())
            .map_err(|error| AppError::General(error.to_string()))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn remove_stale_prepared_active_window(app: &AppHandle, label: &str) {
    app.state::<crate::mcp::active::ActiveProjectState>()
        .remove_window(label);
    crate::runtime::remote::local::schedule_active_context_publication(app);
}

/// How the window stands to the project; a window that closed without its
/// destroy event no longer holds the project.
pub fn window_binding(app: &AppHandle, window_label: &str, project_id: &str) -> WindowBinding {
    let state = app.state::<AppWindowState>();
    let binding = state.binding_for(window_label, project_id);
    if let WindowBinding::OtherWindow(owner) = &binding
        && app.get_webview_window(owner).is_none()
    {
        if let Some(released) = state.release_stale_window(owner) {
            release_remote_project(app, &released);
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        remove_stale_prepared_active_window(app, owner);
        emit_project_windows_changed(app);
        return state.binding_for(window_label, project_id);
    }
    binding
}

/// Binds the project to the window and releases the route of the project the
/// window served before.
pub fn bind_window_project(
    app: &AppHandle,
    window_label: &str,
    project_id: &str,
    view: WindowView,
) -> WindowBinding {
    let binding = app
        .state::<AppWindowState>()
        .bind_project(window_label, project_id, view);
    if let WindowBinding::Bound { previous } = &binding {
        crate::native_quit::cancel_close(app, window_label);
        release_window_content(app, window_label);
        if let Some(previous) = previous {
            release_remote_project(app, previous);
        }
        emit_project_windows_changed(app);
    }
    remember_last_view(app);
    binding
}

/// The display focus is already tracked natively; use it only as evidence
/// on prepared source loss when the active aggregate had reset to fallback.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn is_native_focused_window(app: &AppHandle, label: &str) -> bool {
    app.state::<AppWindowState>()
        .last_focused_window()
        .as_deref()
        == Some(label)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn invalidate_prepared_active_context(app: &AppHandle, label: &str) {
    app.state::<crate::mcp::active::ActiveProjectState>()
        .invalidate_window(label, is_native_focused_window(app, label));
}

/// Retire client-local content consumers before publishing another source.
pub(crate) fn release_window_content(app: &AppHandle, label: &str) {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    app.state::<crate::runtime::remote::RemoteRoutes>()
        .detach_sign_in_window(label);
    app.state::<crate::runtime::remote::RemoteRoutes>()
        .linked
        .release_window(app, label);
    app.state::<svode_runtime::content_source::ContentSourceState>()
        .revoke_consumer(label);
    app.state::<crate::apps::AppSourceState>()
        .release_webview(label);
    crate::attachments::managed_import::release_consumer(app, label);
}

/// Brings the window of the project forward and hands it the action.
pub fn hand_off_to_project_window(
    app: &AppHandle,
    owner_label: &str,
    request: &ProjectWindowRequest,
) -> Result<(), AppError> {
    let window = app
        .get_webview_window(owner_label)
        .ok_or_else(|| AppError::General(format!("window {owner_label} is closed")))?;
    focus_window(&window)?;
    if !matches!(request, ProjectWindowRequest::Focus) {
        app.emit_to(
            EventTarget::window(owner_label),
            EVENT_PROJECT_REQUEST,
            request,
        )
        .map_err(|error| AppError::General(error.to_string()))?;
    }
    Ok(())
}

/// Unbinding a saved machine removes its persistent window intent, but does
/// not discard the detached renderer's in-memory draft or its fence against
/// local fallback. The route remains suspended until the user leaves it.
pub(crate) fn release_saved_binding(app: &AppHandle, project_id: &str) {
    let state = app.state::<AppWindowState>();
    let consumer = state.project_window_label(project_id);
    if state.release_project(project_id) {
        if let Some(label) = consumer {
            app.state::<crate::runtime::remote::RemoteRoutes>()
                .linked
                .release_window(app, &label);
            app.state::<svode_runtime::content_source::ContentSourceState>()
                .revoke_consumer(&label);
            app.state::<crate::apps::AppSourceState>()
                .release_webview(&label);
            crate::attachments::managed_import::release_consumer(app, &label);
        }
        emit_project_windows_changed(app);
        remember_last_view(app);
    }
}

/// Frees the window of a project removed from the list.
pub fn release_project_window(app: &AppHandle, project_id: &str) {
    let state = app.state::<AppWindowState>();
    let consumer = state.project_window_label(project_id);
    if state.release_project(project_id) {
        if let Some(ref label) = consumer {
            app.state::<crate::runtime::remote::RemoteRoutes>()
                .linked
                .release_window(app, &label);
            app.state::<svode_runtime::content_source::ContentSourceState>()
                .revoke_consumer(&label);
            app.state::<crate::apps::AppSourceState>()
                .release_webview(&label);
            crate::attachments::managed_import::release_consumer(app, &label);
        }
        if let Some(routes) = app.try_state::<crate::runtime::remote::RemoteRoutes>() {
            routes.release_project(project_id);
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if let Some(label) = consumer.as_deref() {
                invalidate_prepared_active_context(app, label);
                crate::runtime::remote::local::schedule_active_context_publication(app);
            }
        }
        emit_project_windows_changed(app);
        remember_last_view(app);
    }
}

fn emit_project_windows_changed(app: &AppHandle) {
    if let Err(error) = app.emit(EVENT_PROJECT_WINDOWS_CHANGED, ()) {
        tracing::warn!("failed to emit project windows change: {error}");
    }
}

pub fn handle_menu_event(app: &AppHandle, id: &str) {
    if id == crate::native_quit::MENU_QUIT {
        crate::native_quit::request(app);
        return;
    }
    let Ok(_topology) = crate::native_quit::topology_change(app) else {
        return;
    };
    match id {
        MENU_NEW_WINDOW => {
            if let Err(error) = open_home_window(app) {
                tracing::warn!("failed to open launcher window from menu: {error}");
            }
        }
        MENU_OPEN_FOLDER => {
            if let Err(error) = emit_open_folder_to_focused_window(app) {
                tracing::warn!("failed to emit open-folder menu event: {error}");
            }
        }
        _ if id.starts_with(MENU_OPEN_RECENT_PREFIX) => {
            let project_id = &id[MENU_OPEN_RECENT_PREFIX.len()..];
            if !project_id.is_empty() && project_id != "empty" {
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                {
                    let app = app.clone();
                    let project_id = project_id.to_owned();
                    tauri::async_runtime::spawn(async move {
                        if let Err(error) = open_prepared_project_window(&app, &project_id).await {
                            tracing::warn!(%error, "failed to open recent project");
                        }
                    });
                }
            }
        }
        _ => {}
    }
}

pub fn handle_window_event(app: &AppHandle, window: &Window, event: &WindowEvent) {
    let label = window.label().to_string();
    let window_state = app.state::<AppWindowState>();
    let active_state = app.state::<crate::mcp::active::ActiveProjectState>();

    match event {
        WindowEvent::Focused(true) => {
            window_state.focus_window(&label);
            active_state.focus_window(label);
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            crate::runtime::remote::local::schedule_active_context_publication(app);
            remember_last_view(app);
        }
        WindowEvent::CloseRequested { api, .. } => {
            if app.webview_windows().len() <= 1 {
                api.prevent_close();
                crate::native_quit::request(app);
                return;
            }
            if !crate::native_quit::begin_close(app, &label) {
                api.prevent_close();
                return;
            }
            if let Some(attempt) = window_state.begin_close_guard(&label) {
                api.prevent_close();
                if let Some(attempt) = attempt {
                    emit_close_guard(app, &label, attempt);
                }
            }
        }
        WindowEvent::Destroyed => {
            crate::native_quit::invalidate_window(app, &label);
            let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
            routes.detach_window(&label);
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            routes.detach_sign_in_window(&label);
            routes.linked.release_window(app, &label);
            if let Some(attempts) = app.try_state::<crate::ssh::inspection::Attempts>() {
                attempts.release_webview(&label);
            }
            app.state::<crate::runtime::RuntimeSignals>()
                .release(&label);
            let (released, had_projects) = window_state.remove_window(&label);
            if let Some(project_id) = released {
                release_remote_project(app, &project_id);
            }
            if had_projects {
                emit_project_windows_changed(app);
            }
            active_state.remove_window(&label);
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            crate::runtime::remote::local::schedule_active_context_publication(app);
            app.state::<svode_runtime::content_source::ContentSourceState>()
                .revoke_consumer(&label);
            crate::attachments::managed_import::release_consumer(app, &label);
            crate::speech::commands::release_webview(app, &label);
            app.state::<crate::apps::AppSourceState>()
                .release_webview(&label);
        }
        _ => {}
    }
}

fn release_remote_project(app: &AppHandle, project_id: &str) {
    if let Some(routes) = app.try_state::<crate::runtime::remote::RemoteRoutes>() {
        routes.release_project(project_id);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum IndicatorAction {
    Open,
    ServerSettings,
}

fn indicator_action(
    args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
) -> Option<IndicatorAction> {
    if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        return None;
    }
    let mut args = args.into_iter().skip(1);
    let flag = args.next()?;
    if args.next().is_some() {
        return None;
    }
    match flag.as_ref().to_str()? {
        "--open-svode" => Some(IndicatorAction::Open),
        "--server-settings" => Some(IndicatorAction::ServerSettings),
        _ => None,
    }
}

// A renderer may still be behind the startup gates. It subscribes first,
// then takes any pending request. Repeated notifications coalesce per window.
#[tauri::command]
pub fn take_server_settings_request(
    state: tauri::State<'_, AppWindowState>,
    window: Window,
) -> bool {
    state.take_server_settings(window.label())
}

pub fn handle_single_instance(app: &AppHandle, args: Vec<String>, _cwd: String) {
    let action = indicator_action(args);
    // The single-instance plugin starts before setup builds the first window.
    // Don't create a second window or expose the hidden startup WebView.
    let state = app.state::<AppWindowState>();
    let mut inner = state.lock();
    if !inner.main_built {
        if action == Some(IndicatorAction::ServerSettings)
            && let Some(config) = app.config().app.windows.first()
        {
            inner.server_settings.insert(config.label.clone());
        }
        return;
    }
    drop(inner);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // Two activations may arrive while no window exists. Serialize
        // selection with creation, independently of slow project opens.
        let state = app.state::<AppWindowState>();
        let _activation = state.activation.lock().await;
        if let Err(error) = activate_window(&app, action) {
            tracing::warn!("failed to handle single-instance activation: {error}");
        }
    });
}

fn open_home_window(app: &AppHandle) -> Result<WebviewWindow, AppError> {
    let _topology = crate::native_quit::topology_change(app)?;
    let state = app.state::<AppWindowState>();
    let label = state.next_home_label();
    state.register_home_window(&label);
    build_window(app, &label, "Svode")
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn open_prepared_project_window(
    app: &AppHandle,
    project_id: &str,
) -> Result<WebviewWindow, AppError> {
    let _topology = crate::native_quit::topology_change(app)?;
    let state = app.state::<AppWindowState>();
    let _opening = state.project_window_open.lock().await;
    let snapshot =
        crate::runtime::remote::local::windows::local_window_snapshot(app, project_id.to_owned())
            .await
            .map_err(crate::runtime::remote::remote_open_error)?;
    if let Some(label) = state.project_window_label(project_id) {
        if let Some(window) = app.get_webview_window(&label) {
            focus_window(&window)?;
            return Ok(window);
        }
        if let Some(released) = state.release_stale_window(&label) {
            release_remote_project(app, &released);
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        remove_stale_prepared_active_window(app, &label);
    }
    let label = project_window_label(project_id);
    state.reserve_project_window(project_id, &label);
    emit_project_windows_changed(app);
    build_window(app, &label, &format!("{} - Svode", snapshot.name))
}

/// The first window, declared in `tauri.conf.json` without being created so
/// that it gets the handler of new windows like every other one.
pub fn build_main_window(app: &AppHandle) -> tauri::Result<()> {
    #[cfg(target_os = "linux")]
    linux_webview::prepare(app)?;
    // The first renderer's Git/identity gates need the local host before
    // `get_window_open_intent` can be reached. This is the actual Desktop
    // launch, not a passive Git read or a reconnect from a renderer.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if let Some(complete) = app
        .state::<crate::runtime::remote::RemoteRoutes>()
        .begin_local_home_startup()
    {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            let result = crate::runtime::remote::local::windows::ensure_home(&handle).await;
            handle
                .state::<crate::runtime::remote::RemoteRoutes>()
                .finish_local_home_startup(complete, result)
                .await;
        });
    }
    if let Some(config) = app.config().app.windows.first() {
        if let Some(action) = indicator_action(std::env::args_os()) {
            app.state::<AppWindowState>()
                .prepare_indicator_launch(&config.label, action);
        }
        let builder = WebviewWindowBuilder::from_config(app, config)?;
        #[cfg(target_os = "linux")]
        let builder = linux_webview::configure(app, builder)?;
        builder.on_new_window(new_window_handler(app)).build()?;
    }
    app.state::<AppWindowState>().lock().main_built = true;
    Ok(())
}

/// A request of a page to open a new window, from Svode itself or from any
/// frame inside it (Stage 11 `06` A3): an `http(s)` address opens in the
/// system browser; no WebView window is ever created.
fn new_window_handler(
    app: &AppHandle,
) -> impl Fn(
    tauri::Url,
    tauri::webview::NewWindowFeatures,
) -> tauri::webview::NewWindowResponse<tauri::Wry>
+ Send
+ 'static {
    let app = app.clone();
    move |url, _features| {
        if opens_in_browser(&url) {
            if let Err(error) = app.opener().open_url(url.as_str(), None::<&str>) {
                tracing::warn!(%error, "a new window address did not open in the browser");
            }
        }
        tauri::webview::NewWindowResponse::Deny
    }
}

fn opens_in_browser(url: &tauri::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

fn build_window(app: &AppHandle, label: &str, title: &str) -> Result<WebviewWindow, AppError> {
    let builder = WebviewWindowBuilder::new(app, label, WebviewUrl::default())
        .on_new_window(new_window_handler(app))
        .title(title)
        .inner_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
        .min_inner_size(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        .decorations(true);

    #[cfg(target_os = "linux")]
    let builder = linux_webview::configure(app, builder)
        .map_err(|error| AppError::General(error.to_string()))?;

    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(tauri::LogicalPosition::new(20.0, 20.0))
        // Keep WebKit's DOM drag lifecycle available for Plate and sidebar
        // resources. External file paths are read from NSDragPboard instead.
        .disable_drag_drop_handler();

    #[cfg(windows)]
    let builder = builder.drag_and_drop(false);

    let window = builder
        .focused(true)
        .build()
        .map_err(|error| AppError::General(error.to_string()))?;
    focus_window(&window)?;
    Ok(window)
}

fn focus_window(window: &WebviewWindow) -> Result<(), AppError> {
    window
        .show()
        .map_err(|error| AppError::General(error.to_string()))?;
    window
        .set_focus()
        .map_err(|error| AppError::General(error.to_string()))
}

fn activate_window(app: &AppHandle, action: Option<IndicatorAction>) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    if action.is_some() {
        app.show()
            .map_err(|error| AppError::General(error.to_string()))?;
    }
    let state = app.state::<AppWindowState>();
    let window = match state
        .last_focused_window()
        .and_then(|label| app.get_webview_window(&label))
        .or_else(|| app.webview_windows().into_values().next())
    {
        Some(window) => {
            if window.is_minimized().unwrap_or(false) {
                window
                    .unminimize()
                    .map_err(|error| AppError::General(error.to_string()))?;
            }
            if window.label() != "main" || window.is_visible().unwrap_or(true) {
                focus_window(&window)?;
            }
            window
        }
        None => open_home_window(app)?,
    };
    if action == Some(IndicatorAction::ServerSettings) {
        request_server_settings(&state, &window)?;
    }
    Ok(())
}

fn request_server_settings<R: Runtime>(
    state: &AppWindowState,
    window: &WebviewWindow<R>,
) -> Result<(), AppError> {
    state.lock().server_settings.insert(window.label().into());
    window
        .emit_to(
            EventTarget::window(window.label()),
            EVENT_SERVER_SETTINGS,
            (),
        )
        .map_err(|error| AppError::General(error.to_string()))
}

#[cfg(target_os = "macos")]
fn set_macos_window_title(window: WebviewWindow, title: String) -> Result<(), AppError> {
    // Keep the title change and inset redraw in one main-thread callback.
    // Tao's asynchronous set_title can otherwise reset the inset afterward:
    // https://github.com/tauri-apps/tauri/issues/13044
    window
        .with_webview(move |webview| unsafe {
            use objc2_app_kit::{NSView, NSWindow};
            use objc2_foundation::NSString;

            // SAFETY: Tauri executes with_webview on the main thread and keeps
            // these AppKit handles alive for the duration of the callback.
            // WKWebView is an NSView subclass, so the superclass cast is valid.
            let ns_window = &*webview.ns_window().cast::<NSWindow>();
            ns_window.setTitle(&NSString::from_str(&title));

            let wk_webview = &*webview.inner().cast::<NSView>();
            let Some(parent_view) = wk_webview.superview() else {
                tracing::warn!(
                    "failed to reapply macOS traffic light position: parent view missing"
                );
                return;
            };

            // Wry stores the configured traffic-light inset on this parent view
            // and reapplies it from drawRect. Force the same draw path that a
            // native window resize triggers after AppKit has laid out the titlebar.
            parent_view.setNeedsDisplay(true);
            parent_view.displayIfNeeded();
        })
        .map_err(|error| AppError::General(error.to_string()))
}

fn emit_open_folder_to_focused_window(app: &AppHandle) -> Result<(), AppError> {
    let window = match app
        .state::<AppWindowState>()
        .last_focused_window()
        .and_then(|label| app.get_webview_window(&label))
    {
        Some(window) => {
            focus_window(&window)?;
            window
        }
        None => open_home_window(app)?,
    };
    emit_open_folder_request(&window)
}

fn emit_open_folder_request<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), AppError> {
    window
        .emit_to(EventTarget::window(window.label()), EVENT_OPEN_FOLDER, ())
        .map_err(|error| AppError::General(error.to_string()))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
struct RecentProject {
    id: String,
    label: String,
    last_opened: Option<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn sort_recent_projects(projects: &mut [RecentProject]) {
    projects.sort_by(|a, b| {
        b.last_opened
            .cmp(&a.last_opened)
            .then_with(|| a.label.cmp(&b.label))
    });
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn project_window_label(project_id: &str) -> String {
    let safe = project_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("project-{safe}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn indicator_launch_requests_home_without_changing_normal_restore() {
        let state = AppWindowState::new();
        assert_eq!(indicator_action(["svode"]), None);
        assert_eq!(
            indicator_action(["svode", "--server-settings", "remote"]),
            None
        );
        assert!(state.intent_for_window("main").is_none());
        state
            .prepare_indicator_launch("main", indicator_action(["svode", "--open-svode"]).unwrap());
        assert!(is_home(&state, "main"));
        assert!(!state.take_server_settings("main"));
        state.prepare_indicator_launch(
            "main",
            indicator_action(["svode", "--server-settings"]).unwrap(),
        );
        assert!(is_home(&state, "main"));
        assert!(state.take_server_settings("main"));
        assert!(!state.take_server_settings("main"));
    }

    #[test]
    fn server_settings_reaches_one_window_without_rebinding_or_replaying_after_close() {
        use tauri::Listener;
        let app = tauri::test::mock_app();
        let state = AppWindowState::new();
        let first = WebviewWindowBuilder::new(&app, "first", WebviewUrl::default())
            .build()
            .unwrap();
        let second = WebviewWindowBuilder::new(&app, "second", WebviewUrl::default())
            .build()
            .unwrap();
        state.bind_project("second", "project", WindowView::Project);
        first
            .as_ref()
            .window()
            .listen(EVENT_SERVER_SETTINGS, |_| panic!("wrong window"));
        request_server_settings(&state, &second).unwrap();
        assert!(!state.take_server_settings("first"));
        assert!(state.take_server_settings("second"));
        let (sent, received) = std::sync::mpsc::channel();
        second
            .as_ref()
            .window()
            .listen(EVENT_SERVER_SETTINGS, move |_| sent.send(()).unwrap());
        request_server_settings(&state, &second).unwrap();
        assert!(received.try_recv().is_ok());
        assert_eq!(
            state.binding_for("second", "project"),
            WindowBinding::Unchanged
        );
        state.remove_window("second");
        assert!(!state.take_server_settings("second"));
    }

    #[test]
    fn open_folder_request_reaches_only_its_window() {
        use std::sync::mpsc;
        use tauri::Listener;

        let app = tauri::test::mock_app();
        let first = WebviewWindowBuilder::new(&app, "first-project", WebviewUrl::default())
            .build()
            .unwrap();
        let second = WebviewWindowBuilder::new(&app, "second-project", WebviewUrl::default())
            .build()
            .unwrap();
        let (sent, received) = mpsc::channel();
        let first_sent = sent.clone();
        first.as_ref().window().listen(EVENT_OPEN_FOLDER, move |_| {
            first_sent.send("first").unwrap()
        });
        second
            .as_ref()
            .window()
            .listen(EVENT_OPEN_FOLDER, move |_| sent.send("second").unwrap());

        emit_open_folder_request(&second).unwrap();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["second"]);
        emit_open_folder_request(&first).unwrap();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), ["first"]);
    }

    #[test]
    fn prepared_close_guard_is_window_scoped_and_retarget_fenced() {
        let state = AppWindowState::new();
        assert_eq!(state.begin_close_guard("unbound"), None);
        assert_eq!(state.register_close_guard("one"), None);
        assert_eq!(
            state.bind_project("one", "a", WindowView::Project),
            WindowBinding::Bound { previous: None }
        );
        let Some(Some(attempt)) = state.begin_close_guard("one") else {
            panic!()
        };
        assert_eq!(state.begin_close_guard("one"), Some(Some(attempt)));
        assert!(!state.finish_close_guard("other", attempt, true));
        assert!(!state.finish_close_guard("one", attempt, false)); // cancel leaves window open
        let Some(Some(next)) = state.begin_close_guard("one") else {
            panic!()
        };
        assert_ne!(attempt, next);
        assert!(!state.finish_close_guard("one", attempt, true));
        assert_eq!(
            state.bind_project("one", "b", WindowView::Home),
            WindowBinding::Bound {
                previous: Some("a".into())
            }
        );
        assert!(!state.finish_close_guard("one", next, true)); // old draft guard cannot destroy a retargeted window
        let Some(Some(current)) = state.begin_close_guard("one") else {
            panic!()
        };
        assert_eq!(state.register_close_guard("one"), Some(current));
        assert!(state.finish_close_guard("one", current, true));
        assert!(!state.finish_close_guard("one", current, true));
        let Some(Some(pending)) = state.begin_close_guard("one") else {
            panic!()
        };
        state.remove_window("one");
        assert!(!state.finish_close_guard("one", pending, true));
        // A source that was bound before its renderer guard registered is
        // never destroyed on an unanswered request.
        state.bind_project("loading", "c", WindowView::Project);
        assert_eq!(state.begin_close_guard("loading"), Some(None));
        let waiting = state.register_close_guard("loading").unwrap();
        assert!(state.finish_close_guard("loading", waiting, true));
    }

    #[test]
    fn only_http_addresses_of_a_new_window_open_in_the_browser() {
        for address in ["https://example.com/a?b", "http://127.0.0.1:4000/"] {
            assert!(
                opens_in_browser(&tauri::Url::parse(address).unwrap()),
                "{address}"
            );
        }
        for address in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "tauri://localhost/index.html",
            "data:text/html,<p>",
            "about:blank",
            "blob:http://127.0.0.1:4000/x",
        ] {
            assert!(
                !opens_in_browser(&tauri::Url::parse(address).unwrap()),
                "{address}"
            );
        }
    }

    fn is_home(state: &AppWindowState, label: &str) -> bool {
        matches!(state.intent_for_window(label), Some(WindowOpenIntent::Home))
    }

    #[test]
    fn opening_another_project_in_a_window_rebinds_it_and_stops_the_previous() {
        let state = AppWindowState::new();
        state.bind_project("main", "project-a", WindowView::Project);

        let binding = state.bind_project("main", "project-b", WindowView::Project);

        assert_eq!(
            binding,
            WindowBinding::Bound {
                previous: Some("project-a".to_string())
            }
        );
        assert_eq!(state.project_window_label("project-a"), None);
        assert_eq!(
            state.project_window_label("project-b"),
            Some("main".to_string())
        );
    }

    #[test]
    fn home_activation_binds_the_project_and_keeps_the_home_view() {
        let state = AppWindowState::new();
        state.register_home_window("launcher-1");

        let binding = state.bind_project("launcher-1", "project-a", WindowView::Home);

        assert_eq!(binding, WindowBinding::Bound { previous: None });
        assert!(is_home(&state, "launcher-1"));
        assert_eq!(
            state.project_window_label("project-a"),
            Some("launcher-1".to_string())
        );
    }

    #[test]
    fn a_request_for_a_project_of_another_window_leaves_the_home_window_unbound() {
        let state = AppWindowState::new();
        state.register_home_window("launcher-1");
        state.bind_project("main", "project-a", WindowView::Project);

        assert_eq!(
            state.binding_for("launcher-1", "project-a"),
            WindowBinding::OtherWindow("main".to_string())
        );
        assert_eq!(
            state.binding_for("launcher-1", "project-b"),
            WindowBinding::Bound { previous: None }
        );
        assert!(is_home(&state, "launcher-1"));
        assert_eq!(
            state.project_window_label("project-a"),
            Some("main".to_string())
        );
        assert_eq!(state.project_window_label("project-b"), None);
        assert_eq!(
            state.projects_in_other_windows("launcher-1"),
            vec!["project-a".to_string()]
        );
    }

    #[test]
    fn home_activation_of_another_project_stops_the_previous_and_stays_home() {
        let state = AppWindowState::new();
        state.register_home_window("launcher-1");
        state.bind_project("launcher-1", "project-a", WindowView::Home);

        let binding = state.bind_project("launcher-1", "project-b", WindowView::Home);

        assert_eq!(
            binding,
            WindowBinding::Bound {
                previous: Some("project-a".to_string())
            }
        );
        assert!(is_home(&state, "launcher-1"));
        assert_eq!(state.project_window_label("project-a"), None);
    }

    #[test]
    fn going_home_from_a_space_keeps_the_project_bound_without_restart() {
        let state = AppWindowState::new();
        state.bind_project("main", "project-a", WindowView::Project);

        state.show_home("main");

        assert!(is_home(&state, "main"));
        assert_eq!(
            state.project_window_label("project-a"),
            Some("main".to_string())
        );
        assert_eq!(
            state.bind_project("main", "project-a", WindowView::Home),
            WindowBinding::Unchanged
        );
        assert_eq!(
            state.bind_project("main", "project-a", WindowView::Project),
            WindowBinding::Unchanged
        );
        assert!(matches!(
            state.intent_for_window("main"),
            Some(WindowOpenIntent::Project { project_id }) if project_id == "project-a"
        ));
    }

    #[test]
    fn a_project_of_another_window_is_not_rebound() {
        let state = AppWindowState::new();
        state.bind_project("project-project-a", "project-a", WindowView::Project);
        state.register_home_window("launcher-1");
        state.bind_project("launcher-1", "project-b", WindowView::Home);

        for view in [WindowView::Home, WindowView::Project] {
            assert_eq!(
                state.bind_project("launcher-1", "project-a", view),
                WindowBinding::OtherWindow("project-project-a".to_string())
            );
        }
        assert_eq!(
            state.project_window_label("project-a"),
            Some("project-project-a".to_string())
        );
        assert_eq!(
            state.project_window_label("project-b"),
            Some("launcher-1".to_string())
        );
        assert!(is_home(&state, "launcher-1"));
    }

    #[test]
    fn a_loading_project_window_holds_its_project_until_it_opens_it() {
        let state = AppWindowState::new();
        state.reserve_project_window("project-a", "project-project-a");

        assert_eq!(
            state.binding_for("launcher-1", "project-a"),
            WindowBinding::OtherWindow("project-project-a".to_string())
        );
        assert_eq!(
            state.bind_project("project-project-a", "project-a", WindowView::Project),
            WindowBinding::Bound { previous: None }
        );
        assert_eq!(
            state.binding_for("project-project-a", "project-a"),
            WindowBinding::Unchanged
        );
    }

    #[test]
    fn projects_in_other_windows_exclude_the_calling_window() {
        let state = AppWindowState::new();
        state.bind_project("launcher-1", "project-a", WindowView::Home);
        state.bind_project("project-project-b", "project-b", WindowView::Project);
        state.reserve_project_window("project-c", "project-project-c");

        assert_eq!(
            state.projects_in_other_windows("launcher-1"),
            vec!["project-b".to_string(), "project-c".to_string()]
        );
        assert_eq!(
            state.projects_in_other_windows("project-project-b"),
            vec!["project-a".to_string(), "project-c".to_string()]
        );
    }

    #[test]
    fn closing_a_window_frees_its_project() {
        let state = AppWindowState::new();
        state.bind_project("launcher-1", "project-a", WindowView::Home);
        state.focus_window("launcher-1");

        let (released, had_projects) = state.remove_window("launcher-1");

        assert_eq!(released, Some("project-a".to_string()));
        assert!(had_projects);
        assert_eq!(state.project_window_label("project-a"), None);
        assert_eq!(state.last_focused_window(), None);
        assert_eq!(
            state.bind_project("launcher-2", "project-a", WindowView::Home),
            WindowBinding::Bound { previous: None }
        );
    }

    #[test]
    fn closing_a_loading_project_window_frees_its_reservation() {
        let state = AppWindowState::new();
        state.reserve_project_window("project-a", "project-project-a");

        assert_eq!(state.remove_window("project-project-a"), (None, true));
        assert_eq!(state.project_window_label("project-a"), None);
    }

    #[test]
    fn removing_a_project_from_the_list_frees_its_window() {
        let state = AppWindowState::new();
        state.bind_project("project-project-a", "project-a", WindowView::Project);
        state.bind_project("launcher-1", "project-b", WindowView::Home);

        assert!(state.release_project("project-a"));
        assert!(state.release_project("project-b"));
        assert!(!state.release_project("project-c"));

        assert!(is_home(&state, "project-project-a"));
        assert!(is_home(&state, "launcher-1"));
        assert_eq!(
            state.binding_for("launcher-1", "project-b"),
            WindowBinding::Bound { previous: None }
        );
    }

    #[test]
    fn a_stale_window_releases_the_project_it_served() {
        let state = AppWindowState::new();
        state.bind_project("project-project-a", "project-a", WindowView::Project);

        assert_eq!(
            state.release_stale_window("project-project-a"),
            Some("project-a".to_string())
        );
        assert_eq!(state.project_window_label("project-a"), None);
    }

    fn project_view(project_id: &str) -> LastView {
        LastView::Project {
            project_id: project_id.to_string(),
        }
    }

    #[test]
    fn a_focused_window_gives_its_view_once() {
        let state = AppWindowState::new();
        state.register_home_window("launcher-1");

        state.focus_window("launcher-1");

        assert_eq!(state.view_to_remember(), Some(LastView::Home));
        assert_eq!(state.view_to_remember(), None);
    }

    #[test]
    fn the_focused_window_changing_its_view_gives_the_new_view() {
        let state = AppWindowState::new();
        state.register_home_window("launcher-1");
        state.focus_window("launcher-1");
        state.view_to_remember();

        state.bind_project("launcher-1", "project-a", WindowView::Project);
        assert_eq!(state.view_to_remember(), Some(project_view("project-a")));

        state.show_home("launcher-1");
        assert_eq!(state.view_to_remember(), Some(LastView::Home));
    }

    #[test]
    fn home_activation_keeps_the_last_view_home() {
        let state = AppWindowState::new();
        state.register_home_window("launcher-1");
        state.focus_window("launcher-1");
        state.view_to_remember();

        state.bind_project("launcher-1", "project-a", WindowView::Home);
        state.bind_project("launcher-1", "project-b", WindowView::Home);

        assert_eq!(state.view_to_remember(), None);
    }

    #[test]
    fn the_window_focused_last_wins_over_later_changes_in_other_windows() {
        let state = AppWindowState::new();
        state.bind_project("project-project-a", "project-a", WindowView::Project);
        state.register_home_window("launcher-1");
        state.focus_window("launcher-1");
        assert_eq!(state.view_to_remember(), Some(LastView::Home));

        state.focus_window("project-project-a");
        assert_eq!(state.view_to_remember(), Some(project_view("project-a")));

        state.bind_project("launcher-1", "project-b", WindowView::Project);
        assert_eq!(state.view_to_remember(), None);
    }

    #[test]
    fn closing_the_focused_window_keeps_its_view_as_the_last_view() {
        let state = AppWindowState::new();
        state.bind_project("project-project-a", "project-a", WindowView::Project);
        state.focus_window("project-project-a");
        state.view_to_remember();

        state.remove_window("project-project-a");

        assert_eq!(state.view_to_remember(), None);
    }

    #[test]
    fn a_window_without_a_view_gives_nothing_to_remember() {
        let state = AppWindowState::new();
        state.focus_window("main");

        assert_eq!(state.view_to_remember(), None);
    }

    #[test]
    fn serializes_project_window_requests_for_the_target_window() {
        let open: ProjectWindowRequest = serde_json::from_value(serde_json::json!({
            "kind": "open",
            "item": {
                "key": { "kind": "page", "path": "notes/plan.md" },
                "title": "Plan"
            }
        }))
        .expect("decode open request");
        assert!(matches!(
            &open,
            ProjectWindowRequest::Open { item } if item.title == "Plan"
        ));
        assert_eq!(
            serde_json::to_value(ProjectWindowRequest::NewChat).expect("encode new chat"),
            serde_json::json!({ "kind": "newChat" })
        );
        assert_eq!(
            serde_json::from_value::<ProjectWindowRequest>(serde_json::json!({ "kind": "focus" }))
                .expect("decode focus"),
            ProjectWindowRequest::Focus
        );
        assert_eq!(
            serde_json::from_value::<ProjectWindowRequest>(serde_json::json!({ "kind": "search" }))
                .expect("decode search"),
            ProjectWindowRequest::Search
        );
        assert_eq!(
            serde_json::to_value(ProjectWindowRequest::Search).expect("encode search"),
            serde_json::json!({ "kind": "search" })
        );
    }

    #[test]
    fn serializes_project_intent_with_camel_case_project_id() {
        let intent = WindowOpenIntent::Project {
            project_id: "project-a".to_string(),
        };

        let value = serde_json::to_value(intent).expect("serialize intent");

        assert_eq!(
            value,
            serde_json::json!({
                "kind": "project",
                "projectId": "project-a"
            })
        );
    }

    #[test]
    fn code_owned_window_defaults_match_tauri_config() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("parse Tauri config");
        let window = &config["app"]["windows"][0];

        assert_eq!(window["width"], DEFAULT_WINDOW_WIDTH);
        assert_eq!(window["height"], DEFAULT_WINDOW_HEIGHT);
        assert_eq!(window["minWidth"], MIN_WINDOW_WIDTH);
        assert_eq!(window["minHeight"], MIN_WINDOW_HEIGHT);
    }

    /// The first window takes file drops as the windows of `build_window`
    /// do on Linux: by the native handler of Tauri, which reads the paths
    /// on disk and leaves the HTML5 drags of the page to WebKitGTK.
    #[test]
    fn the_first_window_of_linux_differs_only_by_the_native_drop_handler() {
        let base: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("parse Tauri config");
        let linux: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.linux.conf.json"))
                .expect("parse Linux Tauri config");
        let mut window = base["app"]["windows"][0].clone();
        assert_eq!(window["dragDropEnabled"], false);
        window["dragDropEnabled"] = true.into();
        assert_eq!(linux, serde_json::json!({ "app": { "windows": [window] } }));
    }
}

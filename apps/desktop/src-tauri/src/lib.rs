mod actors;
mod agent_actors;
mod agent_context;
mod agent_runtime;
mod agent_setup;
mod app_windows;
mod apps;
mod attachments;
mod commands;
mod content_bridge;
mod content_export;
mod document;
mod exit_sequence;
mod external_apps;
mod files;
mod git;
mod index;
mod installation;
mod logging;
#[cfg(target_os = "macos")]
mod macos_fullscreen;
pub mod mcp;
mod media;
mod native_file_drop;
mod native_quit;
mod navigation;
mod process;
mod project_list;
mod project_runtime;
mod properties;
mod repo_path;
mod routines;
mod runtime;
mod space;
mod speech;
pub mod ssh;
mod storage;
mod terminal;
mod webview_file_drop;

use std::sync::Arc;

use tauri::Manager;

use svode_agents::host::sessions::AgentSessionHost;
use svode_runtime::error;
pub use svode_runtime::error::AppError;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    logging::init();

    tracing::info!("Starting Svode desktop app");

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            app_windows::handle_single_instance(app, args, cwd);
        }))
        .plugin(webview_file_drop::plugin())
        .manage(ssh::inspection::Attempts::default())
        .manage(svode_runtime::agent_context::state::AgentContextState::new())
        .manage(svode_runtime::agent_sessions::AgentSessionCatalog::new())
        .manage(agent_runtime::WebviewClients::default())
        .manage(Arc::new(svode_core::page::nonce::WriteNonceRegistry::new()))
        .manage(git::GitState::new())
        .manage(routines::RoutineSchedulerState::new())
        .manage(project_list::ProjectListState::new())
        .manage(app_windows::AppWindowState::new())
        .manage(native_quit::QuitCoordinator::default())
        .manage(space::settings::AppSettingsState::new())
        .manage(mcp::active::ActiveProjectState::new())
        .manage(svode_runtime::mcp::host::McpConfigState::new())
        .manage(actors::ActorCatalogState::new())
        .manage(media::MediaSourceState::new())
        .manage(svode_runtime::content_source::ContentSourceState::default())
        .manage(content_export::ExportAttempts::default())
        .manage(svode_runtime::attachment_import::AttachmentImports::default())
        .manage(attachments::managed_import::DeviceImportAttempts::default())
        .register_asynchronous_uri_scheme_protocol(
            "svode-content",
            |context, request, responder| {
                content_bridge::handle(
                    context.app_handle().clone(),
                    context.webview_label().to_owned(),
                    request,
                    responder,
                );
            },
        )
        .manage(apps::AppSourceState::new())
        .register_asynchronous_uri_scheme_protocol("svode-media", |context, request, responder| {
            media::protocol::handle_media_protocol(
                context.app_handle().clone(),
                request,
                responder,
            );
        })
        .menu(app_windows::build_initial_app_menu)
        .on_menu_event(|app, event| {
            app_windows::handle_menu_event(app, event.id().as_ref());
        })
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started {
                native_quit::invalidate_window(webview.app_handle(), webview.window().label());
                webview
                    .state::<app_windows::AppWindowState>()
                    .invalidate_close_guard(webview.window().label());
                if let Some(routes) = webview.try_state::<runtime::remote::RemoteRoutes>() {
                    routes
                        .linked
                        .release_window(webview.app_handle(), webview.window().label());
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    routes.detach_sign_in_window(webview.window().label());
                }
                webview
                    .state::<runtime::RuntimeSignals>()
                    .release(webview.label());
                if let Some(terminals) =
                    webview.try_state::<svode_runtime::terminal::TerminalManager>()
                {
                    terminals.detach_client(webview.label());
                }
                webview
                    .state::<svode_runtime::content_source::ContentSourceState>()
                    .revoke_consumer(webview.label());
                attachments::managed_import::release_consumer(
                    webview.app_handle(),
                    webview.label(),
                );
                if let Some(routes) = webview.try_state::<runtime::remote::RemoteRoutes>()
                    && let Some(route) = routes.window(webview.window().label())
                {
                    route.release_content();
                }
                agent_runtime::release_webview(webview.app_handle(), webview.label());
                webview
                    .state::<ssh::inspection::Attempts>()
                    .release_webview(webview.label());
                speech::commands::reload_webview(webview.app_handle(), webview.label());
                webview
                    .state::<apps::AppSourceState>()
                    .release_webview(webview.label());
            }
        })
        .on_window_event(|window, event| {
            let app = window.app_handle();
            app_windows::handle_window_event(app, window, event);
        })
        .setup(|app| {
            if let Ok(dir) = app.path().app_log_dir() {
                logging::open_log_files(&dir);
            }
            app.manage(runtime::identity::EmbeddedHost::new(
                app.path().app_config_dir()?,
            ));
            runtime::identity::EmbeddedHost::prepare(app.handle());
            app.manage(runtime::remote::RemoteRoutes::default());
            // The atomic cutover will construct the prepared routes here.
            // Installation fails before a dirty renderer can exist if the
            // native Quit ingress cannot be verified.
            native_quit::install(app.handle())?;
            if native_quit::enabled(app.handle()) {
                app_windows::rebuild_prepared_initial_menu(app.handle())?;
            }
            app.manage(ssh::catalog::MachineCatalog::new(
                &app.path().app_config_dir()?,
            ));
            let projects = project_runtime::ProjectRuntimeState::default();
            let runtime = projects.runtime();
            app.manage(Arc::new(routines::RoutineStoreState::from_runtime(
                runtime.routines().clone(),
            )));
            app.manage(index::IndexState::from_runtime(runtime.index().clone()));
            app.manage(index::update::IndexUpdateState::from_runtime(
                runtime.index_updates().clone(),
            ));
            app.manage(projects);
            let agent_data = app.path().app_data_dir()?;
            let agent_setup =
                svode_agents::host::AgentSetupHost::new(&agent_data, app.path().app_config_dir()?);
            agent_setup::publish_enabled_changes(app.handle().clone(), &agent_setup);
            if let Err(error) = agent_setup.seed_default_agent() {
                tracing::warn!("the initial default agent was not stored: {error}");
            }
            app.manage(agent_setup.clone());
            let agents = Arc::new(AgentSessionHost::for_installation(
                &agent_data,
                agent_setup,
                tauri::async_runtime::handle().inner().clone(),
            ));
            // Managed PTYs use the same writer registry as the ACP host.
            app.manage(svode_runtime::terminal::TerminalManager::new(
                agents.runtime().writers(),
            ));
            app.manage(routines::RoutineAcpLaunches::new(agents.clone()));
            app.manage(agents.clone());
            app.manage(git::access::RepositoryAccessState::new(
                app.handle().clone(),
            ));
            git::delivery::initialize(app.handle(), &app.path().app_config_dir()?);
            app_windows::build_main_window(app.handle())?;
            let speech = speech::SpeechState::new(
                &app.path().app_data_dir()?,
                &app.package_info().version.to_string(),
            );
            speech.refresh_measurements(speech::commands::events(app.handle()));
            app.manage(speech);
            if let Err(error) = native_file_drop::clear_materialized_file_drops(app.handle()) {
                tracing::warn!("failed to clear dropped-file cache during setup: {error}");
            }
            if let Err(error) = app_windows::rebuild_app_menu(app.handle()) {
                tracing::warn!("failed to rebuild app menu during setup: {error}");
            }
            // ACP turns in a repository hold its content versions (Stage 11 1.E).
            agents
                .runtime()
                .observe_turns(git::delivery::service(app.handle()).inner().clone());
            app.state::<routines::RoutineSchedulerState>()
                .sync(app.handle());
            app.state::<project_list::ProjectListState>()
                .follow(app.handle());
            #[cfg(target_os = "macos")]
            macos_fullscreen::install(app.handle());
            app.state::<svode_runtime::agent_sessions::AgentSessionCatalog>()
                .follow_acp_changes(tauri::async_runtime::handle().inner(), &agents);
            if !app
                .state::<runtime::remote::RemoteRoutes>()
                .is_client_only()
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let updated_from = installation::take_ownership(&handle).await;
                    mcp::commands::reconcile_clients(&handle, updated_from).await;
                });
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = mcp::ipc::start_desktop_ipc(handle).await {
                        tracing::warn!("failed to start MCP desktop IPC: {}", error.message);
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(commands::ordered::ordered_handler![
            runtime::runtime_request,
            content_export::save_content_copy,
            runtime::remote::native_intents::session_native_external,
            runtime::remote::config_repair::begin_degraded_config_repair,
            runtime::remote::config_repair::degraded_config_repair_call,
            runtime::remote::config_repair::end_degraded_config_repair,
            content_export::cancel_content_copy,
            ssh::inspection::ssh_inspect_start,
            ssh::catalog::ssh_saved_machines,
            ssh::catalog::copies::linked_project_copies,
            ssh::catalog::copies::update_linked_project_copies,
            ssh::machines::ssh_machine_status,
            ssh::machines::ssh_read_owner_profile,
            ssh::machines::ssh_update_owner_profile,
            ssh::machines::ssh_machine_disconnect,
            ssh::machines::ssh_machine_forget,
            ssh::machines::local_machine_stop,
            ssh::inspection::ssh_inspect_action,
            ssh::inspection::ssh_inspect_answer,
            ssh::inspection::ssh_inspect_cancel,
            attachments::commands::attachments_inspect_import_source,
            attachments::managed_import::attachments_import_virtual_file,
            apps::commands::app_open_owner_directory,
            apps::commands::app_open_browser,
            document::commands::document_list_external_apps,
            document::commands::document_open_external,
            document::commands::document_reveal_external,
            document::commands::html_document_local_inspect,
            document::commands::html_document_local_read,
            document::commands::html_document_local_list_external_apps,
            document::commands::html_document_local_open_external,
            document::commands::html_document_local_reveal_external,
            media::commands::media_create_local_source,
            media::commands::media_revoke_source,
            media::commands::media_list_external_apps,
            media::commands::media_open_external,
            media::commands::media_reveal_external,
            media::commands::media_local_list_external_apps,
            media::commands::media_local_open_external,
            media::commands::media_local_reveal_external,
            commands::space::get_app_preferences,
            commands::space::path_exists,
            commands::space::path_kind,
            app_windows::new_project_window,
            app_windows::open_project_window,
            app_windows::get_window_open_intent,
            app_windows::register_window_close_guard,
            native_quit::register_window_quit_guard,
            native_quit::unregister_window_quit_guard,
            native_quit::complete_window_quit_guard,
            native_quit::window_quit_guard_status,
            app_windows::complete_window_close_guard,
            app_windows::show_home_in_current_window,
            app_windows::list_projects_in_other_windows,
            app_windows::send_project_window_request,
            app_windows::set_current_window_title,
            commands::project_openers::list_project_openers,
            commands::project_openers::open_project_in_tool,
            commands::project_openers::list_artifact_apps,
            commands::project_openers::open_artifact_in_app,
            commands::project_openers::open_artifact_in_tool,
            agent_setup::commands::agent_setup_sign_in,
            agent_setup::commands::agent_setup_sign_in_attach,
            agent_setup::commands::agent_setup_sign_in_detach,
            agent_setup::commands::agent_setup_sign_in_control,
            storage::commands::read_file_for_upload,
            storage::commands::open_asset_external,
            terminal::commands::managed_terminal_resize,
            terminal::commands::managed_terminal_kill,
            terminal::commands::managed_terminal_prepare_paths,
            terminal::commands::managed_terminal_prepare_resource_paths,
            native_file_drop::native_file_drop_paths,
            native_file_drop::materialize_file_drop,
            native_file_drop::materialize_native_file_drop_paths,
            native_file_drop::native_clipboard_file_paths,
            native_file_drop::save_pasted_image,
            mcp::commands::mcp_set_active_context,
            mcp::commands::mcp_clear_active_context,
            mcp::commands::mcp_get_active_context,
            speech::commands::speech_models,
            speech::commands::speech_model_install,
            speech::commands::speech_model_cancel,
            speech::commands::speech_model_prepare,
            speech::commands::speech_model_activate,
            speech::commands::speech_model_delete,
            speech::commands::speech_language_set,
            speech::commands::speech_model_licenses,
            speech::commands::speech_dictation_owner,
            speech::commands::speech_dictated_texts,
            speech::commands::speech_dictation_start,
            speech::commands::speech_dictation_finish,
            speech::commands::speech_dictation_cancel,
            speech::commands::speech_open_system_settings,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");
    let app_handle = app.handle().clone();
    run_event_loop(
        move || {
            app.run(|app_handle, event| {
                // Every normal exit path ends in `Exit`; macOS app-menu Quit and Windows
                // File → Quit never emit `ExitRequested` (tauri#9198).
                match event {
                    tauri::RunEvent::ExitRequested { api, code, .. } => {
                        native_quit::on_exit_requested(app_handle, &api, code)
                    }
                    tauri::RunEvent::Exit => shutdown_desktop(app_handle),
                    _ => {}
                }
            });
        },
        || emergency_stop(&app_handle),
    );
}

/// Runs the event loop. A panic that ends it skips `Exit` and with it the
/// exit sequence, so before the panic goes on `emergency_stop` runs once;
/// the panic then continues with its own payload, as if never caught
/// (DF-333 R3). A panic of `emergency_stop` itself is logged and does not
/// replace the panic of the loop.
fn run_event_loop<T>(event_loop: impl FnOnce() -> T, emergency_stop: impl FnOnce()) -> T {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    match catch_unwind(AssertUnwindSafe(event_loop)) {
        Ok(value) => value,
        Err(payload) => {
            tracing::error!(
                "the desktop event loop ended in a panic; emergency stop of managed processes"
            );
            if catch_unwind(AssertUnwindSafe(emergency_stop)).is_err() {
                tracing::error!("the emergency stop of managed processes panicked");
            }
            resume_unwind(payload)
        }
    }
}

/// What the emergency stop after a panic of the event loop signals, without
/// any wait and without the waiting steps of the exit (DF-333 R3): the App
/// processes, the agent process trees and the terminal processes. The
/// speech recognizer exits by itself once its stdin closes.
fn emergency_stop(app_handle: &tauri::AppHandle) {
    let routes = app_handle.state::<runtime::remote::RemoteRoutes>();
    if routes.is_client_only() {
        routes.begin_client_exit();
        app_handle.state::<ssh::inspection::Attempts>().cancel_all();
        return;
    }
    app_handle.state::<ssh::inspection::Attempts>().cancel_all();
    app_handle
        .state::<project_runtime::ProjectRuntimeState>()
        .runtime()
        .apps()
        .kill_all();
    force_stop_managed_processes(app_handle);
}

/// The exit sequence of DF-365 R3. The main thread runs it inside `Exit`
/// and never waits for the tokio runtime: the waiting steps run on the exit
/// thread for at most `exit_sequence::WAIT_DEADLINE`.
fn shutdown_desktop(app_handle: &tauri::AppHandle) {
    if app_handle
        .state::<runtime::remote::RemoteRoutes>()
        .is_client_only()
    {
        detach_desktop_client(app_handle);
        return;
    }
    tracing::info!("running desktop shutdown sequence");
    exit_sequence::run(
        || stop_before_exit_waits(app_handle),
        exit_waiting_steps(app_handle),
        exit_sequence::WAIT_DEADLINE,
        || {
            force_stop_managed_processes(app_handle);
            if let Err(error) = native_file_drop::clear_materialized_file_drops(app_handle) {
                tracing::warn!("failed to clear dropped-file cache during exit: {error}");
            }
        },
    );
}

/// Prepared quitting only retires client connections, native recognizer and
/// temporary file drops. Server jobs, project stores and Git stay with their
/// owner; the old exit sequence remains exclusive to the embedded placement.
fn detach_desktop_client(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    exit_sequence::run(
        || {
            app.state::<runtime::remote::RemoteRoutes>()
                .begin_client_exit();
            app.state::<ssh::inspection::Attempts>().cancel_all();
        },
        vec![exit_sequence::WaitingStep::new(
            "client connections",
            move || {
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                {
                    if let Some(view) = app_handle
                        .state::<app_windows::AppWindowState>()
                        .remembered_view()
                        && let Err(error) = on_exit_thread(
                            runtime::remote::local::windows::remember_view(&app_handle, view),
                        )
                    {
                        tracing::warn!(?error, "failed to persist last client view during quit");
                    }
                    on_exit_thread(
                        app_handle
                            .state::<runtime::remote::RemoteRoutes>()
                            .detach_local_home(),
                    );
                }
                on_exit_thread(app_handle.state::<speech::SpeechState>().shutdown());
            },
        )],
        exit_sequence::WAIT_DEADLINE,
        || {
            if let Err(error) = native_file_drop::clear_materialized_file_drops(app) {
                tracing::warn!("failed to clear dropped-file cache during exit: {error}");
            }
        },
    );
}

/// What stops without any wait before the exit waits (DF-365 R3 step 1):
/// the Routine scheduler and the App processes, which get their signal.
fn stop_before_exit_waits(app_handle: &tauri::AppHandle) {
    app_handle.state::<ssh::inspection::Attempts>().cancel_all();
    app_handle
        .state::<routines::RoutineSchedulerState>()
        .stop_all();
    app_handle
        .state::<project_runtime::ProjectRuntimeState>()
        .runtime()
        .apps()
        .kill_all();
}

/// The waiting steps of the exit in their order, each with its own timeouts
/// (DF-365 R3 step 2).
fn exit_waiting_steps(app_handle: &tauri::AppHandle) -> Vec<exit_sequence::WaitingStep> {
    let step = |name, run: fn(&tauri::AppHandle)| {
        let app_handle = app_handle.clone();
        exit_sequence::WaitingStep::new(name, move || run(&app_handle))
    };
    vec![
        step("agent sessions", |app| {
            on_exit_thread(app.state::<Arc<AgentSessionHost>>().shutdown());
        }),
        step("speech recognition", |app| {
            on_exit_thread(app.state::<speech::SpeechState>().shutdown());
        }),
        step("routine outcomes", |app| {
            app.state::<routines::RoutineAcpLaunches>().record_exit();
        }),
        step("terminals", |app| {
            app.state::<svode_runtime::terminal::TerminalManager>()
                .kill_all();
        }),
        step("automatic versions", |app| {
            on_exit_thread(git::delivery::service(app).close_on_quit());
        }),
        step("autocommit flush", |app| {
            on_exit_thread(
                app.state::<Arc<svode_core::git::autocommit::AutocommitService>>()
                    .flush_all(),
            );
        }),
        step("project runtime", |app| {
            on_exit_thread(
                app.state::<project_runtime::ProjectRuntimeState>()
                    .close_all(app),
            );
        }),
    ]
}

/// Waits for `future` on the exit thread, never on the main thread.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the desktop-exit thread of the exit sequence (DF-365 R3), never on the main thread"
)]
fn on_exit_thread<F: std::future::Future>(future: F) -> F::Output {
    tauri::async_runtime::block_on(future)
}

/// Stops the agent process trees and terminal processes still running
/// without waiting for them (DF-365 R3 step 3, R4).
fn force_stop_managed_processes(app_handle: &tauri::AppHandle) {
    app_handle
        .state::<Arc<AgentSessionHost>>()
        .runtime()
        .kill_process_trees();
    app_handle
        .state::<svode_runtime::terminal::TerminalManager>()
        .force_stop_all();
}

#[cfg(test)]
mod event_loop_panic {
    use std::any::Any;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::run_event_loop;

    /// The payload of the panic the fake event loop ends in.
    #[derive(Debug, PartialEq)]
    struct LoopPanic(u32);

    /// Runs the event loop on its own thread with a fake emergency stop that
    /// counts its calls, and gives up on it, instead of hanging, when it
    /// does not end in a few seconds.
    fn run_bounded<T: Send + 'static>(
        event_loop: impl FnOnce() -> T + Send + 'static,
        emergency_stop: impl FnOnce() + Send + 'static,
    ) -> (Result<T, Box<dyn Any + Send>>, usize) {
        let stops = Arc::new(AtomicUsize::new(0));
        let counted = stops.clone();
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                run_event_loop(event_loop, move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    emergency_stop();
                })
            }));
            let _ = done_tx.send(outcome);
        });
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the event loop ends instead of hanging");
        (outcome, stops.load(Ordering::SeqCst))
    }

    fn loop_panic(payload: Box<dyn Any + Send>) -> LoopPanic {
        *payload
            .downcast::<LoopPanic>()
            .expect("the panic of the event loop goes on with its own payload")
    }

    #[test]
    fn a_panic_of_the_event_loop_stops_managed_processes_once_and_goes_on() {
        let (outcome, stops) = run_bounded::<()>(|| std::panic::panic_any(LoopPanic(333)), || {});
        assert_eq!(loop_panic(outcome.unwrap_err()), LoopPanic(333));
        assert_eq!(stops, 1);
    }

    #[test]
    fn an_event_loop_that_returns_runs_no_emergency_stop() {
        let (outcome, stops) = run_bounded(|| 7, || {});
        assert_eq!(outcome.unwrap(), 7);
        assert_eq!(stops, 0);
    }

    #[test]
    fn a_panic_of_the_emergency_stop_leaves_the_panic_of_the_event_loop() {
        let (outcome, stops) = run_bounded::<()>(
            || std::panic::panic_any(LoopPanic(333)),
            || panic!("the emergency stop failed"),
        );
        assert_eq!(loop_panic(outcome.unwrap_err()), LoopPanic(333));
        assert_eq!(stops, 1);
    }
}

#[cfg(test)]
mod shell_open_scope {
    /// What the shell plugin lets the window open with the system app: web
    /// and mail addresses and local paths of every OS, never a network share
    /// (Stage 10 `08` security).
    fn scope() -> regex::Regex {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("parse Tauri config");
        regex::Regex::new(
            config["plugins"]["shell"]["open"]
                .as_str()
                .expect("open scope"),
        )
        .expect("open scope regex")
    }

    #[test]
    fn the_system_app_opens_local_paths_of_every_os_and_no_network_share() {
        let scope = scope();
        for target in [
            "https://example.com/a",
            "http://localhost:1420",
            "mailto:me@example.com",
            "tel:+100",
            "/Users/me/a b.png",
            "/home/me/notes/",
            "/tmp/svode-pasted-images/a.png",
            r"C:\Users\me\a.png",
            r"c:\Users\me\folder\",
            "C:/Users/me/a.png",
            "file:///Users/me/a.png",
            "file:///C:/Users/me/a.png",
        ] {
            assert!(scope.is_match(target), "{target}");
        }
        for target in [
            r"\\server\share\a.png",
            "//server/share/a.png",
            r"/\server\share\a.png",
            r"\\?\UNC\server\share\a.png",
            "file://server/share/a.png",
            "file:////server/share/a.png",
            "file:///%5C%5Cserver/share/a.png",
            "javascript:alert(1)",
            "vscode://file/a",
            "relative/a.png",
            "/",
            "",
        ] {
            assert!(!scope.is_match(target), "{target}");
        }
    }
}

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
mod logging;
#[cfg(target_os = "macos")]
mod macos_fullscreen;
pub mod mcp;
mod media;
mod native_file_drop;
mod native_quit;
mod process;
mod runtime;
mod space;
mod speech;
pub mod ssh;
mod storage;
mod webview_file_drop;

use tauri::Manager;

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
        .manage(runtime::RuntimeSignals::default())
        .manage(app_windows::AppWindowState::new())
        .manage(native_quit::QuitCoordinator::default())
        .manage(space::settings::AppSettingsState::new())
        .manage(mcp::active::ActiveProjectState::new())
        .manage(media::MediaSourceState::new())
        .manage(svode_runtime::content_source::ContentSourceState::default())
        .manage(content_export::ExportAttempts::default())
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
            logging::open_app_log_files(app.handle());
            app.manage(runtime::remote::RemoteRoutes::client_only_installed(
                app.path().app_config_dir()?,
            ));
            // Installation fails before a dirty renderer can exist if the
            // native Quit ingress cannot be verified.
            native_quit::install(app.handle())?;
            app_windows::rebuild_prepared_initial_menu(app.handle())?;
            app.manage(ssh::catalog::MachineCatalog::new(
                &app.path().app_config_dir()?,
            ));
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
            #[cfg(target_os = "macos")]
            macos_fullscreen::install(app.handle());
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
            ssh::machines::local_machine_update,
            ssh::inspection::ssh_inspect_action,
            ssh::inspection::ssh_inspect_answer,
            ssh::inspection::ssh_inspect_cancel,
            attachments::commands::attachments_inspect_import_source,
            attachments::managed_import::attachments_import_virtual_file,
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
            app_windows::take_server_settings_request,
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
                    tauri::RunEvent::Exit => detach_desktop_client(app_handle),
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
/// any wait: client routes are detached and SSH inspection attempts cancelled.
/// Server jobs, project stores and Git stay with their owner. The speech
/// recognizer exits by itself once its stdin closes.
fn emergency_stop(app_handle: &tauri::AppHandle) {
    app_handle
        .state::<runtime::remote::RemoteRoutes>()
        .begin_client_exit();
    app_handle.state::<ssh::inspection::Attempts>().cancel_all();
}

/// Client quitting only retires client connections, native recognizer and
/// temporary file drops. Server jobs, project stores and Git stay with their
/// owner.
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

/// Waits for `future` on the exit thread, never on the main thread.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on the desktop-exit thread of the exit sequence (DF-365 R3), never on the main thread"
)]
fn on_exit_thread<F: std::future::Future>(future: F) -> F::Output {
    tauri::async_runtime::block_on(future)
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

//! Isolated macOS ingress probe. No windows, single-instance integration,
//! project state, or user configuration. Calls the real public AppKit
//! terminate: path twice, then the separately admitted Tauri exit.
//! Run from an isolated development checkout, not an installed app:
//! cargo run -p svode-desktop --example native_quit_probe
#[cfg(target_os = "macos")]
#[path = "../src/native_quit/macos.rs"]
mod macos;

#[cfg(target_os = "macos")]
fn main() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tauri::RunEvent;

    let calls = Arc::new(AtomicUsize::new(0));
    let received = calls.clone();
    let scheduled = Arc::new(AtomicUsize::new(0));
    let delivered = scheduled.clone();
    let mut context = tauri::generate_context!();
    context.config_mut().identifier = "app.svode.quit-guard-probe".into();
    context.config_mut().app.windows.clear();
    let app = tauri::Builder::default()
        .setup(move |app| {
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let handle = app.handle().clone();
            macos::install(move || {
                let count = received.fetch_add(1, Ordering::SeqCst) + 1;
                println!("applicationShouldTerminate cancelled request {count}");
                // Same callback→async runtime→main-thread ingress as the
                // prepared application, not an AppKit nested wait.
                let handle = handle.clone();
                let delivered = delivered.clone();
                tauri::async_runtime::spawn(async move {
                    let queued = handle.clone();
                    handle
                        .run_on_main_thread(move || {
                            let count = delivered.fetch_add(1, Ordering::SeqCst) + 1;
                            println!("Main-thread guarded request {count}");
                            if count == 2 {
                                queued.exit(0);
                            }
                        })
                        .expect("queue guarded request");
                });
            })
            .map_err(std::io::Error::other)?;
            println!("Installed hook on existing Tao delegate");
            Ok(())
        })
        .build(context)
        .expect("isolated Tao application");
    app.run(move |handle, event| match event {
        RunEvent::Ready => {
            let handle = handle.clone();
            let calls = calls.clone();
            tauri::async_runtime::spawn(async move {
                // Let the Ready callback unwind before asking AppKit to quit.
                handle.run_on_main_thread(move || {
                    let ns_app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
                    ns_app.terminate(None);
                    assert_eq!(calls.load(Ordering::SeqCst), 1);
                    ns_app.terminate(None);
                    assert_eq!(calls.load(Ordering::SeqCst), 2);
                }).expect("queue probe");
            });
        }
        RunEvent::ExitRequested { api, code, .. } => {
            if calls.load(Ordering::SeqCst) != 2 || scheduled.load(Ordering::SeqCst) != 2 || code != Some(0) {
                api.prevent_exit();
                panic!("unexpected quit before both cancellations");
            }
            println!("Tauri ExitRequested after two native cancellations");
        }
        RunEvent::Exit => {
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(scheduled.load(Ordering::SeqCst), 2);
            println!("PROBE PASS: actual AppKit terminate: cancelled; Tauri event loop survived and exited separately");
        }
        _ => {}
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("This probe requires native macOS.");
}

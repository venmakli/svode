//! Synchronous AppKit callbacks run on the calling thread only. The observer
//! owns all channels to the runtime and never crosses the native boundary.

use super::Result;
use super::ui::{Action, Menu, Update};
use std::ffi::{CString, c_char, c_void};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError};
use tokio::sync::mpsc::UnboundedSender;

unsafe extern "C" {
    fn svode_menu_run(
        ctx: *mut c_void,
        resident: bool,
        poll: unsafe extern "C" fn(*mut c_void, bool) -> *const c_char,
        action: unsafe extern "C" fn(*mut c_void, i32, u64),
    );
}

struct Bridge {
    menu: Menu,
    actions: UnboundedSender<Action>,
    updates: Receiver<Update>,
    json: CString,
}

unsafe extern "C" fn poll(ctx: *mut c_void, opening: bool) -> *const c_char {
    // SAFETY: run passes its live, exclusively borrowed Bridge. AppKit decodes
    // this JSON immediately, before the next callback can replace it.
    let bridge = unsafe { &mut *ctx.cast::<Bridge>() };
    let frame = if opening {
        bridge.menu.open();
        serde_json::json!({"Menu": bridge.menu.render(), "icon": bridge.menu.labels.icon})
    } else {
        match bridge.updates.try_recv() {
            Ok(Update::Menu {
                summary,
                icon,
                reveal,
            }) => {
                bridge.menu.summary = summary;
                serde_json::json!({"Menu": bridge.menu.render(), "icon": icon, "reveal": reveal})
            }
            Ok(Update::Dialog { id, prompt }) => serde_json::json!({"id": id, "prompt": prompt}),
            Ok(Update::Dismiss) => serde_json::json!("Dismiss"),
            Err(TryRecvError::Empty) => return c"".as_ptr(),
            Err(TryRecvError::Disconnected) => return std::ptr::null(),
        }
    };
    let Ok(text) = CString::new(frame.to_string()) else {
        return std::ptr::null();
    };
    bridge.json = text;
    bridge.json.as_ptr()
}

unsafe extern "C" fn action(ctx: *mut c_void, command: i32, id: u64) {
    // SAFETY: the same main-thread call boundary as poll.
    let bridge = unsafe { &*ctx.cast::<Bridge>() };
    let event = match command {
        1 => Action::Refresh,
        2 => Action::Open,
        3 => Action::Settings,
        4 => Action::Stop,
        5 => Action::Cancel(id),
        6 => Action::Confirm(id),
        _ => return,
    };
    let _ = bridge.actions.send(event);
}

pub(super) fn run(
    menu: Menu,
    resident: bool,
    actions: UnboundedSender<Action>,
    updates: Receiver<Update>,
) -> Result<()> {
    let mut bridge = Bridge {
        menu,
        actions,
        updates,
        json: CString::default(),
    };
    // SAFETY: AppKit only invokes the callbacks synchronously on this thread
    // and removes its timer and observers before the outer call returns.
    unsafe {
        svode_menu_run((&raw mut bridge).cast(), resident, poll, action);
    }
    Ok(())
}

fn bundle_for(binaries: &Path, home: &Path) -> Option<std::path::PathBuf> {
    let bundle = binaries.parent()?.parent()?;
    (binaries == bundle.join("Contents/MacOS")
        && (bundle == Path::new("/Applications/Svode.app")
            || bundle == home.join("Applications/Svode.app")))
    .then(|| bundle.to_owned())
}

pub(super) fn open_desktop(settings: bool) -> Result<()> {
    let layout = svode_install::Layout::user()?;
    let home = svode_install::effective_home()?;
    let bundle = layout
        .active()
        .and_then(|runtime| runtime.record.binaries)
        .and_then(|dir| bundle_for(&dir, &home))
        .or_else(|| {
            // A one-shot check can also come from a newly installed app
            // before the Desktop has published its first generation.
            let file = std::env::current_exe().ok()?;
            bundle_for(file.parent()?, &home)
        })
        .ok_or("No installed Desktop")?;
    let binary = bundle.join("Contents/MacOS/svode-desktop");
    if std::fs::canonicalize(&binary)? != binary {
        return Err("Invalid installed Desktop path".into());
    }
    // A second process hands off its arguments through the normal instance
    // guard. LaunchServices owns its lifetime independently of the indicator.
    let status = Command::new("/usr/bin/open")
        .args(["-n", "-a"])
        .arg(bundle)
        .arg("--args")
        .arg(if settings {
            "--server-settings"
        } else {
            "--open-svode"
        })
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err("Desktop did not launch".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_callbacks_preserve_dialog_id_and_distinguish_idle_from_exit() {
        let (actions, mut inbox) = tokio::sync::mpsc::unbounded_channel();
        let (sender, updates) = std::sync::mpsc::channel();
        let root = tempfile::tempdir().unwrap();
        let mut bridge = Bridge {
            menu: Menu::new(root.path().to_owned()),
            actions,
            updates,
            json: CString::default(),
        };
        let ctx = (&raw mut bridge).cast();
        let ru = &super::super::ui::RU;
        let prompt = super::super::ui::Prompt {
            title: ru.question,
            message: "question".into(),
            work: Some("◆ files \n new\0".into()),
            cancel: ru.cancel,
            confirm: ru.confirm,
            ok: ru.ok,
        };
        sender
            .send(Update::Dialog {
                id: Some(17),
                prompt: prompt.clone(),
            })
            .unwrap();
        // SAFETY: this test is a synchronous caller with the same lifetime as run.
        unsafe {
            let frame = std::ffi::CStr::from_ptr(poll(ctx, false));
            let json = serde_json::from_slice::<serde_json::Value>(frame.to_bytes()).unwrap();
            assert_eq!(json, serde_json::json!({"id":17, "prompt":prompt}));
            assert!(std::ffi::CStr::from_ptr(poll(ctx, false)).is_empty());
            action(ctx, 5, 17);
            action(ctx, 6, 18);
            action(ctx, 7, 18);
            assert_eq!(inbox.try_recv().unwrap(), Action::Cancel(17));
            assert_eq!(inbox.try_recv().unwrap(), Action::Confirm(18));
            assert!(inbox.try_recv().is_err());
            drop(sender);
            assert!(poll(ctx, false).is_null());
        }
    }

    #[test]
    fn appkit_uses_the_open_language_for_updates_and_the_latest_icon() {
        use super::super::ui::{EN, RU};
        let (actions, _) = tokio::sync::mpsc::unbounded_channel();
        let (sender, updates) = std::sync::mpsc::channel();
        let root = tempfile::tempdir().unwrap();
        let mut bridge = Bridge {
            menu: Menu::new(root.path().to_owned()),
            actions,
            updates,
            json: CString::default(),
        };
        let ctx = (&raw mut bridge).cast();
        // SAFETY: poll is synchronous; decode before the next call.
        let event = |opening| unsafe {
            let frame = std::ffi::CStr::from_ptr(poll(ctx, opening));
            serde_json::from_slice::<serde_json::Value>(frame.to_bytes()).unwrap()
        };
        assert_eq!(event(true)["Menu"]["labels"]["open"], EN.open);
        std::fs::write(
            root.path().join("settings.json"),
            r#"{"appearance":{"language":"ru"}}"#,
        )
        .unwrap();
        sender
            .send(Update::Menu {
                summary: svode_runtime::local::observation::menu::MenuSummary::checking(),
                icon: RU.icon,
                reveal: false,
            })
            .unwrap();
        let update = event(false);
        assert_eq!(update["icon"], RU.icon);
        assert_eq!(update["Menu"]["rows"][1], EN.checking);
        let opened = event(true);
        assert_eq!(opened["Menu"]["labels"]["open"], RU.open);
        assert_eq!(opened["Menu"]["rows"][1], RU.checking);
    }

    #[test]
    fn only_installed_bundles_are_activation_targets() {
        let home = Path::new("/Users/example");
        for bin in [
            "/Applications/Svode.app/Contents/MacOS",
            "/Users/example/Applications/Svode.app/Contents/MacOS",
        ] {
            assert!(bundle_for(Path::new(bin), home).is_some());
        }
        for bin in [
            "/Users/other/Applications/Svode.app/Contents/MacOS",
            "/Volumes/Svode/Svode.app/Contents/MacOS",
            "/tmp/Svode.app/Contents/MacOS",
            "/Applications/Svode.app/bin/x",
        ] {
            assert!(bundle_for(Path::new(bin), home).is_none());
        }
    }
}

//! Synchronous AppKit callbacks run on the calling thread only. The observer
//! owns all channels to the runtime and never crosses the native boundary.

use super::Result;
use super::ui::{Action, Labels, Update};
use std::ffi::{CString, c_char, c_void};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError};
use tokio::sync::mpsc::UnboundedSender;

unsafe extern "C" {
    fn svode_menu_russian() -> bool;
    fn svode_menu_run(
        ctx: *mut c_void,
        resident: bool,
        labels: *const c_char,
        poll: unsafe extern "C" fn(*mut c_void) -> *const c_char,
        action: unsafe extern "C" fn(*mut c_void, i32, u64),
    );
}

pub(super) fn russian() -> bool {
    // SAFETY: reads Foundation locale inside its own autorelease pool.
    unsafe { svode_menu_russian() }
}

struct Bridge {
    actions: UnboundedSender<Action>,
    updates: Receiver<Update>,
    json: CString,
}

unsafe extern "C" fn poll(ctx: *mut c_void) -> *const c_char {
    // SAFETY: run passes its live, exclusively borrowed Bridge. AppKit decodes
    // this JSON immediately, before the next callback can replace it.
    let bridge = unsafe { &mut *ctx.cast::<Bridge>() };
    match bridge.updates.try_recv() {
        Ok(update) => {
            let Ok(json) = serde_json::to_vec(&update) else {
                return std::ptr::null();
            };
            let Ok(text) = CString::new(json) else {
                return std::ptr::null();
            };
            bridge.json = text;
            bridge.json.as_ptr()
        }
        Err(TryRecvError::Empty) => c"".as_ptr(),
        Err(TryRecvError::Disconnected) => std::ptr::null(),
    }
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
    resident: bool,
    actions: UnboundedSender<Action>,
    updates: Receiver<Update>,
) -> Result<()> {
    let labels = CString::new(serde_json::to_vec(&Labels::default())?)?;
    let mut bridge = Bridge {
        actions,
        updates,
        json: CString::default(),
    };
    // SAFETY: AppKit only invokes the callbacks synchronously on this thread
    // and removes its timer and observers before the outer call returns.
    unsafe {
        svode_menu_run(
            (&raw mut bridge).cast(),
            resident,
            labels.as_ptr(),
            poll,
            action,
        );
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
        let mut bridge = Bridge {
            actions,
            updates,
            json: CString::default(),
        };
        let ctx = (&raw mut bridge).cast();
        let confirm = Update::Confirm {
            id: 17,
            title: "title".into(),
            message: "question".into(),
            work: "◆ files \n new\0".into(),
        };
        sender.send(confirm.clone()).unwrap();
        // SAFETY: this test is a synchronous caller with the same lifetime as run.
        unsafe {
            let frame = std::ffi::CStr::from_ptr(poll(ctx));
            let json = serde_json::from_slice::<serde_json::Value>(frame.to_bytes()).unwrap();
            assert_eq!(json, serde_json::to_value(confirm).unwrap());
            assert!(std::ffi::CStr::from_ptr(poll(ctx)).is_empty());
            action(ctx, 5, 17);
            action(ctx, 6, 18);
            action(ctx, 7, 18);
            assert_eq!(inbox.try_recv().unwrap(), Action::Cancel(17));
            assert_eq!(inbox.try_recv().unwrap(), Action::Confirm(18));
            assert!(inbox.try_recv().is_err());
            drop(sender);
            assert!(poll(ctx).is_null());
        }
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

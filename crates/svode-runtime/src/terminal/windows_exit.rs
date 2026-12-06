//! ConPTY keeps its output pipe alive while the pseudoconsole handle is
//! open, unlike the Unix PTY slave. Observe the exact child independently
//! so a natural exit can close the pseudoconsole and let the reader settle.

use std::collections::HashMap;
use std::io;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::sync::{Arc, Mutex};
use std::thread;

use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    System::Threading::{INFINITE, WaitForSingleObject},
};

use super::TerminalProcess;
use crate::error::AppError;

pub(super) fn follow(
    sessions: Arc<Mutex<HashMap<String, TerminalProcess>>>,
    pty_id: &str,
) -> Result<(), AppError> {
    let child = {
        let owned = sessions.lock().unwrap();
        let Some(process) = owned.get(pty_id) else {
            // The reader already observed and retired this terminal.
            return Ok(());
        };
        let raw = process
            .child
            .as_raw_handle()
            .ok_or_else(|| AppError::General("The ConPTY child has no process handle".into()))?;
        // SAFETY: the child remains in the locked owner until the exact
        // process handle is duplicated. No lookup by a recyclable PID.
        unsafe { BorrowedHandle::borrow_raw(raw) }.try_clone_to_owned()?
    };

    let pty_id = pty_id.to_string();
    thread::Builder::new()
        .name(format!("terminal-child-exit-{pty_id}"))
        .spawn(move || {
            // SAFETY: the owned process handle remains valid until this
            // observation ends. No sessions lock is held while waiting.
            if unsafe { WaitForSingleObject(child.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
                tracing::warn!(pty_id, error = %io::Error::last_os_error(), "Could not observe ConPTY child exit");
                return;
            }

            let master = {
                let mut owned = sessions.lock().unwrap();
                let Some(process) = owned.get_mut(&pty_id) else {
                    // Explicit Stop or the normal reader has already retired
                    // the only owner. Its path closes the master instead.
                    return;
                };
                process.input.close();
                process.master.take()
            };
            // ClosePseudoConsole may wait for its final output to be read.
            // The independent reader is still draining, and the original
            // process/work/project claims stay in the map for its settlement.
            // Dropping the master under the sessions lock would block the
            // reader or a concurrent Stop.
            drop(master);
        })
        .map(|_| ())
        .map_err(|error| AppError::General(format!("Failed to observe ConPTY child exit: {error}")))
}

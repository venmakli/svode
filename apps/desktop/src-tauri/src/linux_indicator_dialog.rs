//! Short-lived GTK presentation for the Linux tray. The indicator keeps the
//! confirmation token. This process never initializes Tauri or joins a server.

use gtk::glib::{self, ControlFlow, IOCondition};
use gtk::prelude::*;
use gtk::{Dialog, Label, ResponseType, ScrolledWindow, TextView, WrapMode};
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::fd::AsRawFd;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Prompt {
    title: String,
    message: String,
    work: Option<String>,
    cancel: String,
    confirm: String,
    ok: String,
}

fn read_prompt(input: impl BufRead) -> io::Result<Prompt> {
    // Allow room for JSON escaping around the observer's 8 MiB inventory.
    let mut line = String::new();
    input.take(16 * 1024 * 1024).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_str(&line).map_err(io::Error::other)
}

pub(super) fn run_if_requested() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != "--server-indicator-dialog" {
        return None;
    }
    Some(i32::from(args.next().is_some() || run().is_err()))
}

fn run() -> io::Result<()> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let prompt = read_prompt(stdin.lock())?;
    gtk::init().map_err(io::Error::other)?;
    let dialog = Dialog::new();
    dialog.set_title(&prompt.title);
    dialog.set_default_size(480, -1);
    let content = dialog.content_area();
    content.set_border_width(16);
    content.set_spacing(12);
    let message = Label::new(Some(&prompt.message));
    message.set_line_wrap(true);
    message.set_xalign(0.0);
    content.pack_start(&message, false, false, 0);

    let initial_focus = if let Some(work) = &prompt.work {
        let inventory = TextView::new();
        inventory.set_editable(false);
        inventory.set_accepts_tab(false);
        inventory.set_wrap_mode(WrapMode::WordChar);
        inventory
            .buffer()
            .ok_or(io::ErrorKind::InvalidData)?
            .set_text(work);
        let scroll = ScrolledWindow::default();
        scroll.set_min_content_height(180);
        scroll.add(&inventory);
        content.pack_start(&scroll, true, true, 0);
        let cancel = dialog.add_button(&prompt.cancel, ResponseType::Cancel);
        let stop = dialog.add_button(&prompt.confirm, ResponseType::Accept);
        stop.style_context()
            .add_class(gtk::STYLE_CLASS_DESTRUCTIVE_ACTION);
        dialog.set_default_response(ResponseType::Cancel);
        cancel
    } else {
        let ok = dialog.add_button(&prompt.ok, ResponseType::Ok);
        dialog.set_default_response(ResponseType::Ok);
        ok
    };

    // The indicator keeps the writer open for the lifetime of this request.
    let owner = dialog.clone();
    glib::source::unix_fd_add_local(
        stdin.as_raw_fd(),
        IOCondition::HUP | IOCondition::ERR | IOCondition::NVAL,
        move |_, _| {
            owner.response(ResponseType::Cancel);
            ControlFlow::Break
        },
    );
    dialog.show_all();
    initial_focus.grab_focus();
    if dialog.run() == ResponseType::Accept && prompt.work.is_some() {
        io::stdout().lock().write_all(b"confirm\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_requires_a_complete_line_and_preserves_every_entry() {
        let line = br#"{"title":"Stop?","message":"Review","work":"first\nsecond","cancel":"Cancel","confirm":"Stop","ok":"OK"}
"#;
        assert!(read_prompt(&line[..line.len() - 1]).is_err());
        let prompt = read_prompt(&line[..]).unwrap();
        assert_eq!(prompt.work.as_deref(), Some("first\nsecond"));
    }
}

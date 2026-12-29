//! StatusNotifierItem is hosted by the user's panel. Only the aggregate menu
//! is public on D-Bus. A private pipe carries the inventory to a GTK dialog.

use super::Result;
use super::ui::{Action, Labels, Update, tr};
use futures_util::StreamExt;
use ksni::{Icon, MenuItem, Tray, TrayMethods, menu::StandardItem};
use std::io::{self, Cursor};
use std::path::Path;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const DESKTOP: &str = "/usr/bin/svode-desktop";
const DIALOG: &str = "--server-indicator-dialog";

// A systemd user service can predate graphical login. Subscribe before checking
// the current owner so the first panel registration cannot slip past us.
pub(super) async fn wait_for_tray() -> bool {
    let Ok(connection) = zbus::Connection::session().await else {
        return false;
    };
    let Ok(bus) = zbus::fdo::DBusProxy::new(&connection).await else {
        return false;
    };
    let Ok(mut changes) = bus
        .receive_name_owner_changed_with_args(&[(0, WATCHER)])
        .await
    else {
        return false;
    };
    let name = zbus::names::BusName::try_from(WATCHER).expect("valid watcher name");
    while let Ok(owned) = bus.name_has_owner(name.clone()).await {
        if owned {
            return true;
        }
        if changes.next().await.is_none() {
            break;
        }
    }
    false
}

pub(super) fn russian() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .is_some_and(|locale| locale.split(['_', '.', '@']).next() == Some("ru"))
}

fn icon() -> Result<Icon> {
    let png = include_bytes!("../../../../../apps/desktop/src-tauri/icons/32x32.png");
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info()?;
    let mut data = vec![0; 32 * 32 * 4];
    let frame = reader.next_frame(&mut data)?;
    if (frame.width, frame.height, frame.color_type, frame.bit_depth)
        != (32, 32, png::ColorType::Rgba, png::BitDepth::Eight)
    {
        return Err("Invalid Svode icon".into());
    }
    // StatusNotifierItem uses ARGB in network byte order.
    for pixel in data.chunks_exact_mut(4) {
        pixel.rotate_right(1);
    }
    Ok(Icon {
        width: 32,
        height: 32,
        data,
    })
}

struct Indicator {
    actions: UnboundedSender<Action>,
    labels: Labels,
    icon: Icon,
    rows: Vec<String>,
    retry: bool,
    stop: bool,
    pending: bool,
    error: bool,
}

impl Indicator {
    fn new(actions: UnboundedSender<Action>) -> Result<Self> {
        Ok(Self {
            actions,
            labels: Labels::default(),
            icon: icon()?,
            rows: vec![],
            retry: false,
            stop: false,
            pending: false,
            error: false,
        })
    }

    fn command(&self, label: &str, action: Action) -> MenuItem<Self> {
        StandardItem {
            label: label.into(),
            enabled: !self.pending && (action != Action::Stop || self.stop),
            activate: Box::new(move |tray: &mut Self| {
                if tray.pending || (action == Action::Stop && !tray.stop) {
                    return;
                }
                tray.pending = action == Action::Stop;
                tray.error = false;
                let _ = tray.actions.send(action);
            }),
            ..Default::default()
        }
        .into()
    }
}

impl Tray for Indicator {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "svode-server".into()
    }

    fn title(&self) -> String {
        self.labels.icon.into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.title(),
            ..Default::default()
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![self.icon.clone()]
    }

    fn menu_about_to_show(&mut self) {
        let _ = self.actions.send(Action::Refresh);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let row = |label: &str| {
            StandardItem {
                label: label.into(),
                enabled: false,
                ..Default::default()
            }
            .into()
        };
        let mut items: Vec<_> = self.rows.iter().map(|text| row(text)).collect();
        if self.error {
            items.push(row(tr(
                "Could not display the dialog",
                "Не удалось показать диалог",
            )));
        }
        if self.retry {
            items.push(self.command(self.labels.retry, Action::Refresh));
        }
        items.extend([
            MenuItem::Separator,
            self.command(self.labels.open, Action::Open),
            self.command(self.labels.settings, Action::Settings),
            MenuItem::Separator,
            self.command(self.labels.stop, Action::Stop),
        ]);
        items
    }
}

// Use the current graphical environment of the user manager even if the
// server was started before login. Desktop must outlive the server's unit.
fn desktop_command(flag: &str) -> io::Result<Command> {
    let path = Path::new(DESKTOP);
    if path.canonicalize()? != path || !path.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut command = if std::env::var_os("INVOCATION_ID").is_some() {
        let mut unit = Command::new("/usr/bin/systemd-run");
        unit.args([
            "--user",
            "--quiet",
            "--collect",
            "--no-ask-password",
            "--property=Type=exec",
        ]);
        if flag == DIALOG {
            unit.arg("--pipe");
        }
        unit.arg("--").arg(path);
        unit
    } else {
        Command::new(path)
    };
    command.arg(flag).stderr(Stdio::null());
    Ok(command)
}

pub(super) async fn open_desktop(settings: bool) -> Result<()> {
    let flag = if settings {
        "--server-settings"
    } else {
        "--open-svode"
    };
    let mut command = desktop_command(flag)?;
    let managed = command.as_std().get_program() != DESKTOP;
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).spawn()?;
    if managed {
        // Type=exec reports whether systemd could actually start Desktop.
        if !child.wait().await?.success() {
            return Err("Failed to start Desktop in the user session".into());
        }
    } else {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
    Ok(())
}

async fn dialog(title: String, message: String, work: Option<String>) -> io::Result<bool> {
    let labels = Labels::default();
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "title": title, "message": message, "work": work,
        "cancel": labels.cancel, "confirm": labels.confirm, "ok": labels.ok,
    }))?;
    bytes.push(b'\n');
    let mut child = desktop_command(DIALOG)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    // Keep the writer until the dialog exits. Dismissal or owner death
    // closes it, including when systemd-run has already passed it to GTK.
    let mut input = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    input.write_all(&bytes).await?;
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(io::Error::other("Could not display the server dialog"));
    }
    Ok(output.stdout == b"confirm\n")
}

pub(super) async fn run(
    actions: UnboundedSender<Action>,
    mut updates: UnboundedReceiver<Update>,
) -> Result<()> {
    let tray = Indicator::new(actions.clone())?.spawn().await?;
    let mut dialogs = JoinSet::new();
    loop {
        tokio::select! {
            update = updates.recv() => match update {
                Some(Update::Menu { rows, retry, stop, .. }) => {
                    if tray.update(|item| {
                        item.rows = rows;
                        item.retry = retry;
                        item.stop = stop;
                    }).await.is_none() {
                        break;
                    }
                }
                Some(Update::Dismiss) => {
                    dialogs.shutdown().await;
                    tray.update(|item| item.pending = false).await;
                }
                Some(Update::Confirm { id, title, message, work }) => {
                    dialogs.spawn(async move { (Some(id), dialog(title, message, Some(work)).await) });
                }
                Some(Update::Notice(message)) => {
                    tray.update(|item| item.pending = true).await;
                    dialogs.spawn(async move { (None, dialog(Labels::default().icon.into(), message, None).await) });
                }
                None => break,
            },
            Some(result) = dialogs.join_next(), if !dialogs.is_empty() => {
                let (id, reply) = result?;
                let confirmed = matches!(reply, Ok(true)) && id.is_some();
                if let Some(id) = id {
                    actions.send(if confirmed { Action::Confirm(id) } else { Action::Cancel(id) })?;
                }
                tray.update(|item| {
                    item.pending = confirmed;
                    item.error = reply.is_err();
                }).await;
            }
        }
    }
    tray.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn tray_exposes_the_transparent_gold_desktop_mark_in_argb_order() {
        let icon = icon().unwrap();
        assert_eq!((icon.width, icon.height), (32, 32));
        assert_eq!(icon.data.len(), 32 * 32 * 4);
        assert!(icon.data.chunks_exact(4).any(|pixel| pixel[0] == 0));
        assert!(icon.data.chunks_exact(4).any(|pixel| {
            let [alpha, red, green, blue] = *pixel else {
                unreachable!()
            };
            alpha == 255 && red > 240 && (175..205).contains(&green) && blue < 15
        }));
    }

    #[test]
    fn tray_opens_the_menu_and_only_requests_stop_once_for_an_available_target() {
        let (actions, mut inbox) = unbounded_channel();
        let mut tray = Indicator::new(actions).unwrap();
        tray.menu_about_to_show();
        assert_eq!(inbox.try_recv().unwrap(), Action::Refresh);
        let stop = |tray: &Indicator| match tray.menu().pop().unwrap() {
            MenuItem::Standard(item) => item,
            _ => panic!("missing stop item"),
        };
        assert!(!stop(&tray).enabled);
        (stop(&tray).activate)(&mut tray);
        assert!(inbox.try_recv().is_err());
        tray.stop = true;
        let item = stop(&tray);
        assert!(item.enabled);
        (item.activate)(&mut tray);
        (item.activate)(&mut tray);
        assert_eq!(inbox.try_recv().unwrap(), Action::Stop);
        assert!(inbox.try_recv().is_err());
        assert!(!stop(&tray).enabled);
    }
}

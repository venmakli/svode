//! Single serialized owner of observer requests. No native callback waits for
//! an observation, talks to a server, or keeps the confirmation token.

use super::ui::{self, Action, Update, tr};
use super::{Result, SHOW, guard_installation_command, native};
use std::io::{self, Write};
use std::path::Path;
#[cfg(not(target_os = "linux"))]
use std::sync::mpsc::Sender;
use std::time::Duration;
use svode_runtime::local::observation::menu::{MenuSummary, StopDialog, StopStep};
use svode_runtime::local::observation::{ServerObserver, ServerState};
use tokio::sync::mpsc;
#[cfg(target_os = "linux")]
use tokio::sync::mpsc::UnboundedSender as Sender;

#[derive(Default)]
struct Confirmation {
    id: u64,
    dialog: Option<StopDialog>,
}

impl Confirmation {
    fn take(&mut self, id: u64) -> Option<StopDialog> {
        if id != self.id {
            return None;
        }
        self.dialog.take()
    }

    fn show(&mut self, next: StopStep, changed: bool) -> Update {
        self.dialog = None;
        let message = match next {
            StopStep::Confirm(dialog) => {
                self.id += 1;
                let update = ui::confirmation(self.id, dialog.status(), changed);
                self.dialog = Some(dialog);
                return update;
            }
            StopStep::Replaced => tr(
                "The server changed. Check its current work before stopping.",
                "Экземпляр сервера сменился. Перед остановкой проверьте его работу.",
            ),
            StopStep::Stopped => tr("Server stopped.", "Сервер остановлен."),
            StopStep::Stopping => tr("Server is stopping…", "Сервер останавливается…"),
            StopStep::OutcomeUnknown => tr(
                "Stop result unknown. Check the server again.",
                "Результат остановки неизвестен. Проверьте сервер снова.",
            ),
            StopStep::Protected { .. } => tr(
                "The server cannot safely interrupt its work. Check active work and recovery in Server Settings.",
                "Сервер не может безопасно прервать работу. Проверьте активные задачи и восстановление в настройках сервера.",
            ),
            StopStep::Unavailable => tr(
                "Stopping is unavailable. Check the server again.",
                "Остановка недоступна. Проверьте сервер снова.",
            ),
        };
        Update::Notice(message.into())
    }
}

pub(super) async fn serve(
    config: &Path,
    expected: Option<String>,
    mut requests: mpsc::Receiver<()>,
    mut actions: mpsc::UnboundedReceiver<Action>,
    updates: Sender<Update>,
) -> Result<()> {
    let mut observer = ServerObserver::new(config.to_owned(), super::super::BUILD);
    let mut confirmation = Confirmation::default();
    let mut summary = MenuSummary::checking();
    let mut first = true;
    let mut reveal = expected.is_none();
    let mut explicit = true;
    loop {
        if explicit && !(first && reveal) {
            updates.send(ui::menu(&MenuSummary::checking(), reveal))?;
        }
        let state = if expected.is_some() || guard_installation_command().is_ok() {
            observer.refresh().await
        } else {
            ServerState::Unknown
        };
        match (&expected, &state) {
            (Some(id), ServerState::Running { snapshot, .. })
                if snapshot.instance_id.to_string() != *id =>
            {
                return Ok(());
            }
            (Some(_), ServerState::Stopped | ServerState::Unsupported) => return Ok(()),
            (None, ServerState::Running { .. }) if first && observer.show_indicator().await => {
                return Ok(());
            }
            _ => {}
        }
        if first && reveal {
            updates.send(ui::menu(&MenuSummary::checking(), true))?;
        }
        first = false;
        if let Some(dialog) = &confirmation.dialog
            && let Err(step) = dialog.check(&state)
        {
            updates.send(Update::Dismiss)?;
            updates.send(confirmation.show(step, false))?;
        }
        let next = if explicit {
            super::super::menu::summary(config, &state).await
        } else {
            MenuSummary::from_state(&state, summary.login)
        };
        if explicit || next != summary {
            summary = next;
            updates.send(ui::menu(&summary, false))?;
        }
        explicit = false;
        reveal = false;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(500)),
                if expected.is_some() || confirmation.dialog.is_some() || matches!(state, ServerState::Running{..} | ServerState::Switching) => {}
            request = requests.recv(), if expected.is_some() => {
                if request.is_none() { return Ok(()); }
                reveal = true;
                explicit = true;
                io::stdout().write_all(&[SHOW])?;
                io::stdout().flush()?;
            }
            action = actions.recv() => match action {
                None => return Ok(()),
                Some(Action::Refresh) => explicit = true,
                Some(Action::Stop) => {
                    if confirmation.dialog.is_none() {
                        let step = summary.prepare_stop(&mut observer).await;
                        updates.send(confirmation.show(step, false))?;
                    }
                }
                Some(Action::Cancel(id)) => {
                    confirmation.take(id);
                }
                Some(Action::Confirm(id)) => {
                    if let Some(dialog) = confirmation.take(id) {
                        let step = dialog.confirm(&mut observer).await;
                        updates.send(confirmation.show(step, true))?;
                    }
                }
                Some(action @ (Action::Open | Action::Settings)) => {
                    let settings = action == Action::Settings;
                    #[cfg(target_os = "linux")]
                    let opened = native::open_desktop(settings).await;
                    #[cfg(not(target_os = "linux"))]
                    let opened = native::open_desktop(settings);
                    if opened.is_err() {
                        updates.send(Update::Notice(tr("Could not open Svode. Check your Desktop installation.", "Не удалось открыть Svode. Проверьте установку приложения.").into()))?;
                    } else if expected.is_none() {
                        return Ok(());
                    }
                }
            },
        }
    }
}

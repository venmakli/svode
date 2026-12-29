//! Single serialized owner of observer requests. No native callback waits for
//! an observation, talks to a server, or keeps the confirmation token.

use super::ui::{self, Action, Labels, Update};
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

    fn show(&mut self, labels: &Labels, next: StopStep, changed: bool) -> Update {
        self.dialog = None;
        let message = match next {
            StopStep::Confirm(dialog) => {
                self.id += 1;
                let update = ui::confirmation(labels, self.id, dialog.status(), changed);
                self.dialog = Some(dialog);
                return update;
            }
            StopStep::Replaced => labels.replaced,
            StopStep::Stopped => labels.stopped_notice,
            StopStep::Stopping => labels.stopping_notice,
            StopStep::OutcomeUnknown => labels.outcome_unknown,
            StopStep::Protected { .. } => labels.protected,
            StopStep::Unavailable => labels.unavailable,
        };
        ui::notice(labels, message)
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
    let mut icon = ui::labels(config).icon;
    let mut first = true;
    let mut reveal = expected.is_none();
    let mut explicit = true;
    loop {
        if explicit && !(first && reveal) {
            updates.send(Update::Menu {
                summary: MenuSummary::checking(),
                icon: ui::labels(config).icon,
                reveal,
            })?;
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
            updates.send(Update::Menu {
                summary: MenuSummary::checking(),
                icon: ui::labels(config).icon,
                reveal: true,
            })?;
        }
        first = false;
        if let Some(dialog) = &confirmation.dialog
            && let Err(step) = dialog.check(&state)
        {
            updates.send(Update::Dismiss)?;
            updates.send(confirmation.show(ui::labels(config), step, false))?;
        }
        let next = if explicit {
            super::super::menu::summary(config, &state).await
        } else {
            MenuSummary::from_state(&state, summary.login)
        };
        let next_icon = ui::labels(config).icon;
        if explicit || next != summary || icon != next_icon {
            summary = next;
            icon = next_icon;
            updates.send(Update::Menu {
                summary: summary.clone(),
                icon,
                reveal: false,
            })?;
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
                        updates.send(confirmation.show(ui::labels(config), step, false))?;
                    }
                }
                Some(Action::Cancel(id)) => {
                    confirmation.take(id);
                }
                Some(Action::Confirm(id)) => {
                    if let Some(dialog) = confirmation.take(id) {
                        let step = dialog.confirm(&mut observer).await;
                        updates.send(confirmation.show(ui::labels(config), step, true))?;
                    }
                }
                Some(action @ (Action::Open | Action::Settings)) => {
                    let settings = action == Action::Settings;
                    #[cfg(target_os = "linux")]
                    let opened = native::open_desktop(settings).await;
                    #[cfg(not(target_os = "linux"))]
                    let opened = native::open_desktop(settings);
                    if opened.is_err() {
                        let labels = ui::labels(config);
                        updates.send(ui::notice(labels, labels.open_failed))?;
                    } else if expected.is_none() {
                        return Ok(());
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_use_the_dialog_language() {
        let mut dialog = Confirmation::default();
        for language in [&ui::EN, &ui::RU] {
            for (step, text) in [
                (StopStep::OutcomeUnknown, language.outcome_unknown),
                (StopStep::Stopped, language.stopped_notice),
            ] {
                let Update::Dialog { id: None, prompt } = dialog.show(language, step, false) else {
                    panic!()
                };
                assert_eq!(prompt.message, text);
                assert_eq!(prompt.title, language.icon);
                assert_eq!(prompt.ok, language.ok);
                assert_eq!(prompt.work, None);
            }
        }
    }
}

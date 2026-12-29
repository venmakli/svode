//! Text and commands shared by the native server indicators. Only the
//! confirmation, never a tooltip/status row, receives the full inventory.

use std::path::{Path, PathBuf};
use svode_protocol::RequestAddress;
use svode_runtime::lifecycle::{BootStart, LifecycleStatus, RuntimeMode, Work};
use svode_runtime::local::observation::WorkSummary;
use svode_runtime::local::observation::menu::{MenuSummary, Phase, Reason};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Refresh,
    Open,
    Settings,
    Stop,
    Cancel(u64),
    Confirm(u64),
}

pub(super) enum Update {
    Menu {
        summary: MenuSummary,
        icon: &'static str,
        reveal: bool,
    },
    Dialog {
        id: Option<u64>,
        prompt: Prompt,
    },
    Dismiss,
}

// Exact private GTK wire format. Neither the observer token nor the
// native callback id leaves the indicator process.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct Prompt {
    pub title: &'static str,
    pub message: String,
    pub work: Option<String>,
    pub cancel: &'static str,
    pub confirm: &'static str,
    pub ok: &'static str,
}

impl Prompt {
    fn new(labels: &Labels, message: String, work: Option<String>) -> Self {
        Self {
            title: if work.is_some() {
                labels.question
            } else {
                labels.icon
            },
            message,
            work,
            cancel: labels.cancel,
            confirm: labels.confirm,
            ok: labels.ok,
        }
    }
}

pub(super) fn notice(labels: &Labels, text: &str) -> Update {
    Update::Dialog {
        id: None,
        prompt: Prompt::new(labels, text.into(), None),
    }
}

include!(concat!(env!("OUT_DIR"), "/indicator.rs"));

pub(super) fn labels(config: &Path) -> &'static Labels {
    use svode_core::variables::files;
    if files::check_pending(config).is_ok()
        && let Ok(settings) = files::read(&config.join("settings.json"), false)
        && settings["appearance"]["language"].as_str() == Some("ru")
    {
        &RU
    } else {
        &EN
    }
}

// Native menus can outlive a preference change. Only the opening callback
// selects a new set of captions. Observer updates replace the facts only.
pub(super) struct Menu {
    config: PathBuf,
    pub labels: &'static Labels,
    pub summary: MenuSummary,
}

impl Menu {
    pub fn new(config: PathBuf) -> Self {
        Self {
            labels: labels(&config),
            config,
            summary: MenuSummary::checking(),
        }
    }

    pub fn open(&mut self) {
        self.labels = labels(&self.config);
    }

    pub fn render(&self) -> MenuView {
        menu(self.labels, &self.summary)
    }
}

#[derive(serde::Serialize)]
pub(super) struct MenuView {
    pub labels: &'static Labels,
    pub rows: Vec<String>,
    pub retry: bool,
    pub stop: bool,
}

fn menu(labels: &'static Labels, summary: &MenuSummary) -> MenuView {
    let mut rows = vec![labels.icon.to_string()];
    rows.push(
        match summary.phase {
            Phase::Checking => labels.checking,
            Phase::Unknown => labels.unknown,
            Phase::Stopped => labels.stopped,
            Phase::Unsupported => labels.unsupported,
            Phase::Switching => labels.switching,
            Phase::WaitingForWork => labels.waiting,
            Phase::Stopping => labels.stopping,
            Phase::Running => labels.running,
        }
        .into(),
    );

    if let Some(running) = &summary.running {
        match &running.work {
            WorkSummary::Detailed(counts) => {
                for (title, count) in [
                    (labels.agents, counts.agents),
                    (labels.routines, counts.routines),
                    (labels.terminals, counts.terminals),
                    (labels.other, counts.other),
                ] {
                    rows.push(title.replace("{count}", &count.to_string()));
                }
            }
            WorkSummary::Total { total } => {
                rows.push(labels.active.replace("{count}", &total.to_string()))
            }
        }
        rows.push(
            match running.mode {
                RuntimeMode::OnDemand => labels.on_demand,
                RuntimeMode::Permanent => labels.permanent,
            }
            .into(),
        );
        if summary.phase != Phase::Stopping {
            match running.reason {
                Reason::Connections => rows.push(labels.connected.into()),
                Reason::IdleExit => rows.push(labels.idle.into()),
                Reason::Work | Reason::Permanent | Reason::Finishing => {}
            }
            if running.reading {
                rows.push(labels.reading.into());
            }
            if running.recovery {
                rows.push(labels.recovery.into());
            }
        }
    }
    if summary.phase != Phase::Checking {
        rows.push(
            match summary.login {
                BootStart::AfterLogin => labels.login,
                BootStart::NotStarted => labels.no_login,
                BootStart::WithoutLogin if cfg!(target_os = "linux") => labels.without_login,
                BootStart::WithoutLogin | BootStart::Unknown => labels.unconfirmed,
            }
            .into(),
        );
    }
    MenuView {
        labels,
        rows,
        retry: summary.phase == Phase::Unknown,
        stop: summary.can_stop(),
    }
}

fn line(value: &str) -> String {
    value.replace(char::is_control, " ")
}

fn inventory_entry(labels: &Labels, work: &Work) -> String {
    match work {
        Work::AgentTurn {
            agent,
            session,
            cwd,
        } => {
            let mut item = format!(
                "• {} {}\n{}",
                labels.agent,
                line(agent),
                line(&cwd.to_string_lossy())
            );
            if let Some(session) = session {
                item.push('\n');
                item.push_str(&line(&session.session_id));
            }
            item
        }
        Work::Operation { operation, address } => {
            let target = match address {
                RequestAddress::Host => labels.computer.into(),
                RequestAddress::Project { project }
                | RequestAddress::Space {
                    project,
                    space_id: None,
                } => line(&project.project_id),
                RequestAddress::Space {
                    project,
                    space_id: Some(space),
                } => format!("{}\n{}", line(&project.project_id), line(space)),
            };
            format!("• {}\n{target}", line(operation))
        }
    }
}

pub(super) fn confirmation(
    labels: &Labels,
    id: u64,
    status: &LifecycleStatus,
    changed: bool,
) -> Update {
    let mut parts = Vec::new();
    if changed {
        parts.push(labels.changed);
    }
    parts.push(labels.warning);
    parts.push(match status.guarantees.mode {
        RuntimeMode::Permanent => labels.keep_service,
        RuntimeMode::OnDemand => labels.restart,
    });
    let work = if status.work.is_empty() {
        labels.empty.to_string()
    } else {
        status
            .work
            .iter()
            .map(|item| inventory_entry(labels, &item.work))
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    Update::Dialog {
        id: Some(id),
        prompt: Prompt::new(labels, parts.join(" "), Some(work)),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use svode_runtime::lifecycle::ActiveWork;
    use svode_runtime::local::observation::{Observation, ServerState, WorkCounts};

    #[test]
    fn saved_language_is_read_only_and_recovers_on_the_next_read() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("device");
        let path = config.join("settings.json");
        assert_eq!(labels(&config).icon, "Svode Server");
        assert!(!config.exists());
        std::fs::create_dir(&config).unwrap();
        assert_eq!(labels(&config).icon, EN.icon);
        assert!(!path.exists());
        for (data, expected) in [
            (r#"{"appearance":{"language":"ru","theme":2}}"#, &RU),
            (r#"{"appearance":{"language":"en"}}"#, &EN),
            (r#"{"appearance":{"language":"ru-RU"}}"#, &EN),
            (r#"{"appearance":{"language":false}}"#, &EN),
            (r#"{"appearance":{}}"#, &EN),
            (r#"{"appearance":1}"#, &EN),
            ("{", &EN),
            (r#"{"appearance":{"language":"ru"}}"#, &RU),
        ] {
            std::fs::write(&path, data).unwrap();
            assert!(std::ptr::eq(labels(&config), expected));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), data);
        }
        let marker = config.join(svode_core::variables::files::PENDING_FILE);
        std::fs::write(&marker, "").unwrap();
        assert_eq!(labels(&config).icon, EN.icon);
        std::fs::remove_file(marker).unwrap();
        assert_eq!(labels(&config).icon, "Сервер Svode");
        assert_eq!(std::fs::read_dir(&config).unwrap().count(), 1);
    }

    pub(in crate::server::indicator) fn running(counts: WorkSummary) -> ServerState {
        ServerState::Running {
            generation: "private generation".into(),
            waiting_for_update: false,
            snapshot: Observation {
                instance_id: Default::default(),
                guarantees: crate::server::foreground_spec(vec![]).guarantees,
                clients: 1,
                counts,
                reading: false,
                recovery: false,
                stopping: false,
                inventory: None,
            },
        }
    }

    #[test]
    fn each_open_pins_commands_and_rows_without_pinning_future_dialogs() {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join("settings.json");
        let mut model = Menu::new(root.path().to_owned());
        model.open();
        assert_eq!(model.render().labels.open, EN.open);
        std::fs::write(&settings, r#"{"appearance":{"language":"ru"}}"#).unwrap();
        let current = labels(root.path());
        assert_eq!(current.icon, RU.icon);
        model.summary = MenuSummary::from_state(
            &running(WorkSummary::Total { total: 4 }),
            BootStart::NotStarted,
        );
        let view = model.render();
        assert_eq!(view.labels.stop, EN.stop);
        assert!(view.stop);
        assert_eq!(view.rows[1], EN.running);
        let Update::Dialog { id: None, prompt } = notice(current, current.open_failed) else {
            panic!()
        };
        assert_eq!((prompt.title, prompt.ok), (RU.icon, RU.ok));
        assert_eq!(prompt.message, RU.open_failed);
        // Reopening must not require any change in the observed summary.
        model.open();
        let view = model.render();
        assert_eq!(view.labels.settings, RU.settings);
        assert_eq!(view.rows[1], RU.running);
        std::fs::write(&settings, r#"{"appearance":{"language":"en"}}"#).unwrap();
        model.summary = MenuSummary::from_state(&ServerState::Unknown, BootStart::Unknown);
        let view = model.render();
        assert_eq!(view.rows[1], RU.unknown);
        assert!(view.retry && !view.stop);
        assert_eq!(view.labels.retry, RU.retry);
        model.open();
        assert_eq!(model.render().labels.retry, EN.retry);
        assert_eq!(model.render().rows[1], EN.unknown);
        assert_eq!(prompt.ok, RU.ok);
    }

    #[test]
    fn presentation_never_offers_stop_without_a_target_or_invents_counts() {
        for state in [
            ServerState::Stopped,
            ServerState::Unsupported,
            ServerState::Unknown,
            ServerState::Switching,
        ] {
            let model = MenuSummary::from_state(&state, BootStart::AfterLogin);
            let MenuView {
                rows, retry, stop, ..
            } = menu(&EN, &model);
            assert!(!stop);
            assert_eq!(retry, matches!(state, ServerState::Unknown));
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0], "Svode Server");
            assert_eq!(rows[2], "Starts at login");
        }
        let state = running(WorkSummary::Detailed(WorkCounts {
            agents: 2,
            routines: 1,
            terminals: 0,
            other: 1,
        }));
        let summary = MenuSummary::from_state(&state, BootStart::NotStarted);
        let MenuView { rows, stop, .. } = menu(&EN, &summary);
        assert!(stop);
        assert!(
            rows[2].ends_with(" 2")
                && rows[3].ends_with(" 1")
                && rows[4].ends_with(" 0")
                && rows[5].ends_with(" 1")
        );
        assert!(!rows.join(" ").contains("private"));
        let summary = MenuSummary::from_state(
            &running(WorkSummary::Total { total: 4 }),
            BootStart::Unknown,
        );
        let MenuView { rows, .. } = menu(&EN, &summary);
        assert_eq!(rows.len(), 5);
        assert!(rows[2].ends_with(" 4"));
        let MenuView { rows, .. } = menu(&RU, &summary);
        assert_eq!(rows[0], "Сервер Svode");
        assert_eq!(rows[1], "Работает в фоне");
        assert_eq!(rows[2], "Всего в работе 4");
    }

    #[test]
    fn stop_inventory_keeps_every_entry_without_leaking_revision() {
        let mut status = LifecycleStatus {
            instance_id: Default::default(),
            guarantees: crate::server::foreground_spec(vec![]).guarantees,
            stopping: false,
            work: vec![],
            confirmation: "secret-revision".into(),
            shutdown_fence: None,
        };
        let Update::Dialog {
            prompt: Prompt {
                work: Some(work), ..
            },
            ..
        } = confirmation(&EN, 1, &status, false)
        else {
            panic!()
        };
        assert_eq!(work, "No active work");
        status.work = (0..1000)
            .map(|id| ActiveWork {
                id,
                work: Work::AgentTurn {
                    agent: "actor".into(),
                    cwd: format!("/project/{id}\nline").into(),
                    session: None,
                },
            })
            .collect();
        let Update::Dialog {
            id: Some(id),
            prompt,
        } = confirmation(&RU, 2, &status, true)
        else {
            panic!()
        };
        let wire = serde_json::to_value(&prompt).unwrap();
        assert!(!wire.to_string().contains("secret-revision"));
        assert_eq!(wire.as_object().unwrap().len(), 6);
        assert_eq!(wire["ok"], RU.ok);
        let Prompt {
            work: Some(work),
            title,
            message,
            cancel,
            confirm,
            ..
        } = prompt
        else {
            panic!()
        };
        assert_eq!(id, 2);
        assert_eq!((cancel, confirm), (RU.cancel, RU.confirm));
        assert_eq!(title, RU.question);
        assert!(message.starts_with(RU.changed));
        assert!(work.starts_with("• Агент actor"));
        assert_eq!(work.matches("• ").count(), 1000);
        assert!(work.ends_with("/project/999 line"));
    }
}

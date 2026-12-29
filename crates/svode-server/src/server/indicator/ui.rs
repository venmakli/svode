//! Text and commands shared by the native server indicators. Only the
//! confirmation, never a tooltip/status row, receives the full inventory.

use super::native;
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

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) enum Update {
    Menu {
        rows: Vec<String>,
        retry: bool,
        stop: bool,
        reveal: bool,
    },
    Confirm {
        id: u64,
        title: String,
        message: String,
        work: String,
    },
    Dismiss,
    Notice(String),
}

pub(super) fn tr(en: &'static str, ru: &'static str) -> &'static str {
    static RU: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *RU.get_or_init(native::russian) {
        ru
    } else {
        en
    }
}

#[derive(serde::Serialize)]
pub(super) struct Labels {
    pub icon: &'static str,
    pub open: &'static str,
    pub settings: &'static str,
    pub stop: &'static str,
    pub cancel: &'static str,
    pub confirm: &'static str,
    pub retry: &'static str,
    pub close: &'static str,
    pub ok: &'static str,
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            icon: tr("Svode Server", "Сервер Svode"),
            open: tr("Open Svode", "Открыть Svode"),
            settings: tr("Server Settings…", "Настройки сервера…"),
            stop: tr("Stop Server…", "Остановить сервер…"),
            cancel: tr("Cancel", "Отмена"),
            confirm: tr("Stop Server", "Остановить сервер"),
            retry: tr("Check Again", "Проверить снова"),
            close: tr("Close", "Закрыть"),
            ok: tr("OK", "ОК"),
        }
    }
}

pub(super) fn menu(summary: &MenuSummary, reveal: bool) -> Update {
    let mut rows = vec!["Svode Server".to_string()];
    rows.push(
        match summary.phase {
            Phase::Checking => tr("Checking…", "Проверяем…"),
            Phase::Unknown => tr("Status unknown", "Состояние неизвестно"),
            Phase::Stopped => tr("Stopped", "Остановлен"),
            Phase::Unsupported => tr(
                "This version does not report status",
                "Эта версия не передаёт состояние",
            ),
            Phase::Switching => tr("Updating…", "Идёт обновление"),
            Phase::WaitingForWork => tr(
                "Update waiting for work to finish",
                "Обновление ждёт завершения работы",
            ),
            Phase::Stopping => tr("Stopping…", "Останавливается"),
            Phase::Running => tr("Running in the background", "Работает в фоне"),
        }
        .into(),
    );

    if let Some(running) = &summary.running {
        match &running.work {
            WorkSummary::Detailed(counts) => {
                for (title, count) in [
                    (tr("Agents", "Агенты"), counts.agents),
                    (tr("Routines", "Рутины"), counts.routines),
                    (tr("Terminals", "Терминалы"), counts.terminals),
                    (tr("Other operations", "Другие операции"), counts.other),
                ] {
                    rows.push(format!("{title} {count}"));
                }
            }
            WorkSummary::Total { total } => {
                rows.push(format!("{} {total}", tr("Active work", "Всего в работе")))
            }
        }
        rows.push(
            match running.mode {
                RuntimeMode::OnDemand => tr("On demand", "По требованию"),
                RuntimeMode::Permanent => tr("Persistent service", "Постоянная служба"),
            }
            .into(),
        );
        if summary.phase != Phase::Stopping {
            match running.reason {
                Reason::Connections => {
                    rows.push(tr("Clients connected", "Есть подключения").into())
                }
                Reason::IdleExit => rows.push(
                    tr(
                        "Idle, will exit automatically",
                        "Нет работы, завершится автоматически",
                    )
                    .into(),
                ),
                Reason::Work | Reason::Permanent | Reason::Finishing => {}
            }
            if running.reading {
                rows.push(tr("Finishing a read", "Завершается чтение").into());
            }
            if running.recovery {
                rows.push(
                    tr(
                        "Recovery protection active",
                        "Действует защита восстановления",
                    )
                    .into(),
                );
            }
        }
    }
    if summary.phase != Phase::Checking {
        rows.push(
            match summary.login {
                BootStart::AfterLogin => tr("Starts at login", "Запускается при входе"),
                BootStart::NotStarted => tr("Does not start at login", "Не запускается при входе"),
                BootStart::WithoutLogin if cfg!(target_os = "linux") => {
                    tr("Starts without login", "Запускается без входа пользователя")
                }
                BootStart::WithoutLogin | BootStart::Unknown => {
                    tr("Login launch unconfirmed", "Автозапуск не подтверждён")
                }
            }
            .into(),
        );
    }
    Update::Menu {
        rows,
        retry: summary.phase == Phase::Unknown,
        stop: summary.can_stop(),
        reveal,
    }
}

fn line(value: &str) -> String {
    value.replace(char::is_control, " ")
}

fn inventory_entry(work: &Work) -> String {
    match work {
        Work::AgentTurn {
            agent,
            session,
            cwd,
        } => {
            let mut item = format!(
                "• {} {}\n{}",
                tr("Agent", "Агент"),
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
                RequestAddress::Host => tr("This computer", "Этот компьютер").into(),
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

pub(super) fn confirmation(id: u64, status: &LifecycleStatus, changed: bool) -> Update {
    let mut parts = Vec::new();
    if changed {
        parts.push(tr(
            "The work list changed. Review it again.",
            "Список изменился. Проверьте его ещё раз.",
        ));
    }
    parts.push(tr(
        "Stopping the server on this computer disconnects clients and interrupts the work below.",
        "Остановка сервера на этом компьютере отключит клиентов и прервёт работу из списка.",
    ));
    parts.push(match status.guarantees.mode {
        RuntimeMode::Permanent => tr(
            "The service setting will be kept.",
            "Настройка службы сохранится.",
        ),
        RuntimeMode::OnDemand => tr(
            "Opening a client can start the server again.",
            "При следующем открытии клиента сервер может запуститься снова.",
        ),
    });
    let work = if status.work.is_empty() {
        tr("No active work", "Нет активной работы").to_string()
    } else {
        status
            .work
            .iter()
            .map(|item| inventory_entry(&item.work))
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    Update::Confirm {
        id,
        title: tr(
            "Stop server on this computer?",
            "Остановить сервер на этом компьютере?",
        )
        .into(),
        message: parts.join(" "),
        work,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_runtime::lifecycle::ActiveWork;
    use svode_runtime::local::observation::{Observation, ServerState, WorkCounts};

    fn running(counts: WorkSummary) -> ServerState {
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
    fn presentation_never_offers_stop_without_a_target_or_invents_counts() {
        for state in [
            ServerState::Stopped,
            ServerState::Unsupported,
            ServerState::Unknown,
            ServerState::Switching,
        ] {
            let model = MenuSummary::from_state(&state, BootStart::AfterLogin);
            let Update::Menu {
                rows,
                retry,
                stop,
                reveal,
            } = menu(&model, true)
            else {
                panic!()
            };
            assert!(reveal && !stop);
            assert_eq!(retry, matches!(state, ServerState::Unknown));
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0], "Svode Server");
            assert_eq!(rows[2], tr("Starts at login", "Запускается при входе"));
        }
        let state = running(WorkSummary::Detailed(WorkCounts {
            agents: 2,
            routines: 1,
            terminals: 0,
            other: 1,
        }));
        let summary = MenuSummary::from_state(&state, BootStart::NotStarted);
        let Update::Menu { rows, stop, .. } = menu(&summary, false) else {
            panic!()
        };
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
        let Update::Menu { rows, .. } = menu(&summary, false) else {
            panic!()
        };
        assert_eq!(rows.len(), 5);
        assert!(rows[2].ends_with(" 4"));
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
        let Update::Confirm { work, .. } = confirmation(1, &status, false) else {
            panic!()
        };
        assert_eq!(work, tr("No active work", "Нет активной работы"));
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
        let event = confirmation(2, &status, true);
        assert!(
            !serde_json::to_string(&event)
                .unwrap()
                .contains("secret-revision")
        );
        let Update::Confirm { id, work, .. } = event else {
            panic!()
        };
        assert_eq!(id, 2);
        assert_eq!(work.matches("• ").count(), 1000);
        assert!(work.ends_with("/project/999 line"));
    }
}

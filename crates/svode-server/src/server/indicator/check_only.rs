//! Windows keeps the check-only presentation until its native host is wired.
use super::*;
use std::io::Write;
use svode_runtime::local::observation::{ServerObserver, ServerState, menu::Phase};

pub(in crate::server) fn run(args: impl Iterator<Item = OsString>) -> Result<ExitCode> {
    update::refuse_preparation_restart()?;
    let args = args.collect::<Vec<_>>();
    let resident = match args.as_slice() {
        [flag] if flag == "--check-server" => false,
        [flag] if flag == CHILD && !io::stdin().is_terminal() => true,
        _ => return Err("Invalid indicator arguments".into()),
    };
    let config = installed_config()?;
    let ingress = guard_installation_command();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut observer = ServerObserver::new(config.clone(), super::super::BUILD);
            match resident {
                false if ingress.is_err() => {
                    present(&config, &ServerState::Unknown, Presentation::Check).await
                }
                false => check(&config, &mut observer).await,
                true => {
                    ingress?;
                    // Hyphenated UUID from the elected host, never argv.
                    let mut expected = [0; 36];
                    io::stdin().read_exact(&mut expected)?;
                    let requests = lifetime_pipe()?;
                    if selected_image(&Layout::user()?)?.is_none() {
                        return Err("The selected generation has no indicator".into());
                    }
                    observe(
                        &config,
                        &mut observer,
                        std::str::from_utf8(&expected)?,
                        requests,
                    )
                    .await
                }
            }
        })?;
    Ok(ExitCode::SUCCESS)
}

async fn check(config: &Path, observer: &mut ServerObserver) -> Result<()> {
    let state = observer.refresh().await;
    if matches!(state, ServerState::Running { .. }) && observer.show_indicator().await {
        return Ok(());
    }
    present(config, &state, Presentation::Check).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Presentation {
    Check,
    Reveal,
    Refresh,
}

/// The same rendering boundary serves the resident icon and explicit checks.
/// No paths, inventory or previous snapshots cross the control pipe.
async fn present(config: &Path, state: &ServerState, mode: Presentation) -> Result<()> {
    // Look up next-login configuration on explicit open, never on a timer.
    if mode != Presentation::Refresh {
        let summary = super::super::menu::summary(config, state).await;
        if mode == Presentation::Check {
            println!(
                "{}",
                match summary.phase {
                    Phase::Checking => "checking",
                    Phase::Running => "running",
                    Phase::Stopped => "stopped",
                    Phase::Unsupported => "unsupported",
                    Phase::Unknown => "unknown",
                    Phase::Switching => "switching",
                    Phase::WaitingForWork => "waiting_for_work",
                    Phase::Stopping => "stopping",
                }
            );
        }
    }
    Ok(())
}

async fn observe(
    config: &Path,
    observer: &mut ServerObserver,
    expected: &str,
    mut requests: mpsc::Receiver<()>,
) -> Result<()> {
    let mut reveal = false;
    loop {
        let state = observer.refresh().await;
        match &state {
            ServerState::Running { snapshot, .. }
                if snapshot.instance_id.to_string() != expected =>
            {
                return Ok(());
            }
            ServerState::Stopped | ServerState::Unsupported => return Ok(()),
            _ => {}
        }
        let mode = if reveal {
            Presentation::Reveal
        } else {
            Presentation::Refresh
        };
        present(config, &state, mode).await?;
        if reveal {
            io::stdout().write_all(&[SHOW])?;
            io::stdout().flush()?;
        }
        reveal = tokio::select! {
            _ = sleep(Duration::from_millis(500)) => false,
            received = requests.recv() => {
                if received.is_none() {
                    return Ok(());
                }
                true
            }
        };
    }
}

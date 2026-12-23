//! Process lifetime for the installed Desktop indicator. The serving instance
//! is the only spawner. Its child owns neither the election nor a runtime
//! lease. A user-opened check can reveal that child or give a one-shot result.

use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use svode_core::process::native_sources::observe_current_native_source;
use svode_install::{InstalledPeerImage, Layout};
use svode_runtime::lifecycle::Supervisor;
use svode_runtime::local::observation::{ServerObserver, ServerState, menu::Phase};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};

use super::{Result, guard_installation_command, installed_config, update};

const CHILD: &str = "--server-indicator";
const SHOW: u8 = 1;
const BACKOFF: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
];

type Requests = mpsc::Receiver<oneshot::Sender<()>>;

pub(super) fn run(args: impl Iterator<Item = OsString>) -> Result<ExitCode> {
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
            let mut observer = ServerObserver::new(config.clone(), super::BUILD);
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

/// No resolution through PATH, the mutable app package or an updater.
/// Verify both the loaded process and the selected immutable bytes.
fn selected_image(layout: &Layout) -> Result<Option<PathBuf>> {
    let source = observe_current_native_source()?;
    let image = InstalledPeerImage::for_observation(layout)?;
    let Some(binary) = image.indicator_executable() else {
        return Ok(None);
    };
    if source.path().canonicalize()? != binary || observe_current_native_source()? != source {
        return Err("Indicator image is not the selected server".into());
    }
    Ok(Some(binary.to_owned()))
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
        let summary = super::menu::summary(config, state).await;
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

fn lifetime_pipe() -> io::Result<mpsc::Receiver<()>> {
    let (sender, receiver) = mpsc::channel(1);
    // A native event loop or a stalled read must not leave the old image
    // running after a crash or exec. Only the serving host holds the writer.
    std::thread::Builder::new()
        .name("indicator-owner".into())
        .spawn(move || {
            let mut byte = [0];
            let mut input = io::stdin().lock();
            while input.read_exact(&mut byte).is_ok() && byte[0] == SHOW {
                if matches!(
                    sender.try_send(()),
                    Err(mpsc::error::TrySendError::Closed(_))
                ) {
                    return;
                }
            }
            std::process::exit(0);
        })?;
    Ok(receiver)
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

#[cfg(target_os = "macos")]
async fn graphical_session() -> bool {
    use super::launch::Manager;
    matches!(Manager::detect().await, Ok(Manager::Aqua))
}

#[cfg(windows)]
async fn graphical_session() -> bool {
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::WSF_VISIBLE;
    let mut flags = USEROBJECTFLAGS::default();
    let mut size = 0;
    // SAFETY: the current station is borrowed. Both writable buffers live
    // through the call and the flags buffer is exactly the advertised size.
    unsafe {
        GetUserObjectInformationW(
            GetProcessWindowStation(),
            UOI_FLAGS,
            (&raw mut flags).cast(),
            size_of::<USEROBJECTFLAGS>() as u32,
            &mut size,
        ) != 0
            && flags.dwFlags & WSF_VISIBLE as u32 != 0
    }
}

fn command(binary: &Path, supervisor: Supervisor) -> Command {
    #[cfg(target_os = "macos")]
    {
        if supervisor != Supervisor::LaunchdBackground {
            return Command::new(binary);
        }
        // The user can sign in after a background launchd job started.
        let mut command = Command::new("/bin/launchctl");
        // SAFETY: geteuid has no pointer arguments.
        command
            .arg("asuser")
            .arg(unsafe { libc::geteuid() }.to_string())
            .arg(binary);
        command
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let _ = supervisor;
        let mut command = Command::new(binary);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
}

async fn spawn(command: &mut Command, instance: &str) -> io::Result<Child> {
    let mut child = command
        .arg(CHILD)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .as_mut()
        .ok_or(io::ErrorKind::BrokenPipe)?
        .write_all(instance.as_bytes())
        .await?;
    Ok(child)
}

async fn resident(child: &mut Child, requests: &mut Requests) -> io::Result<()> {
    let mut input = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut output = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    loop {
        tokio::select! {
            status = child.wait() => {
                status?;
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            request = requests.recv() => {
                let Some(request) = request else { return Ok(()) };
                if request.is_closed() { continue; }
                timeout(Duration::from_secs(3), async {
                    input.write_u8(SHOW).await?;
                    if output.read_u8().await? != SHOW {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    let _ = request.send(());
                    io::Result::Ok(())
                }).await??;
            }
        }
    }
}

pub(super) async fn supervise(instance: String, supervisor: Supervisor, requests: Requests) {
    monitor(requests, || async {
        #[cfg(windows)]
        if !graphical_session().await {
            return Ok(None);
        }
        #[cfg(target_os = "macos")]
        while supervisor != Supervisor::LaunchdAqua && !graphical_session().await {
            let supported = tokio::task::spawn_blocking(|| {
                Layout::user().and_then(|layout| layout.observation_selection())
            })
            .await?
            .map_err(io::Error::other)?;
            if !matches!(
                supported,
                svode_install::ObservationSelection::Active {
                    supports_observation: true,
                    ..
                }
            ) {
                return Ok(None);
            }
            // The background service can predate GUI login. Never launch
            // Desktop or install a second login item to discover login.
            sleep(Duration::from_secs(15)).await;
        }
        let selected = tokio::task::spawn_blocking(|| {
            Layout::user()
                .ok()
                .and_then(|layout| selected_image(&layout).ok())
        })
        .await?
        .ok_or(io::ErrorKind::PermissionDenied)?;
        let Some(binary) = selected else {
            return Ok(None);
        };
        spawn(&mut command(&binary, supervisor), &instance)
            .await
            .map(Some)
    })
    .await;
}

async fn monitor<F: Future<Output = io::Result<Option<Child>>>>(
    mut requests: Requests,
    mut start: impl FnMut() -> F,
) {
    let mut failures = 0;
    loop {
        match start().await {
            Ok(None) => return,
            Ok(Some(mut child)) => {
                let started = tokio::time::Instant::now();
                let result = resident(&mut child, &mut requests).await;
                let _ = child.kill().await;
                if result.is_ok() {
                    return;
                }
                if started.elapsed() >= Duration::from_secs(60) {
                    failures = 0;
                }
            }
            Err(error) => tracing::warn!(%error, "Could not start the installed server indicator"),
        }
        if let Some(delay) = BACKOFF.get(failures) {
            failures += 1;
            sleep(*delay).await;
        } else {
            // Exhaustion is final until the user explicitly checks again.
            let Some(request) = requests.recv().await else {
                return;
            };
            drop(request);
            failures = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test(start_paused = true)]
    async fn failures_stop_until_explicit_check_and_unsupported_does_not_retry() {
        let calls = Cell::new(0);
        let (sender, requests) = mpsc::channel(1);
        let monitor = monitor(requests, || async {
            let count = calls.get() + 1;
            calls.set(count);
            if count <= BACKOFF.len() + 1 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(None)
        });
        tokio::pin!(monitor);
        assert!(
            timeout(Duration::from_secs(600), &mut monitor)
                .await
                .is_err()
        );
        assert_eq!(calls.get(), 4);
        let (ack, receipt) = oneshot::channel();
        sender.send(ack).await.unwrap();
        monitor.await;
        assert!(receipt.await.is_err());
        assert_eq!(calls.get(), 5);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_crash_then_two_checks_share_one_child_until_retirement() {
        // Only the external presentation process is replaced. The first
        // crashes before reading, the replacement echoes each reveal byte.
        let (sender, requests) = mpsc::channel(2);
        let launches = Cell::new(0);
        let (ready, mut launched) = mpsc::channel(1);
        let monitor = monitor(requests, || async {
            let number = launches.get() + 1;
            launches.set(number);
            let mut command = Command::new("/bin/sh");
            command.args([
                "-c",
                if number == 1 {
                    "exit 1"
                } else {
                    "dd bs=1 count=36 >/dev/null; exec /bin/cat"
                },
            ]);
            let child = spawn(&mut command, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").await?;
            if number == 2 {
                ready.try_send(()).unwrap();
            }
            Ok(Some(child))
        });
        let checks = async {
            launched.recv().await.unwrap();
            let (first, one) = oneshot::channel();
            let (second, two) = oneshot::channel();
            sender.send(first).await.unwrap();
            sender.send(second).await.unwrap();
            one.await.unwrap();
            two.await.unwrap();
            drop(sender);
        };
        timeout(Duration::from_secs(10), async {
            tokio::join!(monitor, checks);
        })
        .await
        .unwrap();
        assert_eq!(launches.get(), 2);
    }
}

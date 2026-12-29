#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::Manager;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::Manager;

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use svode_core::runtime::device;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
use svode_runtime::local::LocalStartup;
use tokio::process::Command;
use tokio::time::{Instant, timeout_at};

use super::{LaunchSpec, Result};

pub(super) const MANAGED_ARGUMENT: &str = "--serve-on-demand";
pub(super) const PERMANENT_ARGUMENT: &str = "--serve-permanent";
pub(super) const SPEC_FILE: &str = "demand.json";

fn report(
    supervisor: Supervisor,
    last_logout: LoginSurvival,
    condition: HostCondition,
    action: OwnerAction,
) -> Guarantees {
    Guarantees {
        mode: RuntimeMode::OnDemand,
        supervisor,
        last_logout,
        boot_start: BootStart::NotStarted,
        condition,
        action,
    }
}

pub(super) async fn start(
    lock: &LocalStartup,
    installation_id: &str,
    paths: Vec<PathBuf>,
) -> Result<()> {
    #[cfg(test)]
    if let Some(receipt) = std::env::var_os("SVODE_TEST_LAUNCH_RECEIPT") {
        return Ok(fs::write(receipt, installation_id)?);
    }
    let environment = launch_environment();
    let binary = super::update::supervisor_executable(std::env::current_exe()?).await?;
    let directory = lock.directory();
    let manager = Manager::detect().await?;
    let spec = LaunchSpec {
        paths,
        guarantees: manager.guarantees(),
    };
    replace_file(&directory.join(SPEC_FILE), |file| {
        serde_json::to_writer(file, &spec).map_err(io::Error::other)
    })?;
    manager
        .start(directory, installation_id, &binary, &environment)
        .await
}

pub(super) fn read_spec(config: &Path) -> Result<LaunchSpec> {
    let mut spec: LaunchSpec =
        serde_json::from_reader(File::open(config.join(".rt").join(SPEC_FILE))?)?;
    for path in &mut spec.paths {
        *path = path.canonicalize()?;
    }
    spec.paths.sort();
    spec.paths.dedup();
    Ok(spec)
}

pub(super) fn launch_environment() -> Vec<(&'static str, OsString)> {
    [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "PATH",
        "SHELL",
        "LANG",
        "LC_ALL",
        device::PRODUCT_IDENTIFIER_ENV,
    ]
    .into_iter()
    .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
    .collect()
}

fn uid() -> u32 {
    // SAFETY: geteuid accesses no memory owned by the caller.
    unsafe { libc::geteuid() }
}

pub(super) fn replace_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = path.with_extension("next");
    let _ = fs::remove_file(&temporary);
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        write(&mut file)?;
        file.flush()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

// Only scoped over the on-demand manager call. Permanent service commands
// and ordinary CLI launches keep the short per-command timeout.
tokio::task_local! {
    static DESKTOP_DEADLINE: Instant;
}

pub(super) async fn submit(
    desktop_deadline: Option<Instant>,
    manager: impl Future<Output = Result<()>>,
) -> Result<Instant> {
    if let Some(deadline) = desktop_deadline {
        timeout_at(deadline, DESKTOP_DEADLINE.scope(deadline, manager)).await??;
        Ok(deadline)
    } else {
        manager.await?;
        Ok(Instant::now() + super::START_TIMEOUT)
    }
}

async fn run(command: &mut Command) -> Result<Output> {
    command.stdin(Stdio::null()).kill_on_drop(true);
    let deadline = DESKTOP_DEADLINE
        .try_with(|deadline| *deadline)
        .unwrap_or_else(|_| Instant::now() + Duration::from_secs(5));
    Ok(timeout_at(deadline, command.output()).await??)
}

fn succeeded(output: Output, action: &str) -> Result<()> {
    if !output.status.success() {
        return Err(format!(
            "{action} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_desktop_shares_the_remaining_budget_across_manager_and_welcome() {
        use svode_runtime::local::control::BOOTSTRAP_TIMEOUT;
        let delayed = || async {
            tokio::time::sleep(Duration::from_secs(31)).await;
            Ok(())
        };
        let deadline = Instant::now() + BOOTSTRAP_TIMEOUT;
        assert_eq!(submit(Some(deadline), delayed()).await.unwrap(), deadline);
        assert!(deadline - Instant::now() <= Duration::from_secs(9));
        let short = submit(None, delayed()).await.unwrap();
        assert_eq!(short - Instant::now(), super::super::START_TIMEOUT);
        let deadline = Instant::now() + BOOTSTRAP_TIMEOUT;
        let stuck = async { run(Command::new("sleep").arg("60")).await.map(|_| ()) };
        assert!(submit(Some(deadline), stuck).await.is_err());
        assert!(Instant::now() >= deadline);
    }
}

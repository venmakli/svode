//! `svode-launcher`. Copied to `~/.svode/bin/svode` and `~/.svode/bin/svode-mcp`
//! it runs that binary of the active runtime; under its own name it is the
//! standalone installer the install script calls from an unpacked archive.

#[cfg(any(unix, windows))]
fn main() {
    let mut args = std::env::args_os();
    let program = args
        .next()
        .map(std::path::PathBuf::from)
        .and_then(|path| path.file_name()?.to_str().map(str::to_string))
        .unwrap_or_default();
    #[cfg(windows)]
    let program = program.to_ascii_lowercase();
    #[cfg(windows)]
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    #[cfg(unix)]
    let program = program.as_str();
    if svode_install::LAUNCHERS.contains(&program) {
        launch(program, args);
    }
    let args = args
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    #[cfg(unix)]
    std::process::exit(unix::installer(&args));
    #[cfg(windows)]
    if matches!(args.as_slice(), [flag] if flag == "--version" || flag == "-V") {
        println!("svode-launcher {}", svode_install::VERSION);
    } else {
        eprintln!("svode-launcher: standalone installation is supported on macOS and Linux only");
        std::process::exit(1);
    }
}

#[cfg(not(any(unix, windows)))]
fn main() {
    eprintln!("svode-launcher: the stable location is supported on macOS and Linux only");
    std::process::exit(1);
}

/// Run the selected generation, preserving native arguments and MCP stdio.
/// On Windows the launcher waits for the child in place of Unix exec.
#[cfg(any(unix, windows))]
fn launch(name: &str, args: impl Iterator<Item = std::ffi::OsString>) -> ! {
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;
    use svode_install::{Layout, Unavailable, diagnostic, resolve_launch};

    let unavailable = match Layout::user() {
        Err(error) => Unavailable::from_error(&error),
        Ok(layout) => match resolve_launch(&layout, name) {
            Err(unavailable) => unavailable,
            Ok(binary) => {
                let mut command = std::process::Command::new(&binary);
                command.args(args);
                #[cfg(unix)]
                let error = command.exec();
                #[cfg(windows)]
                let error = match command.status() {
                    Ok(status) => std::process::exit(status.code().unwrap_or(1)),
                    Err(error) => error,
                };
                Unavailable::start_failed(&binary, &error)
            }
        },
    };
    if name == "svode-mcp" {
        diagnostic::serve(&unavailable);
        std::process::exit(0);
    }
    if let Some(reason) = unavailable.reason {
        eprintln!(
            "{name}: error[{reason}]: {}\n  hint: {}",
            unavailable.message, unavailable.hint
        );
    } else {
        eprintln!(
            "{name}: {}\n  hint: {}",
            unavailable.message, unavailable.hint
        );
    }
    std::process::exit(69);
}

#[cfg(unix)]
mod unix {
    use std::path::Path;
    use std::process::{Command, Stdio};

    use svode_install::host_inspection::inspect_host;
    use svode_install::shell_path::{self, PathEntry, Shell};
    use svode_install::{
        InstallError, Layout, RuntimeKind, RuntimeRecord, StandaloneInstall, StandaloneRemoval,
        VERSION, install_delivered, install_delivered_with_consent, install_standalone,
        resolve_launch, uninstall_standalone,
    };

    const USAGE: &str = "Usage:
  svode-launcher install     Install or update the standalone Svode runtime this
                             binary belongs to (the unpacked archive around it)
  svode-launcher uninstall   Remove the standalone Svode runtime
  svode-launcher status      Read the active and pending installation as JSON
  svode-launcher inspect-host
                             Read the host account, platform and installation as JSON
  svode-launcher --version";

    pub fn installer(args: &[String]) -> i32 {
        let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["install"] => install(false, None),
            ["install", "--delivered"] => install(true, None),
            ["install", "--delivered", "--consent", digest] => install(true, Some(digest)),
            ["status"] | ["status", "--json"] => status(),
            ["inspect-host"] => inspect(),
            ["uninstall"] => uninstall(),
            ["--version" | "-V"] => {
                println!("svode-launcher {VERSION}");
                return 0;
            }
            ["--help" | "-h"] => {
                println!("{USAGE}");
                return 0;
            }
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        };
        match result {
            Ok(report) => {
                println!("{report}");
                0
            }
            Err(error) => {
                eprintln!("error[{}]: {}", error.code, error.message);
                1
            }
        }
    }

    fn status() -> Result<String, InstallError> {
        serde_json::to_string(&Layout::user()?.install_status()?)
            .map_err(|error| InstallError::new("INSTALL_IO_ERROR", error.to_string()))
    }

    fn inspect() -> Result<String, InstallError> {
        serde_json::to_string(&inspect_host()?)
            .map_err(|error| InstallError::new("INSTALL_IO_ERROR", error.to_string()))
    }

    fn install(delivered: bool, consent: Option<&str>) -> Result<String, InstallError> {
        let exe = std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .map_err(|error| InstallError::new("INSTALL_IO_ERROR", error.to_string()))?;
        let source = exe.parent().and_then(Path::parent).ok_or_else(|| {
            InstallError::new(
                "INVALID_RUNTIME",
                "run the installer from an unpacked Svode archive",
            )
        })?;
        let layout = Layout::user()?;
        let launchers = launchers(&layout);
        let installed = if let Some(digest) = consent {
            install_delivered_with_consent(&layout, source, VERSION, digest)?
        } else if delivered {
            install_delivered(&layout, source, VERSION)?
        } else {
            install_standalone(&layout, source, VERSION)?
        };
        let mut report = match installed {
            StandaloneInstall::Active { previous } => format!(
                "Installed the standalone Svode runtime {VERSION}{}; it is the active runtime.\n{launchers}{}",
                replaced(previous.as_ref()),
                integration(
                    &layout,
                    "sync",
                    "Updated the connected agent clients to this version; open agent sessions get it after a restart."
                )
            ),
            StandaloneInstall::Pending { active } => format!(
                "Prepared Svode {VERSION}. Svode {} remains active until the runtime finishes its work.\n{launchers}",
                active.version
            ),
            StandaloneInstall::UpdatedInactive { desktop } => format!(
                "Updated the standalone Svode runtime to {VERSION}. Svode Desktop {desktop} is installed and stays the active runtime; the standalone runtime takes over when Svode Desktop is removed.\n{launchers}"
            ),
            StandaloneInstall::DesktopRuntime { desktop } => format!(
                "Svode Desktop {desktop} is installed, so its runtime stays active and the standalone runtime was not installed.\n{launchers}"
            ),
        };
        report.push('\n');
        report.push_str(&path_report(&shell_path::add(&Shell {
            home: home(&layout),
            shell: std::env::var_os("SHELL").as_deref(),
            zdotdir: std::env::var_os("ZDOTDIR").as_deref(),
            path: std::env::var_os("PATH").as_deref(),
        })?));
        Ok(report)
    }

    fn uninstall() -> Result<String, InstallError> {
        let layout = Layout::user()?;
        let secrets = secrets_file(&layout);
        let mut disconnected = String::new();
        let removal = uninstall_standalone(&layout, |layout| {
            disconnected = integration(
                layout,
                "disconnect",
                "Disconnected the agent clients from Svode.",
            );
        })?;
        let mut report = match removal {
            StandaloneRemoval::Active => format!(
                "Removed the standalone Svode runtime and its launchers ({}).{disconnected}",
                layout.root().display()
            ),
            StandaloneRemoval::Inactive { desktop } => format!(
                "Removed the standalone Svode runtime. Svode Desktop {desktop} stays the active runtime with its launchers."
            ),
            StandaloneRemoval::NotInstalled { desktop } => format!(
                "No standalone Svode runtime is installed; Svode Desktop {desktop} stays the active runtime with its launchers."
            ),
            StandaloneRemoval::Nothing => "No Svode runtime is installed.".to_string(),
        };
        let zdotdir = std::env::var_os("ZDOTDIR");
        for file in shell_path::remove(home(&layout), zdotdir.as_deref())? {
            report.push_str(&format!(
                "\nRemoved ~/.svode/bin from PATH in {}.",
                file.display()
            ));
        }
        if let Some(file) = secrets {
            report.push_str(&format!(
                "\nThe secrets file {file} stays on this device with the Secret values it holds; delete it yourself when Svode no longer needs them."
            ));
        }
        Ok(report)
    }

    /// The secrets file of this account while it is the active Secret store.
    /// The device store belongs to the runtime, not to the launchers, so
    /// `svode doctor` of the active runtime names it before anything is
    /// removed; uninstalling never touches the file.
    fn secrets_file(layout: &Layout) -> Option<String> {
        let binary = resolve_launch(layout, "svode").ok()?;
        let output = Command::new(&binary)
            .args(["doctor", "--json"])
            .current_dir(home(layout))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let result = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok()?;
        let secrets = &result["doctor"]["secrets"];
        if secrets["store"] != "file" {
            return None;
        }
        secrets["file"].as_str().map(str::to_string)
    }

    /// Runs `svode integration sync` or `disconnect --all` of the runtime
    /// the launchers start: the connection manager is part of the runtime,
    /// not of the launchers. Returns a report line when something changed
    /// or failed.
    fn integration(layout: &Layout, verb: &str, changed: &str) -> String {
        let failed =
            |reason: String| format!("\nThe agent client connections were not updated: {reason}");
        if let Err(error) = layout.guard_ordinary_pending() {
            return failed(error.to_string());
        }
        let runtime = layout
            .active()
            .filter(|runtime| runtime.runs("svode"))
            .or_else(|| layout.standalone().filter(|runtime| runtime.runs("svode")));
        let binary = match runtime {
            Some(runtime) => runtime.binary("svode"),
            None => return failed("No working Svode runtime is installed".into()),
        };
        let mut command = Command::new(&binary);
        command.args(["integration", verb, "--json"]);
        if verb == "disconnect" {
            command.arg("--all");
        }
        let output = match command.stdin(Stdio::null()).stderr(Stdio::null()).output() {
            Ok(output) => output,
            Err(error) => return failed(format!("could not start {}: {error}", binary.display())),
        };
        let result =
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap_or_default();
        match (result["ok"].as_bool(), result["changed"].as_bool()) {
            (Some(true), Some(true)) => format!("\n{changed}"),
            (Some(true), _) => String::new(),
            _ => failed(
                result["error"]["message"]
                    .as_str()
                    .map_or_else(|| format!("{} failed", binary.display()), str::to_string),
            ),
        }
    }

    fn home(layout: &Layout) -> &Path {
        layout.root().parent().unwrap_or(layout.root())
    }

    fn launchers(layout: &Layout) -> String {
        format!(
            "Launchers: {} and {}.",
            layout.launcher("svode").display(),
            layout.launcher("svode-mcp").display()
        )
    }

    fn replaced(previous: Option<&RuntimeRecord>) -> String {
        previous
            .map(|record| {
                let kind = match record.kind {
                    RuntimeKind::Desktop => "Svode Desktop",
                    RuntimeKind::Standalone => "the standalone runtime",
                };
                format!(" in place of {kind} {}", record.version)
            })
            .unwrap_or_default()
    }

    fn path_report(entry: &PathEntry) -> String {
        match entry {
            PathEntry::Added(file) => format!(
                "Added ~/.svode/bin to PATH in {}. Open a new terminal, or run in this one:\n  export PATH=\"$HOME/.svode/bin:$PATH\"",
                file.display()
            ),
            PathEntry::Present(file) => {
                format!("~/.svode/bin is on PATH through {}.", file.display())
            }
            PathEntry::OnPath => "~/.svode/bin is already on PATH.".to_string(),
        }
    }
}

//! Client-side OpenSSH process policy. The generated config lives only on this
//! device and is included by every ProxyJump child, unlike destination-only
//! command-line overrides. Neither user config nor known_hosts is edited.

use std::io::{self, Write};
use std::path::Path;
use std::process::Stdio;

use tempfile::TempDir;
use tokio::process::Command;

pub(super) struct Client {
    executable: std::path::PathBuf,
    config: TempDir,
    multiplex: bool,
}

/// Accept a single OpenSSH destination (alias, hostname or user@host) -- no
/// options, command arguments, path or shell. Preserve it as one argv value.
pub(super) fn valid_address(address: &str) -> bool {
    !address.is_empty()
        && address.len() <= 512
        && !address.starts_with('-')
        && address.matches('@').count() <= 1
        && !address.split('@').any(str::is_empty)
        && address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@:[]".contains(&b))
}

impl Client {
    pub(super) fn new() -> io::Result<Self> {
        let executable = which::which("ssh")
            .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "OpenSSH was not found"))?;
        let config = tempfile::tempdir()?;
        let system = system_config();
        let policy = configuration(&system, true)?;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(config.path().join("config"))?
            .write_all(policy.as_bytes())?;
        Ok(Self {
            executable,
            config,
            multiplex: false,
        })
    }

    fn base_command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command
            // A relative -F also works when the temporary directory has
            // spaces: OpenSSH forwards this argument to implicit jump commands.
            .current_dir(self.config.path())
            .args(["-T", "-F", "config"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    pub(super) fn command(&self, address: &str) -> Command {
        let mut command = self.base_command();
        if self.multiplex {
            // OpenSSH can fall back to a new login if a control socket has
            // disappeared. Commands in an already-authenticated attempt must
            // instead fail closed: only its own live master can carry them.
            command.args([
                "-S",
                "control",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ProxyCommand=/usr/bin/false",
            ]);
        }
        command.args(["--", address]);
        command
    }

    #[cfg(unix)]
    pub(super) fn master(&self, address: &str) -> io::Result<Command> {
        let mut command = self.base_command();
        command
            .args(["-N", "-M", "-S", "control", "--", address])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(
                self.config.path().join("master.stderr"),
            )?);
        Ok(command)
    }

    #[cfg(unix)]
    pub(super) fn master_ready(&mut self) -> bool {
        use std::os::unix::fs::FileTypeExt;
        if std::fs::symlink_metadata(self.config.path().join("control"))
            .is_ok_and(|metadata| metadata.file_type().is_socket())
        {
            self.multiplex = true;
        }
        self.multiplex
    }

    #[cfg(unix)]
    pub(super) fn master_diagnostic(&self) -> String {
        use std::io::Read;
        let mut bytes = Vec::new();
        if let Ok(file) = std::fs::File::open(self.config.path().join("master.stderr")) {
            let _ = file.take(64 * 1024).read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).trim().to_owned()
    }
}

#[cfg(unix)]
fn system_config() -> std::path::PathBuf {
    "/etc/ssh/ssh_config".into()
}

#[cfg(windows)]
fn system_config() -> std::path::PathBuf {
    std::env::var_os("PROGRAMDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "C:/ProgramData".into())
        .join("ssh")
        .join("ssh_config")
}

fn configuration(system: &Path, interactive: bool) -> io::Result<String> {
    let system = system
        .to_str()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid system SSH configuration path",
            )
        })?
        .replace('\\', "/");
    if system.contains(['"', '\r', '\n']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid system SSH configuration path",
        ));
    }
    let trust = if interactive { "ask" } else { "yes" };
    let batch = if interactive { "no" } else { "yes" };
    // Only the process we own may opt in to a private multiplex connection.
    // Jump processes never attach under an unrelated host-key policy.
    // Never run a configured RemoteCommand or start unrelated forwards as a
    // side effect of this connection. User identity, aliases, agent and the
    // known-hosts stores are still OpenSSH configuration.
    Ok(format!(
        "Host *\n StrictHostKeyChecking {trust}\n BatchMode {batch}\n RequestTTY no\n SessionType default\n RemoteCommand none\n ForkAfterAuthentication no\n StdinNull no\n ClearAllForwardings yes\n ForwardAgent no\n ForwardX11 no\n PermitLocalCommand no\n UpdateHostKeys no\n ControlMaster no\n ControlPath none\n ControlPersist no\n EscapeChar none\n ConnectTimeout 120\n Include ~/.ssh/config\nHost *\n Include \"{system}\"\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_is_not_a_command_or_option() {
        for address in [
            "alias",
            "user@host",
            "user@[2001:db8::1]",
            "192.0.2.10",
            "team-prod",
        ] {
            assert!(valid_address(address), "{address}");
        }
        for address in [
            "",
            "-oProxyCommand=x",
            "host;cmd",
            "host cmd",
            "host/dir",
            "x\nhost",
            "user@",
            "@host",
            "x@y@z",
        ] {
            assert!(!valid_address(address), "{address}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_multiplex_commands_cannot_fall_back_to_independent_login() {
        let client = Client {
            executable: "ssh".into(),
            config: tempfile::tempdir().unwrap(),
            multiplex: true,
        };
        let command = client.command("fixture");
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            args,
            [
                "-T",
                "-F",
                "config",
                "-S",
                "control",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ProxyCommand=/usr/bin/false",
                "--",
                "fixture"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn effective_policy_covers_alias_and_jump_without_changing_user_config() {
        let directory = tempfile::tempdir().unwrap();
        let user = directory.path().join("fixture-user");
        std::fs::write(&user, "Host target\n HostName target.example\n User fixture\n ProxyJump jump\n StrictHostKeyChecking no\nHost jump\n HostName jump.example\n StrictHostKeyChecking accept-new\n BatchMode yes\n").unwrap();
        let system = directory.path().join("fixture-system");
        std::fs::write(&system, "Host *\n ServerAliveInterval 15\n").unwrap();
        let wrapper = directory.path().join("wrapper");
        let policy = configuration(&system, true)
            .unwrap()
            .replace("~/.ssh/config", user.to_str().unwrap());
        std::fs::write(&wrapper, policy).unwrap();
        for host in ["target", "jump"] {
            let output = std::process::Command::new("ssh")
                .arg("-G")
                .arg("-F")
                .arg(&wrapper)
                .arg(host)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains("stricthostkeychecking ask\n"));
            assert!(stdout.contains("batchmode no\n"));
            assert!(stdout.contains("serveraliveinterval 15\n"));
            assert!(stdout.contains(&format!("hostname {host}.example\n")));
            if host == "target" {
                assert!(stdout.contains("proxyjump jump\n"));
                assert!(stdout.contains("user fixture\n"));
            }
        }
        assert!(
            std::fs::read_to_string(user)
                .unwrap()
                .contains("StrictHostKeyChecking accept-new")
        );
    }
}

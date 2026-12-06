#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod server;

use std::process::ExitCode;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let legacy_alias = args
        .next()
        .as_deref()
        .and_then(|program| std::path::Path::new(program).file_name())
        .is_some_and(|name| name == svode_install::LEGACY_SERVER_BINARY);
    match server::run(args) {
        Ok(status) => status,
        Err(error) => {
            // Compatible Desktop builds use this exact join-only failure to
            // distinguish a stopped runtime from a network/login failure.
            let name = if legacy_alias && error.to_string() == server::JOIN_ONLY_STOPPED {
                svode_install::LEGACY_SERVER_BINARY
            } else {
                svode_install::SERVER_BINARY
            };
            eprintln!("{name}: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn main() -> ExitCode {
    eprintln!("svode-server requires macOS, Linux or Windows");
    ExitCode::FAILURE
}

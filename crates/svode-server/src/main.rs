#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod server;

use std::process::ExitCode;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    let _hold = {
        use std::{fs::File, path::PathBuf, thread, time::Duration};
        let mut files = Vec::new();
        if let Some(dir) = std::env::var_os("DF423_EXHAUST") {
            thread::spawn(move || {
                let root = PathBuf::from(dir);
                while !root.join("fill").exists() {
                    thread::sleep(Duration::from_millis(10));
                }
                let mut held = Vec::new();
                loop {
                    match File::open("/dev/null") {
                        Ok(fd) => held.push(fd),
                        Err(err) => {
                            assert_eq!(err.raw_os_error(), Some(libc::EMFILE));
                            break;
                        }
                    }
                }
                eprintln!("DF423 exhausted {}", held.len());
                while !root.join("release").exists() {
                    thread::sleep(Duration::from_millis(10));
                }
                drop(held);
                eprintln!("DF423 released");
            });
        }
        if std::env::var_os("DF423_HIGH").is_some() {
            for _ in 0..1100 {
                files.push(File::open("/dev/null").unwrap());
            }
        }
        files
    };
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

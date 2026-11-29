#[cfg(any(target_os = "linux", target_os = "macos"))]
mod server;

use std::process::ExitCode;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main]
async fn main() -> ExitCode {
    match server::run(std::env::args_os().skip(1)).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("svode-remote-agent: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> ExitCode {
    eprintln!("svode-remote-agent requires macOS or Linux");
    ExitCode::FAILURE
}

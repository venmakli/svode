use std::ffi::OsString;

use svode_core::runtime::device;
pub(super) use svode_runtime::local::control::startup::Stage;
use svode_runtime::local::control::startup::{Cause, PREFIX, Signal};
use svode_runtime::local::control::{BOOTSTRAP_TIMEOUT, DESKTOP_BOOTSTRAP_ENV};
use svode_runtime::ssh_bridge::READY_LINE;
use tokio::io::{self, AsyncReadExt, AsyncWriteExt};

use super::{Result, connect_existing, start};

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    let join_only = match (args.next(), args.next()) {
        (None, None) => false,
        (Some(flag), None) if flag == "--join-only" => true,
        _ => return Err("Use stdio-bridge [--join-only]".into()),
    };
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = executor.block_on(relay(join_only));
    // If the socket closes first, a blocking Tokio stdin read may still be
    // waiting for the client. The bridge process exits after dropping its socket.
    executor.shutdown_background();
    result
}

pub(super) fn desktop() -> bool {
    std::env::var_os(DESKTOP_BOOTSTRAP_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
}

// Desktop consumes only these small, bounded preamble lines. Never write
// diagnostics after READY, when stdout belongs to the binary channel.
fn report(signal: Signal) {
    use std::io::Write;
    let mut output = std::io::stdout().lock();
    if output.write_all(PREFIX).is_ok() && serde_json::to_writer(&mut output, &signal).is_ok() {
        let _ = output.write_all(b"\n");
    }
}

pub(super) fn progress(stage: Stage) {
    report(Signal::Progress(stage));
}

fn cause(error: &(dyn std::error::Error + 'static)) -> Cause {
    if let Some(error) = error.downcast_ref::<svode_install::InstallError>() {
        Cause::installation(error.code)
    } else if let Some(error) = error.downcast_ref::<svode_runtime::channel::ChannelError>() {
        Cause::channel(error)
    } else if let Some(error) = error.downcast_ref::<svode_runtime::local::LocalError>() {
        Cause::local(error)
    } else if error.is::<tokio::time::error::Elapsed>() {
        Cause::Timeout
    } else {
        Cause::BridgeRefused
    }
}

pub(super) fn refused(error: &(dyn std::error::Error + 'static)) {
    report(Signal::Failed(cause(error)));
}

async fn connect(
    join_only: bool,
    deadline: Option<tokio::time::Instant>,
) -> Result<tokio::net::UnixStream> {
    let config = device::config_dir().ok_or("No Svode configuration directory is available")?;
    let socket = match connect_existing(&config).await? {
        Some(socket) => socket,
        None if join_only => {
            return Err(super::JOIN_ONLY_STOPPED.into());
        }
        None => {
            let (startup_client, _) = start(&config, Vec::new(), deadline).await?;
            let socket = connect_existing(&config).await?.ok_or(
                "The newly started Svode runtime disconnected. Retry the explicit connection.",
            )?;
            // Keep the startup client alive until the bridge has its own socket.
            drop(startup_client);
            socket
        }
    };

    Ok(socket)
}

async fn relay(join_only: bool) -> Result<()> {
    // SSH and ordinary CLI callers retain their own policy.
    let deadline =
        (!join_only && desktop()).then(|| tokio::time::Instant::now() + BOOTSTRAP_TIMEOUT);
    let mut socket = connect(join_only, deadline).await.inspect_err(|error| {
        if deadline.is_some() {
            refused(error.as_ref());
        }
    })?;
    let mut input = io::stdin();
    let mut output = io::stdout();
    output.write_all(READY_LINE).await?;
    output.flush().await?;
    let (mut from_runtime, mut to_runtime) = socket.split();
    let forward_output = async {
        let mut buffer = [0; 8 * 1024];
        loop {
            let read = from_runtime.read(&mut buffer).await?;
            if read == 0 {
                return Ok::<_, io::Error>(());
            }
            output.write_all(&buffer[..read]).await?;
            // Stdout is line-buffered, and a binary frame may have no newline.
            output.flush().await?;
        }
    };
    tokio::select! {
        result = io::copy(&mut input, &mut to_runtime) => { result?; }
        result = forward_output => result?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_bridge_refusal_never_transports_server_error_text() {
        let error = svode_install::InstallError::new("INSTALL_IMAGE_CHANGED", "unsafe local path");
        assert_eq!(cause(&error), Cause::SourceUnverified);
        let raw = std::io::Error::other("private token or project data");
        let line = serde_json::to_string(&Signal::Failed(cause(&raw))).unwrap();
        assert_eq!(line, r#"{"Failed":"bridge_refused"}"#);
    }
}

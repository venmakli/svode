use std::ffi::OsString;

use svode_core::runtime::device;
use svode_runtime::ssh_bridge::READY_LINE;
use tokio::io::{self, AsyncWriteExt};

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

async fn relay(join_only: bool) -> Result<()> {
    let config = device::config_dir().ok_or("No Svode configuration directory is available")?;
    let mut socket = match connect_existing(&config).await? {
        Some(socket) => socket,
        None if join_only => {
            return Err("Svode runtime is not running. Connect explicitly to start it.".into());
        }
        None => {
            let (startup_client, _) = start(&config, Vec::new()).await?;
            let socket = connect_existing(&config).await?.ok_or(
                "The newly started Svode runtime disconnected. Retry the explicit connection.",
            )?;
            // Keep the startup client alive until the bridge has its own socket.
            drop(startup_client);
            socket
        }
    };

    let mut input = io::stdin();
    let mut output = io::stdout();
    output.write_all(READY_LINE).await?;
    output.flush().await?;
    let (mut from_runtime, mut to_runtime) = socket.split();
    tokio::select! {
        result = io::copy(&mut input, &mut to_runtime) => result?,
        result = io::copy(&mut from_runtime, &mut output) => result?,
    };
    Ok(())
}

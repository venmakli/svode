mod connection;
mod project_host;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use svode_core::project::registry;
use svode_core::runtime::device;
use svode_runtime::channel::{
    ChannelClient, ChannelResources, ClientClass, ClientHello, RequestAddress,
    SUPPORTED_GENERATIONS, serve_channel_with_registry,
};
use svode_runtime::identity::{ProjectAddress, RuntimeHost};
use svode_runtime::local::{LocalListener, LocalStart, ProjectLease, start_or_connect};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;

use connection::ClientPlacement;
use project_host::ProjectPlacement;

const BUILD: &str = env!("CARGO_PKG_VERSION");
const MAX_CLIENTS: usize = 64;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub async fn run(args: impl IntoIterator<Item = OsString>) -> Result<()> {
    let Some(paths) = parse(args)? else {
        return Ok(());
    };
    let config = device::config_dir().ok_or("No Svode configuration directory is available")?;
    let data = device::data_dir().ok_or("No Svode data directory is available")?;
    let runtime = Arc::new(RuntimeHost::open(&config)?);
    match start_or_connect(runtime.clone()).await? {
        LocalStart::Serve(listener) => serve(listener, runtime, data, paths).await,
        LocalStart::Connected(io) => {
            // A second invocation never takes ownership away from the winner.
            // Confirm the winner actually serves this invocation's selection.
            let instance = tokio::time::timeout(Duration::from_secs(30), async {
                let client = ChannelClient::connect(io, hello()).await?;
                for path in paths {
                    let project = registry::find_by_path(&config, &path)?;
                    client
                        .call(
                            RequestAddress::Space {
                                project: ProjectAddress {
                                    machine_id: client.hello().machine.id,
                                    project_id: project.id,
                                },
                                space_id: None,
                            },
                            "get_space_config",
                            Default::default(),
                        )
                        .await
                        .map_err(|error| {
                            format!("Running runtime did not serve {}: {error}", path.display())
                        })?;
                }
                Ok::<_, Box<dyn std::error::Error>>(client.hello().instance_id)
            })
            .await??;
            println!("Connected to Svode runtime {instance}");
            Ok(())
        }
    }
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Option<Vec<PathBuf>>> {
    let mut args = args.into_iter().peekable();
    match args.peek().and_then(|arg| arg.to_str()) {
        Some("--help" | "-h") => {
            println!(
                "Usage: svode-remote-agent --project <folder> [--project <folder> ...]\n\nServe existing local Svode projects over the installation's private channel."
            );
            return Ok(None);
        }
        Some("--version" | "-V") => {
            println!("svode-remote-agent {BUILD}");
            return Ok(None);
        }
        _ => {}
    }
    let mut paths = Vec::<PathBuf>::new();
    while let Some(option) = args.next() {
        if option != "--project" {
            return Err(format!("Unknown option: {}", option.to_string_lossy()).into());
        }
        let path =
            PathBuf::from(args.next().ok_or("--project requires a folder")?).canonicalize()?;
        svode_core::space_config::read(&path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Err("Specify one or more existing projects with --project".into());
    }
    Ok(Some(paths))
}

fn claim(listener: &LocalListener, paths: Vec<PathBuf>) -> Result<Vec<(PathBuf, ProjectLease)>> {
    // Acquire the whole requested selection before preparing a project.
    paths
        .into_iter()
        .map(|path| {
            let claim = listener.owner().claim_project(&path)?;
            Ok((path, claim))
        })
        .collect()
}

async fn serve(
    listener: Box<LocalListener>,
    runtime: Arc<RuntimeHost>,
    data: PathBuf,
    paths: Vec<PathBuf>,
) -> Result<()> {
    let mut terminated = signal(SignalKind::terminate())?;
    let mut interrupted = signal(SignalKind::interrupt())?;
    let claims = claim(&listener, paths)?;
    // Validate all existing registrations before preparing stores or registering
    // a missing project. Ambiguous aliases must not create a second address.
    let missing = claims
        .iter()
        .filter_map(
            |(path, _)| match registry::find_by_path(runtime.config_dir(), path) {
                Ok(_) => None,
                Err(registry::RegistryError::NotRegistered) => Some(Ok(path)),
                Err(error) => Some(Err(error)),
            },
        )
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for path in missing {
        registry::register(runtime.config_dir(), path)?;
    }
    let placement = ProjectPlacement::new(runtime.clone(), &data);
    for (path, claim) in claims {
        placement
            .projects()
            .open_claimed_project(&placement, &path, claim)
            .await?;
    }
    placement.follow_agents();

    let mut clients = JoinSet::new();
    let result = loop {
        tokio::select! {
            _ = terminated.recv() => break Ok(()),
            _ = interrupted.recv() => break Ok(()),
            _ = clients.join_next(), if !clients.is_empty() => {},
            accepted = listener.accept(), if clients.len() < MAX_CLIENTS => {
                let (io, caller) = match accepted {
                    Ok(accepted) => accepted,
                    Err(svode_runtime::local::LocalError::WrongPeer) => continue,
                    Err(error) => break Err(error.into()),
                };
                let placement = placement.clone();
                let runtime = runtime.clone();
                clients.spawn(async move {
                    let result = serve_channel_with_registry(
                        io,
                        &runtime,
                        &caller,
                        |subscriber| ClientPlacement::registry(placement.clone(), subscriber),
                        BUILD,
                        |_, _, registration| placement.serves(Path::new(&registration.path)),
                        ChannelResources {
                            signals: Some(placement.signals()),
                            streams: Some(&placement),
                        },
                    )
                    .await;
                    if let Err(error) = result {
                        tracing::debug!("local runtime connection ended: {error}");
                    }
                });
            }
        }
    };
    clients.shutdown().await;
    placement.shutdown().await;
    result
}

fn hello() -> ClientHello {
    ClientHello {
        generations: SUPPORTED_GENERATIONS,
        client_class: ClientClass::Cli,
        build: BUILD.to_owned(),
    }
}

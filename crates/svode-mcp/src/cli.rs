use serde_json::json;
use svode_connect::{Client, ConnectError, Machine};
use svode_tools::error::ToolError;

use crate::{MCP_BRIDGE_PROTOCOL, MCP_VERSION, agent, bridge, headless, stdio};

pub async fn run() -> i32 {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match run_args(&args).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{}: {}", error.code, error.message);
            1
        }
    }
}

async fn run_args(args: &[String]) -> Result<(), ToolError> {
    match args.first().map(String::as_str) {
        None => {
            guard_runtime_ingress()?;
            automatic().await
        }
        Some("--app") if args.get(1).map(String::as_str) == Some("server") => {
            if args.len() != 2 {
                return Err(ToolError::new("INVALID_ARGS", "expected --app server"));
            }
            guard_runtime_ingress()?;
            agent::run().await
        }
        Some("--app") if args.get(1).map(String::as_str) == Some("desktop") => {
            guard_runtime_ingress()?;
            if has_managed_token() {
                // A dedicated server launch cannot fall through to the old
                // Desktop bridge with its different provenance model.
                return Err(ToolError::new(
                    "AGENT_CALLER_ORIGIN_UNVERIFIED",
                    "A managed Agent launch requires the server bridge.",
                ));
            }
            stdio::run_stdio().await
        }
        Some("--project" | "--space") => {
            let (project, space) = parse_project_args(args)?;
            guard_runtime_ingress()?;
            headless::run(project, space).await
        }
        // The connection manager shared with the desktop app and `svode
        // integration`: install connects the whole kit of the client, remove
        // takes off its own part and keeps the shared skill.
        Some("install") => change(args, svode_connect::connect),
        Some("remove") => change(args, svode_connect::disconnect),
        Some("print-config") => {
            let client = parse_client_arg(args)?;
            println!(
                "{}",
                svode_connect::manual_config_text(&machine()?, client).trim_end()
            );
            Ok(())
        }
        Some("doctor") => {
            let machine = machine()?;
            let explicit_server = args.get(1).map(String::as_str) == Some("--app")
                && args.get(2).map(String::as_str) == Some("server")
                && args.len() == 3;
            let probe = if explicit_server || machine.uses_server_agent_config() {
                svode_runtime::mcp::agent::probe(MCP_VERSION).await
            } else {
                bridge::probe().await
            };
            let report = svode_connect::doctor(&machine, Some(&probe));
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Some("--bridge-protocol") => {
            if args.get(1).map(String::as_str) == Some("--app")
                && args.get(2).map(String::as_str) == Some("server")
                && args.len() == 3
            {
                println!("{}", svode_runtime::mcp::agent::protocol());
            } else {
                println!("{MCP_BRIDGE_PROTOCOL}");
            }
            Ok(())
        }
        Some("--version") | Some("-V") => {
            println!("{MCP_VERSION}");
            Ok(())
        }
        Some("--help") | Some("-h") => {
            println!("{}", usage());
            Ok(())
        }
        _ => {
            eprintln!("{}", usage());
            Ok(())
        }
    }
}

/// Mode of a session started without arguments, fixed for its lifetime:
/// the desktop bridge when a compatible desktop app answers at session
/// start, otherwise headless for the Project containing the launch
/// directory.
fn has_managed_token() -> bool {
    std::env::var_os(svode_tools::host::MANAGED_AGENT_TOKEN_ENV)
        .is_some_and(|token| !token.is_empty())
}

async fn automatic() -> Result<(), ToolError> {
    if has_managed_token() {
        return agent::run().await;
    }
    if bridge::desktop_reachable().await {
        stdio::run_stdio().await
    } else {
        headless::run_in_cwd().await
    }
}

/// `--project <path> [--space <root|space-id>]`, each given once.
fn parse_project_args(args: &[String]) -> Result<(&str, Option<&str>), ToolError> {
    let invalid = || {
        ToolError::new(
            "INVALID_ARGUMENT",
            "expected --project <path> [--space <root|space-id>]",
        )
    };
    let (mut project, mut space) = (None, None);
    let mut rest = args.iter().map(String::as_str);
    while let Some(flag) = rest.next() {
        let value = rest.next().filter(|value| !value.starts_with("--"));
        let slot = match flag {
            "--project" => &mut project,
            "--space" => &mut space,
            _ => return Err(invalid()),
        };
        if slot.is_some() {
            return Err(invalid());
        }
        *slot = Some(value.ok_or_else(invalid)?);
    }
    Ok((project.ok_or_else(invalid)?, space))
}

fn change(
    args: &[String],
    step: fn(&Machine, Client) -> Result<bool, ConnectError>,
) -> Result<(), ToolError> {
    let client = parse_client_arg(args)?;
    let machine = machine()?;
    let changed = step(&machine, client).map_err(connect_error)?;
    let status = svode_connect::client_statuses(&machine, &[])
        .into_iter()
        .find(|status| status.id == client.as_str());
    let result = json!({
        "client": client.as_str(),
        "changed": changed,
        "message": svode_connect::RESTART_NOTICE,
        "status": status,
    });
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn machine() -> Result<Machine, ToolError> {
    Machine::user().map_err(connect_error)
}

fn guard_runtime_ingress() -> Result<(), ToolError> {
    svode_connect::guard_runtime_ingress().map_err(connect_error)
}

fn connect_error(error: ConnectError) -> ToolError {
    ToolError::new(error.code, error.message)
}

fn parse_client_arg(args: &[String]) -> Result<Client, ToolError> {
    let client = args
        .windows(2)
        .find_map(|pair| (pair[0] == "--client").then(|| pair[1].as_str()))
        .ok_or_else(|| {
            ToolError::new(
                "INVALID_ARGS",
                format!("expected --client <{}>", client_ids().join("|")),
            )
        })?;
    Client::parse(client).map_err(connect_error)
}

/// Ids of the agents the connection manager gives a part of their own.
fn client_ids() -> Vec<&'static str> {
    Client::all()
        .into_iter()
        .filter(|client| client.has_own_part())
        .map(Client::as_str)
        .collect()
}

fn usage() -> String {
    let ids = client_ids().join("|");
    format!(
        "Usage:
  svode-mcp
      Automatic mode, chosen once at session start. With the Svode desktop
      app running: its bridge, targeting SVODE_MCP_PROJECT_PATH, else the
      project of the current directory, else the active window. Without it:
      the Svode project containing the current directory, served headless;
      outside a project, tools that need one answer PROJECT_UNAVAILABLE
      until create_project gives the session the project it creates.
  svode-mcp --app desktop
  svode-mcp --app server
      Use the existing OS-private server Agent endpoint. An unverified
      origin or unavailable endpoint is refused without fallback.
  svode-mcp --project <path> [--space <root|space-id>]
  svode-mcp install --client <{ids}>
      Connect the client to Svode: skill, svode and this server (same as
      `svode integration connect`).
  svode-mcp remove --client <{ids}>
      Remove the client's own Svode part (the Claude Code plugin, the MCP
      entry of the others); the skill shared by the agents of the machine
      stays, and `svode integration disconnect --shared-skill` removes it.
  svode-mcp print-config --client <agent>
      MCP config for a client you configure by hand.
  svode-mcp doctor [--app server]
  svode-mcp --bridge-protocol [--app server]
  svode-mcp --version
  svode-mcp --help"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_mode_takes_one_project_and_an_optional_space() {
        let args = |raw: &[&str]| raw.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            parse_project_args(&args(&["--project", "/p"])).unwrap(),
            ("/p", None)
        );
        assert_eq!(
            parse_project_args(&args(&["--project", "p", "--space", "root"])).unwrap(),
            ("p", Some("root"))
        );
        for invalid in [
            &["--project"][..],
            &["--project", "--space", "root"],
            &["--project", "a", "--project", "b"],
            &["--project", "a", "--space"],
            &["--project", "a", "--other", "x"],
        ] {
            assert_eq!(
                parse_project_args(&args(invalid)).unwrap_err().code,
                "INVALID_ARGUMENT",
                "{invalid:?}"
            );
        }
        assert_eq!(
            parse_project_args(&args(&["--space", "child", "--project", "p"])).unwrap(),
            ("p", Some("child"))
        );
        assert_eq!(
            parse_project_args(&args(&["--space", "child"]))
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert!(usage().contains("--project <path> [--space <root|space-id>]"));
    }
}

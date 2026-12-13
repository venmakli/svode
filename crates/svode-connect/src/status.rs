//! Status and diagnostics of the connections, the shared skill, the runtime
//! they use and the manual MCP config for users who configure a client by
//! hand.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use svode_core::agent_adapters::AgentAdapterKind;

use crate::entry::{self, Entry};
use crate::error::ConnectError;
use crate::hermes;
use crate::link::{self, Link};
use crate::machine::{ActiveRuntime, Client, Kit, Machine};
use crate::manager::{self, Inspection};
use crate::policy;

/// Said wherever a connection changes: an open agent session keeps its
/// skill and MCP server until it restarts, while `svode` switches at once.
pub const RESTART_NOTICE: &str = "Agent sessions that are already open get the new skill and MCP server after a restart; svode itself runs the new version at once.";

/// The runtime the connections start, under the name `server` that the
/// settings of the desktop app read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    /// `installed` when the launchers start a runtime, else `not_found`.
    pub status: String,
    /// Stable `svode-mcp` launcher that client configs start.
    pub command: Option<String>,
    pub version: Option<String>,
    pub message: Option<String>,
    pub runtime: Option<ActiveRuntime>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactStatus {
    /// `plugin`, `skill`, `mcp-entry` or `skills-entry` (the skill
    /// directory entry of Hermes).
    pub kind: String,
    pub path: String,
    /// `absent`, `managed`, `previous`, `foreign`, `custom`, `unreadable`,
    /// or `external` for a Svode installation made outside the manager.
    pub state: String,
    /// Channel of an `external` installation, such as an agent marketplace.
    /// Recognizing channels comes with the plugin distribution (Stage 11);
    /// until then none is reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientStatus {
    pub id: String,
    pub name: String,
    /// The client CLI or its user config exists.
    pub found: bool,
    /// Connected: at least one artifact carries the Svode marker.
    pub installed: bool,
    /// Every connection is managed; kept equal to `installed`.
    pub managed: bool,
    /// `not_found`, `mcp_not_installed`, `installed` or `attention`.
    pub status: String,
    /// The most important issue when `status` is `attention`.
    pub attention_code: Option<String>,
    /// Path of the client CLI.
    pub path: Option<String>,
    /// User config that holds its own entry: the MCP entry, or the skill
    /// directory entry of Hermes.
    pub config_path: Option<String>,
    pub message: Option<String>,
    /// Every artifact of a connected client is in place.
    pub complete: bool,
    /// Version of the connected payload.
    pub version: Option<String>,
    pub issues: Vec<Issue>,
    pub artifacts: Vec<ArtifactStatus>,
    /// The part of the kit that belongs to this agent alone; its marker is
    /// the agent's consent. `None` for an agent that only reads the shared
    /// skill.
    pub own_part: Option<ArtifactStatus>,
    /// What the kit of the agent lacks compared to the others.
    pub limitation: Option<String>,
}

/// The skill shared by the agents of the machine, a part of the machine
/// rather than of one agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedSkillStatus {
    pub path: String,
    /// `absent`, `managed` or `foreign`.
    pub state: String,
    /// Ids of the found agents that read it, connected or not. It does not
    /// promise that their open sessions loaded it.
    pub readers: Vec<String>,
    /// Ids of the connected agents whose own part needs it.
    pub required_by: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualConfig {
    pub name: String,
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentBridgeProbe {
    /// A native Agent handshake actually answered.
    pub endpoint_reachable: bool,
    /// A refused origin is distinct from an unreachable endpoint.
    pub error_code: Option<String>,
}

/// Bridge probe as the host that asks for a doctor report sees it.
#[derive(Debug, Clone)]
pub struct BridgeProbe {
    pub protocol: String,
    pub discovery_file: Option<String>,
    pub discovery_present: bool,
    pub desktop_reachable: bool,
    pub agent: Option<AgentBridgeProbe>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub ok: bool,
    /// Stable `svode-mcp` launcher.
    pub command: Option<String>,
    pub discovery_file: Option<String>,
    pub messages: Vec<String>,
    pub errors: Vec<String>,
    /// `svode-mcp` of the active runtime.
    pub binary_path: String,
    pub binary_exists: bool,
    pub binary_executable: bool,
    /// Version of the active runtime.
    pub version: String,
    pub bridge_protocol: String,
    /// `svode-mcp` of the runtime speaks the bridge protocol of the host that
    /// asked; unknown without a bridge probe or a runtime.
    pub bridge_compatible: Option<bool>,
    pub discovery_present: bool,
    pub desktop_reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentBridgeProbe>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub server: RuntimeInfo,
    pub clients: Vec<ClientStatus>,
    pub shared_skill: SharedSkillStatus,
    pub manual_config: ManualConfig,
    pub doctor: DoctorReport,
}

pub fn runtime_info(machine: &Machine) -> RuntimeInfo {
    match machine.guard_ingress() {
        Ok(()) => ordinary_runtime_info(machine),
        Err(error) => blocked_runtime_info(error),
    }
}

fn blocked_runtime_info(error: ConnectError) -> RuntimeInfo {
    RuntimeInfo {
        status: "not_found".into(),
        command: None,
        version: None,
        message: Some(error.to_string()),
        runtime: None,
    }
}

fn ordinary_runtime_info(machine: &Machine) -> RuntimeInfo {
    let Some(stable) = &machine.stable else {
        return RuntimeInfo {
            status: "not_found".into(),
            command: None,
            version: None,
            message: Some(
                "connecting agent clients through ~/.svode is supported on macOS and Linux only"
                    .into(),
            ),
            runtime: None,
        };
    };
    let command = Some(stable.launcher_mcp.display().to_string());
    match (stable.runtime(&machine.home), stable.installed()) {
        (Some(runtime), true) => RuntimeInfo {
            status: "installed".into(),
            command,
            version: Some(runtime.version.clone()),
            message: None,
            runtime: Some(runtime),
        },
        _ => RuntimeInfo {
            status: "not_found".into(),
            command,
            version: None,
            message: Some(
                "the Svode runtime is not installed in ~/.svode: start Svode Desktop once or run the standalone Svode installer"
                    .into(),
            ),
            runtime: None,
        },
    }
}

/// Status of every client. `failed` carries what a reconcile just before
/// could not repair.
pub fn client_statuses(machine: &Machine, failed: &[(Client, ConnectError)]) -> Vec<ClientStatus> {
    Client::all()
        .into_iter()
        .map(|client| {
            let error = failed
                .iter()
                .find(|(candidate, _)| *candidate == client)
                .map(|(_, error)| error);
            client_status(machine, client, error)
        })
        .collect()
}

fn client_status(
    machine: &Machine,
    client: Client,
    repair_error: Option<&ConnectError>,
) -> ClientStatus {
    let inspection = manager::inspect(machine, client);
    let connected = inspection.connected();
    let complete = connected && manager::complete(machine, client, &inspection);
    let command = machine.find(client.agent());
    let config = machine.entry_config(client);
    let found =
        command.is_some() || config.as_ref().is_some_and(|path| path.is_file()) || connected;
    let issues = issues(
        machine,
        client,
        &inspection,
        connected,
        complete,
        repair_error,
    );
    let attention = issues.first();
    ClientStatus {
        id: client.as_str().into(),
        name: client.name().into(),
        found,
        installed: connected,
        managed: connected,
        status: match (attention, connected, found) {
            (Some(_), _, _) => "attention",
            (None, true, _) => "installed",
            (None, false, true) => "mcp_not_installed",
            (None, false, false) => "not_found",
        }
        .into(),
        attention_code: attention.map(|issue| issue.code.clone()),
        path: command.map(|path| path.display().to_string()),
        config_path: config.map(|path| path.display().to_string()),
        message: attention.map(|issue| issue.message.clone()),
        complete,
        version: (connected && machine.guard_ingress().is_ok())
            .then(|| machine.stable.as_ref()?.payload_version())
            .flatten(),
        issues,
        artifacts: artifacts(machine, client, &inspection),
        own_part: own_part(machine, client, &inspection),
        limitation: client.limitation().map(str::to_string),
    }
}

/// The shared skill with the found agents that read it and the connected
/// ones that need it.
pub fn shared_skill_status(machine: &Machine) -> SharedSkillStatus {
    let path = machine.shared_skill_link();
    let state = match &machine.stable {
        Some(stable) => link::state(&path, &Machine::shared_skill_target(stable)),
        None => Link::Absent,
    };
    let ids = |clients: Vec<Client>| {
        clients
            .into_iter()
            .map(|client| client.as_str().to_string())
            .collect()
    };
    SharedSkillStatus {
        path: path.display().to_string(),
        state: link_state(state).into(),
        readers: ids(Client::all()
            .into_iter()
            .filter(|client| reads_shared_skill(machine, *client))
            .collect()),
        required_by: ids(manager::shared_skill_required_by(machine)),
    }
}

/// A found agent that reads `~/.agents/skills`; Hermes reads it only while
/// its skill directories list it.
fn reads_shared_skill(machine: &Machine, client: Client) -> bool {
    let reads = match client.kit {
        Kit::ClaudePlugin => false,
        Kit::HermesSkills => hermes::lists_shared_dir(machine),
        Kit::CodexMcp | Kit::AgentMcp(_) | Kit::SharedSkillOnly => true,
    };
    reads && machine.find(client.agent()).is_some()
}

/// Issues of one client, the most important first.
fn issues(
    machine: &Machine,
    client: Client,
    inspection: &Inspection,
    connected: bool,
    complete: bool,
    repair_error: Option<&ConnectError>,
) -> Vec<Issue> {
    let mut issues = Vec::new();
    let mut push = |code: &str, message: String| {
        issues.push(Issue {
            code: code.into(),
            message,
        })
    };
    if let Entry::Unreadable(message) = &inspection.entry {
        push("config_unreadable", message.clone());
    }
    match &inspection.higher {
        Err(error) => push("config_unreadable", error.message.clone()),
        Ok(Some(path)) => push(
            "higher_precedence_conflict",
            format!(
                "a project or local svode MCP entry in {} overrides the user one",
                path.display()
            ),
        ),
        Ok(None) => {}
    }
    if inspection.entry == Entry::Custom {
        push(
            "custom_conflict",
            format!(
                "{} holds a custom svode MCP entry; Svode does not replace it",
                machine.entry_config(client).map_or_else(
                    || client.name().to_string(),
                    |path| path.display().to_string()
                )
            ),
        );
    }
    if inspection.skill == Link::Foreign {
        push(
            "skill_conflict",
            format!(
                "{} is not the Svode skill; Svode does not replace it",
                machine.skill_link(client).display()
            ),
        );
    }
    for policy in policy::blocking(machine, client) {
        push("client_policy_blocked", policy);
    }
    if connected {
        let runtime = runtime_info(machine);
        if runtime.status != "installed" {
            push("runtime_unavailable", runtime.message.unwrap_or_default());
        }
        if let Some(error) = repair_error {
            push("repair_failed", error.message.clone());
        } else if !complete {
            push(
                "incomplete",
                format!(
                    "part of the Svode connection of {} is missing; reconcile restores it",
                    client.name()
                ),
            );
        }
        if client.kit == Kit::ClaudePlugin
            && let Some(seconds) = policy::claude_mcp_blocked_for(machine)
        {
            push(
                "mcp_start_failed",
                format!(
                    "Claude Code will not start the Svode MCP server in new sessions for about {} min after it failed to start; start a new session after that",
                    seconds.div_ceil(60)
                ),
            );
        }
    }
    issues
}

/// The artifacts of the way `client` is connected, in display order.
/// Claude Code gets skill, MCP server and `svode` from one plugin; its user
/// entry is listed only while it exists, as one the plugin makes redundant
/// or conflicts with. The others read the shared skill and, except an agent
/// without an own part, have a managed entry: an MCP entry, or the skill
/// directory entry of Hermes.
fn artifacts(machine: &Machine, client: Client, inspection: &Inspection) -> Vec<ArtifactStatus> {
    let mut artifacts = vec![skill_artifact(machine, client, inspection)];
    let entry = match client.kit {
        Kit::ClaudePlugin => inspection.entry != Entry::Absent,
        Kit::CodexMcp | Kit::AgentMcp(_) | Kit::HermesSkills => true,
        Kit::SharedSkillOnly => false,
    };
    if entry {
        artifacts.push(entry_artifact(machine, client, inspection));
    }
    artifacts
}

fn own_part(machine: &Machine, client: Client, inspection: &Inspection) -> Option<ArtifactStatus> {
    match client.kit {
        Kit::ClaudePlugin => Some(skill_artifact(machine, client, inspection)),
        Kit::CodexMcp | Kit::AgentMcp(_) | Kit::HermesSkills => {
            Some(entry_artifact(machine, client, inspection))
        }
        Kit::SharedSkillOnly => None,
    }
}

fn skill_artifact(machine: &Machine, client: Client, inspection: &Inspection) -> ArtifactStatus {
    ArtifactStatus {
        kind: match client.kit {
            Kit::ClaudePlugin => "plugin",
            _ => "skill",
        }
        .into(),
        path: machine.skill_link(client).display().to_string(),
        state: link_state(inspection.skill).into(),
        source: None,
    }
}

fn entry_artifact(machine: &Machine, client: Client, inspection: &Inspection) -> ArtifactStatus {
    ArtifactStatus {
        kind: match client.kit {
            Kit::HermesSkills => "skills-entry",
            _ => "mcp-entry",
        }
        .into(),
        path: machine
            .entry_config(client)
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        state: match &inspection.entry {
            Entry::Absent => "absent",
            Entry::Managed(_) => "managed",
            Entry::Previous => "previous",
            Entry::Custom => "custom",
            Entry::Unreadable(_) => "unreadable",
        }
        .into(),
        source: None,
    }
}

fn link_state(link: Link) -> &'static str {
    match link {
        Link::Absent => "absent",
        Link::Managed => "managed",
        Link::Foreign => "foreign",
    }
}

/// MCP config for a client configured by hand: the stable launcher in
/// automatic mode, without the marker, so the manager never takes it over.
pub fn manual_config(machine: &Machine) -> ManualConfig {
    ManualConfig {
        name: "svode".into(),
        transport: "stdio".into(),
        command: manual_command(machine),
        args: Vec::new(),
        env: HashMap::new(),
    }
}

/// The manual config in the form of `client`.
pub fn manual_config_text(machine: &Machine, client: Client) -> String {
    let command = manual_command(machine);
    match client.kit {
        Kit::ClaudePlugin => format!(
            "claude mcp add --transport stdio --scope user svode -- {}",
            shell_quote(&command)
        ),
        Kit::CodexMcp => entry::codex_block(
            Path::new(&command),
            false,
            entry::codex_token_env(machine.uses_server_agent_config()),
        ),
        Kit::AgentMcp(kind) => kind
            .manual(&shell_quote(&command))
            .unwrap_or_else(|| mcp_servers_json(&command)),
        // Configured by hand the entry works in the agent's terminal, where
        // the agent starts MCP servers in the session directory.
        Kit::HermesSkills => format!(
            "mcp_servers:\n  svode:\n    command: '{}'\n",
            command.replace('\'', "''")
        ),
        Kit::SharedSkillOnly => match client.agent() {
            AgentAdapterKind::GrokBuild => {
                format!("grok mcp add svode {}", shell_quote(&command))
            }
            _ => mcp_servers_json(&command),
        },
    }
}

/// The standard `mcpServers` entry of a JSON config.
fn mcp_servers_json(command: &str) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": { "svode": { "command": command, "args": [] } }
    }))
    .unwrap_or_default()
}

fn manual_command(machine: &Machine) -> String {
    machine
        .launcher_mcp()
        .map_or_else(|| "svode-mcp".into(), |path| path.display().to_string())
}

/// Diagnostics of the runtime, every client and, when given, the desktop
/// bridge.
pub fn doctor(machine: &Machine, bridge: Option<&BridgeProbe>) -> DoctorReport {
    doctor_with(machine, bridge, &client_statuses(machine, &[]))
}

pub(crate) fn doctor_with(
    machine: &Machine,
    bridge: Option<&BridgeProbe>,
    clients: &[ClientStatus],
) -> DoctorReport {
    // Never launch the selected binary or describe a bridge/headless route
    // as available when the account cannot pass the current refusal check.
    let (runtime, bridge) = match machine.guard_ingress() {
        Ok(()) => (ordinary_runtime_info(machine), bridge),
        Err(error) => (blocked_runtime_info(error), None),
    };
    let mut messages = Vec::new();
    let mut issues = Vec::new();
    let mut bridge_compatible = None;
    let binary = runtime
        .runtime
        .as_ref()
        .map(|runtime| runtime.mcp_binary.clone());
    let binary_exists = binary.as_ref().is_some_and(|binary| binary.exists());
    let binary_executable = binary.as_ref().is_some_and(|binary| is_executable(binary));
    match &runtime.runtime {
        Some(active) => messages.push(format!(
            "Svode runtime {} ({}) behind {}",
            active.version,
            active.kind,
            runtime.command.as_deref().unwrap_or_default()
        )),
        None => issues.push(runtime.message.clone().unwrap_or_default()),
    }
    if let Some(bridge) = bridge {
        messages.push(format!("Bridge protocol: {}", bridge.protocol));
        if let Some(binary) = &binary {
            let protocol = bridge_protocol_of(binary, bridge.agent.is_some());
            bridge_compatible = Some(protocol.as_deref() == Some(bridge.protocol.as_str()));
            match protocol {
                Some(protocol) if protocol == bridge.protocol => {
                    messages.push("svode-mcp of the runtime speaks this bridge protocol".into())
                }
                Some(protocol) => issues.push(format!(
                    "svode-mcp of the runtime speaks bridge protocol {protocol}, not {}",
                    bridge.protocol
                )),
                None => issues.push(format!(
                    "{} did not report its bridge protocol",
                    binary.display()
                )),
            }
        }
        if let Some(agent) = &bridge.agent {
            if agent.endpoint_reachable {
                messages.push("Svode server OS-private Agent endpoint is reachable".into());
            }
            if let Some(code) = &agent.error_code {
                issues.push(format!("Server Agent probe refused: {code}"));
            }
        } else if !bridge.discovery_present {
            messages.push("Svode Desktop is not running: sessions use the headless runtime".into());
        } else if bridge.desktop_reachable {
            messages.push("Svode Desktop IPC is reachable".into());
        } else {
            issues.push(
                "Svode desktop discovery file exists but desktop IPC is not reachable".into(),
            );
        }
    }
    for client in clients {
        let state = if client.installed {
            format!(
                "connected{}",
                client
                    .version
                    .as_deref()
                    .map(|version| format!(" ({version})"))
                    .unwrap_or_default()
            )
        } else if client.found && client.own_part.is_none() {
            "reads the shared skill only".into()
        } else if client.found {
            "not connected".into()
        } else {
            "not found".into()
        };
        messages.push(format!("{}: {state}", client.name));
        for issue in &client.issues {
            issues.push(format!("{}: {}", client.name, issue.message));
        }
    }
    DoctorReport {
        ok: issues.is_empty(),
        command: runtime.command.clone(),
        discovery_file: bridge.and_then(|bridge| bridge.discovery_file.clone()),
        messages,
        errors: issues.clone(),
        binary_path: binary
            .map(|binary| binary.display().to_string())
            .unwrap_or_default(),
        binary_exists,
        binary_executable,
        version: runtime.version.unwrap_or_default(),
        bridge_protocol: bridge
            .map(|bridge| bridge.protocol.clone())
            .unwrap_or_default(),
        bridge_compatible,
        discovery_present: bridge.is_some_and(|bridge| bridge.discovery_present),
        desktop_reachable: bridge.is_some_and(|bridge| bridge.desktop_reachable),
        agent: bridge.and_then(|bridge| bridge.agent.clone()),
        issues,
    }
}

fn bridge_protocol_of(binary: &Path, agent: bool) -> Option<String> {
    let mut command = Command::new(binary);
    command.arg("--bridge-protocol");
    if agent {
        command.args(["--app", "server"]);
    }
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

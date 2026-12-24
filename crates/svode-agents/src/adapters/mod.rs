//! Adapters of agents whose ACP entrypoint is an npm package: the pin a
//! Svode release fixes with its whole dependency tree, the Node.js runtime
//! that executes it, installation into a host-chosen device-local
//! directory, CLI launch requirements and the setup facts a host
//! shows for an agent, and the launch plan of an available agent with the
//! launcher through which the Codex adapter runs Codex. Nothing here starts
//! an ACP process.

mod install;
mod launch;
mod launcher;
mod node;
mod setup;
mod source;

use serde::Serialize;
use svode_core::agent_adapters::AgentAdapterKind;

pub use install::{AdapterInstallState, AdapterStore, InstalledAdapter};
pub use launch::{ChatOffer, LaunchContext, LaunchUnavailable, chat_offer, chat_unoffered};
pub use node::{NodeStatus, detect_node};
pub use setup::{AdapterSetup, AgentSetup, agent_enabled};
pub use source::{PackageSource, RegistryPackageSource};

/// An adapter version fixed by the Svode release. `manifest` is the full
/// resolved lockfile tree, including every package with its tarball
/// URL and sha512 integrity; optional packages are the agents' platform
/// binaries and are never installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterPin {
    pub agent: AgentAdapterKind,
    pub package: &'static str,
    pub version: &'static str,
    /// The adapter's bin script, relative to its package directory.
    pub entry: &'static str,
    /// Lowest Node.js major the adapter supports.
    pub node_major: u64,
    pub manifest: &'static str,
}

const CLAUDE_AGENT_ACP: AdapterPin = AdapterPin {
    agent: AgentAdapterKind::ClaudeCode,
    package: "@agentclientprotocol/claude-agent-acp",
    version: "0.119.2",
    entry: "dist/index.js",
    node_major: 22,
    manifest: include_str!("pins/claude-agent-acp.json"),
};

const CODEX_ACP: AdapterPin = AdapterPin {
    agent: AgentAdapterKind::Codex,
    package: "@agentclientprotocol/codex-acp",
    version: "2.17.0",
    entry: "dist/index.js",
    node_major: 20,
    manifest: include_str!("pins/codex-acp.json"),
};

/// A third-party adapter of pi, not written by the pi team; it runs the
/// user's `pi --mode rpc`.
const PI_ACP: AdapterPin = AdapterPin {
    agent: AgentAdapterKind::Pi,
    package: "pi-acp",
    version: "0.0.36",
    entry: "dist/index.js",
    node_major: 20,
    manifest: include_str!("pins/pi-acp.json"),
};

/// The adapter pin of an agent, or `None` when its ACP entrypoint is its
/// own command.
pub fn adapter_pin(agent: AgentAdapterKind) -> Option<&'static AdapterPin> {
    match agent {
        AgentAdapterKind::ClaudeCode => Some(&CLAUDE_AGENT_ACP),
        AgentAdapterKind::Codex => Some(&CODEX_ACP),
        AgentAdapterKind::Pi => Some(&PI_ACP),
        _ => None,
    }
}

/// A diagnostic version is not a capability probe. Only explicit launch
/// requirements can prevent an ACP attempt. Terminal work is independent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CliVersionStatus {
    Supported,
    Unsupported { minimum: String },
    Unknown,
}

fn evaluate_cli_version(agent: AgentAdapterKind, version: Option<&str>) -> CliVersionStatus {
    let Some(parsed) = version.and_then(parse_version) else {
        return CliVersionStatus::Unknown;
    };
    let minimum = match agent {
        // claude-agent-acp delivers settings over stdin from this CLI version.
        AgentAdapterKind::ClaudeCode => "2.1.327",
        // Required by the pinned codex-acp.
        AgentAdapterKind::Codex => "0.166.0",
        // The archived Kimi CLI 1.x installs the same command as Kimi Code.
        AgentAdapterKind::KimiCode if parsed.0 == 1 => "2.0.0",
        _ => return CliVersionStatus::Supported,
    };
    if parsed < parse_version(minimum).expect("adapter CLI minimum is a version") {
        CliVersionStatus::Unsupported {
            minimum: minimum.into(),
        }
    } else {
        CliVersionStatus::Supported
    }
}

/// The first `major.minor.patch` in a version output such as
/// `2.1.287 (Claude Code)`, `codex-cli 0.159.3` or `v22.23.1`.
pub(crate) fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find_map(|token| {
            let mut parts = token.split('.');
            let major = parts.next()?.parse().ok()?;
            let minor = parts.next()?.parse().ok()?;
            let patch = parts.next()?.parse().ok()?;
            Some((major, minor, patch))
        })
}

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum AdapterError {
    /// The agent's ACP entrypoint is its own command.
    #[error("the agent has no adapter to install")]
    NoAdapter,
    #[error("Node.js {required} or newer was not found")]
    NodeMissing { required: u64 },
    #[error("Node.js {version} is older than the required {required}")]
    NodeUnsupported { version: String, required: u64 },
    #[error("Node.js version could not be read: {message}")]
    NodeUnknown { message: String },
    #[error("downloading {package} failed: {message}")]
    Download { package: String, message: String },
    #[error("{package} does not match its pinned integrity")]
    Integrity { package: String },
    #[error("{package} could not be unpacked: {message}")]
    Package { package: String, message: String },
    #[error("adapter files could not be written: {message}")]
    Io { message: String },
}

impl From<std::io::Error> for AdapterError {
    fn from(error: std::io::Error) -> Self {
        Self::Io {
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_from_cli_outputs() {
        assert_eq!(parse_version("2.1.287 (Claude Code)"), Some((2, 1, 287)));
        assert_eq!(parse_version("codex-cli 0.159.3\n"), Some((0, 159, 3)));
        assert_eq!(parse_version("v22.23.1"), Some((22, 23, 1)));
        assert_eq!(parse_version("unknown"), None);
    }

    #[test]
    fn setup_values_serialize_in_the_platform_shape() {
        assert_eq!(
            serde_json::to_value(CliVersionStatus::Unsupported {
                minimum: "2.0.0".into()
            })
            .unwrap(),
            serde_json::json!({ "state": "unsupported", "minimum": "2.0.0" })
        );
        assert_eq!(
            serde_json::to_value(AdapterInstallState::NeedsUpdate {
                installed_version: "2.1.0".into()
            })
            .unwrap(),
            serde_json::json!({ "state": "needs_update", "installedVersion": "2.1.0" })
        );
        assert_eq!(
            serde_json::to_value(AdapterError::Integrity {
                package: "zod".into()
            })
            .unwrap(),
            serde_json::json!({ "code": "integrity", "package": "zod" })
        );
    }
}

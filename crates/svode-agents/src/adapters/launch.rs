use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;
use svode_core::agent_adapters::{AgentAdapterKind, resolve_space_executable, system_home_dir};

use super::launcher::{CODEX_EXECUTABLE_ENV, codex_launcher};
use super::{
    AdapterError, AdapterInstallState, AdapterPin, AdapterStore, CliVersionStatus,
    InstalledAdapter, detect_node, evaluate_cli_version,
};
use crate::registry::{AcpEntrypoint, AdapterRuntimeRegistry, AdapterTarget, RuntimeCommandRunner};
use crate::runtime::{AcpLaunch, LaunchEnvironment};

/// Why an agent cannot start now (Stage 10 `03` A1). Each is a recoverable
/// outcome of its own; one agent's outcome never changes another's. Sign-in
/// and start failures appear only once the agent runs.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "code",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LaunchUnavailable {
    #[error("the agent is disabled")]
    Disabled,
    #[error("{executable} executable was not found")]
    ExecutableMissing { executable: String },
    #[error("the agent is not supported yet")]
    NotSupported,
    #[error("Node.js {required} or newer was not found")]
    NodeMissing { required: u64 },
    #[error("Node.js {version} is older than the required {required}")]
    NodeUnsupported { version: String, required: u64 },
    #[error("Node.js version could not be read: {message}")]
    NodeUnknown { message: String },
    #[error("the adapter is not installed")]
    AdapterNotInstalled,
    #[error("the installed adapter {installed_version} needs an update")]
    AdapterNeedsUpdate { installed_version: String },
    #[error("CLI {version} is older than the supported {minimum}")]
    CliUnsupported {
        agent: AgentAdapterKind,
        version: String,
        minimum: String,
    },
}

/// How a new session offers an agent for chat (Stage 10 `04`, `03` A1/A8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ChatOffer {
    /// The agent can start a chat session now.
    Available,
    /// The agent can start, but its own sign-in check reports no sign-in
    /// (`03` A5): the draft offers "Sign in" before the first send.
    SignInRequired,
    /// The agent is enabled and on this device, but cannot start until
    /// the user recovers it in the agent settings.
    Unavailable { reason: LaunchUnavailable },
}

/// The offer of an agent whose launch plan resolved to `plan` and whose
/// sign-in check reported `authenticated` (`None` without a check or with
/// an unreadable one); `None` for an agent a new session does not offer at
/// all: deferred, disabled, not on this device, unsupported, or with an
/// adapter that is not installed, which leaves it disabled.
pub fn chat_offer<T>(
    deferred: bool,
    plan: &Result<T, LaunchUnavailable>,
    authenticated: Option<bool>,
) -> Option<ChatOffer> {
    if deferred {
        return None;
    }
    match plan {
        Ok(_) if authenticated == Some(false) => Some(ChatOffer::SignInRequired),
        Ok(_) => Some(ChatOffer::Available),
        Err(
            LaunchUnavailable::Disabled
            | LaunchUnavailable::ExecutableMissing { .. }
            | LaunchUnavailable::NotSupported
            | LaunchUnavailable::AdapterNotInstalled,
        ) => None,
        Err(reason) => Some(ChatOffer::Unavailable {
            reason: reason.clone(),
        }),
    }
}

/// Why a new session leaves out an agent that `chat_offer` does not offer
/// although it is not deferred: disabled, not on this device, unsupported
/// or without its adapter. `None` for an offered or a deferred agent. The
/// Agents collection names its readiness by it (Stage 11 DF-308).
pub fn chat_unoffered<T>(
    deferred: bool,
    plan: &Result<T, LaunchUnavailable>,
) -> Option<LaunchUnavailable> {
    match plan {
        Err(reason) if !deferred && chat_offer(deferred, plan, None).is_none() => {
            Some(reason.clone())
        }
        _ => None,
    }
}

/// Where and with what a host starts an agent.
#[derive(Debug, Clone)]
pub struct LaunchContext {
    /// `cwd` is the Space whose local override of the executable applies,
    /// otherwise the home directory; `search_path` is the login shell PATH
    /// when the host knows it.
    pub target: AdapterTarget,
    /// Base environment of the agent process; `None` inherits the host's.
    pub environment: Option<LaunchEnvironment>,
    /// Variables of the launch provenance, such as a Routine caller token.
    pub env: BTreeMap<String, String>,
}

impl AdapterStore {
    /// The launch plan of an available agent, or the first reason it is
    /// not available, in the order of A1. `enabled_choice` is the user's
    /// last enable or disable choice, which the host stores. Only bounded
    /// `--version` probes run; nothing is installed and no ACP process
    /// starts.
    pub async fn launch_plan(
        &self,
        agent: AgentAdapterKind,
        enabled_choice: Option<bool>,
        context: &LaunchContext,
        runner: &dyn RuntimeCommandRunner,
    ) -> Result<AcpLaunch, LaunchUnavailable> {
        if enabled_choice == Some(false) {
            return Err(LaunchUnavailable::Disabled);
        }
        let target = &context.target;
        let home = system_home_dir().unwrap_or_else(|| target.cwd.clone());
        let executable =
            resolve_space_executable(agent, &target.cwd, &home, target.search_path.as_deref())
                .ok_or_else(|| LaunchUnavailable::ExecutableMissing {
                    executable: agent.executable().to_string(),
                })?;
        let entrypoint = AdapterRuntimeRegistry
            .acp_entrypoint(agent)
            .ok_or(LaunchUnavailable::NotSupported)?;
        let adapter_run = match entrypoint {
            AcpEntrypoint::Command { .. } => None,
            AcpEntrypoint::Adapter { adapter: pin, .. } => {
                Some(self.adapter_run(pin, target, runner).await?)
            }
        };
        let version = AdapterRuntimeRegistry
            .cli_version(agent, &executable, target, runner)
            .await
            .ok();
        if let CliVersionStatus::Unsupported { minimum } =
            evaluate_cli_version(agent, version.as_deref())
        {
            return Err(LaunchUnavailable::CliUnsupported {
                agent,
                version: version.unwrap_or_default().trim().to_string(),
                minimum,
            });
        }
        let mut launch = AdapterRuntimeRegistry
            .acp_launch(
                agent,
                &executable,
                adapter_run
                    .as_ref()
                    .map(|(node, installed)| (node.as_path(), installed)),
                &home,
            )
            .ok_or(LaunchUnavailable::NotSupported)?;
        // DF-213: the Codex adapter runs the user's Codex through Svode's
        // launcher. One that cannot be written leaves the direct launch: the
        // agent still starts, and its threads unload after Codex's delay.
        if let (AcpEntrypoint::Adapter { executable_env, .. }, Some((_, installed))) =
            (entrypoint, &adapter_run)
            && agent == AgentAdapterKind::Codex
            && let Ok(launcher) = codex_launcher(&installed.dir)
        {
            launch.env.insert(
                executable_env.to_string(),
                launcher.to_string_lossy().into_owned(),
            );
            launch.env.insert(
                CODEX_EXECUTABLE_ENV.to_string(),
                executable.to_string_lossy().into_owned(),
            );
        }
        launch.environment = context.environment.clone();
        // The description's variables win over the provenance's.
        let mut env = context.env.clone();
        env.append(&mut launch.env);
        launch.env = env;
        Ok(launch)
    }

    /// Node.js of the version the adapter requires and the installed
    /// adapter of the current pin.
    async fn adapter_run(
        &self,
        pin: &AdapterPin,
        target: &AdapterTarget,
        runner: &dyn RuntimeCommandRunner,
    ) -> Result<(PathBuf, InstalledAdapter), LaunchUnavailable> {
        let node = detect_node(
            pin.node_major,
            &target.cwd,
            target.search_path.as_deref(),
            runner,
        )
        .await
        .require(pin.node_major)
        .map_err(|error| match error {
            AdapterError::NodeUnsupported { version, required } => {
                LaunchUnavailable::NodeUnsupported { version, required }
            }
            AdapterError::NodeUnknown { message } => LaunchUnavailable::NodeUnknown { message },
            _ => LaunchUnavailable::NodeMissing {
                required: pin.node_major,
            },
        })?;
        let installed = match self.state(pin) {
            AdapterInstallState::NeedsUpdate { installed_version } => {
                return Err(LaunchUnavailable::AdapterNeedsUpdate { installed_version });
            }
            AdapterInstallState::NotInstalled | AdapterInstallState::Installed { .. } => self
                .installed(pin)
                .ok_or(LaunchUnavailable::AdapterNotInstalled)?,
        };
        Ok((node, installed))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::future::Future;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::pin::Pin;

    use super::*;
    use crate::adapters::adapter_pin;
    use crate::registry::{RuntimeCommandOutput, RuntimeCommandRequest};

    /// Answers `--version` of `node` and of the agent's CLI.
    struct Versions {
        node: &'static str,
        cli: &'static str,
    }

    impl RuntimeCommandRunner for Versions {
        fn run<'a>(
            &'a self,
            request: &'a RuntimeCommandRequest,
        ) -> Pin<Box<dyn Future<Output = Result<RuntimeCommandOutput, String>> + Send + 'a>>
        {
            let stdout = if request.program.ends_with("node") {
                self.node
            } else {
                self.cli
            };
            Box::pin(async move {
                Ok(RuntimeCommandOutput {
                    exit_code: Some(0),
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                })
            })
        }
    }

    fn executable(dir: &Path, name: &str) {
        let path = dir.join(name);
        fs::write(&path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn install(root: &Path, version: &str) {
        let pin = adapter_pin(AgentAdapterKind::Codex).unwrap();
        install_pin(root, pin, version);
    }

    fn install_pin(root: &Path, pin: &AdapterPin, version: &str) {
        let dir = root.join(pin.agent.as_str()).join(version);
        let entry = dir.join("node_modules").join(pin.package).join(pin.entry);
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(&entry, "").unwrap();
        fs::write(
            dir.join("svode-adapter.json"),
            format!(r#"{{"package":"{}","version":"{version}"}}"#, pin.package),
        )
        .unwrap();
    }

    fn context(bin: &Path) -> LaunchContext {
        LaunchContext {
            target: AdapterTarget {
                cwd: bin.to_path_buf(),
                search_path: Some(OsString::from(bin)),
            },
            environment: Some(LaunchEnvironment::new([(
                OsString::from("XAI_API_KEY"),
                OsString::from("from-profile"),
            )])),
            env: BTreeMap::from([
                ("SVODE_MCP_ROUTINE_CALLER_TOKEN".into(), "token".into()),
                ("CODEX_PATH".into(), "/provenance/codex".into()),
            ]),
        }
    }

    const READY: Versions = Versions {
        node: "v20.0.0",
        cli: "codex-cli 0.166.0",
    };

    #[tokio::test]
    async fn an_available_agent_runs_its_adapter_on_node_with_the_users_cli() {
        let root = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        executable(bin.path(), "codex");
        executable(bin.path(), "node");
        let pin = adapter_pin(AgentAdapterKind::Codex).unwrap();
        install(root.path(), pin.version);
        let store = AdapterStore::new(root.path().to_path_buf());

        let mut routine = context(bin.path());
        routine
            .env
            .insert("CODEX_ACP_PROMPT_SUGGESTIONS".into(), "true".into());
        let launch = store
            .launch_plan(AgentAdapterKind::Codex, None, &routine, &READY)
            .await
            .unwrap();
        assert_eq!(
            launch
                .env
                .get("CODEX_ACP_PROMPT_SUGGESTIONS")
                .map(String::as_str),
            Some("false")
        );
        assert_eq!(launch.agent, "codex");
        assert_eq!(launch.program, bin.path().join("node"));
        assert!(launch.args[0].ends_with(pin.entry));
        // DF-213: the adapter runs the user's Codex through the launcher.
        assert_eq!(
            launch.env.get("CODEX_PATH"),
            Some(
                &root
                    .path()
                    .join("codex")
                    .join(pin.version)
                    .join("svode-codex")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(
            launch.env.get("SVODE_CODEX_EXECUTABLE"),
            Some(&bin.path().join("codex").to_string_lossy().into_owned())
        );
        assert_eq!(
            launch
                .env
                .get("SVODE_MCP_ROUTINE_CALLER_TOKEN")
                .map(String::as_str),
            Some("token")
        );
        assert_eq!(
            launch
                .environment
                .as_ref()
                .and_then(|environment| environment.get("XAI_API_KEY")),
            Some(std::ffi::OsStr::new("from-profile"))
        );
        let newer = Versions {
            node: "v22.0.0",
            cli: "codex-cli 0.170.0",
        };
        assert!(
            store
                .launch_plan(
                    AgentAdapterKind::Codex,
                    Some(true),
                    &context(bin.path()),
                    &newer
                )
                .await
                .is_ok()
        );
    }

    /// Answers like `READY` and records the programs whose version it read.
    struct Recording(std::sync::Mutex<Vec<PathBuf>>, Versions);

    impl RuntimeCommandRunner for Recording {
        fn run<'a>(
            &'a self,
            request: &'a RuntimeCommandRequest,
        ) -> Pin<Box<dyn Future<Output = Result<RuntimeCommandOutput, String>> + Send + 'a>>
        {
            self.0.lock().unwrap().push(request.program.clone());
            self.1.run(request)
        }
    }

    #[tokio::test]
    async fn claude_checks_and_passes_the_same_space_cli_to_the_adapter() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        let space = home.path().join("Мой Space");
        let agent = AgentAdapterKind::ClaudeCode;
        let pin = adapter_pin(agent).unwrap();
        let root = home.path().join("adapters");
        install_pin(&root, pin, pin.version);
        let store = AdapterStore::new(root);
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(space.join(".svode")).unwrap();
        executable(&bin, "node");
        executable(&bin, "claude");
        executable(&space, "my claude");
        fs::write(
            space.join(".svode/local.json"),
            r#"{"agent":{"cliPaths":{"claude-code":"my claude"}}}"#,
        )
        .unwrap();
        let mut context = context(&bin);
        context.target.cwd = space.clone();
        let key = "CLAUDE_CODE_EXECUTABLE";
        context.env.insert(key.into(), "/provenance/claude".into());
        let chosen = space.join("my claude");
        for cli in ["2.1.326", "2.1.327", "2.1.355", "dev build"] {
            let runner = Recording(
                Default::default(),
                Versions {
                    node: "v22.0.0",
                    cli,
                },
            );
            let setup = store
                .agent_setup(agent, None, &context.target, &runner)
                .await;
            assert_eq!(setup.cli.executable_path.as_deref(), chosen.to_str());
            let plan = store.launch_plan(agent, None, &context, &runner).await;
            if cli == "2.1.326" {
                assert!(
                    matches!(setup.cli_version, CliVersionStatus::Unsupported {ref minimum} if minimum == "2.1.327")
                );
                assert!(
                    matches!(plan, Err(LaunchUnavailable::CliUnsupported { version, minimum, .. }) if version == cli && minimum == "2.1.327")
                );
            } else {
                let launch = plan.unwrap();
                assert_eq!(launch.env.get(key).map(String::as_str), chosen.to_str());
                assert_eq!(launch.program, bin.join("node"));
            }
            let probes = runner.0.lock().unwrap();
            assert!(probes.contains(&chosen));
            assert!(!probes.contains(&bin.join("claude")));
        }
    }

    #[tokio::test]
    async fn pi_runs_the_selected_space_command_on_node_twenty_without_a_cli_floor() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        let space = home.path().join("Space");
        let root = home.path().join("adapters");
        let agent = AgentAdapterKind::Pi;
        let pin = adapter_pin(agent).unwrap();
        install_pin(&root, pin, pin.version);
        let store = AdapterStore::new(root);
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(space.join(".svode")).unwrap();
        executable(&bin, "node");
        executable(&bin, "pi");
        executable(&space, "my pi");
        fs::write(
            space.join(".svode/local.json"),
            r#"{"agent":{"cliPaths":{"pi":"my pi"}}}"#,
        )
        .unwrap();
        let mut context = context(&bin);
        context.target.cwd = space.clone();
        let key = "PI_ACP_PI_COMMAND";
        context.env.insert(key.into(), "/provenance/pi".into());
        let chosen = space.join("my pi");
        let mut runner = Versions {
            node: "v19.0.0",
            cli: "dev build",
        };
        assert!(matches!(
            store.launch_plan(agent, None, &context, &runner).await,
            Err(LaunchUnavailable::NodeUnsupported { required: 20, .. })
        ));
        runner.node = "v20.0.0";
        let setup = store
            .agent_setup(agent, None, &context.target, &runner)
            .await;
        assert_eq!(setup.cli.executable_path.as_deref(), chosen.to_str());
        let launch = store
            .launch_plan(agent, None, &context, &runner)
            .await
            .unwrap();
        assert_eq!(launch.program, bin.join("node"));
        assert_eq!(launch.env.get(key).map(String::as_str), chosen.to_str());
        assert!(launch.session_per_connection);
    }

    #[tokio::test]
    async fn codex_runs_the_executable_of_its_provenance_through_the_launcher() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("Svode данные").join("agent-adapters");
        let bin = home.path().join("bin");
        let space = home.path().join("Мой Space");
        let codex = space.join("tools").join("my codex");
        fs::create_dir_all(codex.parent().unwrap()).unwrap();
        fs::create_dir_all(&bin).unwrap();
        executable(&bin, "codex");
        executable(&bin, "node");
        executable(codex.parent().unwrap(), "my codex");
        fs::create_dir_all(space.join(".svode")).unwrap();
        fs::write(
            space.join(".svode/local.json"),
            r#"{"agent":{"cliPaths":{"codex":"tools/my codex"}}}"#,
        )
        .unwrap();
        let pin = adapter_pin(AgentAdapterKind::Codex).unwrap();
        install(&root, pin.version);
        let store = AdapterStore::new(root.clone());
        let context = LaunchContext {
            target: AdapterTarget {
                cwd: space.clone(),
                search_path: Some(OsString::from(&bin)),
            },
            environment: None,
            env: BTreeMap::new(),
        };
        let runner = Recording(Default::default(), READY);

        let launch = store
            .launch_plan(AgentAdapterKind::Codex, None, &context, &runner)
            .await
            .unwrap();
        let setup = store
            .agent_setup(AgentAdapterKind::Codex, None, &context.target, &runner)
            .await;
        assert_eq!(setup.cli.executable_path.as_deref(), codex.to_str());
        assert_eq!(setup.cli_version, CliVersionStatus::Supported);
        let launcher = root.join("codex").join(pin.version).join("svode-codex");
        assert_eq!(
            launch
                .env
                .get("CODEX_ACP_PROMPT_SUGGESTIONS")
                .map(String::as_str),
            Some("false")
        );
        // The Space-local override reaches the launcher, and the version
        // check reads that executable, not the launcher.
        assert_eq!(
            launch.env.get("SVODE_CODEX_EXECUTABLE"),
            Some(&codex.to_string_lossy().into_owned())
        );
        assert_eq!(
            launch.env.get("CODEX_PATH"),
            Some(&launcher.to_string_lossy().into_owned())
        );
        assert!(runner.0.lock().unwrap().contains(&codex));
        assert!(!runner.0.lock().unwrap().contains(&launcher));
        assert!(
            fs::read_to_string(&launcher)
                .unwrap()
                .starts_with("#!/bin/sh")
        );
        assert_ne!(
            fs::metadata(&launcher).unwrap().permissions().mode() & 0o111,
            0
        );

        // A launcher that cannot be written leaves the direct launch.
        let dir = launcher.parent().unwrap();
        fs::remove_file(&launcher).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        let direct = store
            .launch_plan(AgentAdapterKind::Codex, None, &context, &runner)
            .await;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        let direct = direct.unwrap();
        assert_eq!(
            direct.env.get("CODEX_PATH"),
            Some(&codex.to_string_lossy().into_owned())
        );
        assert_eq!(direct.env.get("SVODE_CODEX_EXECUTABLE"), None);
    }

    #[tokio::test]
    async fn each_missing_prerequisite_is_its_own_outcome_and_starts_nothing() {
        let root = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        executable(bin.path(), "codex");
        let store = AdapterStore::new(root.path().to_path_buf());
        let plan = |choice, runner| {
            let store = &store;
            let context = context(bin.path());
            async move {
                store
                    .launch_plan(AgentAdapterKind::Codex, choice, &context, runner)
                    .await
                    .unwrap_err()
            }
        };

        assert_eq!(plan(Some(false), &READY).await, LaunchUnavailable::Disabled);
        assert_eq!(
            plan(None, &READY).await,
            LaunchUnavailable::NodeMissing { required: 20 }
        );
        executable(bin.path(), "node");
        let old_node = Versions {
            node: "v19.0.0",
            cli: "codex-cli 0.166.0",
        };
        assert_eq!(
            plan(None, &old_node).await,
            LaunchUnavailable::NodeUnsupported {
                version: "v19.0.0".into(),
                required: 20
            }
        );
        assert_eq!(
            plan(None, &READY).await,
            LaunchUnavailable::AdapterNotInstalled
        );
        install(root.path(), "0.0.1");
        assert_eq!(
            plan(None, &READY).await,
            LaunchUnavailable::AdapterNeedsUpdate {
                installed_version: "0.0.1".into()
            }
        );
        install(
            root.path(),
            adapter_pin(AgentAdapterKind::Codex).unwrap().version,
        );
        fs::remove_dir_all(root.path().join("codex/0.0.1")).unwrap();
        let old_cli = Versions {
            node: "v22.0.0",
            cli: "codex-cli 0.165.9\n",
        };
        assert_eq!(
            plan(None, &old_cli).await,
            LaunchUnavailable::CliUnsupported {
                agent: AgentAdapterKind::Codex,
                version: "codex-cli 0.165.9".into(),
                minimum: "0.166.0".into()
            }
        );
        assert_eq!(
            serde_json::to_value(LaunchUnavailable::AdapterNeedsUpdate {
                installed_version: "0.0.1".into()
            })
            .unwrap(),
            serde_json::json!({ "code": "adapter_needs_update", "installedVersion": "0.0.1" })
        );
    }

    #[tokio::test]
    async fn an_agent_with_its_own_command_needs_no_node_or_adapter() {
        let root = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        executable(bin.path(), "opencode");
        let store = AdapterStore::new(root.path().to_path_buf());
        let opencode = |cli| Versions { node: "", cli };

        let launch = store
            .launch_plan(
                AgentAdapterKind::Opencode,
                None,
                &context(bin.path()),
                &opencode("2.0.22"),
            )
            .await
            .unwrap();
        assert_eq!(launch.agent, "opencode");
        assert_eq!(launch.program, bin.path().join("opencode"));
        assert_eq!(launch.args, ["acp"]);
        // Only the provenance variables are added.
        assert_eq!(
            launch.env.keys().collect::<Vec<_>>(),
            ["CODEX_PATH", "SVODE_MCP_ROUTINE_CALLER_TOKEN"]
        );
    }

    #[tokio::test]
    async fn setup_and_launch_apply_the_same_cli_requirements() {
        let root = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        executable(bin.path(), "node");
        let store = AdapterStore::new(root.path().to_path_buf());
        let context = context(bin.path());
        for agent in AgentAdapterKind::ALL {
            let current = match agent {
                AgentAdapterKind::Codex => "0.166.0",
                AgentAdapterKind::ClaudeCode => "2.1.327",
                AgentAdapterKind::Opencode => "2.0.22",
                AgentAdapterKind::Cursor => "2026.10.01-e373342",
                AgentAdapterKind::Pi => "1.0.0",
                AgentAdapterKind::Hermes => "2026.9.24",
                AgentAdapterKind::GrokBuild => "1.0.46",
                AgentAdapterKind::QwenCode => "0.24.7",
                AgentAdapterKind::KimiCode => "2.0.0",
            };
            executable(bin.path(), agent.executable());
            if let Some(pin) = adapter_pin(agent) {
                install_pin(root.path(), pin, pin.version);
            }
            for cli in [
                "0.165.9",
                "2.1.326",
                "kimi, version 1.52.0",
                current,
                "9999.1.1",
                "dev build",
                "",
            ] {
                let runner = Versions {
                    node: "v22.0.0",
                    cli,
                };
                let setup = store
                    .agent_setup(agent, None, &context.target, &runner)
                    .await;
                let plan = store.launch_plan(agent, None, &context, &runner).await;
                let wire = serde_json::to_value(&setup).unwrap();
                assert!(wire.get("cliRange").is_none());
                assert_eq!(
                    setup.cli.version.as_deref(),
                    (!cli.is_empty()).then_some(cli)
                );
                let excluded = match (agent, cli) {
                    (AgentAdapterKind::Codex, "0.165.9") => Some("0.166.0"),
                    (
                        AgentAdapterKind::ClaudeCode,
                        "0.165.9" | "kimi, version 1.52.0" | "2.1.326",
                    ) => Some("2.1.327"),
                    (AgentAdapterKind::KimiCode, "kimi, version 1.52.0") => Some("2.0.0"),
                    _ => None,
                };
                if let Some(minimum) = excluded {
                    assert_eq!(
                        wire["cliVersion"],
                        serde_json::json!({"state":"unsupported","minimum":minimum})
                    );
                    assert_eq!(
                        plan.unwrap_err(),
                        LaunchUnavailable::CliUnsupported {
                            agent,
                            version: cli.into(),
                            minimum: minimum.into(),
                        }
                    );
                } else {
                    let state = if matches!(cli, "" | "dev build") {
                        "unknown"
                    } else {
                        "supported"
                    };
                    assert_eq!(wire["cliVersion"]["state"], state, "{agent:?} {cli}");
                    assert!(plan.is_ok(), "{agent:?} {cli}: {:?}", plan.err());
                }
            }
        }
    }
}

#[cfg(test)]
mod chat_offer_tests {
    use super::*;

    #[test]
    fn a_new_session_offers_agents_on_this_device_and_names_why_it_leaves_out_the_others() {
        let available: Result<(), LaunchUnavailable> = Ok(());
        assert_eq!(
            chat_offer(false, &available, None),
            Some(ChatOffer::Available)
        );
        assert_eq!(
            chat_offer(false, &available, Some(true)),
            Some(ChatOffer::Available)
        );
        assert_eq!(
            chat_offer(false, &available, Some(false)),
            Some(ChatOffer::SignInRequired)
        );
        assert_eq!(chat_offer(true, &available, Some(false)), None);
        for hidden in [
            LaunchUnavailable::Disabled,
            LaunchUnavailable::ExecutableMissing {
                executable: "codex".into(),
            },
            LaunchUnavailable::NotSupported,
            LaunchUnavailable::AdapterNotInstalled,
        ] {
            assert_eq!(
                chat_offer::<()>(false, &Err(hidden.clone()), Some(false)),
                None
            );
            assert_eq!(
                chat_unoffered::<()>(false, &Err(hidden.clone())),
                Some(hidden.clone())
            );
            assert_eq!(chat_unoffered::<()>(true, &Err(hidden)), None);
        }
        assert_eq!(chat_unoffered(false, &available), None);
        let outdated = LaunchUnavailable::AdapterNeedsUpdate {
            installed_version: "0.1.0".into(),
        };
        assert_eq!(
            chat_offer::<()>(false, &Err(outdated.clone()), Some(false)),
            Some(ChatOffer::Unavailable {
                reason: outdated.clone()
            })
        );
        assert_eq!(chat_unoffered::<()>(false, &Err(outdated)), None);
    }
}

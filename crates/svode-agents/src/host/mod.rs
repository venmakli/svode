//! Agent selection, settings and launch preparation on the machine that
//! runs the agent. Desktop and windowless runtimes use the same owner.

mod drafts;
pub mod session_types;
pub mod sessions;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use svode_core::agent_adapters::{
    AgentAdapterKind, AgentId, CustomAgentId, resolve_executable_path, system_home_dir,
};
use svode_core::default_agent::{self, DefaultAgent};
use tokio::task::JoinSet;

use crate::adapters::{
    AdapterError, AdapterStore, AgentSetup, ChatOffer, LaunchContext, LaunchUnavailable,
    RegistryPackageSource, adapter_pin, agent_enabled, chat_offer, chat_unoffered,
};
use crate::custom::{
    CustomAgent, CustomAgentDefinition, CustomAgentError, CustomAgentSetup, custom_agent_setup,
    custom_draft_launch_plan, custom_launch_plan, new_custom_agent_id,
};
use crate::environment::{LoginEnvironment, ProcessPath};
use crate::registry::{
    AdapterRuntimeRegistry, AdapterTarget, AgentVerdict, CatalogSource, SystemRuntimeCommandRunner,
};
use crate::{AcpLaunch, AgentCheck, AgentInfo, AgentRuntime};

#[derive(Debug, thiserror::Error)]
pub enum AgentSetupError {
    #[error("home directory is unavailable")]
    HomeUnavailable,
    #[error("{0}")]
    InvalidConfig(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Serde(#[from] serde_json::Error),
    #[error(transparent)]
    CustomAgent(#[from] CustomAgentError),
    #[error(transparent)]
    Adapter(#[from] AdapterError),
}

/// One agent a new session offers for chat.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAgent {
    pub agent: String,
    pub name: String,
    pub offer: ChatOffer,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAgents {
    /// In the order of the agent settings: registry agents, then custom
    /// agents in the order the user added them.
    pub agents: Vec<ChatAgent>,
    /// The agents the chat leaves out, in the same order, with why: only
    /// the Agents collection reads them, for its readiness (DF-308).
    pub unoffered: Vec<UnofferedChatAgent>,
}

/// An agent a new session does not offer, and why.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnofferedChatAgent {
    pub agent: String,
    pub reason: LaunchUnavailable,
}

const ENABLEMENT_FILE: &str = "agents.json";
const CUSTOM_AGENTS: &str = "customAgents";
const DECLARED: &str = "declared";
const LAST_CHAT_AGENT: &str = "lastChatAgent";

/// Clones share one store, package source, choices lock and draft checks.
#[derive(Clone)]
pub struct AgentSetupHost {
    store: Arc<AdapterStore>,
    source: Arc<RegistryPackageSource>,
    config_dir: PathBuf,
    search_path: Arc<ProcessPath>,
    /// Serializes read-modify-write of `agents.json`.
    choices: Arc<Mutex<()>>,
    /// The last passed check of a form before it was saved, by the custom
    /// agent it edits; `None` adds one.
    draft_checks: Arc<Mutex<HashMap<Option<CustomAgentId>, DraftCheck>>>,
    enabled: Arc<EnabledAgentsPublication>,
}

/// The set of enabled built-in agents subscribers last learned and how they
/// learn it changed (DF-257). Every computation of the set records it here,
/// so an agent found or lost on the device is published like an enable or
/// disable.
#[derive(Default)]
struct EnabledAgentsPublication {
    published: Mutex<Option<Vec<AgentAdapterKind>>>,
    notify: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl EnabledAgentsPublication {
    /// Records `agents` as the set subscribers know and tells them when it
    /// differs from the one recorded before, or when `announce` asks to.
    /// The first set recorded is the one its reader got, so it tells
    /// nobody.
    fn publish(&self, agents: &[AgentAdapterKind], announce: bool) {
        let changed = {
            let mut published = self.published.lock().unwrap();
            let changed = published.as_deref().is_some_and(|last| last != agents);
            *published = Some(agents.to_vec());
            changed
        };
        if changed || announce {
            self.notify();
        }
    }

    fn notify(&self) {
        if let Some(notify) = self.notify.get() {
            notify();
        }
    }
}

struct DraftCheck {
    definition: CustomAgentDefinition,
    declared: AgentInfo,
}

impl AgentSetupHost {
    pub fn new(data_dir: &Path, config_dir: PathBuf) -> Self {
        Self {
            store: Arc::new(AdapterStore::new(data_dir.join("agent-adapters"))),
            source: Arc::new(RegistryPackageSource::new()),
            config_dir,
            search_path: ProcessPath::session(),
            choices: Arc::new(Mutex::new(())),
            draft_checks: Arc::default(),
            enabled: Arc::default(),
        }
    }

    /// The home directory, where no Space-local override applies, and the
    /// login shell PATH.
    pub async fn settings_target(&self) -> Result<AdapterTarget, AgentSetupError> {
        let cwd = system_home_dir().ok_or(AgentSetupError::HomeUnavailable)?;
        Ok(AdapterTarget {
            cwd,
            search_path: self.search_path.get().await.map(ToOwned::to_owned),
        })
    }

    /// Every registry agent in registry order; the agents are read concurrently,
    /// so a slow CLI does not hold the others.
    pub async fn list(&self) -> Result<Vec<AgentSetup>, AgentSetupError> {
        let target = self.settings_target().await?;
        let mut reads = JoinSet::new();
        for (order, agent) in AgentAdapterKind::ALL.into_iter().enumerate() {
            let state = self.clone();
            let target = target.clone();
            reads.spawn(async move { (order, state.setup_in(agent, &target).await) });
        }
        let mut setups = reads.join_all().await;
        setups.sort_by_key(|(order, _)| *order);
        // An agent found or lost on the device changes the enabled agents.
        self.enabled_agents_in(&target, false);
        Ok(setups.into_iter().map(|(_, setup)| setup).collect())
    }

    /// The agents a new session draft offers (Stage 10 `04`, `03` A1/A5/A8).
    /// Launch plans and the agents' own sign-in checks are resolved: bounded
    /// version and sign-in status probes, no ACP process. An agent's ACP
    /// `initialize` succeeds without sign-in, so its sign-in check is what
    /// shows "Sign in" before the first send.
    pub async fn chat_agents(&self) -> Result<ChatAgents, AgentSetupError> {
        let agents = AgentAdapterKind::ALL
            .into_iter()
            .map(|agent| (agent.as_str().to_string(), agent.display_name().to_string()))
            .chain(self.custom_agents().into_iter().map(|custom| {
                (
                    custom.id.agent_id().as_str().to_string(),
                    custom.definition.name,
                )
            }));
        let target = self.settings_target().await?;
        let mut reads = JoinSet::new();
        for (order, (agent, name)) in agents.enumerate() {
            let state = self.clone();
            let target = target.clone();
            reads.spawn(async move {
                let offer = state.chat_offer(&agent, &target).await;
                (order, agent, name, offer)
            });
        }
        let mut read = reads.join_all().await;
        read.sort_by_key(|(order, ..)| *order);
        // An agent found or lost on the device changes the enabled agents.
        self.enabled_agents_in(&target, false);
        let mut agents = Vec::new();
        let mut unoffered = Vec::new();
        for (_, agent, name, offer) in read {
            match offer {
                Some(Ok(offer)) => agents.push(ChatAgent { agent, name, offer }),
                Some(Err(reason)) => unoffered.push(UnofferedChatAgent { agent, reason }),
                None => {}
            }
        }
        Ok(ChatAgents { agents, unoffered })
    }

    pub async fn setup(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AgentSetupError> {
        Ok(self.setup_in(agent, &self.settings_target().await?).await)
    }

    async fn setup_in(&self, agent: AgentAdapterKind, target: &AdapterTarget) -> AgentSetup {
        self.store
            .agent_setup(
                agent,
                self.choice(agent.as_str()),
                target,
                &SystemRuntimeCommandRunner,
            )
            .await
    }

    /// Record the choice only after preparation succeeds.
    pub async fn enable(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AgentSetupError> {
        self.store
            .prepare_enable(
                agent,
                &self.settings_target().await?,
                &SystemRuntimeCommandRunner,
                self.source.as_ref(),
            )
            .await?;
        self.set_choice(agent.as_str(), true)?;
        self.announce_enabled_agents().await;
        self.setup(agent).await
    }

    pub async fn update_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AgentSetupError> {
        self.store
            .install_adapter(
                agent,
                &self.settings_target().await?,
                &SystemRuntimeCommandRunner,
                self.source.as_ref(),
            )
            .await?;
        self.setup(agent).await
    }

    pub async fn remove_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AgentSetupError> {
        self.store.uninstall(agent).await?;
        self.announce_enabled_agents().await;
        self.setup(agent).await
    }

    /// Lists custom agents in their saved order without starting any process.
    pub async fn list_custom(
        &self,
        runtime: &AgentRuntime,
    ) -> Result<Vec<CustomAgentSetup>, AgentSetupError> {
        let mut setups = Vec::new();
        for agent in self.custom_agents() {
            let declared = runtime.declared(agent.id.agent_id().as_str());
            setups.push(self.custom_setup(&agent, declared).await?);
        }
        Ok(setups)
    }

    pub async fn custom_setup(
        &self,
        agent: &CustomAgent,
        declared: Option<AgentInfo>,
    ) -> Result<CustomAgentSetup, AgentSetupError> {
        Ok(custom_agent_setup(
            agent,
            self.choice(agent.id.agent_id().as_str()),
            &self.settings_target().await?,
            declared,
        ))
    }

    pub fn on_enabled_changed(&self, notify: impl Fn() + Send + Sync + 'static) {
        if self.enabled.notify.set(Box::new(notify)).is_err() {
            tracing::warn!("enabled agent changes are already published");
        }
    }

    fn choice(&self, agent: &str) -> Option<bool> {
        read_choices(&self.config_dir)
            .unwrap_or_else(|error| {
                tracing::warn!("agent enable choices are unreadable: {error}");
                BTreeMap::new()
            })
            .get(agent)
            .copied()
    }

    pub fn set_choice(&self, agent: &str, enabled: bool) -> Result<(), AgentSetupError> {
        let _guard = self.choices.lock().unwrap();
        write_choice(&self.config_dir, agent, enabled)
    }

    /// The agent the chat remembered as last used before the device had a
    /// default agent: only the initial value of the default agent.
    fn last_chat_agent(&self) -> Option<String> {
        read_file(&self.config_dir)
            .ok()
            .flatten()?
            .get(LAST_CHAT_AGENT)?
            .as_str()
            .map(str::to_string)
    }

    #[cfg(test)]
    fn set_last_chat_agent(&self, agent: &str) -> Result<(), AgentSetupError> {
        let _guard = self.choices.lock().unwrap();
        update_file(&self.config_dir, |root| {
            root.insert(LAST_CHAT_AGENT.into(), agent.into());
            Ok(())
        })
    }

    /// Stores the initial default agent of the device once: the last used
    /// chat agent without setting values, or none.
    pub fn seed_default_agent(&self) -> Result<(), default_agent::DefaultAgentError> {
        let _guard = self.choices.lock().unwrap();
        default_agent::seed(&self.config_dir, self.last_chat_agent().as_deref())?;
        Ok(())
    }

    /// The default agent of this device for every project.
    pub fn default_agent(&self) -> Result<Option<DefaultAgent>, default_agent::DefaultAgentError> {
        default_agent::read(&self.config_dir)
    }

    pub fn set_default_agent(
        &self,
        default: Option<&DefaultAgent>,
    ) -> Result<(), default_agent::DefaultAgentError> {
        let _guard = self.choices.lock().unwrap();
        default_agent::write(&self.config_dir, default)
    }

    /// How a new session offers `agent` for chat (Stage 10 `04`, chat and
    /// terminal; `03` A1/A5/A8): the one rule of whether the chat is
    /// available to an agent, for a new session draft and for a Routine
    /// launch. Resolves the launch plan and runs the agent's bounded sign-in
    /// check in `target`; starts no ACP process. `Err` names why the chat
    /// leaves the agent out (DF-308); `None` for a deferred agent.
    async fn chat_offer(
        &self,
        agent: &str,
        target: &AdapterTarget,
    ) -> Option<Result<ChatOffer, LaunchUnavailable>> {
        let builtin = AgentAdapterKind::from_id(agent);
        let deferred = builtin.is_some_and(deferred);
        let plan = self.plan(agent).await;
        let authenticated = match (&plan, builtin) {
            (Ok(_), Some(kind)) if !deferred => {
                AdapterRuntimeRegistry
                    .diagnose(kind, target, &SystemRuntimeCommandRunner)
                    .await
                    .authenticated
            }
            _ => None,
        };
        match chat_offer(deferred, &plan, authenticated) {
            Some(offer) => Some(Ok(offer)),
            None => chat_unoffered(deferred, &plan).map(Err),
        }
    }

    /// The ACP launch plan of a Routine launch of `agent` in `space` with
    /// the launch provenance `env`, and how a new session would offer it
    /// (`chat_offer`), its bounded sign-in check run in `space`. A built-in
    /// agent takes the Space-local executable override; a custom agent is
    /// one of this device, as the default agent may be. Starts no ACP
    /// process.
    pub async fn launch_offer(
        &self,
        agent: &AgentId,
        space: &Path,
        env: BTreeMap<String, String>,
    ) -> (Result<AcpLaunch, LaunchUnavailable>, Option<ChatOffer>) {
        let Some(kind) = agent.builtin() else {
            let plan = match CustomAgentId::parse(agent.as_str())
                .ok()
                .and_then(|id| self.custom_agent(&id).ok())
            {
                Some(custom) => match self.home_launch_context(&custom.definition.command).await {
                    Ok(context) => custom_launch_plan(
                        &custom,
                        self.choice(agent.as_str()),
                        &LaunchContext { env, ..context },
                    ),
                    Err(reason) => Err(reason),
                },
                None => Err(LaunchUnavailable::NotSupported),
            };
            let offer = chat_offer(false, &plan, None);
            return (plan, offer);
        };
        let target = AdapterTarget {
            cwd: space.to_path_buf(),
            search_path: self.search_path.get().await.map(ToOwned::to_owned),
        };
        let context = LaunchContext {
            target: target.clone(),
            environment: LoginEnvironment::session().get().await,
            env,
        };
        let plan = self
            .store
            .launch_plan(
                kind,
                self.choice(kind.as_str()),
                &context,
                &SystemRuntimeCommandRunner,
            )
            .await;
        let authenticated = match &plan {
            Ok(_) if !deferred(kind) => {
                AdapterRuntimeRegistry
                    .diagnose(kind, &target, &SystemRuntimeCommandRunner)
                    .await
                    .authenticated
            }
            _ => None,
        };
        let offer = chat_offer(deferred(kind), &plan, authenticated);
        (plan, offer)
    }

    /// The built-in agents with a native catalogue source whose store
    /// Svode reads (Stage 10 `07` N1): the enabled ones.
    pub async fn native_catalog_agents(&self) -> Vec<AgentAdapterKind> {
        self.enabled_agents()
            .await
            .into_iter()
            .filter(|agent| {
                AdapterRuntimeRegistry
                    .catalog_sources(*agent)
                    .iter()
                    .any(|source| matches!(source, CatalogSource::Native(_)))
            })
            .collect()
    }

    /// The built-in agents enabled in Providers (`03` A1): found on the
    /// device and not disabled by the user.
    pub async fn enabled_agents(&self) -> Vec<AgentAdapterKind> {
        let Ok(target) = self.settings_target().await else {
            return Vec::new();
        };
        self.enabled_agents_in(&target, false)
    }

    /// An agent was enabled or disabled, or lost its adapter: every subscriber
    /// hears it once, whether or not the set changed.
    pub async fn announce_enabled_agents(&self) {
        match self.settings_target().await {
            Ok(target) => {
                self.enabled_agents_in(&target, true);
            }
            Err(_) => self.enabled.notify(),
        }
    }

    /// The enabled built-in agents with their executables looked up in
    /// `target`. Subscribers hear the set when it differs from the one they
    /// last heard, so an agent found or lost on the device reaches them at
    /// the next computation (DF-257), or always with `announce`.
    fn enabled_agents_in(&self, target: &AdapterTarget, announce: bool) -> Vec<AgentAdapterKind> {
        let agents: Vec<_> = AgentAdapterKind::ALL
            .into_iter()
            .filter(|agent| {
                let install = adapter_pin(*agent).map(|pin| self.store.state(pin));
                agent_enabled(self.choice(agent.as_str()), install.as_ref())
            })
            .filter(|agent| {
                resolve_executable_path(*agent, None, &target.cwd, target.search_path.as_deref())
                    .is_some()
            })
            .collect();
        self.enabled.publish(&agents, announce);
        agents
    }

    /// The custom ACP agents in the order the user added them.
    pub fn custom_agents(&self) -> Vec<CustomAgent> {
        self.custom_entries()
            .into_iter()
            .map(|(agent, _)| agent)
            .collect()
    }

    /// Each custom agent with what it declared for its launch definition.
    fn custom_entries(&self) -> Vec<(CustomAgent, Option<AgentInfo>)> {
        read_custom_agents(&self.config_dir).unwrap_or_else(|error| {
            tracing::warn!("custom agents are unreadable: {error}");
            Vec::new()
        })
    }

    pub fn custom_agent(&self, agent: &CustomAgentId) -> Result<CustomAgent, AgentSetupError> {
        self.custom_agents()
            .into_iter()
            .find(|custom| &custom.id == agent)
            .ok_or_else(|| {
                CustomAgentError::NotFound {
                    agent: agent.agent_id().to_string(),
                }
                .into()
            })
    }

    /// The id a new custom agent with this name gets.
    fn next_custom_id(&self, name: &str) -> CustomAgentId {
        let existing = self.custom_agents();
        new_custom_agent_id(name, |id| existing.iter().any(|custom| &custom.id == id))
    }

    /// Adds the agent with what the form's passed check of this launch
    /// definition declared when the form shows it (`checked`), else with
    /// nothing declared.
    pub fn add_custom_agent(
        &self,
        definition: CustomAgentDefinition,
        checked: bool,
    ) -> Result<(CustomAgent, Option<AgentInfo>), AgentSetupError> {
        let definition = definition.normalized()?;
        let declared = self.take_draft_check(None, &definition, checked);
        let _guard = self.choices.lock().unwrap();
        let agent = CustomAgent {
            id: self.next_custom_id(&definition.name),
            definition,
        };
        let entry = custom_entry(&agent, declared.as_ref())?;
        update_file(&self.config_dir, |root| {
            custom_entries(root)?.push(entry);
            Ok(())
        })?;
        Ok((agent, declared))
    }

    /// Changes everything but the id, so the agent's sessions keep theirs.
    /// What the agent declared is the form's passed check of the new launch
    /// definition when the form shows it (`checked`), what it declared
    /// before when only the name changed, else nothing.
    pub fn update_custom_agent(
        &self,
        id: CustomAgentId,
        definition: CustomAgentDefinition,
        checked: bool,
    ) -> Result<(CustomAgent, Option<AgentInfo>), AgentSetupError> {
        let agent = CustomAgent {
            id,
            definition: definition.normalized()?,
        };
        let checked = self.take_draft_check(Some(&agent.id), &agent.definition, checked);
        let _guard = self.choices.lock().unwrap();
        update_file(&self.config_dir, |root| {
            let entries = custom_entries(root)?;
            let index = entries
                .iter()
                .position(|known| entry_id(known) == Some(agent.id.agent_id().as_str()))
                .ok_or_else(|| CustomAgentError::NotFound {
                    agent: agent.id.agent_id().to_string(),
                })?;
            let declared = checked.or_else(|| {
                let (known, declared) = read_custom_entry(&entries[index])?;
                known
                    .definition
                    .launches_as(&agent.definition)
                    .then_some(declared)
                    .flatten()
            });
            entries[index] = custom_entry(&agent, declared.as_ref())?;
            Ok((agent, declared))
        })
    }

    /// Forgets the agent and its enable choice; its sessions stay with the
    /// agent itself.
    pub fn remove_custom_agent(&self, id: &CustomAgentId) -> Result<(), AgentSetupError> {
        self.draft_checks.lock().unwrap().remove(&Some(id.clone()));
        let _guard = self.choices.lock().unwrap();
        let id = id.agent_id().as_str();
        update_file(&self.config_dir, |root| {
            custom_entries(root)?.retain(|known| entry_id(known) != Some(id));
            if let Some(agents) = root
                .get_mut("agents")
                .and_then(serde_json::Value::as_object_mut)
            {
                agents.remove(id);
            }
            Ok(())
        })
    }

    /// The form of `agent` (`None` adds one) checked `definition` before it
    /// was saved; only the last check of a form counts.
    pub fn remember_draft_check(
        &self,
        agent: Option<CustomAgentId>,
        definition: CustomAgentDefinition,
        check: &AgentCheck,
    ) {
        let mut checks = self.draft_checks.lock().unwrap();
        match check {
            AgentCheck::Ready { agent: declared } => {
                checks.insert(
                    agent,
                    DraftCheck {
                        definition,
                        declared: declared.clone(),
                    },
                );
            }
            _ => {
                checks.remove(&agent);
            }
        }
    }

    /// What the form of `agent` declared in its passed check, when the form
    /// shows it (`checked`) and it checked the launch definition being
    /// saved; a save uses the check up either way, so a cancelled form's
    /// check reaches no later one.
    fn take_draft_check(
        &self,
        agent: Option<&CustomAgentId>,
        definition: &CustomAgentDefinition,
        checked: bool,
    ) -> Option<AgentInfo> {
        let check = self.draft_checks.lock().unwrap().remove(&agent.cloned())?;
        (checked && check.definition.launches_as(definition)).then_some(check.declared)
    }

    /// Keeps what the agent declared unless its launch definition changed
    /// meanwhile; an unchanged declaration is not written again.
    fn keep_custom_declared(
        &self,
        agent: &CustomAgent,
        declared: &AgentInfo,
    ) -> Result<(), AgentSetupError> {
        let _guard = self.choices.lock().unwrap();
        let changed = read_custom_agents(&self.config_dir)?
            .into_iter()
            .any(|(known, kept)| {
                known.id == agent.id
                    && known.definition.launches_as(&agent.definition)
                    && kept.as_ref() != Some(declared)
            });
        if !changed {
            return Ok(());
        }
        let id = agent.id.agent_id().as_str();
        update_file(&self.config_dir, |root| {
            let entry = custom_entries(root)?
                .iter_mut()
                .find(|known| entry_id(known) == Some(id))
                .and_then(serde_json::Value::as_object_mut);
            if let Some(entry) = entry {
                entry.insert(DECLARED.into(), serde_json::to_value(declared)?);
            }
            Ok(())
        })
    }

    async fn home_launch_context(&self, command: &str) -> Result<LaunchContext, LaunchUnavailable> {
        let target =
            self.settings_target()
                .await
                .map_err(|_| LaunchUnavailable::ExecutableMissing {
                    executable: command.to_string(),
                })?;
        Ok(LaunchContext {
            target,
            environment: LoginEnvironment::session().get().await,
            env: BTreeMap::new(),
        })
    }

    async fn plan_custom(
        &self,
        agent: &CustomAgent,
        enabled_choice: Option<bool>,
    ) -> Result<AcpLaunch, LaunchUnavailable> {
        let context = self.home_launch_context(&agent.definition.command).await?;
        custom_launch_plan(agent, enabled_choice, &context)
    }

    /// Built-in agents whose list is their declared catalogue and enabled
    /// custom agents, whose list is their catalogue once they declare one.
    pub fn catalog_agents(&self) -> Vec<String> {
        let custom = self
            .custom_agents()
            .into_iter()
            .map(|custom| custom.id.agent_id().as_str().to_string())
            .filter(|agent| self.choice(agent) != Some(false));
        AgentAdapterKind::ALL
            .into_iter()
            .filter(|agent| AdapterRuntimeRegistry.lists_catalog(*agent))
            .map(|agent| agent.as_str().to_string())
            .chain(custom)
            .collect()
    }

    /// Resolves a launch in the device's login environment without running ACP.
    pub async fn plan(&self, agent: &str) -> Result<AcpLaunch, LaunchUnavailable> {
        if let Ok(id) = CustomAgentId::parse(agent) {
            let custom = self
                .custom_agent(&id)
                .map_err(|_| LaunchUnavailable::NotSupported)?;
            return self.plan_custom(&custom, self.choice(agent)).await;
        }
        let Some(kind) = AgentAdapterKind::from_id(agent) else {
            return Err(LaunchUnavailable::NotSupported);
        };
        let context = self.home_launch_context(kind.executable()).await?;
        self.store
            .launch_plan(
                kind,
                self.choice(agent),
                &context,
                &SystemRuntimeCommandRunner,
            )
            .await
    }

    pub async fn plan_draft(
        &self,
        definition: CustomAgentDefinition,
    ) -> Result<AcpLaunch, LaunchUnavailable> {
        let context = self.home_launch_context(&definition.command).await?;
        custom_draft_launch_plan(&definition, &context)
    }

    /// What the custom agents declared for their launch definitions.
    pub fn declarations(&self) -> Vec<(String, AgentInfo)> {
        self.custom_entries()
            .into_iter()
            .filter_map(|(agent, declared)| {
                Some((agent.id.agent_id().as_str().to_string(), declared?))
            })
            .collect()
    }

    /// A custom agent's declaration is kept with it while `launch` is its
    /// launch plan; an `initialize` of a replaced definition describes
    /// another process.
    pub async fn keep_declared(&self, launch: &AcpLaunch, info: &AgentInfo) {
        let Ok(id) = CustomAgentId::parse(&launch.agent) else {
            return;
        };
        let Ok(agent) = self.custom_agent(&id) else {
            return;
        };
        if self.plan_custom(&agent, None).await.as_ref() != Ok(launch) {
            return;
        }
        if let Err(error) = self.keep_custom_declared(&agent, info) {
            tracing::warn!("what {} declared was not kept: {error}", launch.agent);
        }
    }
}

/// An agent whose verdict defers it is offered to nobody (`03` A8).
fn deferred(agent: AgentAdapterKind) -> bool {
    AdapterRuntimeRegistry.verdict(agent) == AgentVerdict::Deferred
}

/// `agents.json`: `{ "agents": { "<agent id>": { "enabled": bool } } }`.
/// Entries of ids this build does not know are kept.
fn read_choices(config_dir: &Path) -> Result<BTreeMap<String, bool>, AgentSetupError> {
    let Some(value) = read_file(config_dir)? else {
        return Ok(BTreeMap::new());
    };
    Ok(value
        .get("agents")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(id, agent)| Some((id.clone(), agent.get("enabled")?.as_bool()?)))
        .collect())
}

fn write_choice(config_dir: &Path, agent: &str, enabled: bool) -> Result<(), AgentSetupError> {
    update_file(config_dir, |root| {
        let agents = root
            .entry("agents")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                AgentSetupError::InvalidConfig(format!(
                    "{ENABLEMENT_FILE} agents must be an object"
                ))
            })?;
        let entry = agents.entry(agent).or_insert_with(|| serde_json::json!({}));
        if !entry.is_object() {
            *entry = serde_json::json!({});
        }
        entry["enabled"] = serde_json::Value::Bool(enabled);
        Ok(())
    })
}

/// `customAgents`: `[{ "id", "name", "command", "args", "env", "declared"? }]`
/// in the order the user added them; `declared` is what the agent declared
/// in its last `initialize` with this command, arguments and variables.
/// Entries this build cannot read are skipped and kept on write; an entry
/// without a readable `declared` declared nothing known.
fn read_custom_agents(
    config_dir: &Path,
) -> Result<Vec<(CustomAgent, Option<AgentInfo>)>, AgentSetupError> {
    let Some(value) = read_file(config_dir)? else {
        return Ok(Vec::new());
    };
    Ok(value
        .get(CUSTOM_AGENTS)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(read_custom_entry)
        .collect())
}

fn read_custom_entry(entry: &serde_json::Value) -> Option<(CustomAgent, Option<AgentInfo>)> {
    let agent = serde_json::from_value(entry.clone()).ok()?;
    let declared = entry
        .get(DECLARED)
        .and_then(|declared| serde_json::from_value(declared.clone()).ok());
    Some((agent, declared))
}

fn custom_entry(
    agent: &CustomAgent,
    declared: Option<&AgentInfo>,
) -> Result<serde_json::Value, AgentSetupError> {
    let mut entry = serde_json::to_value(agent)?;
    if let Some(declared) = declared {
        entry[DECLARED] = serde_json::to_value(declared)?;
    }
    Ok(entry)
}

fn custom_entries(
    root: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<&mut Vec<serde_json::Value>, AgentSetupError> {
    root.entry(CUSTOM_AGENTS)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or_else(|| {
            AgentSetupError::InvalidConfig(format!(
                "{ENABLEMENT_FILE} {CUSTOM_AGENTS} must be a list"
            ))
        })
}

fn entry_id(entry: &serde_json::Value) -> Option<&str> {
    entry.get("id").and_then(serde_json::Value::as_str)
}

/// Reads `agents.json`, applies `change` and replaces the file atomically;
/// a malformed file is never overwritten.
fn update_file<T>(
    config_dir: &Path,
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<T, AgentSetupError>,
) -> Result<T, AgentSetupError> {
    let mut value = read_file(config_dir)?.unwrap_or_else(|| serde_json::json!({}));
    let root = value.as_object_mut().ok_or_else(|| {
        AgentSetupError::InvalidConfig(format!("{ENABLEMENT_FILE} must be an object"))
    })?;
    let changed = change(root)?;
    std::fs::create_dir_all(config_dir)?;
    let staged = tempfile::NamedTempFile::new_in(config_dir)?;
    serde_json::to_writer_pretty(staged.as_file(), &value)?;
    staged.as_file().sync_all()?;
    staged
        .persist(config_dir.join(ENABLEMENT_FILE))
        .map_err(|error| AgentSetupError::Io(error.error))?;
    Ok(changed)
}

fn read_file(config_dir: &Path) -> Result<Option<serde_json::Value>, AgentSetupError> {
    match std::fs::read(config_dir.join(ENABLEMENT_FILE)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests;

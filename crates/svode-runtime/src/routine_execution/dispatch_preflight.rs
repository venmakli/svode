//! Shared, pre-launch Routine readiness and refusal mapping for Desktop and headless hosts.
//! This layer neither admits a run nor starts an ACP session or writes its record.

use std::collections::BTreeMap;
use std::path::PathBuf;

use svode_agents::adapters::ChatOffer;
use svode_agents::host::AgentSetupHost;
use svode_agents::{AcpLaunch, AgentRuntimeError, SettingRefusal, SettingValue};
use svode_core::agent_actors::executor::{
    ExecutorResolution, ExecutorSource, ResolvedExecutor, resolve_executor,
};
use svode_core::agent_actors::{AgentSettingValue, inherited_root};
use svode_core::agent_adapters::AgentId;
use svode_core::routines::dispatch::{
    RoutineDispatchRequest, RoutineDispatchSelection, select_dispatch_candidate,
};
use svode_core::routines::model::{
    CollectionEvent, ResolvedRoutineOwner, RoutineAction, RoutineDefinition,
    RoutineDispatchBlockedCode, RoutineLaunchRefusal, RoutineLaunchRefusalReason,
};
use svode_core::routines::operational::QueuedRoutineEvent;
use svode_core::routines::service;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventDispatchPreflight {
    DiscardInvalid,
    RunAgent,
    UpdateProperties { mutation_paths: Vec<PathBuf> },
}

pub async fn event_dispatch_preflight(
    setup: &AgentSetupHost,
    owner: &ResolvedRoutineOwner,
    event: &QueuedRoutineEvent,
) -> Option<EventDispatchPreflight> {
    let Ok(snapshot) = service::discover_owner(owner).await else {
        return None;
    };
    let RoutineDispatchSelection::Ready(candidate) = select_dispatch_candidate(
        &snapshot,
        &RoutineDispatchRequest::Event {
            routine_id: &event.routine_id,
            definition_fingerprint: &event.definition_fingerprint,
        },
    ) else {
        return Some(EventDispatchPreflight::DiscardInvalid);
    };
    let definition = &candidate.definition;
    match &definition.action {
        RoutineAction::RunAgent { .. } => scheduled_dispatch_ready(setup, owner, definition)
            .await
            .then_some(EventDispatchPreflight::RunAgent),
        RoutineAction::UpdateProperties { .. } => Some(
            property_dispatch_paths(owner, event, definition)
                .map(|mutation_paths| EventDispatchPreflight::UpdateProperties { mutation_paths })
                .unwrap_or(EventDispatchPreflight::DiscardInvalid),
        ),
    }
}

/// Paths of the selected Property event action, using the same source and
/// live-entry eligibility as the ordinary scheduler. No event is consumed.
pub(crate) fn property_dispatch_paths(
    owner: &ResolvedRoutineOwner,
    event: &QueuedRoutineEvent,
    definition: &RoutineDefinition,
) -> Option<Vec<PathBuf>> {
    let RoutineAction::UpdateProperties { set, .. } = &definition.action else {
        return None;
    };
    let payload =
        serde_json::from_str::<svode_core::routines::observation::CollectionEventPayload>(
            &event.payload_json,
        )
        .ok()?;
    if payload.event_type == CollectionEvent::ItemDeleted.as_str() || payload.new_item.is_none() {
        return None;
    }
    svode_core::collections::engine::item_property_batch_mutation_paths_with_project(
        &owner.space_path.to_string_lossy(),
        Some(&owner.project_path.to_string_lossy()),
        &payload.item_path,
        set,
    )
    .ok()
}

/// Whether this device may claim an automatic launch of the Routine (Stage
/// 11 `03`, «Готовность до claim»): its Actor resolves, the agent is known,
/// enabled and ready here, and the participant's agent has a default agent.
/// A device that is not ready leaves the slot or event to another device;
/// values are checked only by the agent when the launch creates its session.
pub async fn scheduled_dispatch_ready(
    setup: &AgentSetupHost,
    owner: &ResolvedRoutineOwner,
    definition: &RoutineDefinition,
) -> bool {
    let RoutineAction::RunAgent { executor } = &definition.action else {
        return false;
    };
    matches!(
        executor_readiness(setup, owner, Some(executor), BTreeMap::new()).await,
        Readiness::Ready(_)
    )
}

/// An executor ready to launch on this device: the agent and values the
/// resolver chose, with the agent's ACP launch plan.
pub struct ReadyExecutor {
    pub executor: ResolvedExecutor,
    pub launch: AcpLaunch,
}

pub enum Readiness {
    Ready(Box<ReadyExecutor>),
    Blocked {
        code: RoutineDispatchBlockedCode,
        message: String,
        refusal: Option<RoutineLaunchRefusal>,
    },
}

/// Resolves the Routine's executor with the device's default agent for the
/// participant's agent and checks the agent is ready by the rule of a new
/// session, its launch plan carrying `env`. Starts no agent process.
pub async fn executor_readiness(
    setup: &AgentSetupHost,
    owner: &ResolvedRoutineOwner,
    executor: Option<&str>,
    env: BTreeMap<String, String>,
) -> Readiness {
    let resolution = resolve_current_executor(setup, owner, executor);
    let executor = match resolution {
        ExecutorResolution::Resolved(executor) => executor,
        unresolved => {
            let refusal = RoutineLaunchRefusal::from_resolution(&unresolved);
            let (code, message) = match &unresolved {
                ExecutorResolution::MissingExecutor => (
                    RoutineDispatchBlockedCode::MissingExecutor,
                    "routine has no Agent Actor executor".to_string(),
                ),
                ExecutorResolution::MissingActor { .. } => (
                    RoutineDispatchBlockedCode::MissingActorId,
                    "routine Agent Actor no longer exists".to_string(),
                ),
                ExecutorResolution::AmbiguousActor { .. } => (
                    RoutineDispatchBlockedCode::AmbiguousActorId,
                    "routine Agent Actor reference is ambiguous between owner catalogs".to_string(),
                ),
                _ => (
                    RoutineDispatchBlockedCode::UnavailableExecutor,
                    refusal
                        .as_ref()
                        .map(RoutineLaunchRefusal::message)
                        .unwrap_or_default(),
                ),
            };
            return Readiness::Blocked {
                code,
                message,
                refusal,
            };
        }
    };
    let (plan, offer) = setup
        .launch_offer(&executor.agent, &owner.space_path, env)
        .await;
    let not_ready = match (offer, plan) {
        (Some(ChatOffer::Available), Ok(launch)) => {
            return Readiness::Ready(Box::new(ReadyExecutor { executor, launch }));
        }
        (Some(ChatOffer::SignInRequired), _) => "the agent is not signed in".to_string(),
        (Some(ChatOffer::Unavailable { reason }), _) | (_, Err(reason)) => reason.to_string(),
        (None, Ok(_)) => "the agent is not offered on this device yet".to_string(),
    };
    let refusal = RoutineLaunchRefusal::new(
        RoutineLaunchRefusalReason::AgentNotReady,
        Some(executor.source),
        Some(executor.agent.as_str().into()),
    )
    .with_detail(&not_ready);
    Readiness::Blocked {
        code: RoutineDispatchBlockedCode::UnavailableExecutor,
        message: refusal.message(),
        refusal: Some(refusal),
    }
}

/// The live portable/device setting resolution; shared with guarded
/// preflight's final readback after asynchronous readiness.
pub(crate) fn resolve_current_executor(
    setup: &AgentSetupHost,
    owner: &ResolvedRoutineOwner,
    executor: Option<&str>,
) -> ExecutorResolution {
    let default_agent = setup.default_agent().unwrap_or_else(|error| {
        tracing::warn!("the default agent of this device is unreadable: {error}");
        None
    });
    resolve_executor(
        &owner.space_path,
        inherited_root(&owner.project_path, &owner.space_path),
        executor,
        default_agent.as_ref(),
    )
}

pub fn setting_values(values: &[AgentSettingValue]) -> Vec<SettingValue> {
    values
        .iter()
        .map(|value| SettingValue {
            setting: value.setting.clone(),
            value: value.value.clone(),
        })
        .collect()
}

/// The reason of a launch the agent or its connection refused before the
/// first prompt, fixed where the refused value was chosen.
pub fn launch_refusal(
    error: &AgentRuntimeError,
    source: ExecutorSource,
    agent: &AgentId,
) -> RoutineLaunchRefusal {
    use RoutineLaunchRefusalReason as Reason;
    let refusal =
        |reason| RoutineLaunchRefusal::new(reason, Some(source), Some(agent.as_str().into()));
    match error {
        AgentRuntimeError::SettingRefused {
            setting,
            value,
            reason,
        } => {
            let refused = match reason {
                SettingRefusal::NotDeclared => refusal(Reason::SettingNotDeclared),
                SettingRefusal::ModeFromCatalog => refusal(Reason::SettingIsMode),
                SettingRefusal::Agent { message } => {
                    refusal(Reason::SettingRefused).with_detail(message)
                }
                SettingRefusal::BeforeFirstPrompt => {
                    refusal(Reason::SettingRefused).with_detail(&reason.to_string())
                }
            };
            refused.with_value(setting, value)
        }
        AgentRuntimeError::AuthRequired { message } => {
            refusal(Reason::AgentNotReady).with_detail(message)
        }
        other => refusal(Reason::ConnectionFailed).with_detail(&other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actors::agent_catalog::{
        CatalogMutation, CompoundCatalogMutation, mutate_catalog_compound,
    };
    use std::fs;
    use std::path::Path;
    use svode_core::agent_actors::local::read_actor_versions;
    use svode_core::agent_actors::{ActorBinding, AgentActor};
    use svode_core::default_agent::DefaultAgent;
    use svode_core::routines::model::{
        MissedRuns, RoutineLaunchRecovery, RoutineOwnerInputKind, RoutineTimeBasis, RoutineTrigger,
    };
    use svode_core::routines::observation::{CollectionEventPayload, IndexedItemSnapshot};
    use svode_core::routines::parser;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    const ACTOR: &str = "01arz3ndektsv4rrffq69g5fav";
    const ROUTINE: &str = "01arz3ndektsv4rrffq69g5faw";

    fn schedule(executor: String) -> RoutineDefinition {
        RoutineDefinition {
            name: None,
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Schedule {
                cron: "0 9 * * *".into(),
                time_basis: RoutineTimeBasis::Local,
                missed_runs: MissedRuns::RunOnce,
            },
            action: RoutineAction::RunAgent { executor },
            body: "Review".into(),
        }
    }

    /// A Project whose catalog has one Actor bound to the participant's
    /// agent, with a device setup of its own.
    fn participant_project() -> (tempfile::TempDir, ResolvedRoutineOwner, AgentSetupHost) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        write(&root.join(".svode/config.json"), r#"{"name":"Project"}"#);
        let root = root.canonicalize().unwrap();
        mutate_catalog_compound(
            &root,
            None,
            CompoundCatalogMutation {
                mutation: CatalogMutation::Create(AgentActor {
                    id: ACTOR.into(),
                    name: "My tasks".into(),
                    description: None,
                    binding: ActorBinding::Participant,
                }),
                mode: None,
            },
        )
        .unwrap();
        let owner = service::resolve_owner(
            &root,
            &root,
            "root",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        let setup = AgentSetupHost::new(&temp.path().join("data"), temp.path().join("config"));
        (temp, owner, setup)
    }

    fn blocked(readiness: Readiness) -> (RoutineDispatchBlockedCode, RoutineLaunchRefusal) {
        match readiness {
            Readiness::Blocked {
                code,
                refusal: Some(refusal),
                ..
            } => (code, refusal),
            Readiness::Blocked { refusal: None, .. } => panic!("blocked without a refusal"),
            Readiness::Ready(_) => panic!("the executor is ready"),
        }
    }

    /// The participant's agent claims no automatic launch and refuses a
    /// manual one without a default agent, and with one that cannot start
    /// on this device; no other agent is tried (Stage 11 `03`).
    #[tokio::test]
    async fn the_participants_agent_without_a_ready_default_agent_is_not_ready() {
        let (_temp, owner, setup) = participant_project();
        let executor = format!("agent:{ACTOR}");
        let definition = schedule(executor.clone());

        assert!(!scheduled_dispatch_ready(&setup, &owner, &definition).await);
        let (code, refusal) =
            blocked(executor_readiness(&setup, &owner, Some(&executor), BTreeMap::new()).await);
        assert_eq!(code, RoutineDispatchBlockedCode::UnavailableExecutor);
        assert_eq!(
            refusal.reason,
            RoutineLaunchRefusalReason::DefaultAgentNotSet
        );
        assert_eq!(refusal.recovery, RoutineLaunchRecovery::AgentSettings);

        setup
            .set_default_agent(Some(&DefaultAgent {
                agent: AgentId::parse("custom-removed").unwrap(),
                settings: Vec::new(),
            }))
            .unwrap();
        assert!(!scheduled_dispatch_ready(&setup, &owner, &definition).await);
        let (code, refusal) =
            blocked(executor_readiness(&setup, &owner, Some(&executor), BTreeMap::new()).await);
        assert_eq!(code, RoutineDispatchBlockedCode::UnavailableExecutor);
        assert_eq!(refusal.reason, RoutineLaunchRefusalReason::AgentNotReady);
        assert_eq!(refusal.agent.as_deref(), Some("custom-removed"));
        assert_eq!(refusal.recovery, RoutineLaunchRecovery::AgentSettings);
    }

    #[tokio::test]
    async fn missing_and_ambiguous_actors_keep_distinct_blocked_codes_and_no_refusal() {
        let (_temp, owner, setup) = participant_project();
        let executor = format!("agent:{ACTOR}");
        let missing_executor = executor_readiness(&setup, &owner, None, BTreeMap::new()).await;
        assert!(matches!(
            missing_executor,
            Readiness::Blocked { code: RoutineDispatchBlockedCode::MissingExecutor, message, refusal: None }
            if message == "routine has no Agent Actor executor"
        ));
        let child = owner.project_path.join("child");
        write(
            &owner.project_path.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child-id","path":"child"}]}"#,
        );
        write(&child.join(".svode/config.json"), r#"{"name":"Child"}"#);
        mutate_catalog_compound(
            &child,
            None,
            CompoundCatalogMutation {
                mutation: CatalogMutation::Create(AgentActor {
                    id: ACTOR.into(),
                    name: "Child actor".into(),
                    description: None,
                    binding: ActorBinding::Participant,
                }),
                mode: None,
            },
        )
        .unwrap();
        let child_owner = service::resolve_owner(
            &owner.project_path,
            &child,
            "child-id",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        let ambiguous =
            executor_readiness(&setup, &child_owner, Some(&executor), BTreeMap::new()).await;
        assert!(matches!(
            ambiguous,
            Readiness::Blocked { code: RoutineDispatchBlockedCode::AmbiguousActorId, message, refusal: None }
            if message == "routine Agent Actor reference is ambiguous between owner catalogs"
        ));
        for path in [&child, &owner.project_path] {
            let version = read_actor_versions(path).unwrap().remove(ACTOR).unwrap();
            mutate_catalog_compound(
                path,
                Some(&version),
                CompoundCatalogMutation {
                    mutation: CatalogMutation::Delete(ACTOR.into()),
                    mode: None,
                },
            )
            .unwrap();
        }
        let missing =
            executor_readiness(&setup, &child_owner, Some(&executor), BTreeMap::new()).await;
        assert!(matches!(
            missing,
            Readiness::Blocked { code: RoutineDispatchBlockedCode::MissingActorId, message, refusal: None }
            if message == "routine Agent Actor no longer exists"
        ));
        assert!(!scheduled_dispatch_ready(&setup, &child_owner, &schedule(executor)).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn actual_default_agent_plan_and_event_readiness_do_not_launch_or_fall_back() {
        use svode_agents::custom::CustomAgentDefinition;

        let (temp, owner, setup) = participant_project();
        let executor = format!("agent:{ACTOR}");
        let program = temp.path().canonicalize().unwrap().join("agent-fixture");
        svode_testkit::write_executable(&program, "#!/bin/sh\n: > \"$0.started\"\n").unwrap();
        let (custom, _) = setup
            .add_custom_agent(
                CustomAgentDefinition {
                    name: "Fixture agent".into(),
                    command: program.to_string_lossy().into(),
                    args: vec!["acp".into()],
                    env: BTreeMap::from([("FIXTURE_AGENT".into(), "custom".into())]),
                },
                false,
            )
            .unwrap();
        let agent = custom.id.agent_id().clone();
        let default = DefaultAgent {
            agent: agent.clone(),
            settings: vec![
                AgentSettingValue {
                    setting: "model".into(),
                    value: "custom-model".into(),
                },
                AgentSettingValue {
                    setting: "mode".into(),
                    value: "review".into(),
                },
            ],
        };
        setup.set_default_agent(Some(&default)).unwrap();
        let scheduled = schedule(executor.clone());
        let env = BTreeMap::from([("FIXTURE_PROVENANCE".into(), "routine".into())]);
        let Readiness::Ready(ready) =
            executor_readiness(&setup, &owner, Some(&executor), env.clone()).await
        else {
            panic!("expected the actual default agent's launch plan");
        };
        assert_eq!(ready.executor.agent, agent);
        assert_eq!(ready.executor.source, ExecutorSource::DefaultAgent);
        assert_eq!(ready.executor.actor_reference, executor);
        assert_eq!(
            ready.executor.launch_space_path,
            owner.space_path.to_string_lossy()
        );
        assert_eq!(ready.launch.agent, agent.as_str());
        assert_eq!(ready.launch.program, program);
        assert_eq!(ready.launch.args, ["acp"]);
        assert_eq!(
            ready.launch.env.get("FIXTURE_PROVENANCE"),
            env.get("FIXTURE_PROVENANCE")
        );
        assert_eq!(ready.launch.env["FIXTURE_AGENT"], "custom");
        assert!(setting_values(&ready.executor.portable_settings).is_empty());
        assert_eq!(
            setting_values(&ready.executor.device_settings),
            vec![
                SettingValue {
                    setting: "model".into(),
                    value: "custom-model".into()
                },
                SettingValue {
                    setting: "mode".into(),
                    value: "review".into()
                },
            ]
        );
        assert!(scheduled_dispatch_ready(&setup, &owner, &scheduled).await);

        let collection_owner = collection_owner(&owner.project_path);
        let mut definition = scheduled.clone();
        definition.trigger = RoutineTrigger::Event {
            event: CollectionEvent::ItemCreated,
            match_: None,
        };
        let mut payload = event_payload(&collection_owner);
        payload.event_type = CollectionEvent::ItemCreated.as_str().into();
        payload.old_item = None;
        payload.property_key = None;
        payload.old_value = None;
        payload.new_value = None;
        let event = write_event(&collection_owner, &definition, &payload);
        assert_eq!(
            event_dispatch_preflight(&setup, &collection_owner, &event).await,
            Some(EventDispatchPreflight::RunAgent)
        );
        setup.set_choice(agent.as_str(), false).unwrap();
        let (code, refusal) =
            blocked(executor_readiness(&setup, &owner, Some(&executor), env.clone()).await);
        assert_eq!(code, RoutineDispatchBlockedCode::UnavailableExecutor);
        assert_eq!(refusal.agent.as_deref(), Some(agent.as_str()));
        assert_eq!(refusal.reason, RoutineLaunchRefusalReason::AgentNotReady);
        assert_eq!(refusal.detail.as_deref(), Some("the agent is disabled"));
        assert!(!scheduled_dispatch_ready(&setup, &owner, &scheduled).await);
        assert_eq!(
            event_dispatch_preflight(&setup, &collection_owner, &event).await,
            None
        );

        // A ready default never substitutes for a disabled explicit binding.
        setup.set_choice(agent.as_str(), true).unwrap();
        setup.set_choice("codex", false).unwrap();
        let version = read_actor_versions(&owner.project_path)
            .unwrap()
            .remove(ACTOR)
            .unwrap();
        mutate_catalog_compound(
            &owner.project_path,
            Some(&version),
            CompoundCatalogMutation {
                mutation: CatalogMutation::Update(AgentActor {
                    id: ACTOR.into(),
                    name: "Explicit agent".into(),
                    description: None,
                    binding: ActorBinding::Agent {
                        agent: AgentId::parse("codex").unwrap(),
                        settings: vec![],
                    },
                }),
                mode: None,
            },
        )
        .unwrap();
        let (_, refusal) = blocked(executor_readiness(&setup, &owner, Some(&executor), env).await);
        assert_eq!(refusal.agent.as_deref(), Some("codex"));
        assert_eq!(refusal.reason, RoutineLaunchRefusalReason::AgentNotReady);
        assert!(!scheduled_dispatch_ready(&setup, &owner, &scheduled).await);
        assert_eq!(
            event_dispatch_preflight(&setup, &collection_owner, &event).await,
            None
        );
        assert_eq!(setup.default_agent().unwrap(), Some(default));
        assert!(!program.with_extension("started").exists());
    }

    #[test]
    fn a_refused_launch_names_the_value_and_where_it_is_fixed() {
        let codex = AgentId::parse("codex").unwrap();
        let refused = |reason| AgentRuntimeError::SettingRefused {
            setting: "model".into(),
            value: "gpt-5.6".into(),
            reason,
        };
        let stale = launch_refusal(
            &refused(SettingRefusal::NotDeclared),
            ExecutorSource::Binding,
            &codex,
        );
        assert_eq!(stale.reason, RoutineLaunchRefusalReason::SettingNotDeclared);
        assert_eq!(stale.recovery, RoutineLaunchRecovery::ActorEditor);
        assert_eq!(
            (stale.setting.as_deref(), stale.value.as_deref()),
            (Some("model"), Some("gpt-5.6"))
        );
        // The same value of the default agent is fixed in the agent settings.
        assert_eq!(
            launch_refusal(
                &refused(SettingRefusal::NotDeclared),
                ExecutorSource::DefaultAgent,
                &codex,
            )
            .recovery,
            RoutineLaunchRecovery::AgentSettings
        );
        assert_eq!(
            launch_refusal(
                &refused(SettingRefusal::ModeFromCatalog),
                ExecutorSource::Binding,
                &codex,
            )
            .reason,
            RoutineLaunchRefusalReason::SettingIsMode
        );
        let failed = launch_refusal(
            &AgentRuntimeError::Spawn {
                message: "not found".into(),
            },
            ExecutorSource::Binding,
            &codex,
        );
        assert_eq!(failed.reason, RoutineLaunchRefusalReason::ConnectionFailed);
        assert_eq!(failed.recovery, RoutineLaunchRecovery::AgentSettings);
        assert_eq!(failed.setting, None);
        assert_eq!(
            failed.detail.as_deref(),
            Some("agent process could not start: not found")
        );
        let auth = launch_refusal(
            &AgentRuntimeError::AuthRequired {
                message: "sign in again".into(),
            },
            ExecutorSource::Binding,
            &codex,
        );
        assert_eq!(auth.reason, RoutineLaunchRefusalReason::AgentNotReady);
        assert_eq!(auth.recovery, RoutineLaunchRecovery::AgentSettings);
        assert_eq!(auth.detail.as_deref(), Some("sign in again"));

        for (reason, detail) in [
            (
                SettingRefusal::Agent {
                    message: "model unavailable".into(),
                },
                "model unavailable",
            ),
            (
                SettingRefusal::BeforeFirstPrompt,
                "the draft session takes values only with its first prompt",
            ),
        ] {
            let refusal = launch_refusal(&refused(reason), ExecutorSource::DefaultAgent, &codex);
            assert_eq!(refusal.reason, RoutineLaunchRefusalReason::SettingRefused);
            assert_eq!(refusal.recovery, RoutineLaunchRecovery::AgentSettings);
            assert_eq!(refusal.agent.as_deref(), Some("codex"));
            assert_eq!(refusal.setting.as_deref(), Some("model"));
            assert_eq!(refusal.value.as_deref(), Some("gpt-5.6"));
            assert_eq!(refusal.detail.as_deref(), Some(detail));
        }
    }

    fn collection_owner(project: &Path) -> ResolvedRoutineOwner {
        let collection = project.join("tasks");
        write(
            &collection.join("schema.yaml"),
            "columns:\n  - { name: reviewed, type: boolean }\nviews: []\n",
        );
        write(
            &collection.join("item.md"),
            "---\ntitle: Item\nreviewed: false\n---\n",
        );
        service::resolve_owner(
            project,
            project,
            "root-id",
            "tasks",
            RoutineOwnerInputKind::CollectionDirectory,
        )
        .unwrap()
    }

    fn event_payload(owner: &ResolvedRoutineOwner) -> CollectionEventPayload {
        let snapshot = IndexedItemSnapshot {
            repository_path: owner.project_path.to_string_lossy().into_owned(),
            collection_path: "tasks".into(),
            item_path: "tasks/item.md".into(),
            title: "Item".into(),
            fields: BTreeMap::from([("reviewed".into(), serde_json::Value::Bool(false))]),
            created: "2026-08-08T00:00:00Z".into(),
            updated: "2026-08-08T00:00:00Z".into(),
        };
        CollectionEventPayload {
            repository_path: snapshot.repository_path.clone(),
            collection_path: snapshot.collection_path.clone(),
            item_path: snapshot.item_path.clone(),
            event_type: CollectionEvent::FieldChanged.as_str().into(),
            property_key: Some("reviewed".into()),
            old_value: Some(serde_json::Value::Bool(false)),
            new_value: Some(serde_json::Value::Bool(true)),
            old_item: Some(snapshot.clone()),
            new_item: Some(snapshot),
            observed_at: "2026-08-08T00:00:01Z".into(),
            source_kind: "watcher".into(),
            origin: None,
            routine_run_id: None,
            lineage_depth: 0,
            execution_run_id: None,
        }
    }

    fn write_event(
        owner: &ResolvedRoutineOwner,
        definition: &RoutineDefinition,
        payload: &CollectionEventPayload,
    ) -> QueuedRoutineEvent {
        write(
            &owner.routines_dir().join("review-item.md"),
            &parser::serialize_definition(definition, ROUTINE).unwrap(),
        );
        let routine = parser::discover_owner(owner).routines.remove(0);
        QueuedRoutineEvent {
            queue_key: "queue".into(),
            event_key: "event".into(),
            owner_path: "tasks".into(),
            routine_id: routine.routine_id.expect("valid routine identity"),
            definition_fingerprint: routine.execution_fingerprint,
            payload_json: serde_json::to_string(payload).unwrap(),
        }
    }

    #[tokio::test]
    async fn event_property_preflight_carries_the_exact_mutation_plan() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        write(&project.join(".svode/config.json"), r#"{"name":"Project"}"#);
        let owner = collection_owner(&project);
        let setup = AgentSetupHost::new(&temp.path().join("data"), temp.path().join("config"));
        let mut definition = RoutineDefinition {
            name: Some("Review item".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Event {
                event: CollectionEvent::FieldChanged,
                match_: Some(svode_core::routines::model::EventMatch {
                    field: "reviewed".into(),
                    from: Some(serde_json::Value::Bool(false)),
                    to: Some(serde_json::Value::Bool(true)),
                }),
            },
            action: RoutineAction::UpdateProperties {
                target: svode_core::routines::model::RoutineActionTarget::TriggerItem,
                set: BTreeMap::from([("reviewed".into(), serde_json::Value::Bool(true))]),
            },
            body: String::new(),
        };
        let payload = event_payload(&owner);
        let event = write_event(&owner, &definition, &payload);
        let item = project.join("tasks/item.md");
        let before = fs::read(&item).unwrap();
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &event).await,
            Some(EventDispatchPreflight::UpdateProperties {
                mutation_paths: vec![item.clone()],
            })
        );
        assert_eq!(fs::read(&item).unwrap(), before);
        assert!(!scheduled_dispatch_ready(&setup, &owner, &definition).await);

        // A changed definition invalidates its old queued generation. An
        // exact new event includes both the source and reverse-relation target.
        write(
            &project.join("tasks/schema.yaml"),
            "columns:\n  - { name: reviewed, type: boolean }\n  - name: Person\n    type: relation\n    relation: people\n    limit: one\n    two_way: Tasks\nviews: []\n",
        );
        write(
            &project.join("people/schema.yaml"),
            "columns:\n  - name: Tasks\n    type: relation\n    relation: tasks\n    two_way: Person\nviews: []\n",
        );
        let inverse = project.join("people/person.md");
        write(&inverse, "---\ntitle: Person\n---\n");
        let inverse_before = fs::read(&inverse).unwrap();
        let RoutineAction::UpdateProperties { set, .. } = &mut definition.action else {
            unreachable!();
        };
        set.insert("Person".into(), serde_json::json!("person.md"));
        let current = write_event(&owner, &definition, &payload);
        assert_ne!(current.definition_fingerprint, event.definition_fingerprint);
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &event).await,
            Some(EventDispatchPreflight::DiscardInvalid)
        );
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &current).await,
            Some(EventDispatchPreflight::UpdateProperties {
                mutation_paths: vec![item.clone(), inverse.clone()],
            })
        );

        let mut deleted = payload.clone();
        deleted.event_type = CollectionEvent::ItemDeleted.as_str().into();
        let mut no_new_item = payload.clone();
        no_new_item.new_item = None;
        let mut invalid = current.clone();
        invalid.payload_json = serde_json::to_string(&deleted).unwrap();
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &invalid).await,
            Some(EventDispatchPreflight::DiscardInvalid)
        );
        invalid.payload_json = serde_json::to_string(&no_new_item).unwrap();
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &invalid).await,
            Some(EventDispatchPreflight::DiscardInvalid)
        );
        invalid.payload_json = "{".into();
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &invalid).await,
            Some(EventDispatchPreflight::DiscardInvalid)
        );

        definition.enabled = Some(false);
        let disabled = write_event(&owner, &definition, &payload);
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &disabled).await,
            Some(EventDispatchPreflight::DiscardInvalid)
        );
        definition.enabled = Some(true);
        definition.trigger = RoutineTrigger::Manual;
        let invalid = write_event(&owner, &definition, &payload);
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &invalid).await,
            Some(EventDispatchPreflight::DiscardInvalid)
        );
        fs::remove_file(owner.routines_dir().join("review-item.md")).unwrap();
        assert_eq!(
            event_dispatch_preflight(&setup, &owner, &current).await,
            Some(EventDispatchPreflight::DiscardInvalid)
        );
        assert_eq!(fs::read(&item).unwrap(), before);
        assert_eq!(fs::read(&inverse).unwrap(), inverse_before);
    }
}

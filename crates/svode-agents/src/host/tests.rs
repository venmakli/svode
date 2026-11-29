use super::*;

/// Agent setup in `dir` that counts the enabled agent changes it
/// publishes, an executable directory for `target` and a built-in agent
/// without an adapter that is not found on this device.
#[cfg(unix)]
fn counting_setup(
    dir: &Path,
) -> (
    AgentSetupHost,
    Arc<std::sync::atomic::AtomicUsize>,
    AdapterTarget,
    AgentAdapterKind,
) {
    let setup = AgentSetupHost::new(&dir.join("data"), dir.join("config"));
    let published = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = published.clone();
    setup.on_enabled_changed(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let target = AdapterTarget {
        cwd: dir.join("home"),
        search_path: Some(bin.into_os_string()),
    };
    let agent = AgentAdapterKind::ALL
        .into_iter()
        .find(|agent| {
            adapter_pin(*agent).is_none()
                && resolve_executable_path(*agent, None, &target.cwd, target.search_path.as_deref())
                    .is_none()
        })
        .expect("a built-in agent without an adapter is missing on this device");
    (setup, published, target, agent)
}

#[cfg(unix)]
fn place_executable(target: &AdapterTarget, agent: AgentAdapterKind) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = PathBuf::from(target.search_path.as_ref().unwrap()).join(agent.executable());
    std::fs::write(&path, "#!/bin/sh\necho 1.0.0\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn an_agent_found_or_lost_on_the_device_publishes_the_enabled_agents_once() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    let (setup, published, target, agent) = counting_setup(dir.path());

    // The first set is the one its reader got; an unchanged one is not
    // published again.
    assert!(!setup.enabled_agents_in(&target, false).contains(&agent));
    assert!(!setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 0);

    // Its executable appears: the next computation publishes once.
    let executable = place_executable(&target, agent);
    assert!(setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 1);
    assert!(setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 1);

    // Clones read the set through the same publication.
    assert!(
        setup
            .clone()
            .enabled_agents_in(&target, false)
            .contains(&agent)
    );
    assert_eq!(published.load(Ordering::SeqCst), 1);

    // Removed outside Svode: published once again.
    std::fs::remove_file(executable).unwrap();
    assert!(!setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 2);
    assert!(!setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 2);
}

#[cfg(unix)]
#[test]
fn enabling_and_disabling_an_agent_publish_once_each() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    let (setup, published, target, agent) = counting_setup(dir.path());
    place_executable(&target, agent);
    assert!(setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 0);

    // Disabling changes the set and is announced: one event, and the
    // reread it causes publishes nothing.
    setup.set_choice(agent.as_str(), false).unwrap();
    assert!(!setup.enabled_agents_in(&target, true).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 1);
    assert!(!setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 1);

    setup.set_choice(agent.as_str(), true).unwrap();
    assert!(setup.enabled_agents_in(&target, true).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 2);
    assert!(setup.enabled_agents_in(&target, false).contains(&agent));
    assert_eq!(published.load(Ordering::SeqCst), 2);

    // An announced choice is published even when the set stays.
    setup.set_choice(agent.as_str(), true).unwrap();
    setup.enabled_agents_in(&target, true);
    assert_eq!(published.load(Ordering::SeqCst), 3);
}

#[test]
fn the_default_agent_starts_as_the_last_used_chat_agent_and_keeps_its_own_value() {
    let dir = tempfile::tempdir().unwrap();
    let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
    setup.set_last_chat_agent("claude-code").unwrap();
    setup.seed_default_agent().unwrap();
    let seeded = setup.default_agent().unwrap().unwrap();
    assert_eq!(seeded.agent.as_str(), "claude-code");
    assert!(seeded.settings.is_empty());

    // A later chat agent no longer changes it; a choice and a clear do.
    setup.set_last_chat_agent("codex").unwrap();
    setup.seed_default_agent().unwrap();
    assert_eq!(setup.default_agent().unwrap(), Some(seeded));
    let chosen = DefaultAgent {
        agent: svode_core::agent_adapters::AgentId::parse("custom-mine").unwrap(),
        settings: vec![svode_core::agent_actors::AgentSettingValue {
            setting: "mode".into(),
            value: "yolo".into(),
        }],
    };
    setup.set_default_agent(Some(&chosen)).unwrap();
    assert_eq!(setup.default_agent().unwrap(), Some(chosen));
    setup.set_default_agent(None).unwrap();
    setup.seed_default_agent().unwrap();
    assert_eq!(setup.default_agent().unwrap(), None);
}

#[test]
fn enable_choices_round_trip_and_keep_unknown_agents() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_choices(dir.path()).unwrap().is_empty());
    std::fs::write(
        dir.path().join(ENABLEMENT_FILE),
        r#"{"agents":{"future-agent":{"enabled":false,"extra":1}},"other":true}"#,
    )
    .unwrap();

    write_choice(dir.path(), "codex", true).unwrap();
    write_choice(dir.path(), "claude-code", false).unwrap();
    write_choice(dir.path(), "codex", false).unwrap();

    let choices = read_choices(dir.path()).unwrap();
    assert_eq!(choices.get("codex"), Some(&false));
    assert_eq!(choices.get("claude-code"), Some(&false));
    assert_eq!(choices.get("future-agent"), Some(&false));
    let value = read_file(dir.path()).unwrap().unwrap();
    assert_eq!(value["agents"]["future-agent"]["extra"], 1);
    assert_eq!(value["other"], true);
}

fn definition(name: &str) -> CustomAgentDefinition {
    CustomAgentDefinition {
        name: name.into(),
        command: "hermes".into(),
        args: vec!["acp".into()],
        env: BTreeMap::from([("HERMES_MODE".into(), "acp".into())]),
    }
}

#[test]
fn custom_agents_keep_their_order_and_id_and_unreadable_entries() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(ENABLEMENT_FILE),
        r#"{"agents":{"codex":{"enabled":false}},"customAgents":[{"id":"not a custom id"}]}"#,
    )
    .unwrap();
    let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());

    let (first, _) = setup
        .add_custom_agent(definition(" Hermes "), false)
        .unwrap();
    let (second, _) = setup.add_custom_agent(definition("Hermes"), false).unwrap();
    assert_eq!(first.id.agent_id().as_str(), "custom-hermes");
    assert_eq!(first.definition.name, "Hermes");
    assert_eq!(second.id.agent_id().as_str(), "custom-hermes-2");
    assert!(matches!(
        setup.add_custom_agent(
            CustomAgentDefinition {
                command: " ".into(),
                ..definition("Empty")
            },
            false
        ),
        Err(AgentSetupError::CustomAgent(
            CustomAgentError::CommandMissing
        ))
    ));

    let (renamed, _) = setup
        .update_custom_agent(
            first.id.clone(),
            CustomAgentDefinition {
                name: "Hermes ACP".into(),
                ..definition("ignored")
            },
            false,
        )
        .unwrap();
    assert_eq!(renamed.id, first.id, "editing keeps the id");
    let names: Vec<_> = setup
        .custom_agents()
        .into_iter()
        .map(|agent| agent.definition.name)
        .collect();
    assert_eq!(names, ["Hermes ACP", "Hermes"]);

    setup.set_choice("custom-hermes", false).unwrap();
    setup.remove_custom_agent(&first.id).unwrap();
    assert!(matches!(
        setup.update_custom_agent(first.id.clone(), definition("Gone"), false),
        Err(AgentSetupError::CustomAgent(
            CustomAgentError::NotFound { .. }
        ))
    ));
    let value = read_file(dir.path()).unwrap().unwrap();
    assert_eq!(value["customAgents"].as_array().unwrap().len(), 2);
    assert_eq!(value["customAgents"][0]["id"], "not a custom id");
    assert_eq!(value["customAgents"][1]["id"], "custom-hermes-2");
    assert_eq!(value["customAgents"][1]["env"]["HERMES_MODE"], "acp");
    assert_eq!(
        value["agents"],
        serde_json::json!({ "codex": { "enabled": false } }),
        "the removed agent's choice goes with it"
    );
}

#[tokio::test]
async fn enabled_custom_agents_are_catalogue_agents_and_a_disabled_one_never_starts() {
    let dir = tempfile::tempdir().unwrap();
    let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
    let (on, _) = setup.add_custom_agent(definition("On"), false).unwrap();
    let (off, _) = setup.add_custom_agent(definition("Off"), false).unwrap();
    setup.set_choice(off.id.agent_id().as_str(), false).unwrap();

    assert_eq!(
        setup.catalog_agents(),
        [
            "codex",
            "claude-code",
            "cursor",
            "opencode",
            "pi",
            "qwen-code",
            "kimi-code",
            "grok-build",
            on.id.agent_id().as_str()
        ]
    );
    assert_eq!(
        setup.plan(off.id.agent_id().as_str()).await,
        Err(LaunchUnavailable::Disabled)
    );
    assert_eq!(
        setup.plan("custom-removed").await,
        Err(LaunchUnavailable::NotSupported)
    );
}

#[tokio::test]
async fn the_chat_names_why_it_leaves_out_a_disabled_or_missing_agent() {
    let dir = tempfile::tempdir().unwrap();
    let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
    setup.set_choice("codex", false).unwrap();
    let (missing, _) = setup
        .add_custom_agent(
            CustomAgentDefinition {
                command: "svode-df308-missing-agent".into(),
                ..definition("Missing")
            },
            false,
        )
        .unwrap();
    let target = AdapterTarget {
        cwd: dir.path().to_path_buf(),
        search_path: Some(std::ffi::OsString::new()),
    };

    assert_eq!(
        setup.chat_offer("codex", &target).await,
        Some(Err(LaunchUnavailable::Disabled))
    );
    assert!(matches!(
        setup
            .chat_offer(missing.id.agent_id().as_str(), &target)
            .await,
        Some(Err(LaunchUnavailable::ExecutableMissing { .. }))
    ));
}

fn declared(name: &str, list_sessions: bool) -> AgentInfo {
    AgentInfo {
        name: Some(name.into()),
        version: Some("0.0.1".into()),
        capabilities: crate::AgentCapabilities {
            list_sessions,
            ..Default::default()
        },
    }
}

fn ready(info: &AgentInfo) -> AgentCheck {
    AgentCheck::Ready {
        agent: info.clone(),
    }
}

fn kept(dir: &Path, agent: &CustomAgentId) -> Option<AgentInfo> {
    read_custom_agents(dir)
        .unwrap()
        .into_iter()
        .find(|(known, _)| &known.id == agent)
        .and_then(|(_, declared)| declared)
}

#[test]
fn what_a_custom_agent_declared_follows_its_launch_definition() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(ENABLEMENT_FILE),
        r#"{"customAgents":[{"id":"custom-old","name":"Old","command":"old","args":[],"env":{}}]}"#,
    )
    .unwrap();
    let setup = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
    let old = CustomAgentId::parse("custom-old").unwrap();
    assert_eq!(
        kept(dir.path(), &old),
        None,
        "a record without it is unknown"
    );
    let mock = declared("qa-acp-mock", false);

    // The form's passed check goes with the agent it adds.
    setup.remember_draft_check(None, definition("Mock"), &ready(&mock));
    let (agent, added) = setup.add_custom_agent(definition("Mock"), true).unwrap();
    assert_eq!(added, Some(mock.clone()));
    let id = agent.id.clone();
    let restarted = AgentSetupHost::new(dir.path(), dir.path().to_path_buf());
    assert_eq!(
        restarted.declarations(),
        [(id.agent_id().to_string(), mock.clone())],
        "a new read of agents.json knows it"
    );

    // A new name keeps it; a new command drops it.
    let renamed = CustomAgentDefinition {
        name: "Mock renamed".into(),
        ..definition("ignored")
    };
    assert_eq!(
        setup
            .update_custom_agent(id.clone(), renamed.clone(), false)
            .unwrap()
            .1,
        Some(mock.clone())
    );
    let moved = CustomAgentDefinition {
        command: "qa-missing-agent".into(),
        ..renamed.clone()
    };
    assert_eq!(
        setup
            .update_custom_agent(id.clone(), moved, false)
            .unwrap()
            .1,
        None
    );
    assert_eq!(kept(dir.path(), &id), None);

    // The form's check of the new definition goes with the save.
    setup.remember_draft_check(Some(id.clone()), renamed.clone(), &ready(&mock));
    assert_eq!(
        setup
            .update_custom_agent(id.clone(), renamed.clone(), true)
            .unwrap()
            .1,
        Some(mock.clone())
    );

    // A check of another definition changes nothing until it is saved,
    // and a save of a different definition does not take it.
    let other = declared("other", true);
    let elsewhere = CustomAgentDefinition {
        command: "other-agent".into(),
        ..renamed.clone()
    };
    setup.remember_draft_check(Some(id.clone()), elsewhere.clone(), &ready(&other));
    assert_eq!(kept(dir.path(), &id), Some(mock.clone()));
    assert_eq!(
        setup
            .update_custom_agent(id.clone(), renamed.clone(), false)
            .unwrap()
            .1,
        Some(mock.clone())
    );
    assert_eq!(
        setup
            .update_custom_agent(id.clone(), elsewhere.clone(), true)
            .unwrap()
            .1,
        None,
        "the check was used up by the earlier save"
    );

    // A check of an added agent that was cancelled reaches no later
    // form: neither one without a check of the same definition, nor one
    // whose own check is of another command. Only the last check of a
    // form counts.
    setup.remember_draft_check(None, definition("Mock"), &ready(&mock));
    let (unchecked, unchecked_declared) =
        setup.add_custom_agent(definition("Mock"), false).unwrap();
    assert_eq!(unchecked_declared, None);
    assert_eq!(kept(dir.path(), &unchecked.id), None);
    assert_eq!(
        setup.add_custom_agent(definition("Mock"), true).unwrap().1,
        None,
        "the cancelled check was used up"
    );
    setup.remember_draft_check(None, definition("Mock"), &ready(&mock));
    let (next, next_declared) = setup
        .add_custom_agent(
            CustomAgentDefinition {
                command: "qa-other".into(),
                ..definition("Mock")
            },
            true,
        )
        .unwrap();
    assert_eq!(next_declared, None);
    setup.remember_draft_check(None, definition("Third"), &ready(&mock));
    setup.remember_draft_check(
        None,
        definition("Third"),
        &AgentCheck::FailedToStart {
            message: "exited".into(),
        },
    );
    assert_eq!(
        setup.add_custom_agent(definition("Third"), true).unwrap().1,
        None
    );

    // What an agent declares is kept only for its current definition.
    setup.keep_custom_declared(&next, &other).unwrap();
    assert_eq!(kept(dir.path(), &next.id), Some(other.clone()));
    setup.keep_custom_declared(&agent, &other).unwrap();
    assert_eq!(
        kept(dir.path(), &id),
        None,
        "an initialize of a replaced definition describes another process"
    );

    setup.remove_custom_agent(&next.id).unwrap();
    assert!(
        setup
            .declarations()
            .iter()
            .all(|(known, _)| known != next.id.agent_id().as_str())
    );
}

#[test]
fn a_malformed_file_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(ENABLEMENT_FILE), "{not json").unwrap();
    assert!(write_choice(dir.path(), "codex", true).is_err());
    assert_eq!(
        std::fs::read_to_string(dir.path().join(ENABLEMENT_FILE)).unwrap(),
        "{not json"
    );
}

#[cfg(unix)]
fn fixture_host(root: &Path) -> (AgentSetupHost, PathBuf) {
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let mut host = AgentSetupHost::new(&root.join("data"), root.join("config"));
    host.search_path = Arc::new(ProcessPath::fixed(Some(bin.clone().into_os_string())));
    (host, bin)
}

#[cfg(unix)]
#[tokio::test]
async fn listing_and_planning_use_the_same_builtin_and_custom_executables_without_running_acp() {
    let root = tempfile::tempdir().unwrap();
    let (host, bin) = fixture_host(root.path());
    let builtin = AgentAdapterKind::Opencode;
    let builtin_cli = bin.join(builtin.executable());
    let custom_cli = bin.join("svode-test-custom-agent");
    let program = r#"#!/bin/sh
case "$1" in
  --version) printf '9.0.0\n';;
  acp) : > "$0.started";;
esac
"#;
    svode_testkit::write_executable(&builtin_cli, program).unwrap();
    svode_testkit::write_executable(&custom_cli, program).unwrap();

    let (custom, _) = host
        .add_custom_agent(
            CustomAgentDefinition {
                command: custom_cli.file_name().unwrap().to_str().unwrap().into(),
                ..definition("Fixture")
            },
            false,
        )
        .unwrap();

    let builtin_rows = host.list().await.unwrap();
    assert_eq!(
        builtin_rows
            .iter()
            .map(|setup| setup.agent)
            .collect::<Vec<_>>(),
        AgentAdapterKind::ALL
    );
    let row = builtin_rows
        .iter()
        .find(|setup| setup.agent == builtin)
        .unwrap();
    let plan = host.plan(builtin.as_str()).await.unwrap();
    assert_eq!(plan.program, builtin_cli);
    assert_eq!(row.cli.executable_path.as_deref(), builtin_cli.to_str());
    assert_eq!(plan.args, ["acp"]);

    let space = root.path().join("space");
    std::fs::create_dir_all(space.join(".svode")).unwrap();
    std::fs::write(
        space.join(".svode/local.json"),
        r#"{"agent":{"cliPaths":{"opencode":"opencode-fixture"}}}"#,
    )
    .unwrap();
    let space_cli = space.join("opencode-fixture");
    svode_testkit::write_executable(&space_cli, program).unwrap();
    let routine_env = BTreeMap::from([("SVODE_TEST_PROVENANCE".into(), "routine".into())]);
    let (routine_plan, _) = host
        .launch_offer(
            &AgentId::parse(builtin.as_str()).unwrap(),
            &space,
            routine_env.clone(),
        )
        .await;
    let routine_plan = routine_plan.unwrap();
    assert_eq!(routine_plan.program, space_cli);
    assert_eq!(routine_plan.env, routine_env);

    let id = custom.id.agent_id();
    let custom_rows = host.list_custom(&AgentRuntime::default()).await.unwrap();
    let custom_plan = host.plan(id.as_str()).await.unwrap();
    assert_eq!(custom_plan.program, custom_cli);
    assert_eq!(
        custom_rows[0].executable_path.as_deref(),
        Some(custom_cli.as_path())
    );
    assert_eq!(custom_plan.args, ["acp"]);
    assert_eq!(custom_plan.env.get("HERMES_MODE").unwrap(), "acp");
    assert!(
        host.chat_agents()
            .await
            .unwrap()
            .agents
            .iter()
            .any(|row| row.agent == id.as_str() && row.offer == ChatOffer::Available)
    );
    assert!(!builtin_cli.with_extension("started").exists());
    assert!(!custom_cli.with_extension("started").exists());
    assert!(!space_cli.with_extension("started").exists());
    assert!(!root.path().join("data/agent-adapters").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn failed_adapter_enable_preserves_the_choice_and_can_be_retried() {
    let root = tempfile::tempdir().unwrap();
    let (host, bin) = fixture_host(root.path());
    // Point at only the fixture PATH even if this machine has Node installed.
    let agent = AgentAdapterKind::Codex;
    host.set_choice(agent.as_str(), false).unwrap();
    let original = std::fs::read(host.config_dir.join(ENABLEMENT_FILE)).unwrap();

    let pin = adapter_pin(agent).unwrap();
    assert!(matches!(
        host.enable(agent).await,
        Err(AgentSetupError::Adapter(AdapterError::NodeMissing { required }))
            if required == pin.node_major
    ));
    assert_eq!(
        host.plan(agent.as_str()).await,
        Err(LaunchUnavailable::Disabled)
    );
    assert_eq!(
        std::fs::read(host.config_dir.join(ENABLEMENT_FILE)).unwrap(),
        original
    );
    assert!(!root.path().join("data").exists());

    // An independently prepared installation has the same on-disk shape
    // both runtimes use. Enabling it again needs no network access.
    let version_dir = root
        .path()
        .join("data/agent-adapters")
        .join(agent.as_str())
        .join(pin.version);
    let entry = version_dir
        .join("node_modules")
        .join(pin.package)
        .join(pin.entry);
    std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
    std::fs::write(&entry, "/* fixture */").unwrap();
    std::fs::write(
        version_dir.join("svode-adapter.json"),
        serde_json::to_vec(&serde_json::json!({
            "package": pin.package,
            "version": pin.version,
        }))
        .unwrap(),
    )
    .unwrap();
    let node = bin.join("node");
    svode_testkit::write_executable(
        &node,
        format!("#!/bin/sh\nprintf 'v{}.0.0\\n'\n", pin.node_major),
    )
    .unwrap();
    svode_testkit::write_executable(
        bin.join(agent.executable()),
        "#!/bin/sh\nprintf 'codex-cli 0.159.3\\n'\n",
    )
    .unwrap();

    assert!(host.enable(agent).await.unwrap().enabled);
    let mut restarted = AgentSetupHost::new(&root.path().join("data"), host.config_dir.clone());
    restarted.search_path = Arc::clone(&host.search_path);
    let plan = restarted.plan(agent.as_str()).await.unwrap();
    assert_eq!(plan.program, node);
    assert_eq!(host.plan(agent.as_str()).await.unwrap(), plan);
}

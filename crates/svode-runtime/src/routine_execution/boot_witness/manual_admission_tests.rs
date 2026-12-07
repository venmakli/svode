//! Real isolated owner, Work, private discovery namespace and verified DB.

use super::*;
use std::collections::BTreeMap;

struct ManualFixture {
    f: Fixture,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    lease: ProjectLease,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
    pool: SqlitePool,
    definition: RoutineDefinition,
}

impl ManualFixture {
    async fn new() -> Self {
        let (f, host, owner, lease) = Fixture::new(true).await;
        let scope = f.scope(&host, "initial");
        let (source, _) = resolve_physical_source(&host, &owner, &lease, &scope).unwrap();
        let runtime = open_prepared_runtime(&source, &lease).await;
        let lifecycle = lifecycle_for(&host);
        let pool = runtime
            .routines()
            .reopen_current_verified(&source.index_key, &source.space_path)
            .await
            .unwrap();
        Self {
            f,
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            pool,
            definition: RoutineDefinition {
                name: Some("Routine".into()),
                description: None,
                enabled: Some(true),
                trigger: RoutineTrigger::Manual,
                action: RoutineAction::RunAgent {
                    executor: "actor".into(),
                },
                body: "Fixture".into(),
            },
        }
    }

    fn scope(&self, id: &str) -> RoutineBootScope {
        self.f.scope(&self.host, id)
    }

    fn work(&self, scope: &RoutineBootScope) -> WorkLease {
        accept_scope_work(&self.lifecycle, &self.host, scope, &self.f.space)
    }

    fn admission(&self, scope: &RoutineBootScope) -> RoutineRunAdmission {
        RoutineRunAdmission {
            project_id: scope.project_id.clone(),
            owner: scope.owner.clone(),
            runtime: scope.runtime,
            executor: RoutineExecutionAgent::Agent {
                actor_id: "actor".into(),
                agent: Some("scripted".into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: self.host.identity().owner(),
            },
            boot_witness: None,
            execution_scope_id: None,
        }
    }

    fn prepared(&self, scope: RoutineBootScope) -> PreparedLocalRoutineExecution {
        PreparedLocalRoutineExecution::prepare(&self.host, &self.owner, &self.lease, scope).unwrap()
    }

    async fn admit(
        &self,
        scope: &RoutineBootScope,
        work: &WorkLease,
        operation_key: Option<Uuid>,
        fingerprint: &str,
    ) -> Result<PreparedManualAdmissionResult, PreparedManualAdmissionError> {
        let admission = self.admission(scope);
        self.prepared(scope.clone())
            .admit_manual(
                &self.host,
                &self.owner,
                &self.lease,
                &self.runtime,
                &self.lifecycle,
                work,
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    routine_id: &scope.routine_id,
                    definition_fingerprint: fingerprint,
                    definition: &self.definition,
                    admission: &admission,
                    operation_key,
                    launch_id: Some(&scope.launch_id),
                    accepted_at: accepted_at(),
                },
            )
            .await
    }

    fn marker_ids(&self) -> Vec<String> {
        self.owner
            .routine_discovery_inventory(&self.host)
            .unwrap()
            .iter()
            .map(|marker| marker.routine_run_id().to_owned())
            .collect()
    }

    fn agents(&self) -> AgentSessionHost {
        AgentSessionHost::new(
            AgentRuntime::default(),
            svode_agents::host::AgentSetupHost::new(&self.f.config, self.f.config.clone()),
            tokio::runtime::Handle::current(),
        )
    }

    fn launch(&self, run_id: &str, scope_id: Uuid, intent: Uuid) -> AcpLaunch {
        AcpLaunch {
            agent: "scripted".into(),
            program: PathBuf::from("/bin/sh"),
            // Read the real durable marker and stored, already bound
            // scope in a separate process before replying with any ACP
            // session data.
            args: vec!["-c".into(), r#"
printf entered > "$ENTERED"
test -f "$DISCOVERY" || exit 71
if [ -x /usr/bin/sqlite3 ]; then
  actual=$(/usr/bin/sqlite3 -readonly "$DB" "SELECT json_extract(execution_scope_json, '$.id') FROM routine_runs WHERE routine_run_id = 'manual-real'")
else
  actual=$(/usr/bin/python3 -c 'import pathlib, sqlite3, sys; db = sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True); print(db.execute("SELECT json_extract(execution_scope_json, ?) FROM routine_runs WHERE routine_run_id = ?", ("$.id", "manual-real")).fetchone()[0])' "$DB")
fi
[ "$actual" = "$SCOPE" ] || exit 72
printf '%s' "$actual" > "$TRACE"
while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"scripted","version":"1"}}}\n' "$id";;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"actual-manual-session"}}\n' "$id";;
    *'"method":"session/prompt"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
  esac
done
"#.into()],
            environment: None,
            env: BTreeMap::from([
                ("DB".into(), storage::database_path(&self.f.space).to_string_lossy().into_owned()),
                ("SCOPE".into(), scope_id.to_string()),
                ("TRACE".into(), self.f.space.join(format!("{run_id}.exec")).to_string_lossy().into_owned()),
                ("ENTERED".into(), self.f.space.join(format!("{run_id}.entered")).to_string_lossy().into_owned()),
                ("DISCOVERY".into(), self.f.config.join(".rt").join(format!("routine-discovery-v1-{intent}")).to_string_lossy().into_owned()),
            ]),
            cwd: self.f.space.clone(),
            acp_id_is_native: true,
            lists_catalog: false,
            read_only_open: false,
            reads_during_external_turn: false,
            writer_refusal: None,
            session_per_connection: false,
            keeps_loaded_sessions: false,
            draft_session: Default::default(),
        }
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn manual_admission_native_commits_marker_before_row_and_reuses_exact_scope_at_exec() {
    let x = ManualFixture::new().await;
    let scope = x.scope("manual-real");
    let work = x.work(&scope);
    let former = x.lifecycle.status();

    // Hold the actual SQLite writer while the accepting host waits for
    // its admission transaction. Observe an actual marker before the
    // row can exist, with the original Work already fenced.
    let mut writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let accept = x.admit(&scope, &work, Some(Uuid::new_v4()), "fixture");
    let before_commit = async {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if fs::read_dir(x.f.config.join(".rt")).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("routine-discovery-v1-")
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(x.lifecycle.status().work, former.work);
        assert_ne!(x.lifecycle.status().confirmation, former.confirmation);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM routine_runs WHERE routine_run_id = 'manual-real'"
            )
            .fetch_one(&mut *writer)
            .await
            .unwrap(),
            0
        );
        assert!(!x.f.space.join("manual-real.exec").exists());
        writer.rollback().await.unwrap();
    };
    let (admission, ()) = tokio::join!(accept, before_commit);
    let PreparedManualAdmissionResult::Admitted(admitted) = admission.unwrap() else {
        panic!("manual run not admitted")
    };
    let row = admitted.record().clone();
    let scope_id = row.admission.as_ref().unwrap().execution_scope_id.unwrap();
    let markers = x.owner.routine_discovery_inventory(&x.host).unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].routine_run_id(), scope.routine_run_id);
    assert_eq!(markers[0].execution_scope_id(), Some(scope_id));
    assert_eq!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap(),
        Some(row)
    );
    let protected_status = x.lifecycle.status();
    assert!(!x.f.space.join("manual-real.exec").exists());
    let agents = x.agents();
    let mut started = admitted
        .start(
            &x.host,
            &x.owner,
            &x.lease,
            &x.runtime,
            &x.lifecycle,
            &work,
            &agents,
            x.launch(&scope.routine_run_id, scope_id, markers[0].intent_id()),
            &LaunchValues::default(),
        )
        .await
        .unwrap();
    assert_eq!(started.session().session_id, "actual-manual-session");
    assert_eq!(
        started.manual_discovery_marker().unwrap().intent_id(),
        markers[0].intent_id()
    );
    assert_eq!(
        started
            .connection()
            .execution_scope()
            .unwrap()
            .observation()
            .id,
        scope_id
    );
    assert_eq!(
        fs::read_to_string(x.f.space.join("manual-real.exec")).unwrap(),
        scope_id.to_string()
    );
    // Start did not create another protection generation or another Work.
    assert_eq!(x.lifecycle.status(), protected_status);
    started
        .accept_prompt(
            &x.host,
            &x.owner,
            &x.lease,
            &x.runtime,
            &[PromptPart::text("fixture")],
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        started
            .observe_terminal(&x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap(),
        Some(RoutineRunChangeResult::Applied)
    );
    let terminal = read_run_by_id(&x.pool, &scope.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        terminal.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    assert!(terminal.scope_cessation_at.is_none());
    let retained = x.lifecycle.status().work;
    let next_scope = x.scope("terminal-fenced-next");
    let next_work = x.work(&next_scope);
    let PreparedManualAdmissionResult::Refused {
        result,
        never_started_cleared,
    } = x
        .admit(&next_scope, &next_work, None, "fixture")
        .await
        .unwrap()
    else {
        panic!("ordinary terminal outcome must not release the original fence");
    };
    assert!(never_started_cleared);
    assert!(matches!(*result, RoutineRunAdmitResult::Fenced(ref row) if row == &terminal));
    drop(next_work);
    assert_eq!(x.lifecycle.status().work, retained);
    assert_eq!(x.marker_ids(), vec!["manual-real"]);
    agents
        .runtime()
        .close_connection(started.connection().connection())
        .await
        .unwrap();
    drop(started);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn manual_admission_native_definite_refusals_clear_only_the_new_never_started_intent() {
    let x = ManualFixture::new().await;
    let first_scope = x.scope("original");
    let first_work = x.work(&first_scope);
    let operation = Uuid::new_v4();
    let PreparedManualAdmissionResult::Admitted(original) = x
        .admit(&first_scope, &first_work, Some(operation), "fp")
        .await
        .unwrap()
    else {
        panic!("first admission");
    };
    let retained = x.lifecycle.status().work;
    assert_eq!(x.marker_ids(), vec!["original"]);

    for (run, key, fp, expected) in [
        ("retry", Some(operation), "fp", "existing"),
        ("blocked", None, "fp", "unsettled"),
        ("key-mismatch", Some(operation), "different", "mismatch"),
    ] {
        let scope = x.scope(run);
        let work = x.work(&scope);
        let PreparedManualAdmissionResult::Refused {
            result,
            never_started_cleared,
        } = x.admit(&scope, &work, key, fp).await.unwrap()
        else {
            panic!("repeat/refusal admitted");
        };
        assert!(never_started_cleared);
        match (*result, expected) {
            (RoutineRunAdmitResult::Existing(row), "existing")
            | (RoutineRunAdmitResult::Unsettled(row), "unsettled") => {
                assert_eq!(&row, original.record());
            }
            (RoutineRunAdmitResult::KeyMismatch, "mismatch") => {}
            _ => panic!("wrong refusal"),
        }
        drop(work);
        assert_eq!(x.lifecycle.status().work, retained);
        assert_eq!(x.marker_ids(), vec!["original"]);
        assert!(read_run_by_id(&x.pool, run).await.unwrap().is_none());
    }

    let duplicate_work = x.work(&first_scope);
    let PreparedManualAdmissionResult::Refused {
        result,
        never_started_cleared: false,
    } = x
        .admit(&first_scope, &duplicate_work, Some(operation), "fp")
        .await
        .unwrap()
    else {
        panic!("same-id existing row is not no-effect proof")
    };
    assert!(matches!(*result, RoutineRunAdmitResult::Existing(_)));
    drop(duplicate_work);
    assert_eq!(x.marker_ids(), vec!["original", "original"]);
    assert_eq!(x.lifecycle.status().work.len(), 2);
    assert_eq!(
        &read_run_by_id(&x.pool, "original").await.unwrap().unwrap(),
        original.record()
    );
}

#[tokio::test]
async fn manual_admission_native_sql_error_keeps_marker_and_exact_protection() {
    let x = ManualFixture::new().await;
    sqlx::query("CREATE TRIGGER fixture_unknown BEFORE INSERT ON routine_runs BEGIN SELECT RAISE(ABORT, 'fixture'); END")
        .execute(&x.pool).await.unwrap();
    let scope = x.scope("unknown");
    let work = x.work(&scope);
    let former = x.lifecycle.status();
    assert!(x.admit(&scope, &work, None, "fp").await.is_err());
    assert_eq!(x.marker_ids(), vec!["unknown"]);
    assert!(read_run_by_id(&x.pool, "unknown").await.unwrap().is_none());
    assert_eq!(x.lifecycle.status().work, former.work);
    assert_ne!(x.lifecycle.status().confirmation, former.confirmation);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn manual_admission_native_wrong_work_and_retarget_refuse_without_execution() {
    let x = ManualFixture::new().await;
    let scope = x.scope("wrong-work");
    let work = x
        .lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: "wrong-agent".into(),
                session: None,
                cwd: x.f.space.clone(),
            },
            Some(x.host.local_project_address(scope.project_id.clone())),
        )
        .unwrap();
    assert!(x.admit(&scope, &work, None, "fp").await.is_err());
    assert!(x.marker_ids().is_empty());
    drop(work);
    assert!(!x.lifecycle.has_pending_work());

    let scope = x.scope("retarget");
    let work = x.work(&scope);
    let PreparedManualAdmissionResult::Admitted(admitted) =
        x.admit(&scope, &work, None, "fp").await.unwrap()
    else {
        panic!("manual admission");
    };
    let marker = x
        .owner
        .routine_discovery_inventory(&x.host)
        .unwrap()
        .pop()
        .unwrap();
    let scope_id = admitted
        .record()
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    write_config(&x.f.project, r#"{"name":"Project","spaces":[]}"#);
    let agents = x.agents();
    assert!(
        admitted
            .start(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &x.lifecycle,
                &work,
                &agents,
                x.launch(&scope.routine_run_id, scope_id, marker.intent_id()),
                &LaunchValues::default(),
            )
            .await
            .is_err()
    );
    assert!(!x.f.space.join("retarget.entered").exists());
    assert!(
        read_run_by_id(&x.pool, "retarget")
            .await
            .unwrap()
            .unwrap()
            .execution_scope
            .is_none()
    );
    assert_eq!(x.marker_ids(), vec!["retarget"]);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn manual_admission_native_wrong_run_and_claim_never_create_a_marker() {
    let x = ManualFixture::new().await;
    let scope = x.scope("wrong-request");
    let work = x.work(&scope);
    let admission = x.admission(&scope);
    let run = NewAdmittedRoutineRun {
        routine_run_id: "another-run",
        routine_id: &scope.routine_id,
        definition_fingerprint: "fp",
        definition: &x.definition,
        admission: &admission,
        operation_key: None,
        launch_id: Some(&scope.launch_id),
        accepted_at: accepted_at(),
    };
    assert!(
        x.prepared(scope.clone())
            .admit_manual(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &x.lifecycle,
                &work,
                run.clone(),
            )
            .await
            .is_err()
    );
    let other = ManualFixture::new().await;
    assert!(
        x.prepared(scope.clone())
            .admit_manual(
                &x.host,
                &x.owner,
                &other.lease,
                &x.runtime,
                &x.lifecycle,
                &work,
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    ..run
                },
            )
            .await
            .is_err()
    );
    assert!(x.marker_ids().is_empty());
    assert!(other.marker_ids().is_empty());
    assert!(
        read_run_by_id(&x.pool, "wrong-request")
            .await
            .unwrap()
            .is_none()
    );
    drop(work);
    assert!(!x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn manual_admission_native_replaced_marker_refuses_scoped_start() {
    let x = ManualFixture::new().await;
    let scope = x.scope("replace-discovery");
    let work = x.work(&scope);
    let PreparedManualAdmissionResult::Admitted(admitted) =
        x.admit(&scope, &work, None, "fp").await.unwrap()
    else {
        panic!("manual admission");
    };
    let marker = x
        .owner
        .routine_discovery_inventory(&x.host)
        .unwrap()
        .pop()
        .unwrap();
    let scope_id = admitted
        .record()
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    let marker_path =
        x.f.config
            .join(".rt")
            .join(format!("routine-discovery-v1-{}", marker.intent_id()));
    let copied_bytes = fs::read(&marker_path).unwrap();
    // Hold old inode alive, then restore the byte copy under another
    // physical file. The admitting marker observation cannot transfer.
    let _old = fs::File::open(&marker_path).unwrap();
    fs::remove_file(&marker_path).unwrap();
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&marker_path)
        .unwrap()
        .write_all(&copied_bytes)
        .unwrap();
    let agents = x.agents();
    assert!(
        admitted
            .start(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &x.lifecycle,
                &work,
                &agents,
                x.launch(&scope.routine_run_id, scope_id, marker.intent_id()),
                &LaunchValues::default(),
            )
            .await
            .is_err()
    );
    assert!(!x.f.space.join("replace-discovery.entered").exists());
    assert!(
        read_run_by_id(&x.pool, "replace-discovery")
            .await
            .unwrap()
            .unwrap()
            .execution_scope
            .is_none()
    );
    assert!(marker_path.exists());
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn manual_admission_native_retarget_during_write_wait_refuses_before_admission() {
    let x = ManualFixture::new().await;
    let scope = x.scope("writer-wait");
    let work = x.work(&scope);
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let accept = x.admit(&scope, &work, None, "fp");
    let mutate = async {
        // Wait for the preparation's durable marker and the ownership
        // transaction actually held while the admission waits for SQLite.
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(x.f.config.join(".rt/p"))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let marker = fs::read_dir(x.f.config.join(".rt")).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("routine-discovery-v1-")
                });
                if marker {
                    match probe.try_lock() {
                        Err(std::fs::TryLockError::WouldBlock) => {
                            // The earlier preparation holds this lock only
                            // for its synchronous write. The admission holds
                            // it while awaiting SQLite; test both boundaries.
                            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                            match probe.try_lock() {
                                Err(std::fs::TryLockError::WouldBlock) => break,
                                Ok(()) => probe.unlock().unwrap(),
                                Err(e) => panic!("lock probe failed: {e:?}"),
                            }
                        }
                        Ok(()) => probe.unlock().unwrap(),
                        Err(e) => panic!("lock probe failed: {e:?}"),
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        write_config(&x.f.project, r#"{"name":"Project","spaces":[]}"#);
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(accept, mutate);
    assert!(result.is_err());
    assert!(
        read_run_by_id(&x.pool, "writer-wait")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(x.marker_ids(), vec!["writer-wait"]);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

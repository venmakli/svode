//! Real isolated owner, Work, private discovery namespace and verified DB.

use super::*;
use std::collections::BTreeMap;
use svode_core::routines::{
    automatic_admission::{
        AutomaticAdmission, AutomaticAdmitResult, AutomaticCoordination, PrepareRemoteResult,
        prepare_remote_automatic,
    },
    model::{CollectionEvent, MissedRuns, RoutineTimeBasis},
    operational::{RoutineScheduleState, schedule_state, write_schedule_state},
};

struct AdmissionFixture {
    f: Fixture,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    lease: ProjectLease,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
    pool: SqlitePool,
    definition: RoutineDefinition,
}

impl AdmissionFixture {
    async fn new() -> Self {
        Self::new_with_event_collection(false).await
    }

    async fn new_with_event_collection(event: bool) -> Self {
        let (f, host, owner, lease) = Fixture::new_with_discovery(true).await;
        let mut scope = f.scope(&host, "initial");
        if event {
            let tasks = f.space.join("tasks");
            fs::create_dir(&tasks).unwrap();
            fs::write(tasks.join("schema.yaml"), "name: Tasks\n").unwrap();
            scope.owner.kind = RoutineOwnerKind::Collection;
            scope.owner.owner_path = "tasks".into();
        }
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
            manual_request: None,
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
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
    ) -> Result<PreparedManualAdmissionResult, PreparedRoutineAdmissionError> {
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
        self.launch_checked(run_id, scope_id, intent, false)
    }

    fn launch_checked(
        &self,
        run_id: &str,
        scope_id: Uuid,
        intent: Uuid,
        automatic: bool,
    ) -> AcpLaunch {
        // Fixture-only IDs are hardcoded alphanumeric/hyphen strings.
        assert!(
            run_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
        let mut check = format!(
            "SELECT json_extract(r.execution_scope_json, '$.id') FROM routine_runs r WHERE r.routine_run_id = '{run_id}'"
        );
        if automatic {
            check.push_str(" AND EXISTS(SELECT 1 FROM routine_automatic_admissions a JOIN routine_automatic_leases l USING(run_key) WHERE a.routine_run_id = r.routine_run_id AND a.phase = 'action_permitted' AND a.attempt_json IS NULL AND l.routine_id = r.routine_id AND (a.event_queue_key IS NULL OR EXISTS(SELECT 1 FROM routine_event_queue q WHERE q.queue_key = a.event_queue_key AND q.state = 'active' AND json_extract(q.payload_json,'$.executionRunId') = r.routine_run_id)))");
        }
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
  actual=$(/usr/bin/sqlite3 -readonly "$DB" "$CHECK_SQL")
else
  actual=$(/usr/bin/python3 -c 'import pathlib, sqlite3, sys; db = sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True); print(db.execute(sys.argv[2]).fetchone()[0])' "$DB" "$CHECK_SQL")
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
                ("CHECK_SQL".into(), check),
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
    let x = AdmissionFixture::new().await;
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
        started.discovery_marker().unwrap().intent_id(),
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
    // An ordinary receipt with the original process still running must
    // retain the exact row, marker and Work even with a fabricated time.
    assert!(
        started
            .scope_witness()
            .unwrap()
            .confirmed_cessation()
            .is_none()
    );
    let marker_path =
        x.f.config
            .join(".rt")
            .join(format!("routine-discovery-v1-{}", markers[0].intent_id()));
    let marker_bytes = fs::read(&marker_path).unwrap();
    let anchor_path = x.f.config.join("routine-discovery-integrity-v1");
    let anchor = fs::read(&anchor_path).unwrap();
    assert_eq!(
        started
            .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap(),
        Some(terminal.clone())
    );
    sqlx::query("UPDATE routine_runs SET scope_cessation_at=? WHERE routine_run_id=?")
        .bind(&terminal.terminal_observed_at)
        .bind(&scope.routine_run_id)
        .execute(&x.pool)
        .await
        .unwrap();
    let inconsistent = read_run_by_id(&x.pool, &scope.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        started
            .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap(),
        Some(inconsistent)
    );
    sqlx::query("UPDATE routine_runs SET scope_cessation_at=NULL WHERE routine_run_id=?")
        .bind(&scope.routine_run_id)
        .execute(&x.pool)
        .await
        .unwrap();
    assert_eq!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap(),
        Some(terminal)
    );
    assert_eq!(fs::read(&marker_path).unwrap(), marker_bytes);
    assert_eq!(fs::read(&anchor_path).unwrap(), anchor);
    assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &retained).await;
    agents
        .runtime()
        .close_connection(started.connection().connection())
        .await
        .unwrap();
    assert!(
        started
            .scope_witness()
            .unwrap()
            .confirmed_cessation()
            .is_some()
    );
    assert_eq!(
        started
            .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap()
            .unwrap()
            .scope_cessation_at
            .is_some()
    );
    assert!(!marker_path.exists());
    drop(started);
    drop(work);
    assert!(x.lifecycle.status().work.is_empty());
}

#[tokio::test]
async fn manual_admission_native_definite_refusals_clear_only_the_new_never_started_intent() {
    let x = AdmissionFixture::new().await;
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
    let x = AdmissionFixture::new().await;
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
    let x = AdmissionFixture::new().await;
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
    let x = AdmissionFixture::new().await;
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
    let other = AdmissionFixture::new().await;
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
    let x = AdmissionFixture::new().await;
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
    let x = AdmissionFixture::new().await;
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

const AUTO_BEFORE: &str = "2026-12-05T11:30:00Z";
const AUTO_DUE: &str = "2026-12-05T11:59:00Z";
const AUTO_CLAIM: &str = "2026-12-05T12:00:00Z";
const AUTO_NEXT: &str = "2026-12-05T13:00:00Z";

fn automatic_schedule_state(checkpoint: &str, next: &str) -> RoutineScheduleState {
    RoutineScheduleState {
        definition_fingerprint: "fp".into(),
        checkpoint_at: checkpoint.into(),
        next_run_at: next.into(),
    }
}

impl AdmissionFixture {
    fn automatic_scope(&self, id: &str, event: bool) -> RoutineBootScope {
        let mut scope = self.scope(id);
        if event {
            scope.owner.kind = RoutineOwnerKind::Collection;
            scope.owner.owner_path = "tasks".into();
        }
        scope
    }

    fn automatic_definition(&self, event: bool) -> RoutineDefinition {
        RoutineDefinition {
            trigger: if event {
                RoutineTrigger::Event {
                    event: CollectionEvent::ItemCreated,
                    match_: None,
                }
            } else {
                RoutineTrigger::Schedule {
                    cron: "0 * * * *".into(),
                    time_basis: RoutineTimeBasis::Fixed {
                        timezone: "UTC".into(),
                    },
                    missed_runs: MissedRuns::RunOnce,
                }
            },
            ..self.definition.clone()
        }
    }

    fn automatic_metadata(&self, scope: &RoutineBootScope, event: bool) -> RoutineRunAdmission {
        RoutineRunAdmission {
            trigger: if event {
                RoutineExecutionTrigger::Event {
                    event: CollectionEvent::ItemCreated,
                    entry_path: "tasks/Item.md".into(),
                }
            } else {
                RoutineExecutionTrigger::Schedule {
                    nominal_civil_time: "2026-12-05T11:59".into(),
                    due_at: AUTO_DUE.into(),
                }
            },
            initiator: RoutineRunInitiator::Automatic {
                participant_id: self.host.identity().owner().participant_id,
            },
            ..self.admission(scope)
        }
    }

    fn automatic_coordination(event: bool) -> AutomaticCoordination {
        if event {
            AutomaticCoordination::Event {
                queue_key: "queue".into(),
                event_key: "event".into(),
            }
        } else {
            AutomaticCoordination::Schedule {
                expected: automatic_schedule_state(AUTO_BEFORE, AUTO_DUE),
                next: automatic_schedule_state(AUTO_CLAIM, AUTO_NEXT),
                discarded: None,
            }
        }
    }

    async fn seed_automatic(&self, event: bool) {
        if event {
            let payload = serde_json::json!({
                "repositoryPath": self.f.project.to_string_lossy(), "collectionPath": "tasks",
                "entryPath": "tasks/Item.md", "eventType": "collection.entry_created",
                "observedAt": AUTO_BEFORE, "sourceKind": "managed", "lineageDepth": 0
            });
            sqlx::query("INSERT INTO routine_event_queue (queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES ('queue','event','tasks','routine','fp','collection.entry_created','tasks/Item.md',?,?,'pending')")
                .bind(payload.to_string()).bind(AUTO_BEFORE).execute(&self.pool).await.unwrap();
        } else {
            write_schedule_state(&self.pool, ".", "routine", "fp", AUTO_BEFORE, AUTO_DUE)
                .await
                .unwrap();
        }
    }

    async fn automatic_admit(
        &self,
        scope: &RoutineBootScope,
        work: &WorkLease,
        repository: &str,
        event: bool,
    ) -> Result<PreparedAutomaticAdmissionResult<'static>, PreparedRoutineAdmissionError> {
        let definition = self.automatic_definition(event);
        let admission = self.automatic_metadata(scope, event);
        self.prepared(scope.clone())
            .admit_local_automatic(
                &self.host,
                &self.owner,
                &self.lease,
                &self.runtime,
                &self.lifecycle,
                work,
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    routine_id: &scope.routine_id,
                    definition_fingerprint: "fp",
                    definition: &definition,
                    admission: &admission,
                    operation_key: None,
                    launch_id: Some(&scope.launch_id),
                    accepted_at: accepted_at(),
                },
                repository,
                Self::automatic_coordination(event),
                AUTO_NEXT.parse().unwrap(),
            )
            .await
    }

    async fn assert_automatic_coordination(&self, event: bool, active: bool, run: &str) {
        if event {
            let (state, execution): (String, Option<String>) = sqlx::query_as(
                "SELECT state, json_extract(payload_json, '$.executionRunId') FROM routine_event_queue WHERE queue_key='queue'",
            ).fetch_one(&self.pool).await.unwrap();
            assert_eq!(state, if active { "active" } else { "completed" });
            assert_eq!(execution.as_deref(), Some(run));
        } else {
            assert_eq!(
                schedule_state(&self.pool, ".", "routine").await.unwrap(),
                Some(automatic_schedule_state(AUTO_CLAIM, AUTO_NEXT))
            );
        }
    }
}

async fn run_prepared_local_automatic_native(event: bool) {
    let x = AdmissionFixture::new_with_event_collection(event).await;
    x.seed_automatic(event).await;
    let id = if event {
        "event-actual"
    } else {
        "schedule-actual"
    };
    let scope = x.automatic_scope(id, event);
    let work = x.work(&scope);
    let before = x.lifecycle.status();
    let mut writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let admit = x.automatic_admit(&scope, &work, "repo", event);
    let before_commit = async {
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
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
        assert_eq!(x.lifecycle.status().work, before.work);
        assert_ne!(x.lifecycle.status().confirmation, before.confirmation);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                .fetch_one(&mut *writer)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&mut *writer)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_admissions")
                .fetch_one(&mut *writer)
                .await
                .unwrap(),
            0
        );
        assert!(!x.f.space.join(format!("{id}.entered")).exists());
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(admit, before_commit);
    let PreparedAutomaticAdmissionResult::Admitted(admitted) = result.unwrap() else {
        panic!("actual automatic run not admitted");
    };
    let record = admitted.record().clone();
    let scope_id = record
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    let marker = x
        .owner
        .routine_discovery_inventory(&x.host)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(marker.routine_run_id(), id);
    assert_eq!(marker.execution_scope_id(), Some(scope_id));
    assert_eq!(read_run_by_id(&x.pool, id).await.unwrap(), Some(record));
    // An actual committed permission (not just the row/checkpoint) must
    // precede any physical process effect.
    let phase: String =
        sqlx::query_scalar("SELECT phase FROM routine_automatic_admissions WHERE routine_run_id=?")
            .bind(id)
            .fetch_one(&x.pool)
            .await
            .unwrap();
    assert_eq!(phase, "action_permitted");
    x.assert_automatic_coordination(event, true, id).await;
    let retained = x.lifecycle.status();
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
            x.launch_checked(id, scope_id, marker.intent_id(), true),
            &LaunchValues::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        started.discovery_marker().unwrap().intent_id(),
        marker.intent_id()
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
        fs::read_to_string(x.f.space.join(format!("{id}.exec"))).unwrap(),
        scope_id.to_string()
    );
    assert_eq!(x.lifecycle.status(), retained);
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
    let terminal = read_run_by_id(&x.pool, id).await.unwrap().unwrap();
    assert_eq!(
        terminal.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    assert!(terminal.scope_cessation_at.is_none());
    x.assert_automatic_coordination(event, false, id).await;

    let prior = x.lifecycle.status().work;
    for (repo, expected) in [
        ("repo", AutomaticAdmitResult::Consumed),
        ("another-repo", AutomaticAdmitResult::Blocked),
    ] {
        let next = x.automatic_scope(
            if repo == "repo" {
                "duplicate"
            } else {
                "blocked"
            },
            event,
        );
        let next_work = x.work(&next);
        let PreparedAutomaticAdmissionResult::Refused {
            result,
            never_started_cleared: true,
        } = x
            .automatic_admit(&next, &next_work, repo, event)
            .await
            .unwrap()
        else {
            panic!("distinct definite nonadmission must clear only its own marker/Work")
        };
        assert_eq!(result, expected);
        assert!(
            read_run_by_id(&x.pool, &next.routine_run_id)
                .await
                .unwrap()
                .is_none()
        );
        drop(next_work);
        assert_eq!(x.lifecycle.status().work, prior);
        assert_eq!(x.marker_ids(), vec![id]);
    }
    assert_eq!(read_run_by_id(&x.pool, id).await.unwrap(), Some(terminal));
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
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn automatic_admission_native_schedule_marker_claim_permit_and_scope() {
    run_prepared_local_automatic_native(false).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn automatic_admission_native_event_marker_claim_permit_and_scope() {
    run_prepared_local_automatic_native(true).await;
}

#[tokio::test]
async fn automatic_admission_native_stale_legacy_consumed_and_same_id_hold() {
    let x = AdmissionFixture::new().await;
    let stale = x.automatic_scope("stale", false);
    let stale_work = x.work(&stale);
    let PreparedAutomaticAdmissionResult::Refused {
        result: AutomaticAdmitResult::Stale,
        never_started_cleared: true,
    } = x
        .automatic_admit(&stale, &stale_work, "repo", false)
        .await
        .unwrap()
    else {
        panic!("definite stale must clear")
    };
    drop(stale_work);
    assert!(x.marker_ids().is_empty());
    assert!(!x.lifecycle.has_pending_work());
    x.seed_automatic(false).await;
    let scope = x.automatic_scope("original-auto", false);
    let work = x.work(&scope);
    let PreparedAutomaticAdmissionResult::Admitted(admitted) = x
        .automatic_admit(&scope, &work, "repo", false)
        .await
        .unwrap()
    else {
        panic!("admit original")
    };
    let record = admitted.record().clone();
    let duplicate = x.work(&scope);
    let PreparedAutomaticAdmissionResult::Refused {
        result: AutomaticAdmitResult::Consumed,
        never_started_cleared: false,
    } = x
        .automatic_admit(&scope, &duplicate, "repo", false)
        .await
        .unwrap()
    else {
        panic!("same ID cannot establish no-effect")
    };
    drop(duplicate);
    assert_eq!(x.marker_ids(), vec!["original-auto", "original-auto"]);
    assert_eq!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap(),
        Some(record)
    );
    drop(admitted);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn automatic_admission_native_pending_intent_and_sql_error_keep_marker() {
    use svode_core::git::access::RoutineClaimAttempt;
    let x = AdmissionFixture::new().await;
    x.seed_automatic(false).await;
    let pending_scope = x.automatic_scope("pending", false);
    let definition = x.automatic_definition(false);
    let admission = x.automatic_metadata(&pending_scope, false);
    let request = AutomaticAdmission::new(
        "pending-repo",
        AdmissionFixture::automatic_coordination(false),
        NewAdmittedRoutineRun {
            routine_run_id: &pending_scope.routine_run_id,
            routine_id: &pending_scope.routine_id,
            definition_fingerprint: "fp",
            definition: &definition,
            admission: &admission,
            operation_key: None,
            launch_id: Some(&pending_scope.launch_id),
            accepted_at: accepted_at(),
        },
    )
    .unwrap();
    // Model an already persisted remote candidate in the isolated DB. The
    // ordinary preparation transaction must record it; no remote is contacted.
    let attempt: RoutineClaimAttempt = serde_json::from_value(serde_json::json!({
        "repository_id": request.repository_id(),
        "routine_id": request.routine_id(),
        "payload": {
            "run_key": request.run_key(),
            "definition_hash": request.definition_fingerprint(),
            "claimed_by": "fixture",
            "claimed_at": accepted_at().timestamp(),
            "attempt_id": Uuid::new_v4(),
        },
    }))
    .unwrap();
    assert!(matches!(
        prepare_remote_automatic(&x.pool, &request, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Prepared
    ));
    let blocked = x.automatic_scope("pending-blocked", false);
    let work = x.work(&blocked);
    let PreparedAutomaticAdmissionResult::Refused {
        result: AutomaticAdmitResult::Blocked,
        never_started_cleared: false,
    } = x
        .automatic_admit(&blocked, &work, "repo", false)
        .await
        .unwrap()
    else {
        panic!("pending intent must retain")
    };
    drop(work);
    assert_eq!(x.marker_ids(), vec!["pending-blocked"]);
    assert!(x.lifecycle.has_pending_work());
    assert!(
        read_run_by_id(&x.pool, &blocked.routine_run_id)
            .await
            .unwrap()
            .is_none()
    );

    let x = AdmissionFixture::new().await;
    x.seed_automatic(false).await;
    sqlx::query("CREATE TRIGGER refuse_auto BEFORE INSERT ON routine_automatic_admissions BEGIN SELECT RAISE(ABORT, 'fixture'); END")
        .execute(&x.pool).await.unwrap();
    let scope = x.automatic_scope("sql-error", false);
    let work = x.work(&scope);
    assert!(
        x.automatic_admit(&scope, &work, "repo", false)
            .await
            .is_err()
    );
    assert!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        schedule_state(&x.pool, ".", "routine").await.unwrap(),
        Some(automatic_schedule_state(AUTO_BEFORE, AUTO_DUE))
    );
    assert_eq!(x.marker_ids(), vec!["sql-error"]);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn automatic_admission_native_changed_permission_refuses_before_effect() {
    let x = AdmissionFixture::new().await;
    x.seed_automatic(false).await;
    let scope = x.automatic_scope("changed-permit", false);
    let work = x.work(&scope);
    let PreparedAutomaticAdmissionResult::Admitted(admitted) = x
        .automatic_admit(&scope, &work, "repo", false)
        .await
        .unwrap()
    else {
        panic!("actual admission")
    };
    let scope_id = admitted
        .record()
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    let marker = x
        .owner
        .routine_discovery_inventory(&x.host)
        .unwrap()
        .pop()
        .unwrap();
    sqlx::query(
        "UPDATE routine_automatic_admissions SET run_key = 'wrong-key' WHERE routine_run_id = ?",
    )
    .bind(&scope.routine_run_id)
    .execute(&x.pool)
    .await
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
                x.launch_checked(&scope.routine_run_id, scope_id, marker.intent_id(), true),
                &LaunchValues::default()
            )
            .await
            .is_err()
    );
    assert!(!x.f.space.join("changed-permit.entered").exists());
    assert_eq!(x.marker_ids(), vec!["changed-permit"]);
    assert!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap()
            .unwrap()
            .execution_scope
            .is_none()
    );
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn automatic_admission_native_retarget_during_local_claim_wait_before_row() {
    let x = AdmissionFixture::new().await;
    x.seed_automatic(false).await;
    let scope = x.automatic_scope("retarget-auto", false);
    let work = x.work(&scope);
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let accept = x.automatic_admit(&scope, &work, "repo", false);
    let retarget = async {
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(x.f.config.join(".rt/p"))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let marker = fs::read_dir(x.f.config.join(".rt")).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("routine-discovery-v1-")
                });
                if marker && matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    if matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                        break;
                    }
                    probe.unlock().unwrap();
                } else if marker {
                    probe.unlock().unwrap();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        write_config(&x.f.project, r#"{"name":"Project","spaces":[]}"#);
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(accept, retarget);
    assert!(result.is_err());
    assert!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(x.marker_ids(), vec!["retarget-auto"]);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn automatic_admission_native_lost_action_permission_after_admitted_keeps_original_fence() {
    let x = AdmissionFixture::new().await;
    x.seed_automatic(false).await;
    // The existing local-claim transaction commits, but the existing
    // separate one-use action permission cannot positively commit.
    sqlx::query("CREATE TRIGGER refuse_action_permit BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase = 'action_permitted' BEGIN SELECT RAISE(ABORT, 'fixture'); END")
        .execute(&x.pool).await.unwrap();
    let scope = x.automatic_scope("lost-permit", false);
    let work = x.work(&scope);
    assert!(
        x.automatic_admit(&scope, &work, "repo", false)
            .await
            .is_err()
    );
    let record = read_run_by_id(&x.pool, &scope.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(record.execution_scope.is_none());
    assert!(record.terminal_status.is_none());
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id = 'lost-permit'"
        )
        .fetch_one(&x.pool)
        .await
        .unwrap(),
        "admitted"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        schedule_state(&x.pool, ".", "routine").await.unwrap(),
        Some(automatic_schedule_state(AUTO_CLAIM, AUTO_NEXT))
    );
    assert_eq!(x.marker_ids(), vec!["lost-permit"]);
    assert!(!x.f.space.join("lost-permit.entered").exists());

    // A distinct repeat can return the existing consumed result without
    // retrying permission or clearing the original potentially-live work.
    let next = x.automatic_scope("repeat-permit", false);
    let next_work = x.work(&next);
    let PreparedAutomaticAdmissionResult::Refused {
        result: AutomaticAdmitResult::Consumed,
        never_started_cleared: true,
    } = x
        .automatic_admit(&next, &next_work, "repo", false)
        .await
        .unwrap()
    else {
        panic!("no re-permit/re-dispatch")
    };
    drop(next_work);
    assert_eq!(x.marker_ids(), vec!["lost-permit"]);
    assert_eq!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap(),
        Some(record)
    );
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn discovery_continuity_native_manual_start_refuses_missing_anchor_with_exact_row_and_marker()
{
    let x = AdmissionFixture::new().await;
    let scope = x.scope("missing-anchor");
    let work = x.work(&scope);
    let PreparedManualAdmissionResult::Admitted(admitted) =
        x.admit(&scope, &work, None, "fp").await.unwrap()
    else {
        panic!("expected marked admission")
    };
    let marker = x
        .owner
        .routine_discovery_inventory(&x.host)
        .unwrap()
        .remove(0);
    let scope_id = admitted
        .record()
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    fs::remove_file(x.f.config.join("routine-discovery-integrity-v1")).unwrap();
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
                &LaunchValues::default()
            )
            .await
            .is_err()
    );
    assert!(!x.f.space.join("missing-anchor.entered").exists());
    assert!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap()
            .unwrap()
            .execution_scope
            .is_none()
    );
    drop(work);
    assert!(x.lifecycle.has_pending_work());
    let diagnostic = x.owner.routine_discovery_diagnostics(&x.host).unwrap();
    assert!(!diagnostic.continuity_verified);
    assert_eq!(
        diagnostic.observed_intent_ids,
        Some(vec![marker.intent_id()])
    );
}

#[tokio::test]
async fn discovery_continuity_native_anchor_loss_during_sql_writer_wait_never_admits() {
    let x = AdmissionFixture::new().await;
    let scope = x.scope("anchor-writer-wait");
    let work = x.work(&scope);
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let accept = x.admit(&scope, &work, None, "fp");
    let interrupt = async {
        let dir = x.f.config.join(".rt");
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("p"))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let marker = fs::read_dir(&dir).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("routine-discovery-v1-")
                });
                if marker {
                    match probe.try_lock() {
                        Err(std::fs::TryLockError::WouldBlock) => {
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
        // The marker and anchor were durably written before this owner
        // entered the actual SQLite transaction; lose only continuity.
        fs::remove_file(x.f.config.join("routine-discovery-integrity-v1")).unwrap();
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(accept, interrupt);
    assert!(result.is_err());
    assert!(
        read_run_by_id(&x.pool, &scope.routine_run_id)
            .await
            .unwrap()
            .is_none()
    );
    drop(work);
    assert!(x.lifecycle.has_pending_work());
    let diagnostic = x.owner.routine_discovery_diagnostics(&x.host).unwrap();
    assert!(!diagnostic.continuity_verified);
    assert_eq!(diagnostic.observed_intent_ids.unwrap().len(), 1);
    assert!(!x.f.config.join("routine-discovery-integrity-v1").exists());
}

// The actual remote marked path uses two independent local installations
// and real clones of a disposable bare repository. No external URL,
// credential or provider participates in these native fixtures.
use std::path::Path;
use svode_core::git::{
    access::{
        ACCESS_STORE_FILE, RepositoryAccessSnapshot, RepositoryAccessState, RoutineClaimObservation,
    },
    cli::GitCli,
};

async fn fixture_git(cli: &GitCli, path: &Path, args: &[&str]) -> String {
    let result = cli.exec(path, args).await.unwrap();
    assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
    result.stdout.trim().to_owned()
}

struct RemoteAdmissionFixture {
    _bare_root: tempfile::TempDir,
    bare: PathBuf,
    cli: GitCli,
    first: AdmissionFixture,
    second: AdmissionFixture,
    first_access: RepositoryAccessState,
    second_access: RepositoryAccessState,
    first_snapshot: RepositoryAccessSnapshot,
    second_snapshot: RepositoryAccessSnapshot,
    event: bool,
}

impl RemoteAdmissionFixture {
    async fn new(event: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("remote.git");
        fs::create_dir(&bare).unwrap();
        let cli = GitCli::detect().unwrap();
        fixture_git(&cli, &bare, &["init", "--bare"]).await;
        let first = AdmissionFixture::new_with_event_collection(event).await;
        let second = AdmissionFixture::new_with_event_collection(event).await;
        for (index, fixture) in [&first, &second].into_iter().enumerate() {
            // The accepted fixture uses a short native socket path under
            // /tmp, which may be on a different filesystem from TMPDIR.
            // Keep the clone whose .git directory is moved on that same
            // physical fixture filesystem; the bare remote stays isolated.
            let clone = fixture.f._root.path().join(format!("clone-{index}"));
            fixture_git(
                &cli,
                root.path(),
                &[
                    "clone",
                    "--no-hardlinks",
                    bare.to_str().unwrap(),
                    clone.to_str().unwrap(),
                ],
            )
            .await;
            // Use the actual clone's Git directory in the already accepted
            // isolated registered Space (same physical ProjectLease/DB).
            fs::rename(clone.join(".git"), fixture.f.space.join(".git")).unwrap();
            fixture.seed_automatic(event).await;
        }
        let first_access = RepositoryAccessState::new();
        let second_access = RepositoryAccessState::new();
        let first_snapshot = first_access
            .verify_requested(
                &cli,
                &first.f.space,
                &first.f.config.join(ACCESS_STORE_FILE),
                false,
                |_| {},
            )
            .await
            .unwrap();
        let second_snapshot = second_access
            .verify_requested(
                &cli,
                &second.f.space,
                &second.f.config.join(ACCESS_STORE_FILE),
                false,
                |_| {},
            )
            .await
            .unwrap();
        Self {
            _bare_root: root,
            bare,
            cli,
            first,
            second,
            first_access,
            second_access,
            first_snapshot,
            second_snapshot,
            event,
        }
    }

    async fn claims(&self) -> String {
        fixture_git(
            &self.cli,
            &self.bare,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/svode/routines/",
            ],
        )
        .await
    }

    fn hook(&self, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = self.bare.join("hooks/pre-receive");
        fs::write(&hook, format!("#!/bin/sh\nset -eu\nwhile read old new ref; do\n case \"$ref\" in refs/svode/routines/*)\n{body}\n;; esac\ndone\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    }

    async fn admit<'a>(
        &'a self,
        first: bool,
        scope: &RoutineBootScope,
        work: &WorkLease,
    ) -> Result<PreparedRemoteAdmissionResult<'a>, PreparedRoutineAdmissionError> {
        let (fixture, access, snapshot) = if first {
            (&self.first, &self.first_access, &self.first_snapshot)
        } else {
            (&self.second, &self.second_access, &self.second_snapshot)
        };
        fixture
            .remote_admit(scope, work, access, &self.cli, snapshot, self.event)
            .await
    }
}

impl AdmissionFixture {
    async fn remote_admit<'a>(
        &self,
        scope: &RoutineBootScope,
        work: &WorkLease,
        access: &'a RepositoryAccessState,
        cli: &'a GitCli,
        snapshot: &RepositoryAccessSnapshot,
        event: bool,
    ) -> Result<PreparedRemoteAdmissionResult<'a>, PreparedRoutineAdmissionError> {
        let definition = self.automatic_definition(event);
        let admission = self.automatic_metadata(scope, event);
        self.prepared(scope.clone())
            .admit_remote_automatic(
                &self.host,
                &self.owner,
                &self.lease,
                &self.runtime,
                &self.lifecycle,
                work,
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    routine_id: &scope.routine_id,
                    definition_fingerprint: "fp",
                    definition: &definition,
                    admission: &admission,
                    operation_key: None,
                    launch_id: Some(&scope.launch_id),
                    accepted_at: accepted_at(),
                },
                access,
                cli,
                snapshot,
                Self::automatic_coordination(event),
            )
            .await
    }

    fn launch_remote_checked(&self, id: &str, scope_id: Uuid, marker: Uuid) -> AcpLaunch {
        let mut launch = self.launch(id, scope_id, marker);
        launch.env.get_mut("CHECK_SQL").unwrap().push_str(" AND EXISTS(SELECT 1 FROM routine_automatic_admissions a JOIN routine_remote_claims c USING(run_key) WHERE a.routine_run_id=r.routine_run_id AND a.phase='action_permitted' AND a.attempt_json IS NOT NULL AND a.intent_json IS NULL AND c.routine_id=r.routine_id AND (a.event_queue_key IS NULL OR EXISTS(SELECT 1 FROM routine_event_queue q WHERE q.queue_key=a.event_queue_key AND q.state='active' AND json_extract(q.payload_json,'$.executionRunId')=r.routine_run_id)))");
        launch
    }

    async fn remote_phase(&self) -> String {
        sqlx::query_scalar("SELECT phase FROM routine_automatic_admissions")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn assert_remote_admitted(&self, run_id: &str, event: bool) {
        assert_eq!(self.remote_phase().await, "action_permitted");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_remote_claims")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            0
        );
        assert!(read_run_by_id(&self.pool, run_id).await.unwrap().is_some());
        self.assert_automatic_coordination(event, true, run_id)
            .await;
        assert_eq!(self.marker_ids(), vec![run_id]);
    }

    async fn assert_remote_unresolved(&self, id: &str, event: bool, phase: &str) {
        assert_eq!(self.remote_phase().await, phase);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_remote_claims")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            0
        );
        assert!(read_run_by_id(&self.pool, id).await.unwrap().is_none());
        if event {
            assert_eq!(
                sqlx::query_scalar::<_, String>(
                    "SELECT state FROM routine_event_queue WHERE queue_key='queue'"
                )
                .fetch_one(&self.pool)
                .await
                .unwrap(),
                "pending"
            );
        } else {
            assert_eq!(
                schedule_state(&self.pool, ".", "routine").await.unwrap(),
                Some(automatic_schedule_state(AUTO_BEFORE, AUTO_DUE))
            );
        }
        assert!(self.lifecycle.has_pending_work());
        assert_eq!(self.marker_ids(), vec![id]);
    }
}

async fn run_remote_actual_scope(event: bool) {
    let remote = RemoteAdmissionFixture::new(event).await;
    let x = &remote.first;
    let id = if event {
        "remote-event"
    } else {
        "remote-schedule"
    };
    let scope = x.automatic_scope(id, event);
    let work = x.work(&scope);
    let original = x.lifecycle.status();
    // The local bare receiving hook verifies the *actual committed intent*
    // and marker before accepting any real service-ref push.
    let trace = remote.bare.join("claim-trace");
    remote.hook(&format!(r#"
        test -f '{config}/routine-discovery-integrity-v1'
        set -- '{config}/.rt'/routine-discovery-v1-*
        test "$#" -eq 1
        test -f "$1"
        if [ -x /usr/bin/sqlite3 ]; then
            intent=$(/usr/bin/sqlite3 -readonly '{db}' "SELECT count(*) FROM routine_automatic_admissions WHERE phase='intent' AND intent_json IS NOT NULL AND attempt_json IS NOT NULL AND routine_run_id IS NULL")
            runs=$(/usr/bin/sqlite3 -readonly '{db}' 'SELECT count(*) FROM routine_runs')
        else
            intent=$(/usr/bin/python3 -c 'import sqlite3,sys; c=sqlite3.connect("file:"+sys.argv[1]+"?mode=ro",uri=True);print(c.execute("SELECT count(*) FROM routine_automatic_admissions WHERE phase=? AND intent_json IS NOT NULL AND attempt_json IS NOT NULL AND routine_run_id IS NULL",("intent",)).fetchone()[0])' '{db}')
            runs=$(/usr/bin/python3 -c 'import sqlite3,sys; c=sqlite3.connect("file:"+sys.argv[1]+"?mode=ro",uri=True);print(c.execute("SELECT count(*) FROM routine_runs").fetchone()[0])' '{db}')
        fi
        test "$intent" = 1
        test "$runs" = 0
        printf submitted > '{trace}'
    "#, config=x.f.config.display(), db=storage::database_path(&x.f.space).display(), trace=trace.display()));
    let PreparedRemoteAdmissionResult::Admitted(admitted) =
        remote.admit(true, &scope, &work).await.unwrap()
    else {
        panic!("actual remote winner required")
    };
    assert_eq!(fs::read_to_string(trace).unwrap(), "submitted");
    assert!(!remote.claims().await.is_empty());
    x.assert_remote_admitted(id, event).await;
    assert_eq!(x.lifecycle.status().work, original.work);
    assert_ne!(x.lifecycle.status().confirmation, original.confirmation);
    let marker = x
        .owner
        .routine_discovery_inventory(&x.host)
        .unwrap()
        .remove(0);
    let scope_id = admitted
        .record()
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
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
            x.launch_remote_checked(id, scope_id, marker.intent_id()),
            &LaunchValues::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(x.f.space.join(format!("{id}.exec"))).unwrap(),
        scope_id.to_string()
    );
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
    let record = read_run_by_id(&x.pool, id).await.unwrap().unwrap();
    assert_eq!(record.terminal_status, Some(RoutineRunTerminalStatus::Done));
    assert!(record.scope_cessation_at.is_none());
    assert_eq!(x.marker_ids(), vec![id]);
    assert!(
        !x.lifecycle
            .stop_for_update(Some(&x.lifecycle.status().confirmation))
    );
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
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn remote_admission_native_schedule_winner_marker_intent_permit_and_scope() {
    run_remote_actual_scope(false).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn remote_admission_native_event_winner_marker_intent_permit_and_scope() {
    run_remote_actual_scope(true).await;
}

#[tokio::test]
async fn remote_admission_native_competing_real_clones_exact_winner_loss_and_no_replay() {
    let remote = RemoteAdmissionFixture::new(true).await;
    let a = &remote.first;
    let b = &remote.second;
    let sa = a.automatic_scope("first", true);
    let sb = b.automatic_scope("second", true);
    let wa = a.work(&sa);
    let wb = b.work(&sb);
    let (first, second) = tokio::join!(remote.admit(true, &sa, &wa), remote.admit(false, &sb, &wb));
    let (winner, winner_first, win_id, loser, loser_first, lose_id) =
        match (first.unwrap(), second.unwrap()) {
            (
                PreparedRemoteAdmissionResult::Admitted(admitted),
                PreparedRemoteAdmissionResult::Refused {
                    result: PreparedRemoteRefusal::ResolvedLoss,
                    never_started_cleared: true,
                },
            ) => {
                drop(admitted);
                (a, true, "first", b, false, "second")
            }
            (
                PreparedRemoteAdmissionResult::Refused {
                    result: PreparedRemoteRefusal::ResolvedLoss,
                    never_started_cleared: true,
                },
                PreparedRemoteAdmissionResult::Admitted(admitted),
            ) => {
                drop(admitted);
                (b, false, "second", a, true, "first")
            }
            _ => panic!("exactly one actual winner and one actual conclusive loss"),
        };
    winner.assert_remote_admitted(win_id, true).await;
    assert_eq!(loser.remote_phase().await, "lost");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
            .fetch_one(&loser.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(sqlx::query_as::<_,(String,Option<String>)>("SELECT state,json_extract(payload_json,'$.executionRunId') FROM routine_event_queue WHERE queue_key='queue'").fetch_one(&loser.pool).await.unwrap(),("completed".into(),None));
    assert!(loser.marker_ids().is_empty());
    assert!(!loser.lifecycle.has_pending_work());
    let refs = remote.claims().await;
    assert_eq!(refs.lines().count(), 1);
    let next = winner.automatic_scope("winner-duplicate", true);
    let work = winner.work(&next);
    assert!(matches!(
        remote.admit(winner_first, &next, &work).await.unwrap(),
        PreparedRemoteAdmissionResult::Refused {
            result: PreparedRemoteRefusal::Prepare(PrepareRemoteResult::Consumed),
            never_started_cleared: true
        }
    ));
    assert_eq!(winner.marker_ids(), vec![win_id]);
    let next = loser.automatic_scope("loss-retry", true);
    let work = loser.work(&next);
    // A historical lost journal lacks exact prior run identity; it is not
    // the direct committed losing proof from this new distinct candidate.
    assert!(matches!(
        remote.admit(loser_first, &next, &work).await.unwrap(),
        PreparedRemoteAdmissionResult::Refused {
            result: PreparedRemoteRefusal::Prepare(PrepareRemoteResult::Consumed),
            never_started_cleared: false
        }
    ));
    assert_eq!(loser.marker_ids(), vec!["loss-retry"]);
    assert_eq!(remote.claims().await, refs);
    assert!(
        read_run_by_id(&loser.pool, lose_id)
            .await
            .unwrap()
            .is_none()
    );
    drop(wa);
    drop(wb);
    drop(work);
    assert!(winner.lifecycle.has_pending_work());
    assert!(loser.lifecycle.has_pending_work());
}

#[tokio::test]
async fn remote_admission_native_prepared_permit_sql_unknown_and_pending_never_submit() {
    let remote = RemoteAdmissionFixture::new(false).await;
    let x = &remote.first;
    sqlx::query("CREATE TRIGGER refuse_cas BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase='intent' BEGIN SELECT RAISE(ABORT,'fixture lost permit'); END").execute(&x.pool).await.unwrap();
    let s = x.automatic_scope("permit-lost", false);
    let w = x.work(&s);
    assert!(remote.admit(true, &s, &w).await.is_err());
    x.assert_remote_unresolved("permit-lost", false, "prepared")
        .await;
    assert!(remote.claims().await.is_empty());
    sqlx::query("DROP TRIGGER refuse_cas")
        .execute(&x.pool)
        .await
        .unwrap();
    let next = x.automatic_scope("later", false);
    let work = x.work(&next);
    assert!(matches!(
        remote.admit(true, &next, &work).await.unwrap(),
        PreparedRemoteAdmissionResult::Refused {
            result: PreparedRemoteRefusal::Prepare(PrepareRemoteResult::Pending),
            never_started_cleared: false
        }
    ));
    assert_eq!(x.remote_phase().await, "prepared");
    assert!(remote.claims().await.is_empty());
    drop(w);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn remote_admission_native_post_remote_winner_sql_loss_retains_intent_no_replay() {
    let remote = RemoteAdmissionFixture::new(false).await;
    let x = &remote.first;
    sqlx::query("CREATE TRIGGER refuse_resolution BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase='admitted' BEGIN SELECT RAISE(ABORT,'fixture lost resolution'); END").execute(&x.pool).await.unwrap();
    let s = x.automatic_scope("remote-committed", false);
    let w = x.work(&s);
    assert!(remote.admit(true, &s, &w).await.is_err());
    x.assert_remote_unresolved("remote-committed", false, "intent")
        .await;
    let refs = remote.claims().await;
    assert_eq!(refs.lines().count(), 1);
    let pending = svode_core::routines::automatic_admission::pending_remote_claims(&x.pool)
        .await
        .unwrap()
        .remove(0);
    assert!(pending.may_have_submitted);
    let observed = remote
        .first_access
        .observe_routine_claim(&remote.cli, &x.f.space, &pending.candidate)
        .await
        .unwrap();
    assert!(matches!(observed,RoutineClaimObservation::Proven(proof) if proof.won()));
    sqlx::query("DROP TRIGGER refuse_resolution")
        .execute(&x.pool)
        .await
        .unwrap();
    let next = x.automatic_scope("no-replay", false);
    let work = x.work(&next);
    assert!(matches!(
        remote.admit(true, &next, &work).await.unwrap(),
        PreparedRemoteAdmissionResult::Refused {
            result: PreparedRemoteRefusal::Prepare(PrepareRemoteResult::Pending),
            never_started_cleared: false
        }
    ));
    assert_eq!(remote.claims().await, refs);
    assert_eq!(x.remote_phase().await, "intent");
    drop(w);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn remote_admission_native_remote_rejection_unknown_and_retarget_retains_without_skip() {
    let remote = RemoteAdmissionFixture::new(true).await;
    let x = &remote.first;
    remote.hook("exit 1");
    let s = x.automatic_scope("rejected", true);
    let w = x.work(&s);
    let result = remote.admit(true, &s, &w).await;
    assert!(
        result.is_err()
            || matches!(
                result.unwrap(),
                PreparedRemoteAdmissionResult::Refused {
                    result: PreparedRemoteRefusal::Unresolved(_),
                    never_started_cleared: false
                }
            )
    );
    x.assert_remote_unresolved("rejected", true, "intent").await;
    assert!(remote.claims().await.is_empty());
    let remote = RemoteAdmissionFixture::new(false).await;
    let x = &remote.first;
    let other = remote._bare_root.path().join("other.git");
    fs::create_dir(&other).unwrap();
    fixture_git(&remote.cli, &other, &["init", "--bare"]).await;
    // A real service-ref receiving hook changes only the isolated local
    // clone's configured origin while the original CAS is awaited.
    remote.hook(&format!(
        "git --git-dir='{}' config remote.origin.url '{}'",
        x.f.space.join(".git").display(),
        other.display()
    ));
    let s = x.automatic_scope("retarget", false);
    let w = x.work(&s);
    assert!(remote.admit(true, &s, &w).await.is_err());
    x.assert_remote_unresolved("retarget", false, "intent")
        .await;
    assert!(!remote.claims().await.is_empty());
    assert!(
        fixture_git(
            &remote.cli,
            &other,
            &["for-each-ref", "refs/svode/routines/"]
        )
        .await
        .is_empty()
    );
    drop(w);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn remote_admission_native_wrong_snapshot_stale_and_action_permit_failure() {
    let remote = RemoteAdmissionFixture::new(false).await;
    let x = &remote.first;
    let s = x.automatic_scope("foreign-access", false);
    let w = x.work(&s);
    assert!(
        x.remote_admit(
            &s,
            &w,
            &remote.first_access,
            &remote.cli,
            &remote.second_snapshot,
            false
        )
        .await
        .is_err()
    );
    assert!(x.marker_ids().is_empty());
    drop(w);
    sqlx::query("DELETE FROM routine_schedule_state")
        .execute(&x.pool)
        .await
        .unwrap();
    let s = x.automatic_scope("stale", false);
    let w = x.work(&s);
    assert!(matches!(
        remote.admit(true, &s, &w).await.unwrap(),
        PreparedRemoteAdmissionResult::Refused {
            result: PreparedRemoteRefusal::Prepare(PrepareRemoteResult::Stale),
            never_started_cleared: true
        }
    ));
    assert!(x.marker_ids().is_empty());
    assert!(!x.lifecycle.has_pending_work());
    assert!(remote.claims().await.is_empty());
    drop(w);
    x.seed_automatic(false).await;
    sqlx::query("CREATE TRIGGER refuse_action BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase='action_permitted' BEGIN SELECT RAISE(ABORT,'fixture lost action permit'); END").execute(&x.pool).await.unwrap();
    let s = x.automatic_scope("action-fail", false);
    let w = x.work(&s);
    assert!(remote.admit(true, &s, &w).await.is_err());
    assert_eq!(x.remote_phase().await, "admitted");
    assert!(
        read_run_by_id(&x.pool, "action-fail")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(x.marker_ids(), vec!["action-fail"]);
    let refs = remote.claims().await;
    assert!(!refs.is_empty());
    let next = x.automatic_scope("duplicate", false);
    let work = x.work(&next);
    assert!(matches!(
        remote.admit(true, &next, &work).await.unwrap(),
        PreparedRemoteAdmissionResult::Refused {
            result: PreparedRemoteRefusal::Prepare(PrepareRemoteResult::Consumed),
            never_started_cleared: true
        }
    ));
    assert_eq!(x.marker_ids(), vec!["action-fail"]);
    assert_eq!(remote.claims().await, refs);
    drop(w);
    drop(work);
    assert!(x.lifecycle.has_pending_work());
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn remote_admission_native_changed_durable_winner_refuses_scoped_effect() {
    let remote = RemoteAdmissionFixture::new(false).await;
    let x = &remote.first;
    let s = x.automatic_scope("tampered-winner", false);
    let w = x.work(&s);
    let PreparedRemoteAdmissionResult::Admitted(admitted) =
        remote.admit(true, &s, &w).await.unwrap()
    else {
        panic!("winner")
    };
    let marker = x
        .owner
        .routine_discovery_inventory(&x.host)
        .unwrap()
        .remove(0);
    let scope_id = admitted
        .record()
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    sqlx::query("UPDATE routine_remote_claims SET claimed_by='other'")
        .execute(&x.pool)
        .await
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
                &w,
                &agents,
                x.launch_remote_checked("tampered-winner", scope_id, marker.intent_id()),
                &LaunchValues::default()
            )
            .await
            .is_err()
    );
    assert!(!x.f.space.join("tampered-winner.entered").exists());
    assert_eq!(x.marker_ids(), vec!["tampered-winner"]);
    drop(w);
    assert!(x.lifecycle.has_pending_work());
}

// This fixture deliberately begins *after* a positive durable row release,
// not after a synthetic OS cessation. It uses real marked admission,
// same verified native namespace/cache and actual retained Work. No
// provider is launched and no ConfirmedExecutionCessation is constructed.
struct ReleasedMarkedScopeFixture {
    x: AdmissionFixture,
    scope: RoutineBootScope,
    admitted: Box<AdmittedPreparedRoutineExecution<'static>>,
    row: RoutineRunRecord,
    scope_id: Uuid,
    claim: ProjectLeaseWitness,
}

async fn seed_released_marked_fixture(
    x: &AdmissionFixture,
    scope: &RoutineBootScope,
    released: bool,
) -> (
    Box<AdmittedPreparedRoutineExecution<'static>>,
    RoutineRunRecord,
    Uuid,
) {
    let work = x.work(scope);
    let PreparedManualAdmissionResult::Admitted(admitted) =
        x.admit(scope, &work, None, "fixture").await.unwrap()
    else {
        panic!("fixture admission")
    };
    let time =
        (accepted_at() + chrono::Duration::seconds(2)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let row = admitted
        .seed_post_verified_terminal_for_test(&x.pool, &time, released)
        .await;
    let scope_id = row.admission.as_ref().unwrap().execution_scope_id.unwrap();
    drop(work);
    (admitted, row, scope_id)
}

impl ReleasedMarkedScopeFixture {
    async fn new(released: bool) -> Self {
        let x = AdmissionFixture::new().await;
        let scope = x.scope("released-marked");
        let (admitted, row, scope_id) = seed_released_marked_fixture(&x, &scope, released).await;
        let claim = x.lease.observe_generation();
        Self {
            x,
            scope,
            admitted,
            row,
            scope_id,
            claim,
        }
    }

    fn marker(&self) -> &crate::local::RoutineDiscoveryMarker {
        self.admitted.marker_work_for_test().0
    }

    fn marker_path(&self) -> PathBuf {
        self.x.f.config.join(".rt").join(format!(
            "routine-discovery-v1-{}",
            self.marker().intent_id()
        ))
    }

    fn anchor_path(&self) -> PathBuf {
        self.x.f.config.join("routine-discovery-integrity-v1")
    }

    fn current(&self) -> bool {
        let (_, protection) = self.admitted.marker_work_for_test();
        protection.matches(&self.x.lease, &self.scope, self.scope_id)
            && recheck_prepared_source(
                &self.x.host,
                &self.x.owner,
                &self.x.lease,
                &self.x.runtime,
                &self.scope,
                self.row
                    .admission
                    .as_ref()
                    .unwrap()
                    .boot_witness
                    .as_ref()
                    .unwrap(),
                &self.claim,
                || observe_local_boot_session(&self.x.host),
            )
            .is_ok()
    }

    async fn finish(
        &self,
        marker: &crate::local::RoutineDiscoveryMarker,
        row: &RoutineRunRecord,
        after_clear: impl FnOnce() -> Result<(), crate::local::RoutineDiscoveryError> + Send,
    ) -> Result<RoutineRunChangeResult, crate::local::RoutineDiscoveryError> {
        let (_, protection) = self.admitted.marker_work_for_test();
        self.x
            .owner
            .clear_live_released_scope_for_test(
                &self.x.host,
                &self.x.lease,
                &self.x.runtime,
                marker,
                row,
                || self.current(),
                || {
                    // Same private verified Work consumption used by the
                    // actual production native proof branch.
                    after_clear()?;
                    if !self.current() {
                        return Err(crate::local::RoutineDiscoveryError::Unverified);
                    }
                    release_verified_scope_work(protection, &self.scope, self.scope_id)
                        .map_err(crate::local::RoutineDiscoveryError::from)
                },
            )
            .await
    }

    async fn assert_retained(&self) {
        assert!(self.current());
        let retained = self.x.lifecycle.status().work;
        assert_eq!(retained.len(), 1);
        assert_retained_stop_refusal(&self.x.lifecycle, &self.x.host, &self.x.f, &retained).await;
    }

    async fn read_row(&self) -> RoutineRunRecord {
        read_run_by_id(&self.x.pool, &self.scope.routine_run_id)
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn live_marked_scope_post_verified_clearance_releases_only_original_work_after_anchor_readback()
 {
    let f = ReleasedMarkedScopeFixture::new(true).await;
    let path = f.marker_path();
    let mut other_scope = f.x.scope("other-protected");
    other_scope.routine_id = "other-routine".into();
    let work = f.x.work(&other_scope);
    let PreparedManualAdmissionResult::Admitted(other) =
        f.x.admit(&other_scope, &work, None, "other").await.unwrap()
    else {
        panic!("independent protection")
    };
    let (other_marker, other_protection) = other.marker_work_for_test();
    let other_scope_id = other
        .record()
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    let other_path =
        f.x.f
            .config
            .join(".rt")
            .join(format!("routine-discovery-v1-{}", other_marker.intent_id()));
    let other_bytes = fs::read(&other_path).unwrap();
    let anchor = fs::read(f.anchor_path()).unwrap();
    let retained = f.x.lifecycle.status().work;
    assert_eq!(retained.len(), 2);

    // Even a perfectly matching retained sibling marker cannot substitute
    // for the original row/Work. No callback is authorized.
    assert!(
        f.finish(other_marker, &f.row, || panic!("foreign marker clearance"))
            .await
            .is_err()
    );
    assert_eq!(f.x.lifecycle.status().work, retained);
    assert!(path.is_file() && other_path.is_file());
    assert_eq!(
        f.finish(f.marker(), &f.row, || {
            assert!(!path.exists(), "Work released before marker unlink");
            assert_ne!(fs::read(f.anchor_path()).unwrap(), anchor);
            assert_eq!(f.x.lifecycle.status().work, retained);
            Ok(())
        })
        .await
        .unwrap(),
        RoutineRunChangeResult::Settled
    );
    assert!(!f.current());
    assert!(other_protection.matches(&f.x.lease, &other_scope, other_scope_id));
    assert_eq!(f.x.lifecycle.status().work.len(), 1);
    assert_eq!(fs::read(&other_path).unwrap(), other_bytes);
    assert_eq!(f.x.marker_ids(), vec!["other-protected"]);
    assert_eq!(f.read_row().await, f.row);
    assert!(
        f.finish(f.marker(), &f.row, || panic!("absent marker replay"))
            .await
            .is_err()
    );
    drop((other, work));
    assert!(f.x.lifecycle.has_pending_work());
}

#[tokio::test]
async fn live_marked_scope_post_verified_sql_mismatch_and_dropped_wait_keep_exact_marker_for_retry()
{
    let f = ReleasedMarkedScopeFixture::new(true).await;
    let path = f.marker_path();
    let marker = fs::read(&path).unwrap();
    let anchor = fs::read(f.anchor_path()).unwrap();
    // Exact snapshot, not merely a matching terminal identity/scope ID.
    sqlx::query(
        "UPDATE routine_runs SET terminal_reason='different history' WHERE routine_run_id=?",
    )
    .bind(&f.scope.routine_run_id)
    .execute(&f.x.pool)
    .await
    .unwrap();
    let changed = f.read_row().await;
    assert!(
        f.finish(f.marker(), &f.row, || panic!("mismatched released row"))
            .await
            .is_err()
    );
    assert_eq!(f.read_row().await, changed);
    assert_eq!(fs::read(&path).unwrap(), marker);
    assert_eq!(fs::read(f.anchor_path()).unwrap(), anchor);
    f.assert_retained().await;
    sqlx::query("UPDATE routine_runs SET terminal_reason=? WHERE routine_run_id=?")
        .bind(&f.row.terminal_reason)
        .bind(&f.scope.routine_run_id)
        .execute(&f.x.pool)
        .await
        .unwrap();

    // A dropped handoff waiting for the actual cache key lock never
    // consumes the marker or Work even though the row was durable.
    let source = resolve_physical_source(&f.x.host, &f.x.owner, &f.x.lease, &f.scope)
        .unwrap()
        .0;
    let held =
        f.x.runtime
            .routines()
            .hold_verified_discovery_store(&source.index_key, &source.space_path)
            .await
            .unwrap();
    let mut pending = Box::pin(f.finish(f.marker(), &f.row, || panic!("dropped clearance")));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), &mut pending)
            .await
            .is_err()
    );
    drop(pending);
    drop(held);
    assert_eq!(f.read_row().await, f.row);
    assert_eq!(fs::read(&path).unwrap(), marker);
    assert_eq!(fs::read(f.anchor_path()).unwrap(), anchor);
    f.assert_retained().await;

    assert_eq!(
        f.finish(f.marker(), &f.row, || Ok(())).await.unwrap(),
        RoutineRunChangeResult::Settled
    );
    assert!(!path.exists());
    assert!(f.x.marker_ids().is_empty());
    assert_eq!(f.read_row().await, f.row);
    assert!(f.x.lifecycle.status().work.is_empty());
    assert!(!f.x.lifecycle.has_pending_work());
    assert!(f.x.lifecycle.stop_if_idle());
}

#[tokio::test]
async fn live_marked_scope_post_verified_unknown_row_marker_anchor_or_source_never_releases_work() {
    for mode in ["unreleased", "missing-marker", "anchor", "source", "store"] {
        let f = ReleasedMarkedScopeFixture::new(mode != "unreleased").await;
        let path = f.marker_path();
        let marker = fs::read(&path).unwrap();
        let anchor_path = f.anchor_path();
        let anchor = fs::read(&anchor_path).unwrap();
        match mode {
            "missing-marker" => fs::remove_file(&path).unwrap(),
            "anchor" => fs::remove_file(&anchor_path).unwrap(),
            "source" => fs::write(
                f.x.f.project.join(".svode/config.json"),
                r#"{"name":"Project"}"#,
            )
            .unwrap(),
            "store" => {
                let db = storage::database_path(&f.x.f.space);
                let old = db.with_extension("parked");
                fs::rename(&db, &old).unwrap();
                fs::copy(&old, &db).unwrap();
            }
            _ => (),
        }
        assert!(
            f.finish(f.marker(), &f.row, || panic!("unverified clearance"))
                .await
                .is_err(),
            "{mode}"
        );
        let retained = f.x.lifecycle.status().work;
        assert_eq!(retained.len(), 1);
        assert_retained_stop_refusal(&f.x.lifecycle, &f.x.host, &f.x.f, &retained).await;
        if mode != "store" {
            assert_eq!(f.read_row().await, f.row, "{mode}");
        }
        if mode == "missing-marker" {
            assert!(!path.exists());
        } else {
            assert_eq!(fs::read(&path).unwrap(), marker, "{mode}");
        }
        if mode == "anchor" {
            assert!(!anchor_path.exists());
        } else {
            assert_eq!(fs::read(&anchor_path).unwrap(), anchor, "{mode}");
        }
    }
}

#[tokio::test]
async fn live_marked_scope_post_verified_failed_final_handoff_cannot_reconstruct_clearance_from_absence()
 {
    let f = ReleasedMarkedScopeFixture::new(true).await;
    let path = f.marker_path();
    let anchor = fs::read(f.anchor_path()).unwrap();
    assert!(
        f.finish(f.marker(), &f.row, || {
            // The actual marker effect completed but the final Work handoff
            // is lost/refused. Its absence alone can never mint another proof.
            assert!(!path.exists());
            assert_ne!(fs::read(f.anchor_path()).unwrap(), anchor);
            // Exercise an actual rejected opaque Work release, not
            // merely a caller-supplied success/failure boolean.
            release_verified_scope_work(
                f.admitted.marker_work_for_test().1,
                &f.scope,
                Uuid::new_v4(),
            )
            .map_err(crate::local::RoutineDiscoveryError::from)
        })
        .await
        .is_err()
    );
    assert!(!path.exists());
    assert!(f.x.marker_ids().is_empty());
    f.assert_retained().await;
    assert!(
        f.finish(f.marker(), &f.row, || panic!("absent marker cannot retry"))
            .await
            .is_err()
    );
    assert_eq!(f.read_row().await, f.row);
    f.assert_retained().await;
}

#[tokio::test]
async fn clearance_pending_native_manual_exact_marker_and_work_only_refusal() {
    for work_only in [false, true] {
        let f = ReleasedMarkedScopeFixture::new(true).await;
        if work_only {
            // The actual post-verified owner clears the marker, but the
            // interrupted final handoff must retain the original Work.
            assert!(
                f.finish(f.marker(), &f.row, || {
                    Err(crate::local::RoutineDiscoveryError::Unverified)
                })
                .await
                .is_err()
            );
            assert!(!f.marker_path().exists());
        }
        let before = f.x.marker_ids();
        let own = f.x.scope("next-manual");
        let work = f.x.work(&own);
        let PreparedManualAdmissionResult::ClearancePending {
            record,
            never_started_cleared: true,
        } =
            f.x.admit(&own, &work, None, "new-definition")
                .await
                .unwrap()
        else {
            panic!("exact old released-but-protected row must refuse new admission");
        };
        assert_eq!(*record, f.row);
        assert_eq!(f.x.marker_ids(), before);
        assert_eq!(f.read_row().await, f.row);
        assert!(
            read_run_by_id(&f.x.pool, &own.routine_run_id)
                .await
                .unwrap()
                .is_none()
        );
        drop(work);
        f.assert_retained().await;

        let mut unrelated = f.x.scope("unrelated");
        unrelated.routine_id = "other".into();
        let work = f.x.work(&unrelated);
        assert!(matches!(
            f.x.admit(&unrelated, &work, None, "fp").await.unwrap(),
            PreparedManualAdmissionResult::Admitted(_)
        ));
        drop(work);
        if !work_only {
            assert_eq!(
                f.finish(f.marker(), &f.row, || Ok(())).await.unwrap(),
                RoutineRunChangeResult::Settled
            );
            let work = f.x.work(&own);
            assert!(matches!(
                f.x.admit(&own, &work, None, "fp").await.unwrap(),
                PreparedManualAdmissionResult::Admitted(_)
            ));
        }
    }
}

#[tokio::test]
async fn clearance_pending_native_local_automatic_never_claims_or_advances() {
    let f = ReleasedMarkedScopeFixture::new(true).await;
    f.x.seed_automatic(false).await;
    let scope = f.x.automatic_scope("next-local", false);
    let work = f.x.work(&scope);
    let PreparedAutomaticAdmissionResult::ClearancePending {
        record,
        never_started_cleared: true,
    } =
        f.x.automatic_admit(&scope, &work, "repo", false)
            .await
            .unwrap()
    else {
        panic!("local clearance-pending refusal");
    };
    assert_eq!(*record, f.row);
    assert_eq!(f.x.marker_ids(), vec!["released-marked"]);
    assert_eq!(
        schedule_state(&f.x.pool, ".", "routine").await.unwrap(),
        Some(automatic_schedule_state(AUTO_BEFORE, AUTO_DUE))
    );
    for table in ["routine_automatic_leases", "routine_automatic_admissions"] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(&f.x.pool)
                .await
                .unwrap(),
            0
        );
    }
    assert!(
        read_run_by_id(&f.x.pool, "next-local")
            .await
            .unwrap()
            .is_none()
    );
    drop(work);
    f.assert_retained().await;
}

#[tokio::test]
async fn clearance_pending_native_remote_never_prepares_or_submits() {
    let remote = RemoteAdmissionFixture::new(false).await;
    let x = &remote.first;
    let old = x.scope("released-remote");
    let (admitted, row, _) = seed_released_marked_fixture(x, &old, true).await;
    let scope = x.automatic_scope("next-remote", false);
    let work = x.work(&scope);
    let PreparedRemoteAdmissionResult::Refused {
        result: PreparedRemoteRefusal::ClearancePending(record),
        never_started_cleared: true,
    } = remote.admit(true, &scope, &work).await.unwrap()
    else {
        panic!("remote clearance-pending refusal");
    };
    assert_eq!(*record, row);
    assert!(remote.claims().await.is_empty());
    assert_eq!(x.marker_ids(), vec!["released-remote"]);
    assert!(
        read_run_by_id(&x.pool, "next-remote")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_admissions")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        schedule_state(&x.pool, ".", "routine").await.unwrap(),
        Some(automatic_schedule_state(AUTO_BEFORE, AUTO_DUE))
    );
    drop((work, admitted));
    assert_eq!(x.lifecycle.status().work.len(), 1);
}

fn bind_contender(x: &AdmissionFixture, scope: &RoutineBootScope) -> RoutineRunAdmission {
    let mut admission = x.admission(scope);
    x.prepared(scope.clone())
        .bind_initial_admission(&mut admission)
        .unwrap();
    admission
}

fn contender_run<'a>(
    x: &'a AdmissionFixture,
    scope: &'a RoutineBootScope,
    admission: &'a RoutineRunAdmission,
) -> NewAdmittedRoutineRun<'a> {
    NewAdmittedRoutineRun {
        routine_run_id: &scope.routine_run_id,
        routine_id: &scope.routine_id,
        definition_fingerprint: "fp",
        definition: &x.definition,
        admission,
        operation_key: None,
        launch_id: Some(&scope.launch_id),
        accepted_at: accepted_at(),
    }
}

#[tokio::test]
async fn clearance_pending_native_pre_marker_and_pre_row_are_not_a_blanket_latch() {
    use crate::local::RoutineDiscoveryIntent;
    for persist in [false, true] {
        let x = AdmissionFixture::new().await;
        let old = x.scope("other-contender");
        let work = x.work(&old);
        let intent = RoutineDiscoveryIntent::generate();
        let admission = bind_contender(&x, &old);
        let witness = x
            .host
            .observe_accepted_agent_work(&x.lifecycle, &x.owner, &work, &x.lease)
            .unwrap();
        let (source, _) = resolve_physical_source(&x.host, &x.owner, &x.lease, &old).unwrap();
        let protection = x
            .lifecycle
            .protect_marked_routine_work(
                &work,
                witness.project(),
                witness.work(),
                &x.lease,
                &source.project_path,
                &old,
                admission.execution_scope_id.unwrap(),
                intent.id(),
            )
            .unwrap();
        let database = x
            .runtime
            .routines()
            .observe_verified_incarnation(&source.index_key, &source.space_path)
            .await
            .unwrap();
        if persist {
            x.owner
                .prepare_routine_discovery_at_incarnation(
                    &x.host,
                    &x.lease,
                    &x.runtime,
                    &intent,
                    &contender_run(&x, &old, &admission),
                    database,
                    &protection,
                )
                .await
                .unwrap();
        }
        let next = x.scope("next");
        let next_work = x.work(&next);
        assert!(matches!(
            x.admit(&next, &next_work, None, "fp").await.unwrap(),
            PreparedManualAdmissionResult::Admitted(_)
        ));
        assert!(
            read_run_by_id(&x.pool, "other-contender")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(x.marker_ids().len(), if persist { 2 } else { 1 });
        assert_eq!(x.lifecycle.status().work.len(), 2);
    }
}

#[tokio::test]
async fn clearance_pending_native_interrupted_marker_attempt_without_own_row_is_unknown() {
    use crate::local::RoutineDiscoveryIntent;
    let x = AdmissionFixture::new().await;
    let intent = RoutineDiscoveryIntent::generate();
    // Force the actual marker writer's exact binding refusal: a legitimate
    // unrelated pre-row marker already owns this fixture intent ID.
    let mut unrelated = x.scope("unrelated-marker");
    unrelated.routine_id = "other".into();
    let metadata = bind_contender(&x, &unrelated);
    x.owner
        .prepare_routine_discovery(
            &x.host,
            &x.lease,
            &x.runtime,
            &intent,
            &contender_run(&x, &unrelated, &metadata),
        )
        .await
        .unwrap();
    let old = x.scope("interrupted");
    let work = x.work(&old);
    let metadata = bind_contender(&x, &old);
    let witness = x
        .host
        .observe_accepted_agent_work(&x.lifecycle, &x.owner, &work, &x.lease)
        .unwrap();
    let (source, _) = resolve_physical_source(&x.host, &x.owner, &x.lease, &old).unwrap();
    let protection = x
        .lifecycle
        .protect_marked_routine_work(
            &work,
            witness.project(),
            witness.work(),
            &x.lease,
            &source.project_path,
            &old,
            metadata.execution_scope_id.unwrap(),
            intent.id(),
        )
        .unwrap();
    let db = x
        .runtime
        .routines()
        .observe_verified_incarnation(&source.index_key, &source.space_path)
        .await
        .unwrap();
    assert!(
        x.owner
            .prepare_routine_discovery_at_incarnation(
                &x.host,
                &x.lease,
                &x.runtime,
                &intent,
                &contender_run(&x, &old, &metadata),
                db,
                &protection,
            )
            .await
            .is_err()
    );
    // Preserve the ordinary stale result, but unknown retained
    // evidence never yields a positive no-effect/marker release.
    let stale = x.automatic_scope("stale-unknown", false);
    let stale_work = x.work(&stale);
    assert!(matches!(
        x.automatic_admit(&stale, &stale_work, "repo", false)
            .await
            .unwrap(),
        PreparedAutomaticAdmissionResult::Refused {
            result: AutomaticAdmitResult::Stale,
            never_started_cleared: false,
        }
    ));
    let next = x.scope("new-candidate");
    let next_work = x.work(&next);
    assert!(x.admit(&next, &next_work, None, "fp").await.is_err());
    assert!(
        read_run_by_id(&x.pool, "interrupted")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        read_run_by_id(&x.pool, "new-candidate")
            .await
            .unwrap()
            .is_none()
    );
    let markers = x.marker_ids();
    assert_eq!(markers.len(), 3);
    assert!(markers.contains(&"unrelated-marker".to_owned()));
    assert!(markers.contains(&"new-candidate".to_owned()));
    assert!(markers.contains(&"stale-unknown".to_owned()));
    drop((work, next_work, stale_work));
    assert_eq!(x.lifecycle.status().work.len(), 3);
}

#[tokio::test]
async fn clearance_pending_native_exact_legacy_consumed_precedes_fence_without_new_coordination() {
    let f = ReleasedMarkedScopeFixture::new(true).await;
    f.x.seed_automatic(false).await;
    let scope = f.x.automatic_scope("legacy-consumed", false);
    let definition = f.x.automatic_definition(false);
    let admission = f.x.automatic_metadata(&scope, false);
    let request = AutomaticAdmission::new(
        "repo",
        AdmissionFixture::automatic_coordination(false),
        NewAdmittedRoutineRun {
            routine_run_id: &scope.routine_run_id,
            routine_id: &scope.routine_id,
            definition_fingerprint: "fp",
            definition: &definition,
            admission: &admission,
            operation_key: None,
            launch_id: Some(&scope.launch_id),
            accepted_at: accepted_at(),
        },
    )
    .unwrap();
    assert!(
        svode_core::routines::operational::claim_local_run(
            &f.x.pool,
            request.run_key(),
            request.routine_id(),
            AUTO_CLAIM,
            AUTO_NEXT,
        )
        .await
        .unwrap()
    );
    let work = f.x.work(&scope);
    assert!(matches!(
        f.x.automatic_admit(&scope, &work, "repo", false)
            .await
            .unwrap(),
        PreparedAutomaticAdmissionResult::Refused {
            result: AutomaticAdmitResult::Consumed,
            never_started_cleared: true
        }
    ));
    assert_eq!(
        schedule_state(&f.x.pool, ".", "routine").await.unwrap(),
        Some(automatic_schedule_state(AUTO_BEFORE, AUTO_DUE)),
        "do not run mutating legacy-consumed coordination branch while clearance is pending"
    );
    assert_eq!(f.x.marker_ids(), vec!["released-marked"]);
    assert!(
        read_run_by_id(&f.x.pool, "legacy-consumed")
            .await
            .unwrap()
            .is_none()
    );
    drop(work);
    f.assert_retained().await;
}

/// The same actual marked manual admission/start, with an isolated native
/// ACP executable whose method trace proves whether a prompt reached the
/// peer. No external service, credentials or active install is involved.
struct MarkedNoSendFixture {
    x: AdmissionFixture,
    scope: RoutineBootScope,
    work: WorkLease,
    agents: AgentSessionHost,
    execution: StartedLocalRoutineExecution,
    trace: PathBuf,
}

impl MarkedNoSendFixture {
    async fn new(id: &str) -> Self {
        let x = AdmissionFixture::new().await;
        let scope = x.scope(id);
        let work = x.work(&scope);
        let PreparedManualAdmissionResult::Admitted(admitted) = x
            .admit(&scope, &work, None, "no-send-fixture")
            .await
            .unwrap()
        else {
            panic!("actual marked admission")
        };
        let scope_id = admitted
            .record()
            .admission
            .as_ref()
            .unwrap()
            .execution_scope_id
            .unwrap();
        let markers = x.owner.routine_discovery_inventory(&x.host).unwrap();
        assert_eq!(markers.len(), 1);
        let program = x.f._root.path().join("no-send-native");
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exclusive_first_host.c");
        #[cfg(target_os = "macos")]
        let compiler = "/usr/bin/clang";
        #[cfg(target_os = "linux")]
        let compiler = "/usr/bin/cc";
        assert!(
            std::process::Command::new(compiler)
                .arg("-O2")
                .arg(source)
                .arg("-o")
                .arg(&program)
                .status()
                .unwrap()
                .success()
        );
        #[cfg(target_os = "macos")]
        assert!(
            std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-", "--timestamp=none"])
                .arg(&program)
                .status()
                .unwrap()
                .success()
        );
        let trace = x.f.space.join("no-send-wire");
        let mut launch = x.launch(id, scope_id, markers[0].intent_id());
        launch.program = program.clone();
        launch.args = [
            trace.clone(),
            x.f.space.join("no-send-gate"),
            x.f.space.join("no-send-change"),
            program,
        ]
        .into_iter()
        .map(|path| path.to_str().unwrap().to_owned())
        .collect();
        let agents = x.agents();
        let execution = admitted
            .start(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &x.lifecycle,
                &work,
                &agents,
                launch,
                &LaunchValues::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            execution.discovery_marker().unwrap().intent_id(),
            markers[0].intent_id()
        );
        assert_eq!(
            execution
                .connection()
                .execution_scope()
                .unwrap()
                .observation()
                .id,
            scope_id
        );
        assert!(execution.session().session_id.starts_with("new"));
        let wire = fs::read_to_string(&trace).unwrap();
        assert!(wire.lines().any(|line| line == "initialize"));
        assert!(wire.lines().any(|line| line == "session/new"));
        Self {
            x,
            scope,
            work,
            agents,
            execution,
            trace,
        }
    }

    async fn record(&self) -> RoutineRunRecord {
        read_run_by_id(&self.x.pool, &self.scope.routine_run_id)
            .await
            .unwrap()
            .unwrap()
    }

    fn assert_no_prompt(&self) {
        assert!(
            !fs::read_to_string(&self.trace)
                .unwrap()
                .lines()
                .any(|line| line == "session/prompt")
        );
    }

    fn assert_sealed(&self) {
        assert!(
            self.agents
                .runtime()
                .prompt_scoped(
                    self.execution.connection(),
                    self.execution.session(),
                    &[PromptPart::text("never another task")],
                    None,
                    None,
                )
                .is_err()
        );
        self.assert_no_prompt();
    }

    async fn retry(&self) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
        self.execution
            .settle_no_send_refusal(&self.x.host, &self.x.owner, &self.x.lease, &self.x.runtime)
            .await
    }

    async fn abort(
        &mut self,
        reason: RoutineScopedNoSendReason,
    ) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
        self.execution
            .abort_before_prompt(
                &self.x.host,
                &self.x.owner,
                &self.x.lease,
                &self.x.runtime,
                reason,
                "actual local refusal",
            )
            .await
    }

    async fn close(&self) {
        self.agents
            .runtime()
            .close_connection(self.execution.connection().connection())
            .await
            .unwrap();
    }

    async fn assert_retained_terminal(
        &self,
        status: RoutineRunTerminalStatus,
        reason: RoutineRunReasonCode,
    ) {
        let row = self.record().await;
        assert_eq!(row.terminal_status, Some(status));
        assert_eq!(row.reason_code, Some(reason));
        assert_eq!(
            row.source_session_id.as_deref(),
            Some(self.execution.session().session_id.as_str())
        );
        assert_eq!(
            row.agent_session_id,
            self.execution.catalog_session_id().unwrap()
        );
        assert!(row.first_prompt_at.is_none());
        assert!(row.has_unreleased_execution_scope());
        assert_eq!(self.x.marker_ids(), vec![self.scope.routine_run_id.clone()]);
        assert_eq!(self.x.lifecycle.status().work.len(), 1);
        assert_eq!(
            self.x.lifecycle.status().work[0].id,
            self.execution.original_work_id()
        );
        // The actual same marked owner refuses a new action even after
        // definitive history; it may clear only the never-started new intent.
        let next = self.x.scope("no-send-next");
        let next_work = self.x.work(&next);
        let PreparedManualAdmissionResult::Refused {
            result,
            never_started_cleared,
        } = self
            .x
            .admit(&next, &next_work, None, "fixture")
            .await
            .unwrap()
        else {
            panic!("retained original scope must block a new action")
        };
        assert!(never_started_cleared);
        assert!(matches!(*result, RoutineRunAdmitResult::Fenced(ref existing) if existing == &row));
        drop(next_work);
        assert_eq!(self.x.marker_ids(), vec![self.scope.routine_run_id.clone()]);
        self.assert_no_prompt();
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn marked_scoped_no_send_ready_abort_records_exact_history_but_retains_scope() {
    for (reason, status, code) in [
        (
            RoutineScopedNoSendReason::DispatchFailed,
            RoutineRunTerminalStatus::Failed,
            RoutineRunReasonCode::DispatchFailed,
        ),
        (
            RoutineScopedNoSendReason::Cancelled,
            RoutineRunTerminalStatus::Stopped,
            RoutineRunReasonCode::Cancelled,
        ),
    ] {
        let mut f = MarkedNoSendFixture::new("ready-refusal").await;
        assert!(f.record().await.source_session_id.is_none());
        assert_eq!(
            f.abort(reason).await.unwrap(),
            RoutineRunChangeResult::Applied
        );
        assert_eq!(f.retry().await.unwrap(), RoutineRunChangeResult::Settled);
        f.assert_sealed();
        f.assert_retained_terminal(status, code).await;
        assert!(matches!(
            f.abort(reason).await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        assert!(matches!(
            f.execution
                .accept_prompt(
                    &f.x.host,
                    &f.x.owner,
                    &f.x.lease,
                    &f.x.runtime,
                    &[PromptPart::text("never replay")],
                    None,
                    None,
                )
                .await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        assert!(
            f.execution
                .observe_terminal(&f.x.host, &f.x.owner, &f.x.lease, &f.x.runtime)
                .await
                .is_err()
        );
        f.close().await;
        assert_eq!(f.retry().await.unwrap(), RoutineRunChangeResult::Settled);
        assert!(f.record().await.has_unreleased_execution_scope());
        assert_eq!(f.x.marker_ids(), vec!["ready-refusal"]);
        drop(f.work);
        assert!(f.x.lifecycle.has_pending_work());
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn marked_scoped_no_send_actual_pretask_callback_rejection_is_not_protocol_receipt() {
    let mut f = MarkedNoSendFixture::new("callback-refusal").await;
    let mut callback = false;
    assert!(matches!(
        f.execution
            .accept_prompt_observed(
                &f.x.host,
                &f.x.owner,
                &f.x.lease,
                &f.x.runtime,
                &[PromptPart::text("must not send")],
                None,
                None,
                |_| {
                    callback = true;
                    Err(AgentRuntimeError::WriterRequired)
                },
            )
            .await,
        Err(RoutineBootRecoveryError::Agent(
            AgentRuntimeError::WriterRequired
        ))
    ));
    assert!(callback);
    f.assert_sealed();
    f.assert_retained_terminal(
        RoutineRunTerminalStatus::Failed,
        RoutineRunReasonCode::DispatchFailed,
    )
    .await;
    assert_eq!(f.retry().await.unwrap(), RoutineRunChangeResult::Settled);
    assert!(
        f.execution
            .observe_terminal(&f.x.host, &f.x.owner, &f.x.lease, &f.x.runtime)
            .await
            .is_err()
    );
    f.close().await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn marked_scoped_no_send_failed_write_retry_refuses_foreign_row_and_source() {
    for conflicting in [false, true] {
        let mut f = MarkedNoSendFixture::new("retry-refusal").await;
        let before = f.record().await;
        sqlx::query("CREATE TRIGGER fixture_no_send_failure BEFORE UPDATE OF terminal_status ON routine_runs WHEN NEW.terminal_status IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture terminal failure'); END").execute(&f.x.pool).await.unwrap();
        assert!(matches!(
            f.abort(RoutineScopedNoSendReason::DispatchFailed).await,
            Err(RoutineBootRecoveryError::Store(_))
        ));
        assert_eq!(
            f.record().await,
            before,
            "canonical link and terminal must roll back together"
        );
        assert_eq!(f.x.marker_ids(), vec!["retry-refusal"]);
        f.assert_sealed();
        sqlx::query("DROP TRIGGER fixture_no_send_failure")
            .execute(&f.x.pool)
            .await
            .unwrap();
        let parked = f.x.f.space.with_file_name("parked-source");
        fs::rename(&f.x.f.space, &parked).unwrap();
        fs::create_dir(&f.x.f.space).unwrap();
        assert!(f.retry().await.is_err());
        fs::remove_dir(&f.x.f.space).unwrap();
        fs::rename(&parked, &f.x.f.space).unwrap();
        assert_eq!(f.record().await, before);
        if conflicting {
            sqlx::query("UPDATE routine_runs SET source_session_id='other', agent_session_id='scripted:other' WHERE routine_run_id='retry-refusal'").execute(&f.x.pool).await.unwrap();
            let conflict = f.record().await;
            assert_eq!(
                f.retry().await.unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
            assert_eq!(f.record().await, conflict);
            assert!(conflict.terminal_status.is_none());
            assert!(conflict.has_unreleased_execution_scope());
        } else {
            assert_eq!(f.retry().await.unwrap(), RoutineRunChangeResult::Applied);
            assert_eq!(f.retry().await.unwrap(), RoutineRunChangeResult::Settled);
            f.assert_retained_terminal(
                RoutineRunTerminalStatus::Failed,
                RoutineRunReasonCode::DispatchFailed,
            )
            .await;
        }
        f.assert_no_prompt();
        f.close().await;
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn marked_scoped_no_send_closed_or_unknown_original_session_cannot_settle() {
    let mut f = MarkedNoSendFixture::new("closed-before-abort").await;
    let before = f.record().await;
    f.close().await;
    assert!(
        f.abort(RoutineScopedNoSendReason::DispatchFailed)
            .await
            .is_err()
    );
    assert!(matches!(
        f.retry().await,
        Err(RoutineBootRecoveryError::TurnUnavailable)
    ));
    assert_eq!(f.record().await, before);
    assert!(before.terminal_status.is_none());
    assert!(before.has_unreleased_execution_scope());
    assert_eq!(f.x.marker_ids(), vec!["closed-before-abort"]);
    assert!(f.x.lifecycle.has_pending_work());
    f.assert_no_prompt();
}

use svode_client::session::Session;
use svode_protocol::{
    CallerIdentity, Capability, GENERATION, MachineIdentity, ProjectAddress, Projection,
    RequestAddress, RuntimeError, ServerHello,
};
use uuid::Uuid;

fn fixture() -> (ProjectAddress, ServerHello) {
    let project = ProjectAddress {
        machine_id: Uuid::from_u128(1),
        project_id: "copy".into(),
    };
    let hello = ServerHello {
        generation: GENERATION,
        build: "server".into(),
        machine: MachineIdentity {
            id: project.machine_id,
            name: "machine".into(),
        },
        instance_id: Uuid::from_u128(2),
        capabilities: vec![Capability::Pages],
        projection: Projection::Interface,
        caller: CallerIdentity {
            participant_id: Uuid::from_u128(3),
            device_id: Uuid::from_u128(4),
        },
    };
    (project, hello)
}

#[test]
fn rejected_replacement_keeps_the_admitted_copy_and_participant() {
    let (project, hello) = fixture();
    let mut session = Session::default();
    session.install(&project, &hello).unwrap();
    let denied = |result| assert!(matches!(result, Err(RuntimeError::AddressDenied)));
    let (_, mut other) = fixture();
    other.machine.id = Uuid::nil();
    denied(session.install(&project, &other));
    other.machine.id = project.machine_id;
    other.projection = Projection::Agent;
    denied(session.install(&project, &other));
    other.projection = Projection::Interface;
    other.caller.participant_id = Uuid::nil();
    denied(session.install(&project, &other));
    let mut wrong = project.clone();
    wrong.project_id.push('2');
    denied(session.install(&wrong, &hello));
    assert_eq!(session.generation(), 1);
    let root = session.read_page(&hello, None, "Plan.md".into()).unwrap();
    assert!(
        matches!(root.address, RequestAddress::Space { project: address, space_id: None } if address == project)
    );
    assert_eq!(session.deliver(root.delivery, Ok(42)).unwrap(), 42);
    session.retire();
    denied(session.install(&project, &other));
}

#[test]
fn equal_ids_and_counters_never_authorize_another_generation_or_recipient() {
    let (project, hello) = fixture();
    let mut first = Session::default();
    let mut other = Session::default();
    first.install(&project, &hello).unwrap();
    other.install(&project, &hello).unwrap();
    let pending = || {
        first
            .read_page(&hello, None, "Plan.md".into())
            .unwrap()
            .delivery
    };
    let (data, error, retired) = (pending(), pending(), pending());
    assert!(matches!(
        other.deliver(pending(), Ok(())),
        Err(RuntimeError::RuntimeRestarted)
    ));
    first.retire();
    assert!(matches!(
        first.deliver(retired, Ok(())),
        Err(RuntimeError::RuntimeRestarted)
    ));
    assert!(matches!(
        first.read_page(&hello, None, "Plan.md".into()),
        Err(RuntimeError::RuntimeUnavailable)
    ));
    first.install(&project, &hello).unwrap();
    assert_eq!(first.generation(), 2);
    assert!(matches!(
        first.deliver(data, Ok(())),
        Err(RuntimeError::RuntimeRestarted)
    ));
    assert!(matches!(
        first.deliver::<()>(error, Err(RuntimeError::AddressDenied)),
        Err(RuntimeError::RuntimeRestarted)
    ));
}

#[test]
fn a_different_server_or_device_cannot_submit_on_the_installed_channel() {
    let (project, mut hello) = fixture();
    let mut session = Session::default();
    session.install(&project, &hello).unwrap();
    hello.instance_id = Uuid::nil();
    assert!(matches!(
        session.read_page(&hello, None, "Plan.md".into()),
        Err(RuntimeError::RuntimeRestarted)
    ));
    session.install(&project, &hello).unwrap();
    hello.caller.device_id = Uuid::nil();
    assert!(matches!(
        session.read_page(&hello, None, "Plan.md".into()),
        Err(RuntimeError::RuntimeRestarted)
    ));
}

#[test]
fn management_binds_selection_and_removal_before_focus_changes() {
    use svode_client::{
        active::ActiveContexts,
        management::{Owner, Removal},
    };
    use svode_protocol::ActiveProjectContext;

    let (a, mut hello) = fixture();
    hello.capabilities.push(Capability::ProjectRemoval);
    let owner = Owner::from_host(&hello);
    let b = owner.address("other".into());
    let mut contexts = ActiveContexts::default();
    let context = || ActiveProjectContext {
        project_path: "same".into(),
        active_space_id: None,
        active_space_path: "same".into(),
    };
    contexts.bind("a".into(), context(), Some((a.clone(), 1)));
    let (revision, source) = contexts.selection();
    let source = source.unwrap();
    let removal = Removal::bind(&hello, &source.project).unwrap();
    contexts.bind("b".into(), context(), Some((b.clone(), 2)));
    assert_ne!(revision, contexts.revision());
    assert_eq!(contexts.selection().1.unwrap().route, 2);
    assert!(!source.admitted(&hello, &b, &hello));
    assert!(source.admitted(&hello, &a, &hello));
    assert!(owner.selection(Some(&a), &b).is_err());
    assert!(owner.snapshot(&a, "other").is_err());
    assert!(owner.catalogue([&a, &a]).is_err());
    let params = removal
        .external_params(&hello, true, || unreachable!())
        .unwrap();
    assert_eq!(params["hostAddress"], serde_json::json!(a));
    assert!(removal.verify([&a, &b]).is_err());
    removal.verify([&b]).unwrap();
    let mut substituted = serde_json::json!({"id":a.project_id,"hostAddress":b});
    assert!(Removal::local_params(&hello, &mut substituted).is_err());
    contexts.invalidate("b", true);
    assert!(contexts.selection().1.is_none());
    assert!(contexts.current().is_none());

    let (_, mut reader) = fixture();
    reader.instance_id = Uuid::nil();
    removal.reader(&reader).unwrap();
    assert!(!source.admitted(&hello, &a, &reader));
    reader.caller.device_id = Uuid::nil();
    assert!(removal.reader(&reader).is_err());
    reader.caller = hello.caller;
    reader.machine.id = Uuid::nil();
    assert!(removal.reader(&reader).is_err());
}

#[test]
fn passive_machine_read_never_claims_explicit_channel_or_survives_disconnect() {
    use svode_client::{management::Handoff, recovery::ConnectionPhase, targets::Machines};
    let (address, hello) = fixture();
    let machine = hello.machine.id;
    let mut machines = Machines::default();
    let mut handoff = Handoff::Waiting(42);
    assert!(
        machines
            .saved(&address, true, || handoff.waiting())
            .is_err()
    );
    machines
        .saved(&address, false, || handoff.waiting())
        .unwrap();
    assert_eq!(handoff.claim().unwrap(), Some(42));
    handoff.cancel();
    assert_eq!(handoff.claim().unwrap(), None);
    let mut cancelled = Handoff::Waiting(1);
    cancelled.cancel();
    assert!(cancelled.claim().is_err());
    machines
        .saved(&address, true, || handoff.waiting())
        .unwrap();

    let read = machines.begin_read(machine).unwrap();
    machines.suspend(machine, ConnectionPhase::Disconnected);
    assert!(machines.begin_read(machine).is_err());
    machines.resume(machine);
    assert!(machines.validate_read(&read, true, Some(machine)).is_err());
    let fresh = machines.begin_read(machine).unwrap();
    machines.validate_read(&fresh, true, Some(machine)).unwrap();
    assert!(
        machines
            .validate_read(&fresh, false, Some(machine))
            .is_err()
    );
    assert!(
        machines
            .validate_read(&fresh, true, Some(Uuid::nil()))
            .is_err()
    );
}

#[test]
fn profile_edit_requires_the_admitted_participant_on_request_and_readback() {
    use svode_client::management::Owner;
    let (_, mut hello) = fixture();
    let owner = Owner::from_host(&hello);
    owner.profile(hello.caller.participant_id).unwrap();
    assert!(owner.profile(Uuid::nil()).is_err());
    hello.projection = Projection::Agent;
    assert!(
        Owner::from_host(&hello)
            .profile(hello.caller.participant_id)
            .is_err()
    );
}

#[test]
fn management_admission_keeps_passive_catalogue_and_explicit_selection_distinct() {
    use svode_client::management::admit_host;
    use svode_protocol::routing::names::{
        LIST_OPERATION, LOCAL_SELECT_OPERATION, SELECT_OPERATION,
    };
    let (_, mut hello) = fixture();
    hello.capabilities.push(Capability::ProjectCatalogue);
    admit_host(&hello, LIST_OPERATION).unwrap();
    assert!(admit_host(&hello, SELECT_OPERATION).is_err());
    assert!(admit_host(&hello, LOCAL_SELECT_OPERATION).is_err());
    hello.capabilities = vec![Capability::ProjectSelection, Capability::Pages];
    admit_host(&hello, LIST_OPERATION).unwrap();
    assert!(admit_host(&hello, SELECT_OPERATION).is_err());
    hello.capabilities.push(Capability::ProjectDetails);
    admit_host(&hello, SELECT_OPERATION).unwrap();
    assert!(admit_host(&hello, LOCAL_SELECT_OPERATION).is_err());
    assert!(admit_host(&hello, "read_page").is_err());
    hello.capabilities.push(Capability::LocalProjectOpen);
    admit_host(&hello, LOCAL_SELECT_OPERATION).unwrap();
    hello.projection = Projection::Agent;
    assert!(admit_host(&hello, LOCAL_SELECT_OPERATION).is_err());
}

#[test]
fn data_call_keeps_the_original_copy_and_gates_stale_errors() {
    use svode_protocol::routing::operations;
    let (project, hello) = fixture();
    let mut session = Session::default();
    session.install(&project, &hello).unwrap();
    let mut other = project.clone();
    other.machine_id = Uuid::nil();
    let address = |project| RequestAddress::Space {
        project,
        space_id: Some("common".into()),
    };
    let write = operations::write_page_body;
    assert!(matches!(
        session.begin_call(&hello, &address(other), write),
        Err(RuntimeError::AddressDenied)
    ));
    let target = address(project.clone());
    assert!(matches!(
        session.begin_call(&hello, &target, operations::personal_view_read),
        Err(RuntimeError::CapabilityUnavailable)
    ));
    let delivery = session.begin_call(&hello, &target, write).unwrap();
    let late = session.begin_call(&hello, &target, write).unwrap();
    assert!(matches!(
        session.deliver::<()>(delivery, Err(RuntimeError::AddressDenied)),
        Err(RuntimeError::AddressDenied)
    ));
    session.install(&project, &hello).unwrap();
    assert!(matches!(
        session.deliver::<()>(late, Err(RuntimeError::AddressDenied)),
        Err(RuntimeError::RuntimeRestarted)
    ));
}

#[test]
fn routine_dispatch_reads_the_original_key_after_restart_without_replay() {
    use serde_json::json;
    use svode_client::outcomes::{self, ReadBack};
    use svode_protocol::{OperationKey, OperationOutcome, routing::operations};
    let (project, mut hello) = fixture();
    hello
        .capabilities
        .extend([Capability::Routines, Capability::RoutineDefinitions]);
    let mut session = Session::default();
    session.install(&project, &hello).unwrap();
    let route = operations::routines_dispatch_manual;
    let key = OperationKey {
        instance_id: hello.instance_id,
        key: Uuid::from_u128(77),
    };
    let address = RequestAddress::Space {
        project: project.clone(),
        space_id: Some("child".into()),
    };
    let ReadBack::Key(original) = outcomes::interrupted(route, Some(key), None, true).unwrap()
    else {
        panic!()
    };
    session.retire();
    hello.instance_id = Uuid::from_u128(9);
    session.install(&project, &hello).unwrap();
    let query = session
        .read_outcome(&hello, &address, route.name, original)
        .unwrap();
    assert_eq!(query.address, address);
    assert_eq!(query.key, key);
    assert_eq!(query.operation, route.name);
    let response = OperationOutcome::Completed {
        value: json!({"runId":"accepted"}),
    };
    let observed = session.deliver(query.delivery, Ok(response)).unwrap();
    assert_eq!(outcomes::recorded(observed).unwrap()["runId"], "accepted");
    assert!(matches!(
        outcomes::recorded(OperationOutcome::Unknown),
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    assert!(matches!(
        session.read_outcome(&hello, &address, operations::routines_create.name, key),
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    hello.capabilities.clear();
    assert!(matches!(
        session.read_outcome(&hello, &address, route.name, key),
        Err(RuntimeError::CapabilityUnavailable)
    ));
}

#[test]
fn import_readback_never_rebinds_a_known_key_to_another_instance() {
    use svode_client::attachments::ImportCheck;
    let (_, mut hello) = fixture();
    let attempt = Uuid::from_u128(41);
    let read = ImportCheck::capture(None, Some(attempt)).unwrap();
    assert!(matches!(
        read.admit(&hello),
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    hello.capabilities.push(Capability::AttachmentImport);
    let key = read.admit(&hello).unwrap();
    assert_eq!(key.instance_id, hello.instance_id);
    assert_eq!(key.key, attempt);
    assert!(matches!(
        ImportCheck::capture(Some(key), Some(attempt)),
        Err(RuntimeError::AddressDenied)
    ));
    hello.instance_id = Uuid::from_u128(99);
    assert!(matches!(
        ImportCheck::capture(Some(key), None).unwrap().admit(&hello),
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
}

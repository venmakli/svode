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

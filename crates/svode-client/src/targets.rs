//! Selection is independent of the lifetime of a physical channel. The
//! adapter supplies opaque recipients, authenticated sources and path checks.
use std::collections::HashMap;
use std::sync::Arc;

use svode_protocol::{
    ProjectAddress, RuntimeError,
    routing::{OperationRouting, Scope},
};
use uuid::Uuid;

use crate::recovery::ConnectionPhase;

pub trait ProjectCopy {
    fn address(&self) -> &ProjectAddress;
    fn session(&self) -> Option<u64>;

    fn require_address(&self, expected: &ProjectAddress) -> Result<(), RuntimeError> {
        (self.address() == expected)
            .then_some(())
            .ok_or(RuntimeError::AddressDenied)
    }
}

pub struct Recipients<T>(HashMap<String, Arc<T>>);

impl<T> Default for Recipients<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T: ProjectCopy> Recipients<T> {
    pub fn bind(&mut self, recipient: &str, copy: Arc<T>) -> Option<Arc<T>> {
        self.0.insert(recipient.to_owned(), copy)
    }

    pub fn detach(&mut self, recipient: &str) -> Option<Arc<T>> {
        self.0.remove(recipient)
    }

    pub fn release(&mut self, mut retire: impl FnMut(&Arc<T>) -> bool) -> bool {
        let before = self.0.len();
        self.0.retain(|_, copy| !retire(copy));
        before != self.0.len()
    }

    pub fn routes(&self) -> impl Iterator<Item = &Arc<T>> {
        self.0.values()
    }

    pub fn get(&self, recipient: &str) -> Option<&Arc<T>> {
        self.0.get(recipient)
    }

    pub fn current(&self, recipient: &str, expected: &T) -> bool {
        self.get(recipient)
            .is_some_and(|copy| std::ptr::eq(copy.as_ref(), expected))
    }

    pub fn reuse(
        &self,
        recipient: &str,
        unchanged: bool,
        address: &ProjectAddress,
    ) -> Option<Arc<T>> {
        self.get(recipient)
            .filter(|copy| unchanged && copy.address() == address)
            .cloned()
    }

    pub fn bound(&self, recipient: &str, session: Option<u64>) -> Option<&Arc<T>> {
        self.get(recipient).filter(|copy| copy.session() == session)
    }

    /// The caller has admitted an operation on a registered local project.
    /// An inactive Home row may name it even in a window showing an external
    /// copy. An expired session must never turn into a detached lookup.
    pub fn saved_search(
        &self,
        recipient: &str,
        session: Option<u64>,
        selected: impl FnOnce(&T) -> bool,
    ) -> bool {
        match self.get(recipient) {
            Some(copy) => copy.session() == session && !selected(copy),
            None => session.is_none(),
        }
    }

    /// None explicitly selects the installation. A retired external binding
    /// can never be reinterpreted as an installation request.
    pub fn host(
        &self,
        recipient: &str,
        session: Option<u64>,
    ) -> Result<Option<Arc<T>>, RuntimeError> {
        session
            .map(|id| {
                self.bound(recipient, Some(id))
                    .cloned()
                    .ok_or(RuntimeError::RuntimeRestarted)
            })
            .transpose()
    }

    pub fn active(
        &self,
        recipient: &str,
        operation: OperationRouting,
        host_address: bool,
        admits: impl FnOnce(&T) -> bool,
    ) -> Result<Arc<T>, RuntimeError> {
        // Connection-owned handles are addressed to the host on the wire,
        // but only the bound project's channel owns them.
        if host_address
            && operation.scope != Scope::Project
            && !matches!(
                operation.name,
                "agent_runtime_subscribe"
                    | "agent_runtime_unsubscribe"
                    | "agent_runtime_release_draft"
                    | "agent_sessions_hold_catalog"
                    | "agent_sessions_raise_catalog"
                    | "agent_sessions_release_catalog"
                    | "agent_context_list_skill_files"
                    | "agent_context_read_skill_file"
                    | "agent_actors_generate_id"
            )
        {
            return Err(RuntimeError::AddressDenied);
        }
        self.get(recipient)
            .filter(|copy| admits(copy))
            .cloned()
            .ok_or(RuntimeError::AddressDenied)
    }
}

/// A superseded or cancelled project opening cannot bind a recipient, even
/// when the replacement opens the very same project.
#[derive(Default)]
pub struct Openings(HashMap<String, Arc<()>>);

pub struct Opening(Arc<()>);

impl Openings {
    pub fn begin(&mut self, recipient: &str) -> Opening {
        let token = Arc::new(());
        self.0.insert(recipient.to_owned(), token.clone());
        Opening(token)
    }

    pub fn cancel(&mut self, recipient: &str) {
        self.0.remove(recipient);
    }

    pub fn finish(&mut self, recipient: &str, opening: Opening) -> Result<(), RuntimeError> {
        if !self
            .0
            .get(recipient)
            .is_some_and(|current| Arc::ptr_eq(current, &opening.0))
        {
            return Err(RuntimeError::RuntimeRestarted);
        }
        self.cancel(recipient);
        Ok(())
    }
}

#[derive(Default)]
pub struct Machines {
    suspended: HashMap<Uuid, ConnectionPhase>,
    readers: HashMap<Uuid, Arc<()>>,
}

/// An in-flight passive read belongs to one admission, even across a
/// disconnect immediately followed by an explicit resume of the same host.
pub struct MachineRead {
    machine: Uuid,
    admission: Arc<()>,
}

impl Machines {
    pub fn phase(&self, machine: Uuid) -> Option<ConnectionPhase> {
        self.suspended.get(&machine).copied()
    }

    pub fn suspend(&mut self, machine: Uuid, phase: ConnectionPhase) {
        self.readers.remove(&machine);
        self.suspended.insert(machine, phase);
    }

    pub fn resume(&mut self, machine: Uuid) {
        self.suspended.remove(&machine);
    }

    pub fn begin_read(&mut self, machine: Uuid) -> Result<MachineRead, ConnectionPhase> {
        if let Some(phase) = self.phase(machine) {
            return Err(phase);
        }
        Ok(MachineRead {
            machine,
            admission: self.readers.entry(machine).or_default().clone(),
        })
    }

    pub fn validate_read(
        &self,
        read: &MachineRead,
        unchanged: bool,
        connected: Option<Uuid>,
    ) -> Result<(), ConnectionPhase> {
        if let Some(phase) = self.phase(read.machine) {
            return Err(phase);
        }
        if !unchanged
            || !self
                .readers
                .get(&read.machine)
                .is_some_and(|admission| Arc::ptr_eq(admission, &read.admission))
        {
            return Err(ConnectionPhase::Reconnecting);
        }
        if connected.is_some_and(|id| id != read.machine) {
            return Err(ConnectionPhase::MachineChanged);
        }
        Ok(())
    }

    pub fn admit(&self, machine: Uuid) -> Result<(), RuntimeError> {
        if self.suspended.contains_key(&machine) {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        Ok(())
    }

    pub fn saved(
        &self,
        address: &ProjectAddress,
        passive: bool,
        awaiting_handoff: impl FnOnce() -> bool,
    ) -> Result<(), RuntimeError> {
        self.admit(address.machine_id)?;
        if passive && awaiting_handoff() {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        Ok(())
    }
}

/// Saved intent is explicit. Never infer it from a mismatched current path.
pub fn saved_metadata(
    operation: &str,
    session: Option<u64>,
    saved: bool,
) -> Result<bool, RuntimeError> {
    if !saved {
        if operation == "agent_sessions_list_saved" {
            return Err(RuntimeError::AddressDenied);
        }
        return Ok(false);
    }
    if session.is_some()
        || !matches!(
            operation,
            "agent_sessions_list_saved"
                | "navigation_read"
                | "navigation_pin"
                | "navigation_keep"
                | "navigation_unpin"
                | "navigation_unkeep"
                | "navigation_forget"
                | "navigation_retitle"
                | "navigation_describe"
        )
    {
        return Err(RuntimeError::AddressDenied);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_protocol::{Projection, routing::interface_operation};

    struct Route(ProjectAddress, Option<u64>);

    impl ProjectCopy for Route {
        fn address(&self) -> &ProjectAddress {
            &self.0
        }

        fn session(&self) -> Option<u64> {
            self.1
        }
    }

    fn route(machine: u128, session: Option<u64>) -> Arc<Route> {
        Arc::new(Route(
            ProjectAddress {
                machine_id: Uuid::from_u128(machine),
                project_id: "same-project".into(),
            },
            session,
        ))
    }

    #[test]
    fn host_and_delivery_do_not_follow_a_replacement_or_detached_recipient() {
        let first = route(1, Some(11));
        let other = route(2, Some(12));
        let mut recipients = Recipients::default();
        recipients.bind("window", first.clone());
        assert!(recipients.reuse("window", true, other.address()).is_none());
        assert!(recipients.host("window", Some(11)).unwrap().is_some());
        assert!(recipients.host("window", None).unwrap().is_none());
        assert!(recipients.saved_search("window", Some(11), |_| false));
        assert!(!recipients.saved_search("window", Some(11), |_| true));
        recipients.bind("window", other);
        assert!(!recipients.saved_search("window", Some(11), |_| false));
        recipients.bind("window", route(1, Some(13)));
        assert!(!recipients.current("window", &first));
        assert!(matches!(
            recipients.host("window", Some(11)),
            Err(RuntimeError::RuntimeRestarted)
        ));
        let current = recipients.detach("window").unwrap();
        assert!(!recipients.current("window", &current));
        recipients.bind("window", route(3, None));
        assert!(matches!(
            recipients.host("window", Some(13)),
            Err(RuntimeError::RuntimeRestarted)
        ));
    }

    #[test]
    fn only_a_connection_owned_handle_can_use_the_bound_host_channel() {
        let mut recipients = Recipients::default();
        recipients.bind("window", route(1, Some(11)));
        let operation = |name| interface_operation(Projection::Interface, name, |_| true).unwrap();
        assert!(
            recipients
                .active(
                    "window",
                    operation("agent_sessions_hold_catalog"),
                    true,
                    |_| true
                )
                .is_ok()
        );
        assert!(
            recipients
                .active("window", operation("get_git_identity"), true, |_| true)
                .is_err()
        );
        assert!(
            recipients
                .active("window", operation("read_page"), false, |_| false)
                .is_err()
        );
    }

    #[test]
    fn passive_selection_does_not_resume_a_machine_or_consume_a_handoff() {
        let mut machines = Machines::default();
        let first = route(1, Some(11));
        let addr = first.address();
        machines.suspend(addr.machine_id, ConnectionPhase::Disconnected);
        assert!(machines.saved(addr, true, || panic!("suspended")).is_err());
        assert_eq!(
            machines.phase(addr.machine_id),
            Some(ConnectionPhase::Disconnected)
        );
        machines.resume(addr.machine_id);
        assert!(machines.saved(addr, true, || true).is_err());
        assert!(machines.saved(addr, false, || panic!("explicit")).is_ok());
        assert!(saved_metadata("navigation_read", None, true).unwrap());
        assert!(!saved_metadata("navigation_read", None, false).unwrap());
        assert!(saved_metadata("navigation_read", Some(11), true).is_err());
        assert!(saved_metadata("read_page", None, true).is_err());
    }

    #[test]
    fn reopening_after_cancel_does_not_authenticate_an_older_open() {
        let mut openings = Openings::default();
        let first = openings.begin("recipient");
        openings.cancel("recipient");
        let second = openings.begin("recipient");
        assert!(openings.finish("recipient", first).is_err());
        openings.finish("recipient", second).unwrap();
    }
}

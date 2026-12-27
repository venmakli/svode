//! Management operations bind to an authenticated host independently of focus.
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use svode_protocol::{
    CallerIdentity, Capability, ProjectAddress, Projection, RuntimeError, ServerHello,
};
use uuid::Uuid;

use svode_protocol::routing::{
    Scope, interface_operation,
    names::{LOCAL_SELECT_OPERATION, SELECT_OPERATION},
};

/// Use the wire declaration, including alternative capabilities, for host
/// calls. Selection also needs enough access to hydrate the resulting copy.
pub fn admit_host(hello: &ServerHello, operation: &str) -> Result<(), RuntimeError> {
    let enabled = |capability| hello.capabilities.contains(&capability);
    let route = interface_operation(hello.projection, operation, enabled)?;
    if route.scope != Scope::Host {
        return Err(RuntimeError::AddressDenied);
    }
    if matches!(operation, SELECT_OPERATION | LOCAL_SELECT_OPERATION)
        && (!enabled(Capability::ProjectDetails) || !enabled(Capability::Pages))
    {
        return Err(RuntimeError::CapabilityUnavailable);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    machine: Uuid,
    caller: CallerIdentity,
    projection: Projection,
}

impl Owner {
    pub fn from_host(hello: &ServerHello) -> Self {
        Self {
            machine: hello.machine.id,
            caller: hello.caller,
            projection: hello.projection,
        }
    }

    pub fn profile(self, participant: Uuid) -> Result<(), RuntimeError> {
        (self.projection == Projection::Interface && self.caller.participant_id == participant)
            .then_some(())
            .ok_or(RuntimeError::AddressDenied)
    }

    pub fn address(self, project_id: String) -> ProjectAddress {
        ProjectAddress {
            machine_id: self.machine,
            project_id,
        }
    }

    pub fn project(self, address: &ProjectAddress) -> Result<(), RuntimeError> {
        (self.projection == Projection::Interface
            && address.machine_id == self.machine
            && !address.project_id.is_empty())
        .then_some(())
        .ok_or(RuntimeError::AddressDenied)
    }

    pub fn catalogue<'a>(
        self,
        records: impl IntoIterator<Item = &'a ProjectAddress>,
    ) -> Result<(), RuntimeError> {
        let mut seen = HashSet::new();
        for address in records {
            self.project(address)?;
            if !seen.insert(address) {
                return Err(RuntimeError::AddressDenied);
            }
        }
        Ok(())
    }

    /// A native folder picker has no previously issued address. A registry
    /// selection must return exactly the address chosen before the await.
    pub fn selection(
        self,
        requested: Option<&ProjectAddress>,
        received: &ProjectAddress,
    ) -> Result<(), RuntimeError> {
        self.project(received)?;
        if requested.is_some_and(|address| address != received) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    pub fn snapshot(self, address: &ProjectAddress, id: &str) -> Result<(), RuntimeError> {
        self.project(address)?;
        if address.project_id != id {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
}

/// A registry check can cross a new connection to the same owner. It does
/// not establish deletion of a local path, which requires a separate read.
pub struct Removal<'a> {
    owner: Owner,
    address: &'a ProjectAddress,
}

impl<'a> Removal<'a> {
    pub fn bind(hello: &ServerHello, address: &'a ProjectAddress) -> Result<Self, RuntimeError> {
        let owner = Owner::from_host(hello);
        owner.project(address)?;
        Ok(Self { owner, address })
    }

    pub fn external_params(
        &self,
        hello: &ServerHello,
        delete_files: bool,
        update_host: impl FnOnce() -> bool,
    ) -> Result<Map<String, Value>, RuntimeError> {
        self.reader(hello)?;
        if admit_host(hello, "delete_project").is_err() {
            return Err(RuntimeError::RemoteCapabilityUnavailable {
                update_host: update_host(),
            });
        }
        Ok(Map::from_iter([
            ("id".into(), json!(self.address.project_id)),
            ("hostAddress".into(), json!(self.address)),
            ("deleteFiles".into(), json!(delete_files)),
        ]))
    }

    pub fn local_params(hello: &ServerHello, params: &mut Value) -> Result<(), RuntimeError> {
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .ok_or(RuntimeError::AddressDenied)?;
        let address = Owner::from_host(hello).address(id.into());
        Owner::from_host(hello).project(&address)?;
        let target = json!(address);
        if params
            .get("hostAddress")
            .is_some_and(|value| !value.is_null() && value != &target)
        {
            return Err(RuntimeError::AddressDenied);
        }
        params["hostAddress"] = target;
        Ok(())
    }

    pub fn reader(&self, hello: &ServerHello) -> Result<(), RuntimeError> {
        if self.owner != Owner::from_host(hello) {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        Ok(())
    }

    pub fn verify<'b>(
        &self,
        records: impl IntoIterator<Item = &'b ProjectAddress>,
    ) -> Result<(), RuntimeError> {
        for address in records {
            if self.owner.project(address).is_err() || address == self.address {
                return Err(RuntimeError::OperationOutcomeUnknown);
            }
        }
        Ok(())
    }
}

/// A dialog owns the authenticated connection until the first explicit
/// consumer claims it. Only a claimed source permits later join-only calls.
pub enum Handoff<T> {
    Waiting(T),
    Claimed,
    Cancelled,
}

impl<T> Handoff<T> {
    pub fn waiting(&self) -> bool {
        matches!(self, Self::Waiting(_))
    }

    pub fn claim(&mut self) -> Result<Option<T>, RuntimeError> {
        if matches!(self, Self::Cancelled) {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        match std::mem::replace(self, Self::Claimed) {
            Self::Waiting(channel) => Ok(Some(channel)),
            Self::Claimed => Ok(None),
            Self::Cancelled => unreachable!(),
        }
    }

    pub fn cancel(&mut self) {
        if self.waiting() {
            *self = Self::Cancelled;
        }
    }
}

//! An interface session belongs to one recipient's selection. Replacing the
//! selection creates a new session, even when the same copy is opened again.

use std::{sync::Arc, time::Duration};

use crate::recovery::{Access, ConnectionFailure, ConnectionPhase, Recovery};

use serde_json::{Map, Value};
use svode_protocol::{
    CallerIdentity, Capability, OperationKey, ProjectAddress, Projection, RequestAddress,
    RuntimeError, ServerHello,
    routing::{self, Kind, operations},
};
use uuid::Uuid;

#[derive(Default)]
pub struct Session {
    channel: Option<Arc<Admission>>,
    retired: bool,
    access: Access,
    pub recovery: Recovery,
    pub interests: crate::interests::Interests,
    pub agents: crate::agent_sessions::Agents,
    published: Option<(Uuid, u64)>,
}

struct Admission {
    project: ProjectAddress,
    generation: u64,
    instance: Uuid,
    caller: CallerIdentity,
    pages: bool,
}

/// A pending delivery keeps its exact admission alive, not the transport.
/// Equal addresses, server instances and counters in two windows do not match.
#[derive(Clone)]
pub struct Delivery(Arc<Admission>);

pub struct OutcomeRead {
    pub address: RequestAddress,
    pub operation: &'static str,
    pub key: OperationKey,
    pub delivery: Delivery,
}

pub struct PageRead {
    pub address: RequestAddress,
    pub operation: &'static str,
    pub params: Map<String, Value>,
    pub delivery: Delivery,
}

impl Session {
    pub fn current_access(&self, access: &Access) -> bool {
        self.access.same_epoch(access)
    }

    /// Return whether the adapter must release a channel from a prior
    /// suspension, including one skipped by a coalesced pause/resume.
    pub fn synchronize(&mut self, access: &Access) -> Result<bool, RuntimeError> {
        access.check()?;
        if self.current_access(access) {
            return Ok(false);
        }
        self.access = access.clone();
        self.retire();
        self.recovery = Recovery::default();
        Ok(true)
    }

    pub fn admit_join(&self, now: Duration, metadata_only: bool) -> Result<(), RuntimeError> {
        if metadata_only {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        self.recovery.check(now)
    }

    pub fn verify_host(
        project: &ProjectAddress,
        hello: &ServerHello,
    ) -> Result<(), ConnectionFailure> {
        if hello.machine.id != project.machine_id {
            return Err(ConnectionFailure::machine_changed());
        }
        if hello.projection != Projection::Interface {
            return Err(RuntimeError::AddressDenied.into());
        }
        Ok(())
    }

    pub fn validate_project(
        &self,
        project: &ProjectAddress,
        hello: &ServerHello,
    ) -> Result<(), RuntimeError> {
        self.validate(project, hello)?;
        if !hello.capabilities.contains(&Capability::ProjectDetails)
            || !hello.capabilities.contains(&Capability::Pages)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        Ok(())
    }

    pub fn already_connected(&self, hello: &ServerHello) -> bool {
        !self.retired
            && self
                .channel
                .as_ref()
                .is_some_and(|prior| prior.instance == hello.instance_id)
    }

    /// Observe only admitted channels. Even a reconnect to the same server
    /// needs a refresh when the recipient had an earlier generation.
    pub fn connected(&mut self) -> Option<(ConnectionPhase, bool)> {
        let current = self.channel.as_ref().filter(|_| !self.retired)?;
        let prior = self
            .published
            .replace((current.instance, current.generation));
        let phase = if prior.is_some_and(|(instance, _)| instance != current.instance) {
            ConnectionPhase::Restarted
        } else {
            ConnectionPhase::Connected
        };
        Some((
            phase,
            prior.is_some_and(|(_, generation)| generation != current.generation),
        ))
    }

    pub fn generation(&self) -> u64 {
        self.channel
            .as_ref()
            .map_or(0, |channel| channel.generation)
    }

    /// Invalidate delivery immediately, retaining the pinned participant
    /// and generation for reconnect.
    pub fn retire(&mut self) {
        self.interests.retire();
        self.agents.retire();
        self.retired = true;
    }

    /// Check the authenticated replacement before retiring a working channel.
    pub fn validate(
        &self,
        project: &ProjectAddress,
        hello: &ServerHello,
    ) -> Result<(), RuntimeError> {
        Self::verify_host(project, hello).map_err(|failure| failure.error)?;
        if self.channel.as_ref().is_some_and(|prior| {
            prior.project != *project || prior.caller.participant_id != hello.caller.participant_id
        }) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    /// Publish only once the adapter has finished opening this exact project.
    pub fn install(
        &mut self,
        project: &ProjectAddress,
        hello: &ServerHello,
    ) -> Result<(), RuntimeError> {
        self.validate(project, hello)?;
        self.channel = Some(Arc::new(Admission {
            project: project.clone(),
            generation: self
                .generation()
                .checked_add(1)
                .ok_or(RuntimeError::RuntimeUnavailable)?,
            instance: hello.instance_id,
            caller: hello.caller,
            pages: hello
                .capabilities
                .contains(&operations::read_page.capability),
        }));
        self.interests.retire();
        self.agents.retire();
        self.retired = false;
        self.recovery = Recovery::default();
        Ok(())
    }

    fn admission(&self, hello: &ServerHello) -> Result<&Arc<Admission>, RuntimeError> {
        let channel = self
            .channel
            .as_ref()
            .filter(|_| !self.retired)
            .ok_or(RuntimeError::RuntimeUnavailable)?;
        self.validate(&channel.project, hello)?;
        if channel.instance != hello.instance_id || channel.caller != hello.caller {
            return Err(RuntimeError::RuntimeRestarted);
        }
        Ok(channel)
    }

    /// Capture the exact recipient before a request can leave the adapter.
    pub fn begin_call(
        &self,
        hello: &ServerHello,
        address: &RequestAddress,
        route: routing::OperationRouting,
    ) -> Result<Delivery, RuntimeError> {
        let channel = self.admission(hello)?;
        if let RequestAddress::Project { project } | RequestAddress::Space { project, .. } = address
            && project != &channel.project
        {
            return Err(RuntimeError::AddressDenied);
        }
        if !hello.capabilities.contains(&route.capability) {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        Ok(Delivery(channel.clone()))
    }

    /// The query requires a fresh authenticated admission, even for the
    /// same project. An old operation key is never reissued or rewritten.
    pub fn read_outcome(
        &self,
        hello: &ServerHello,
        address: &RequestAddress,
        operation: &str,
        key: OperationKey,
    ) -> Result<OutcomeRead, RuntimeError> {
        let channel = self.admission(hello)?;
        if let RequestAddress::Project { project } | RequestAddress::Space { project, .. } = address
            && project != &channel.project
        {
            return Err(RuntimeError::AddressDenied);
        }
        let route = routing::interface_operation(hello.projection, operation, |capability| {
            hello.capabilities.contains(&capability)
        })?;
        if route.kind != Kind::Create {
            return Err(RuntimeError::AddressDenied);
        }
        crate::outcomes::admit_key(operation, key, hello.instance_id)?;
        Ok(OutcomeRead {
            address: address.clone(),
            operation: route.name,
            key,
            delivery: Delivery(channel.clone()),
        })
    }

    /// The adapter resolves an issued Space key. Only the relative document
    /// path crosses the channel alongside the project and Space identifiers.
    pub fn read_page(
        &self,
        hello: &ServerHello,
        space_id: Option<String>,
        path: String,
    ) -> Result<PageRead, RuntimeError> {
        let channel = self.admission(hello)?;
        let route = operations::read_page;
        if !channel.pages {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        Ok(PageRead {
            address: RequestAddress::Space {
                project: channel.project.clone(),
                space_id,
            },
            operation: route.name,
            params: Map::from_iter([("path".into(), Value::String(path))]),
            delivery: Delivery(channel.clone()),
        })
    }

    /// The same fence applies to data and to errors from a retired channel.
    pub fn deliver<T>(
        &self,
        delivery: Delivery,
        result: Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        if !self.retired
            && self
                .channel
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &delivery.0))
        {
            result
        } else {
            Err(RuntimeError::RuntimeRestarted)
        }
    }
}

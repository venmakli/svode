//! An interface session belongs to one recipient's selection. Replacing the
//! selection creates a new session, even when the same copy is opened again.

use std::sync::Arc;

use serde_json::{Map, Value};
use svode_protocol::{
    CallerIdentity, ProjectAddress, Projection, RequestAddress, RuntimeError, ServerHello,
    routing::operations,
};
use uuid::Uuid;

#[derive(Default)]
pub struct Session {
    channel: Option<Arc<Admission>>,
    retired: bool,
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
pub struct Delivery(Arc<Admission>);

pub struct PageRead {
    pub address: RequestAddress,
    pub operation: &'static str,
    pub params: Map<String, Value>,
    pub delivery: Delivery,
}

impl Session {
    pub fn generation(&self) -> u64 {
        self.channel
            .as_ref()
            .map_or(0, |channel| channel.generation)
    }

    /// Invalidate delivery immediately, retaining the pinned participant
    /// and generation for reconnect.
    pub fn retire(&mut self) {
        self.retired = true;
    }

    /// Check the authenticated replacement before retiring a working channel.
    pub fn validate(
        &self,
        project: &ProjectAddress,
        hello: &ServerHello,
    ) -> Result<(), RuntimeError> {
        if hello.projection != Projection::Interface
            || project.machine_id != hello.machine.id
            || self.channel.as_ref().is_some_and(|prior| {
                prior.project != *project
                    || prior.caller.participant_id != hello.caller.participant_id
            })
        {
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
        self.retired = false;
        Ok(())
    }

    /// The adapter resolves an issued Space key. Only the relative document
    /// path crosses the channel alongside the project and Space identifiers.
    pub fn read_page(
        &self,
        hello: &ServerHello,
        space_id: Option<String>,
        path: String,
    ) -> Result<PageRead, RuntimeError> {
        let channel = self
            .channel
            .as_ref()
            .filter(|_| !self.retired)
            .ok_or(RuntimeError::RuntimeUnavailable)?;
        self.validate(&channel.project, hello)?;
        if channel.instance != hello.instance_id || channel.caller != hello.caller {
            return Err(RuntimeError::RuntimeRestarted);
        }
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

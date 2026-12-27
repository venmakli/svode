//! One recipient's declarations survive a channel replacement. Confirmations
//! belong to exactly one admission. Space keys are opaque renderer references.
use std::collections::{BTreeMap, VecDeque};

use serde_json::{Map, Value};
use svode_protocol::{
    Capability, RequestAddress, RuntimeError, SignalNotification, routing::operations,
};

#[derive(Default)]
pub struct Interests {
    declared: BTreeMap<Scope, RequestAddress>,
    watched: BTreeMap<String, (RequestAddress, bool)>,
    confirmed: Confirmed,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Scope {
    ExecutionHost,
    Project,
    Space(String),
}

#[derive(Default, Clone)]
pub struct Confirmed {
    signals: Vec<(RequestAddress, Capability)>,
    trees: Vec<(RequestAddress, bool)>,
    unavailable: Vec<RequestAddress>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Subscribe(RequestAddress, Capability, bool),
    Watch(RequestAddress, Option<bool>),
    Snapshot(RequestAddress),
}

pub enum Effect {
    Interest(RequestAddress, Capability, bool),
    Call(RequestAddress, &'static str, Map<String, Value>),
}

impl Change {
    pub fn effect(&self) -> Effect {
        match self {
            Self::Subscribe(target, capability, enabled) => {
                Effect::Interest(target.clone(), *capability, *enabled)
            }
            Self::Snapshot(target) => {
                Effect::Call(target.clone(), operations::list_spaces.name, Map::new())
            }
            Self::Watch(target, Some(files)) => Effect::Call(
                target.clone(),
                operations::watch_space.name,
                Map::from_iter([("watchFiles".into(), Value::Bool(*files))]),
            ),
            Self::Watch(target, None) => {
                Effect::Call(target.clone(), operations::unwatch_space.name, Map::new())
            }
        }
    }
}

impl<K: crate::project::Keys> crate::project::Project<'_, K> {
    pub fn tree_watch(
        &self,
        route: svode_protocol::routing::OperationRouting,
        target: &RequestAddress,
        params: &Map<String, Value>,
    ) -> Result<Option<(String, bool)>, RuntimeError> {
        if route.name != operations::watch_space.name {
            return Ok(None);
        }
        let space = self.space_path(target).ok_or(RuntimeError::AddressDenied)?;
        let files = params
            .get("watchFiles")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        Ok(Some((space, files)))
    }
}

impl Interests {
    pub fn candidate(&self, joining: bool) -> Confirmed {
        if joining {
            Confirmed::default()
        } else {
            self.confirmed.clone()
        }
    }

    pub fn declare(&mut self, scope: Scope, target: Option<RequestAddress>) {
        if let Some(target) = target {
            self.confirmed.unavailable.retain(|other| other != &target);
            self.declared.insert(scope, target);
        } else {
            self.declared.remove(&scope);
        }
    }

    pub fn watch(&mut self, key: String, watch: Option<(RequestAddress, bool)>) {
        if let Some(watch) = watch {
            self.confirmed.unavailable.retain(|other| other != &watch.0);
            self.watched.insert(key, watch);
        } else {
            self.watched.remove(&key);
        }
    }

    pub fn watched(&self) -> impl Iterator<Item = &String> {
        self.watched.keys()
    }

    pub fn confirmed(&self) -> &Confirmed {
        &self.confirmed
    }

    pub fn retire(&mut self) {
        self.confirmed = Confirmed::default();
    }

    /// The caller commits only the acknowledgements of a successfully
    /// hydrated channel. A failed candidate cannot affect the live admission.
    pub fn commit(&mut self, confirmed: Confirmed) {
        self.confirmed = confirmed;
    }

    pub fn changes(
        &self,
        joining: bool,
        project: RequestAddress,
        supported: &[Capability],
        local_home: bool,
    ) -> Vec<Change> {
        use Capability::*;
        let empty = Confirmed::default();
        let current = if joining { &empty } else { &self.confirmed };
        let mut wanted = Confirmed::default();
        let mut add = |target: &RequestAddress, capabilities: &[Capability]| {
            for &capability in capabilities {
                if supported.contains(&capability)
                    && !(local_home && capability == Variables)
                    && !wanted.contains(target, capability)
                {
                    wanted.signals.push((target.clone(), capability));
                }
            }
        };
        // Project membership is required even without explicit listeners.
        add(
            &project,
            &[
                ProjectDetails,
                ContentSource,
                Git,
                AppProcess,
                Actors,
                AgentContext,
                RoutineDefinitions,
                Storage,
                Navigation,
                PersonalViewQuery,
            ],
        );
        add(&RequestAddress::Host, &[RepositoryAccess]);
        for target in self
            .declared
            .values()
            .chain(self.watched.values().map(|(target, _)| target))
        {
            match target {
                RequestAddress::Host => add(target, &[DeviceAgents, Mcp, Variables]),
                RequestAddress::Space { .. } => add(
                    target,
                    &[
                        Pages,
                        Git,
                        Attachments,
                        Actors,
                        AgentContext,
                        RoutineDefinitions,
                        Storage,
                        PersonalViewQuery,
                    ],
                ),
                RequestAddress::Project { .. } => {}
            }
        }
        wanted.trees.extend(self.watched.values().cloned());
        let mut changes = Vec::new();
        for (target, _) in &current.trees {
            if !wanted.trees.iter().any(|(other, _)| other == target) {
                // Keep passive observation when only an explicit scope remains.
                if wanted.contains(target, Pages) {
                    wanted.trees.push((target.clone(), false));
                } else {
                    changes.push(Change::Watch(target.clone(), None));
                }
            }
        }
        for (target, capability) in &current.signals {
            if !wanted.contains(target, *capability) {
                changes.push(Change::Subscribe(target.clone(), *capability, false));
            }
        }
        for (target, capability) in &wanted.signals {
            if !current.unavailable.contains(target) && !current.contains(target, *capability) {
                changes.push(Change::Subscribe(target.clone(), *capability, true));
            }
        }
        for (target, files) in &wanted.trees {
            if !current.unavailable.contains(target)
                && !current.trees.contains(&(target.clone(), *files))
            {
                changes.push(Change::Watch(target.clone(), Some(*files)));
            }
        }
        if joining {
            changes.push(Change::Snapshot(project));
        }
        changes
    }
}

impl Confirmed {
    /// A vanished Space at rejoin does not invalidate the other declarations.
    /// No other failure can be committed as a successful subscription.
    pub fn observe(
        &mut self,
        joining: bool,
        change: Change,
        result: Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        match (result, change) {
            (Ok(()), change) => self.acknowledge(change),
            (
                Err(RuntimeError::AddressDenied),
                Change::Watch(target @ RequestAddress::Space { .. }, _)
                | Change::Subscribe(target @ RequestAddress::Space { .. }, _, _),
            ) if joining => self.unavailable(&target),
            (Err(error), _) => return Err(error),
        }
        Ok(())
    }

    pub fn contains(&self, target: &RequestAddress, capability: Capability) -> bool {
        self.signals
            .iter()
            .any(|(other, cap)| target == other && *cap == capability)
    }

    /// A vanished Space must not break subsequent declarations for another
    /// Space. Retry it on a fresh declaration or on the next channel.
    fn unavailable(&mut self, target: &RequestAddress) {
        if !self.unavailable.contains(target) {
            self.unavailable.push(target.clone());
        }
    }

    fn acknowledge(&mut self, change: Change) {
        match change {
            Change::Snapshot(_) => {}
            Change::Subscribe(target, capability, enabled) => {
                self.signals
                    .retain(|(other, cap)| *other != target || *cap != capability);
                if enabled {
                    self.signals.push((target, capability));
                }
            }
            Change::Watch(target, files) => {
                self.trees.retain(|(other, _)| *other != target);
                if let Some(files) = files {
                    self.trees.push((target, files));
                }
            }
        }
    }
}

pub fn home(supported: &[Capability]) -> impl Iterator<Item = Capability> + '_ {
    use Capability::*;
    [ProjectCatalogue, Variables, Git, DeviceAgents, Mcp]
        .into_iter()
        .filter(|cap| *cap == ProjectCatalogue || supported.contains(cap))
}

/// Buffered per channel while the adapter installs a snapshot. Preserve
/// operation evidence and both relocation stages verbatim. Lag invalidates
/// the entire snapshot, never just the last path.
#[derive(Default)]
pub struct Inbox(VecDeque<SignalNotification>);

impl Inbox {
    pub fn push(&mut self, event: SignalNotification) {
        if matches!(self.0.front(), Some(SignalNotification::Refresh)) {
            return;
        }
        if self.0.len() == 32
            || matches!(event, SignalNotification::Refresh)
            || !event.fits_signal_frame()
        {
            self.0.clear();
            self.0.push_back(SignalNotification::Refresh);
        } else {
            self.0.push_back(event);
        }
    }

    pub fn pop(&mut self) -> Option<SignalNotification> {
        self.0.pop_front()
    }
}

/// Renderer requests can arrive out of order. Scope changes and tree watches
/// have independent lifetimes, even for the same Space. Drop the whole fence
/// when the renderer is replaced.
pub struct Revisions<K>(std::collections::HashMap<K, u64>);

impl<K> Default for Revisions<K> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<K: Eq + std::hash::Hash> Revisions<K> {
    pub fn admit(&mut self, key: K, revision: u64) -> bool {
        let latest = self.0.entry(key).or_default();
        if *latest >= revision {
            return false;
        }
        *latest = revision;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_protocol::ProjectAddress;

    #[test]
    fn watches_share_pages_and_releasing_offline_cannot_resurrect_a_watch() {
        let project = ProjectAddress {
            machine_id: uuid::Uuid::nil(),
            project_id: "A".into(),
        };
        let root = RequestAddress::Project {
            project: project.clone(),
        };
        let space = RequestAddress::Space {
            project,
            space_id: None,
        };
        let mut state = Interests::default();
        let scope = Scope::Space("opaque".into());
        state.declare(scope.clone(), Some(space.clone()));
        state.watch("opaque".into(), Some((space.clone(), true)));
        let plan =
            |state: &Interests| state.changes(false, root.clone(), &[Capability::Pages], false);
        let mut current = Confirmed::default();
        assert_eq!(
            plan(&state),
            vec![
                Change::Subscribe(space.clone(), Capability::Pages, true),
                Change::Watch(space.clone(), Some(true)),
            ]
        );
        for step in plan(&state) {
            current.acknowledge(step);
        }
        state.commit(current.clone());
        state.watch("opaque".into(), None);
        assert_eq!(
            plan(&state),
            vec![Change::Watch(space.clone(), Some(false))]
        );
        for step in plan(&state) {
            current.acknowledge(step);
        }
        state.commit(current);
        assert!(plan(&state).is_empty());
        state.declare(scope, None);
        assert_eq!(
            plan(&state),
            vec![
                Change::Watch(space.clone(), None),
                Change::Subscribe(space, Capability::Pages, false),
            ]
        );
        state.retire();
        assert_eq!(
            state.changes(true, root.clone(), &[Capability::Pages], false),
            vec![Change::Snapshot(root)]
        );
    }

    #[test]
    fn denied_space_is_not_confirmed_or_retried_on_an_unrelated_change() {
        let project = ProjectAddress {
            machine_id: uuid::Uuid::nil(),
            project_id: "A".into(),
        };
        let root = RequestAddress::Project {
            project: project.clone(),
        };
        let space = RequestAddress::Space {
            project,
            space_id: Some("gone".into()),
        };
        let mut state = Interests::default();
        state.watch("gone".into(), Some((space.clone(), true)));
        let mut current = Confirmed::default();
        current.unavailable(&space);
        assert!(!current.contains(&space, Capability::Pages));
        state.commit(current);
        state.declare(Scope::ExecutionHost, Some(RequestAddress::Host));
        assert_eq!(
            state.changes(
                false,
                root.clone(),
                &[Capability::Pages, Capability::DeviceAgents],
                false
            ),
            vec![Change::Subscribe(
                RequestAddress::Host,
                Capability::DeviceAgents,
                true
            )]
        );
        state.watch("gone".into(), Some((space.clone(), true)));
        assert!(
            state
                .changes(false, root, &[Capability::Pages], false)
                .contains(&Change::Watch(space, Some(true)))
        );
    }

    #[test]
    fn renderer_revisions_are_independent_per_registration_and_recipient() {
        let mut one = Revisions::default();
        let mut two = Revisions::default();
        assert!(one.admit("tree", 3));
        assert!(!one.admit("tree", 1));
        assert!(!one.admit("tree", 3));
        assert!(one.admit("scope", 2));
        assert!(two.admit("tree", 1));
    }

    #[test]
    fn own_home_is_the_only_source_of_local_variables() {
        use Capability::*;
        let caps = [Variables, DeviceAgents, Mcp];
        assert_eq!(
            home(&caps).collect::<Vec<_>>(),
            vec![ProjectCatalogue, Variables, DeviceAgents, Mcp]
        );
        let mut state = Interests::default();
        state.declare(Scope::ExecutionHost, Some(RequestAddress::Host));
        let root = RequestAddress::Project {
            project: svode_protocol::ProjectAddress {
                machine_id: uuid::Uuid::nil(),
                project_id: "A".into(),
            },
        };
        let variables = Change::Subscribe(RequestAddress::Host, Variables, true);
        assert!(
            !state
                .changes(true, root.clone(), &caps, true)
                .contains(&variables)
        );
        assert!(state.changes(true, root, &caps, false).contains(&variables));
    }
}

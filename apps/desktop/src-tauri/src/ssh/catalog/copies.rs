//! Explicit associations of the Desktop's registered project copies. These
//! records are navigation preferences, never runtime addressing authority.

use std::{collections::HashSet, sync::Arc};

use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use svode_core::runtime::identity::RuntimeIdentity;
use svode_core::runtime::identity::{CallerIdentity, MachineIdentity};
use svode_runtime::identity::{ProjectAddress, RuntimeHost};
use svode_runtime::project_open::KnownProject;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use super::{Catalog, MachineCatalog};
use crate::ssh::inspection::SshError;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CopyGroup {
    id: Uuid,
    members: Vec<ProjectAddress>,
    #[serde(default)]
    home: Option<ProjectAddress>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sessions: Vec<SessionSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    admissions: Vec<CopyAdmission>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyGroupView {
    pub(crate) admissions: Vec<CopyAdmission>,
    pub(crate) id: Uuid,
    pub(crate) members: Vec<ProjectAddress>,
    pub(crate) home: ProjectAddress,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectCopiesView {
    pub(crate) local_machine_id: Uuid,
    pub(crate) groups: Vec<CopyGroupView>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum CopyMutation {
    Link { copy: ProjectAddress },
    Unlink { copy: ProjectAddress },
    SetHome { copy: ProjectAddress },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyAdmission {
    pub(crate) address: ProjectAddress,
    pub(crate) token: Uuid,
}

/// Last completely read metadata of one physical source. No transcript,
/// draft, channel reference or actionable resource is persisted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSnapshot {
    pub(crate) address: ProjectAddress,
    pub(crate) owner: svode_runtime::agent_sessions::CatalogOwner,
    pub(crate) result: serde_json::Value,
}

/// Facts about this installation for the device-owned associations. A
/// failed local host read is not proof that a saved local copy was removed.
pub(crate) trait CopyFacts {
    fn machine_id(&self) -> Uuid;
    fn participant(&self) -> Uuid;
    fn known_local(&self) -> Result<Option<HashSet<ProjectAddress>>, SshError>;
}

impl CopyFacts for RuntimeHost {
    fn participant(&self) -> Uuid {
        self.identity().owner().participant_id
    }
    fn machine_id(&self) -> Uuid {
        self.identity().machine.id
    }
    fn known_local(&self) -> Result<Option<HashSet<ProjectAddress>>, SshError> {
        Ok(Some(
            self.projects()
                .map_err(SshError::catalog)?
                .spaces
                .into_iter()
                .map(|entry| self.local_project_address(entry.id))
                .collect(),
        ))
    }
}
impl<T: CopyFacts> CopyFacts for Arc<T> {
    fn participant(&self) -> Uuid {
        self.as_ref().participant()
    }
    fn machine_id(&self) -> Uuid {
        self.as_ref().machine_id()
    }
    fn known_local(&self) -> Result<Option<HashSet<ProjectAddress>>, SshError> {
        self.as_ref().known_local()
    }
}

#[derive(Clone)]
pub(crate) enum CopyContext {
    Legacy(Arc<RuntimeHost>),
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        allow(dead_code)
    )]
    Client {
        machine: MachineIdentity,
        caller: CallerIdentity,
        registered: Option<Vec<KnownProject>>,
    },
}

impl CopyFacts for CopyContext {
    fn participant(&self) -> Uuid {
        match self {
            Self::Legacy(host) => host.participant(),
            Self::Client { caller, .. } => caller.participant_id,
        }
    }
    fn machine_id(&self) -> Uuid {
        match self {
            Self::Legacy(host) => host.machine_id(),
            Self::Client { machine, .. } => machine.id,
        }
    }
    fn known_local(&self) -> Result<Option<HashSet<ProjectAddress>>, SshError> {
        match self {
            Self::Legacy(host) => host.known_local(),
            Self::Client { registered, .. } => Ok(registered.as_ref().map(|records| {
                records
                    .iter()
                    .map(|record| record.address.clone())
                    .collect()
            })),
        }
    }
}

impl CopyContext {
    /// A lease needs only the durable device identity and its exact saved
    /// admission tokens. Do not retain a second catalogue snapshot for its
    /// lifetime; confirmed host removals reconcile those tokens in place.
    pub(crate) fn membership_identity(&self) -> Self {
        match self {
            Self::Legacy(host) => Self::Legacy(host.clone()),
            Self::Client {
                machine, caller, ..
            } => Self::Client {
                machine: machine.clone(),
                caller: *caller,
                registered: None,
            },
        }
    }

    pub(crate) fn legacy(&self) -> Option<&Arc<RuntimeHost>> {
        if let Self::Legacy(host) = self {
            Some(host)
        } else {
            None
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn local_record(
        &self,
        address: &ProjectAddress,
    ) -> Result<KnownProject, svode_runtime::RuntimeError> {
        use svode_runtime::RuntimeError;
        if address.machine_id != self.machine_id() {
            return Err(RuntimeError::AddressDenied);
        }
        match self {
            Self::Legacy(host) => {
                let entry = host
                    .resolve_project(address)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                Ok(KnownProject {
                    address: address.clone(),
                    path: entry.path,
                })
            }
            Self::Client {
                registered: Some(records),
                ..
            } => records
                .iter()
                .find(|record| &record.address == address)
                .cloned()
                .ok_or(RuntimeError::AddressDenied),
            Self::Client { .. } => Err(RuntimeError::RemoteConnectionUnavailable),
        }
    }
    pub(crate) fn local_path(
        &self,
        path: &str,
    ) -> Result<KnownProject, svode_runtime::RuntimeError> {
        use svode_runtime::RuntimeError;
        let canonical = std::path::Path::new(path)
            .canonicalize()
            .map_err(|_| RuntimeError::AddressDenied)?;
        let records: Vec<KnownProject> = match self {
            Self::Legacy(host) => host
                .projects()
                .map_err(crate::AppError::from)?
                .spaces
                .into_iter()
                .map(|entry| KnownProject {
                    address: host.local_project_address(entry.id),
                    path: entry.path,
                })
                .collect(),
            Self::Client {
                registered: Some(records),
                ..
            } => records.clone(),
            Self::Client { .. } => return Err(RuntimeError::RemoteConnectionUnavailable),
        };
        let mut matching = records.into_iter().filter(|record| {
            std::path::Path::new(&record.path)
                .canonicalize()
                .ok()
                .as_ref()
                == Some(&canonical)
        });
        let record = matching.next().ok_or(RuntimeError::AddressDenied)?;
        if matching.next().is_some() {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(record)
    }

    /// Passive copy operations can join the already admitted installation;
    /// the device identity is read-only even if the host is stopped.
    pub(crate) async fn read(app: &AppHandle) -> Result<Self, SshError> {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if routes.is_client_only() {
            let config = app.path().app_config_dir().map_err(SshError::catalog)?;
            let (machine, caller) =
                tokio::task::spawn_blocking(move || RuntimeIdentity::read_local(&config))
                    .await
                    .map_err(SshError::catalog)?
                    .map_err(SshError::catalog)?;
            let catalog = app.state::<MachineCatalog>();
            let before = catalog.local_memberships(machine.id)?;
            let registered = routes
                .registered_copy_records(machine.id, caller)
                .await
                .ok();
            if let Some(records) = &registered {
                catalog.reconcile_local_memberships(&before, records)?;
                routes.linked.retire_unlinked(app);
            }
            return Ok(Self::Client {
                machine,
                caller,
                registered,
            });
        }
        let host = app
            .state::<crate::runtime::identity::EmbeddedHost>()
            .get()
            .await
            .map_err(SshError::catalog)?
            .clone();
        Ok(Self::Legacy(host))
    }
}

fn refusal(message: &str) -> SshError {
    SshError::new("PROJECT_COPY_CONFLICT", message)
}

impl CopyGroupView {
    pub(crate) fn admission(&self, address: &ProjectAddress) -> Uuid {
        self.admissions
            .iter()
            .find(|entry| &entry.address == address)
            .map_or(Uuid::nil(), |entry| entry.token)
    }
}
impl CopyGroup {
    fn admission(&self, address: &ProjectAddress) -> Uuid {
        self.admissions
            .iter()
            .find(|entry| &entry.address == address)
            .map_or(Uuid::nil(), |entry| entry.token)
    }

    fn effective_home(&self, machine: Uuid) -> &ProjectAddress {
        self.home
            .as_ref()
            .filter(|home| self.members.contains(home))
            .or_else(|| self.members.iter().find(|copy| copy.machine_id == machine))
            .unwrap_or(&self.members[0])
    }
}

/// Actual registry removal (not an unavailable connection or missing folder)
/// detaches only the exact removed copy's client preference.
pub(super) fn remove_copies(groups: &mut Vec<CopyGroup>, remove: impl Fn(&ProjectAddress) -> bool) {
    for group in groups.iter_mut() {
        group.members.retain(|copy| !remove(copy));
        group
            .sessions
            .retain(|snapshot| group.members.contains(&snapshot.address));
        group
            .admissions
            .retain(|entry| group.members.contains(&entry.address));
        if group.home.as_ref().is_some_and(&remove) {
            group.home = None;
        }
    }
    groups.retain(|group| group.members.len() > 1);
}

impl Catalog {
    pub(super) fn validate_copy_groups(&self) -> Result<(), SshError> {
        let mut ids = HashSet::new();
        let mut addresses = HashSet::new();
        for group in &self.copy_groups {
            let mut machines = HashSet::new();
            let mut cached = HashSet::new();
            let mut linked = HashSet::new();
            if group.sessions.iter().any(|snapshot| {
                !group.members.contains(&snapshot.address)
                    || snapshot.owner.machine_id != snapshot.address.machine_id
                    || !cached.insert(&snapshot.address)
            }) || group.admissions.iter().any(|entry| {
                !group.members.contains(&entry.address)
                    || !linked.insert(&entry.address)
                    || entry.token == Uuid::nil()
            }) {
                return Err(refusal(
                    "The saved session source associations are inconsistent.",
                ));
            }
            if !ids.insert(group.id)
                || group.members.len() < 2
                || group
                    .home
                    .as_ref()
                    .is_some_and(|home| !group.members.contains(home))
                || group
                    .members
                    .iter()
                    .any(|copy| !machines.insert(copy.machine_id) || !addresses.insert(copy))
            {
                return Err(refusal(
                    "The saved project copy associations are inconsistent.",
                ));
            }
        }
        Ok(())
    }

    fn known_copies(&self, host: &impl CopyFacts) -> Result<HashSet<ProjectAddress>, SshError> {
        let mut copies = host.known_local()?.unwrap_or_else(|| {
            self.copy_groups
                .iter()
                .flat_map(|group| group.members.iter())
                .filter(|address| address.machine_id == host.machine_id())
                .cloned()
                .collect()
        });
        copies.extend(
            self.projects
                .iter()
                .filter(|project| {
                    project.address.machine_id != host.machine_id()
                        && self
                            .machines
                            .iter()
                            .any(|machine| machine.machine.id == project.address.machine_id)
                })
                .map(|project| project.address.clone()),
        );
        Ok(copies)
    }

    fn copy_view(&self, host: &impl CopyFacts) -> Result<ProjectCopiesView, SshError> {
        let local_machine_id = host.machine_id();
        let known = self.known_copies(host)?;
        let mut groups = self.copy_groups.clone();
        remove_copies(&mut groups, |copy| !known.contains(copy));
        Ok(ProjectCopiesView {
            local_machine_id,
            groups: groups
                .into_iter()
                .map(|group| CopyGroupView {
                    id: group.id,
                    home: group.effective_home(local_machine_id).clone(),
                    members: group.members,
                    admissions: group.admissions,
                })
                .collect(),
        })
    }

    fn update_copies(
        &mut self,
        host: &impl CopyFacts,
        origin: ProjectAddress,
        mutation: CopyMutation,
    ) -> Result<ProjectCopiesView, SshError> {
        let known = self.known_copies(host)?;
        // A registry removal may have completed while the Desktop was closed.
        // Never revive an address by a later edit. Offline snapshots remain known.
        remove_copies(&mut self.copy_groups, |copy| !known.contains(copy));
        if !known.contains(&origin) {
            return Err(refusal(
                "The original project copy is no longer registered.",
            ));
        }
        let group = self
            .copy_groups
            .iter()
            .position(|group| group.members.contains(&origin));
        match mutation {
            CopyMutation::Link { copy } => {
                if (origin.machine_id == host.machine_id() || copy.machine_id == host.machine_id())
                    && host.known_local()?.is_none()
                {
                    return Err(refusal("The local project catalogue is unavailable."));
                }
                if !known.contains(&copy) || origin.machine_id == copy.machine_id {
                    return Err(refusal("Choose a registered project on another machine."));
                }
                let existing = self
                    .copy_groups
                    .iter()
                    .position(|group| group.members.contains(&copy));
                if existing.is_some() && existing != group {
                    return Err(refusal(
                        "The selected copy is already linked to another project.",
                    ));
                }
                if let Some(index) = group {
                    let group = &mut self.copy_groups[index];
                    if !group.members.contains(&copy) {
                        if group
                            .members
                            .iter()
                            .any(|member| member.machine_id == copy.machine_id)
                        {
                            return Err(refusal(
                                "This project already has a copy on that machine.",
                            ));
                        }
                        group.admissions.push(CopyAdmission {
                            address: copy.clone(),
                            token: Uuid::new_v4(),
                        });
                        group.members.push(copy);
                    }
                } else {
                    self.copy_groups.push(CopyGroup {
                        id: Uuid::new_v4(),
                        admissions: vec![
                            CopyAdmission {
                                address: origin.clone(),
                                token: Uuid::new_v4(),
                            },
                            CopyAdmission {
                                address: copy.clone(),
                                token: Uuid::new_v4(),
                            },
                        ],
                        members: vec![origin, copy],
                        home: None,
                        sessions: Vec::new(),
                    });
                }
            }
            CopyMutation::Unlink { copy } => {
                if !group.is_some_and(|index| self.copy_groups[index].members.contains(&copy)) {
                    return Err(refusal("The selected copy is not linked to this project."));
                }
                remove_copies(&mut self.copy_groups, |member| member == &copy);
            }
            CopyMutation::SetHome { copy } => {
                let Some(group) = group.map(|index| &mut self.copy_groups[index]) else {
                    return Err(refusal("This project has only one copy."));
                };
                if !group.members.contains(&copy) {
                    return Err(refusal("The selected copy is not linked to this project."));
                }
                group.home = Some(copy);
            }
        }
        self.copy_view(host)
    }
}

impl MachineCatalog {
    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    fn local_memberships(
        &self,
        machine: Uuid,
    ) -> Result<Vec<(Uuid, ProjectAddress, Uuid)>, SshError> {
        let _guard = self.lock.lock().unwrap();
        let catalog = self.read()?;
        Ok(catalog
            .copy_groups
            .iter()
            .flat_map(|group| {
                group
                    .members
                    .iter()
                    .filter(move |member| member.machine_id == machine)
                    .map(move |member| (group.id, member.clone(), group.admission(member)))
            })
            .collect())
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
    fn reconcile_local_memberships(
        &self,
        before: &[(Uuid, ProjectAddress, Uuid)],
        records: &[KnownProject],
    ) -> Result<(), SshError> {
        let missing: Vec<_> = before
            .iter()
            .filter(|(_, address, _)| !records.iter().any(|record| &record.address == address))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let _guard = self.lock.lock().unwrap();
        let mut catalog = self.read()?;
        let remove: HashSet<_> = missing
            .into_iter()
            .filter(|(group_id, address, admission)| {
                catalog.copy_groups.iter().any(|group| {
                    group.id == *group_id
                        && group.members.contains(address)
                        && group.admission(address) == *admission
                })
            })
            .map(|(_, address, _)| address.clone())
            .collect();
        if remove.is_empty() {
            return Ok(());
        }
        remove_copies(&mut catalog.copy_groups, |address| remove.contains(address));
        catalog.validate_copy_groups()?;
        svode_core::variables::files::atomic_write(
            &self.file,
            &serde_json::to_value(catalog).map_err(SshError::catalog)?,
        )
        .map_err(SshError::catalog)
    }

    pub(crate) fn project_copies(
        &self,
        host: &impl CopyFacts,
    ) -> Result<ProjectCopiesView, SshError> {
        let _guard = self.lock.lock().unwrap();
        self.read()?.copy_view(host)
    }

    pub(crate) fn linked_member(
        &self,
        host: &impl CopyFacts,
        group_id: Uuid,
        origin: &ProjectAddress,
        target: &ProjectAddress,
        origin_admission: Uuid,
        target_admission: Uuid,
    ) -> Result<(), SshError> {
        let catalog = self.project_copies(host)?;
        if catalog.groups.iter().any(|group| {
            group.id == group_id
                && group.members.contains(origin)
                && group.members.contains(target)
                && group.admission(origin) == origin_admission
                && group.admission(target) == target_admission
        }) {
            Ok(())
        } else {
            Err(refusal("The source project is no longer linked."))
        }
    }

    /// Final client-side publication may not cross an actual unlink or
    /// relink. Hold the canonical association owner for this synchronous
    /// action, without introducing a second membership map.
    pub(crate) fn with_linked_member<T>(
        &self,
        host: &impl CopyFacts,
        group_id: Uuid,
        origin: &ProjectAddress,
        target: &ProjectAddress,
        origin_admission: Uuid,
        target_admission: Uuid,
        action: impl FnOnce() -> Result<T, svode_runtime::RuntimeError>,
    ) -> Result<T, svode_runtime::RuntimeError> {
        let _guard = self.lock.lock().unwrap();
        let catalog = self
            .read()
            .map_err(|_| svode_runtime::RuntimeError::AddressDenied)?;
        let known = catalog
            .known_copies(host)
            .map_err(|_| svode_runtime::RuntimeError::AddressDenied)?;
        if !known.contains(origin)
            || !known.contains(target)
            || !catalog.copy_groups.iter().any(|group| {
                group.id == group_id
                    && group.members.contains(origin)
                    && group.members.contains(target)
                    && group.admission(origin) == origin_admission
                    && group.admission(target) == target_admission
            })
        {
            return Err(svode_runtime::RuntimeError::AddressDenied);
        }
        action()
    }

    pub(crate) fn session_snapshot(
        &self,
        host: &impl CopyFacts,
        group_id: Uuid,
        origin: &ProjectAddress,
        target: &ProjectAddress,
        origin_admission: Uuid,
        target_admission: Uuid,
    ) -> Result<Option<SessionSnapshot>, SshError> {
        let _guard = self.lock.lock().unwrap();
        let catalog = self.read()?;
        let known = catalog.known_copies(host)?;
        let group = catalog
            .copy_groups
            .iter()
            .find(|group| {
                group.id == group_id
                    && group.members.contains(origin)
                    && group.members.contains(target)
                    && known.contains(origin)
                    && known.contains(target)
                    && group.admission(origin) == origin_admission
                    && group.admission(target) == target_admission
            })
            .ok_or_else(|| refusal("The source project is no longer linked."))?;
        Ok(group
            .sessions
            .iter()
            .find(|snapshot| &snapshot.address == target)
            .cloned())
    }

    pub(crate) fn retire_session_snapshot(
        &self,
        host: &impl CopyFacts,
        group_id: Uuid,
        origin: &ProjectAddress,
        target: &ProjectAddress,
        origin_admission: Uuid,
        target_admission: Uuid,
        owner: Option<svode_runtime::agent_sessions::CatalogOwner>,
    ) -> Result<(), SshError> {
        self.change(|catalog| {
            let known = catalog.known_copies(host)?;
            let group = catalog
                .copy_groups
                .iter_mut()
                .find(|group| {
                    group.id == group_id
                        && group.members.contains(origin)
                        && group.members.contains(target)
                        && known.contains(origin)
                        && known.contains(target)
                        && group.admission(origin) == origin_admission
                        && group.admission(target) == target_admission
                })
                .ok_or_else(|| refusal("The source project is no longer linked."))?;
            // A newly authenticated participant invalidates the old owner's
            // metadata even if its first list is incomplete. An explicit
            // admission denial invalidates any last-source proof.
            group
                .sessions
                .retain(|snapshot| &snapshot.address != target || owner == Some(snapshot.owner));
            Ok(())
        })
    }

    pub(crate) fn save_session_snapshot(
        &self,
        host: &impl CopyFacts,
        group_id: Uuid,
        origin: &ProjectAddress,
        mut snapshot: SessionSnapshot,
        origin_admission: Uuid,
        target_admission: Uuid,
    ) -> Result<(), SshError> {
        self.change(|catalog| {
            let known = catalog.known_copies(host)?;
            let group = catalog
                .copy_groups
                .iter_mut()
                .find(|group| {
                    group.id == group_id
                        && group.members.contains(origin)
                        && group.members.contains(&snapshot.address)
                        && known.contains(origin)
                        && known.contains(&snapshot.address)
                        && group.admission(origin) == origin_admission
                        && group.admission(&snapshot.address) == target_admission
                })
                .ok_or_else(|| refusal("The source project is no longer linked."))?;
            if group.sessions.iter().any(|stored| {
                stored.address == snapshot.address
                    && stored.owner == snapshot.owner
                    && stored.result["generatedAt"].as_str()
                        > snapshot.result["generatedAt"].as_str()
            }) {
                return Ok(());
            }
            // Complete evidence is source-specific: a provider no longer
            // present in today's report cannot prove its prior sessions gone.
            if let Some(previous) = group
                .sessions
                .iter()
                .find(|stored| stored.address == snapshot.address && stored.owner == snapshot.owner)
            {
                let answered: HashSet<_> = snapshot.result["sources"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|report| report["status"] == "ok")
                    .filter_map(|report| report["source"].as_str().map(str::to_owned))
                    .collect();
                if let Some(rows) = snapshot.result["sessions"].as_array_mut() {
                    let seen: HashSet<_> = rows
                        .iter()
                        .filter_map(|row| row["id"].as_str().map(str::to_owned))
                        .collect();
                    for row in previous.result["sessions"].as_array().into_iter().flatten() {
                        if row["id"].as_str().is_some_and(|id| !seen.contains(id))
                            && row["source"]
                                .as_str()
                                .is_some_and(|source| !answered.contains(source))
                        {
                            let mut retained = row.clone();
                            retained["sourceUnavailable"] = serde_json::json!(true);
                            retained["sourceConfirmedAt"] = row
                                .get("sourceConfirmedAt")
                                .cloned()
                                .unwrap_or_else(|| previous.result["generatedAt"].clone());
                            rows.push(retained);
                        }
                    }
                }
            }
            group
                .sessions
                .retain(|stored| stored.address != snapshot.address);
            group.sessions.push(snapshot);
            Ok(())
        })
    }

    /// Accept the authenticated read-only snapshot and its explicit association
    /// together. A failed link leaves the saved catalog unchanged.
    pub(crate) fn save_linked_project(
        &self,
        host: &impl CopyFacts,
        origin: ProjectAddress,
        address: ProjectAddress,
        mut snapshot: svode_runtime::projects::SpaceInfo,
        admit: impl FnOnce() -> Result<(), SshError>,
    ) -> Result<ProjectCopiesView, SshError> {
        if address.machine_id == host.machine_id() || snapshot.id != address.project_id {
            return Err(refusal("The host returned a different project copy."));
        }
        let key = crate::runtime::copy_address::project_key(&address);
        snapshot.id = key.clone();
        snapshot.path = key;
        self.change(|catalog| {
            admit()?;
            if !catalog
                .machines
                .iter()
                .any(|machine| machine.machine.id == address.machine_id)
            {
                return Err(refusal(
                    "The machine is no longer registered on this Desktop.",
                ));
            }
            catalog.projects.retain(|item| item.address != address);
            catalog.projects.push(super::SavedProject {
                address: address.clone(),
                snapshot,
            });
            catalog.update_copies(host, origin, CopyMutation::Link { copy: address })
        })
    }

    pub(crate) fn mutate_copies(
        &self,
        host: &impl CopyFacts,
        origin: ProjectAddress,
        mutation: CopyMutation,
    ) -> Result<ProjectCopiesView, SshError> {
        self.change(|catalog| catalog.update_copies(host, origin, mutation))
    }
}

#[tauri::command]
pub(crate) async fn linked_project_copies(app: AppHandle) -> Result<ProjectCopiesView, SshError> {
    let host = CopyContext::read(&app).await?;
    tokio::task::spawn_blocking(move || app.state::<MachineCatalog>().project_copies(&host))
        .await
        .map_err(SshError::catalog)?
}

#[tauri::command]
pub(crate) async fn update_linked_project_copies(
    app: AppHandle,
    origin: ProjectAddress,
    mutation: CopyMutation,
) -> Result<ProjectCopiesView, SshError> {
    let host = CopyContext::read(&app).await?;
    let handle = app.clone();
    let owner = host.clone();
    let result = tokio::task::spawn_blocking(move || {
        handle
            .state::<MachineCatalog>()
            .mutate_copies(&owner, origin, mutation)
    })
    .await
    .map_err(SshError::catalog)??;
    app.state::<crate::runtime::remote::RemoteRoutes>()
        .linked
        .retire_unlinked(&app);
    app.state::<crate::runtime::RuntimeSignals>().publish(
        &svode_runtime::signals::Signal::Project(
            svode_runtime::signals::ProjectSignal::RegistryChanged(()),
        ),
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_core::project::{registry, scaffold};

    #[test]
    fn confirmed_local_absence_retires_only_the_membership_that_was_read() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = MachineCatalog::new(dir.path());
        let machine = MachineIdentity {
            id: Uuid::new_v4(),
            name: "Local".into(),
        };
        let caller = CallerIdentity {
            participant_id: Uuid::new_v4(),
            device_id: Uuid::new_v4(),
        };
        let local = ProjectAddress {
            machine_id: machine.id,
            project_id: "same".into(),
        };
        let other = MachineIdentity {
            id: Uuid::new_v4(),
            name: "Remote".into(),
        };
        let remote = ProjectAddress {
            machine_id: other.id,
            project_id: "same".into(),
        };
        let offline = CopyContext::Client {
            machine: machine.clone(),
            caller,
            registered: None,
        };
        let context = CopyContext::Client {
            machine,
            caller,
            registered: Some(vec![KnownProject {
                address: local.clone(),
                path: "/fixture".into(),
            }]),
        };
        catalog.save_machine(other, "fixture".into()).unwrap();
        let snapshot:svode_runtime::projects::SpaceInfo=serde_json::from_value(serde_json::json!({"id":"same","name":"Fixture","icon":"","description":"","path":"/remote","hasSpaces":false,"lastOpened":null,"status":"ready"})).unwrap();
        catalog
            .save_project(remote.clone(), snapshot.clone())
            .unwrap();
        assert!(
            catalog
                .mutate_copies(
                    &offline,
                    local.clone(),
                    CopyMutation::Link {
                        copy: remote.clone()
                    }
                )
                .is_err()
        );
        let group = catalog
            .save_linked_project(
                &context,
                local.clone(),
                remote.clone(),
                snapshot.clone(),
                || Ok(()),
            )
            .unwrap()
            .groups
            .remove(0);
        assert_eq!(
            catalog.project_copies(&offline).unwrap().groups[0].id,
            group.id
        );
        let prior = catalog.local_memberships(local.machine_id).unwrap();
        catalog
            .mutate_copies(
                &offline,
                local.clone(),
                CopyMutation::Unlink {
                    copy: remote.clone(),
                },
            )
            .unwrap();
        let renewed = catalog
            .save_linked_project(&context, local.clone(), remote.clone(), snapshot, || Ok(()))
            .unwrap()
            .groups
            .remove(0);
        catalog.reconcile_local_memberships(&prior, &[]).unwrap();
        assert_eq!(
            catalog.project_copies(&offline).unwrap().groups[0].id,
            renewed.id
        );
        let current = catalog.local_memberships(local.machine_id).unwrap();
        catalog.reconcile_local_memberships(&current, &[]).unwrap();
        assert!(catalog.project_copies(&offline).unwrap().groups.is_empty());
        assert!(
            catalog
                .saved_project(&crate::runtime::copy_address::project_key(&remote))
                .is_ok()
        );
    }

    #[test]
    fn persisted_groups_reject_overlapping_addresses_or_duplicates() {
        let a = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "same".into(),
        };
        let b = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "same".into(),
        };
        let c = ProjectAddress {
            machine_id: Uuid::new_v4(),
            project_id: "same".into(),
        };
        let mut catalog = Catalog::default();
        catalog.copy_groups.push(CopyGroup {
            id: Uuid::new_v4(),
            members: vec![a.clone(), b.clone()],
            home: Some(a.clone()),
            sessions: Vec::new(),
            admissions: Vec::new(),
        });
        assert!(catalog.validate_copy_groups().is_ok());
        catalog.copy_groups.push(CopyGroup {
            id: Uuid::new_v4(),
            members: vec![b.clone(), c.clone()],
            home: None,
            sessions: Vec::new(),
            admissions: Vec::new(),
        });
        assert!(catalog.validate_copy_groups().is_err());
        catalog.copy_groups.pop();
        catalog.copy_groups[0].members.push(ProjectAddress {
            machine_id: a.machine_id,
            project_id: "fork".into(),
        });
        assert!(catalog.validate_copy_groups().is_err());
        catalog.copy_groups[0].members.pop();
        catalog.copy_groups[0].home = Some(c);
        assert!(catalog.validate_copy_groups().is_err());
    }

    #[test]
    fn linked_session_snapshots_are_durable_and_exactly_retired() {
        let desktop = tempfile::tempdir().unwrap();
        let remote_b = tempfile::tempdir().unwrap();
        let remote_c = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let c = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(desktop.path()).unwrap();
        let hb = RuntimeHost::open(remote_b.path()).unwrap();
        let hc = RuntimeHost::open(remote_c.path()).unwrap();
        for (owner, root) in [(&host, &a), (&hb, &b), (&hc, &c)] {
            scaffold::scaffold(root.path(), "Project", "", "", scaffold::Storage::Own).unwrap();
            registry::add(owner.config_dir(), "same", root.path().to_str().unwrap()).unwrap();
        }
        let aa = host.local_project_address("same".into());
        let bb = hb.local_project_address("same".into());
        let cc = hc.local_project_address("same".into());
        let catalog = MachineCatalog::new(desktop.path());
        for (other, copy) in [(&hb, &bb), (&hc, &cc)] {
            catalog
                .save_machine(other.identity().machine.clone(), "fixture".into())
                .unwrap();
            catalog
                .save_linked_project(
                    &host,
                    aa.clone(),
                    copy.clone(),
                    svode_runtime::project_provisioning::listed_project_info(
                        &other.resolve_project(copy).unwrap(),
                    ),
                    || Ok(()),
                )
                .unwrap();
        }
        let group = catalog.project_copies(&host).unwrap().groups.remove(0);
        let owner = svode_runtime::agent_sessions::CatalogOwner::for_host(&hb);
        let save = |address: ProjectAddress, owner, result| SessionSnapshot {
            address,
            owner,
            result,
        };
        let result = serde_json::json!({"generatedAt":"2026-12-01T00:00:00Z","sessions":[{"id":"same-native"}]});
        catalog
            .save_session_snapshot(
                &host,
                group.id,
                &aa,
                save(bb.clone(), owner, result.clone()),
                group.admission(&aa),
                group.admission(&bb),
            )
            .unwrap();
        catalog
            .save_session_snapshot(
                &host,
                group.id,
                &aa,
                save(
                    cc.clone(),
                    svode_runtime::agent_sessions::CatalogOwner::for_host(&hc),
                    result.clone(),
                ),
                group.admission(&aa),
                group.admission(&cc),
            )
            .unwrap();
        let reopened = MachineCatalog::new(desktop.path());
        assert_eq!(
            reopened
                .session_snapshot(
                    &host,
                    group.id,
                    &aa,
                    &bb,
                    group.admission(&aa),
                    group.admission(&bb)
                )
                .unwrap()
                .unwrap()
                .result,
            result
        );
        assert!(
            reopened
                .save_session_snapshot(
                    &host,
                    group.id,
                    &aa,
                    save(
                        bb.clone(),
                        svode_runtime::agent_sessions::CatalogOwner::for_host(&hc),
                        result.clone()
                    ),
                    group.admission(&aa),
                    group.admission(&bb)
                )
                .is_err()
        );
        reopened
            .mutate_copies(&host, aa.clone(), CopyMutation::Unlink { copy: bb.clone() })
            .unwrap();
        assert!(
            reopened
                .session_snapshot(
                    &host,
                    group.id,
                    &aa,
                    &bb,
                    group.admission(&aa),
                    group.admission(&bb)
                )
                .is_err()
        );
        assert!(
            reopened
                .session_snapshot(
                    &host,
                    group.id,
                    &aa,
                    &cc,
                    group.admission(&aa),
                    group.admission(&cc)
                )
                .unwrap()
                .is_some()
        );
        let linked = reopened
            .mutate_copies(&host, aa.clone(), CopyMutation::Link { copy: bb.clone() })
            .unwrap()
            .groups
            .remove(0);
        assert_eq!(linked.id, group.id);
        assert_eq!(linked.admission(&cc), group.admission(&cc));
        assert_ne!(linked.admission(&bb), group.admission(&bb));
        assert!(
            reopened
                .linked_member(
                    &host,
                    group.id,
                    &aa,
                    &bb,
                    group.admission(&aa),
                    group.admission(&bb)
                )
                .is_err()
        );
        assert!(
            reopened
                .session_snapshot(
                    &host,
                    linked.id,
                    &aa,
                    &bb,
                    linked.admission(&aa),
                    linked.admission(&bb)
                )
                .unwrap()
                .is_none()
        );
        assert!(
            reopened
                .save_session_snapshot(
                    &host,
                    group.id,
                    &aa,
                    save(bb, owner, result),
                    group.admission(&aa),
                    group.admission(&hb.local_project_address("same".into()))
                )
                .is_err()
        ); // A new participant's partial read retires the old complete proof;
        // a subsequent transport failure must have no metadata to recover.
        let address = hb.local_project_address("same".into());
        let old = SessionSnapshot {
            address: address.clone(),
            owner,
            result: serde_json::json!({"generatedAt":"2026-12-01T00:00:00Z"}),
        };
        reopened
            .save_session_snapshot(
                &host,
                linked.id,
                &aa,
                old,
                linked.admission(&aa),
                linked.admission(&address),
            )
            .unwrap();
        let replacement = svode_runtime::agent_sessions::CatalogOwner {
            machine_id: address.machine_id,
            participant_id: Uuid::new_v4(),
        };
        reopened
            .retire_session_snapshot(
                &host,
                linked.id,
                &aa,
                &address,
                linked.admission(&aa),
                linked.admission(&address),
                Some(replacement),
            )
            .unwrap();
        assert!(
            MachineCatalog::new(desktop.path())
                .session_snapshot(
                    &host,
                    linked.id,
                    &aa,
                    &address,
                    linked.admission(&aa),
                    linked.admission(&address)
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn explicit_links_use_distinct_machine_registration_and_preserve_files() {
        let desktop = tempfile::tempdir().unwrap();
        let local_project = tempfile::tempdir().unwrap();
        let fork = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let remote_config = tempfile::tempdir().unwrap();
        for (project, body) in [
            (&local_project, "Local"),
            (&fork, "Fork"),
            (&remote, "Server"),
        ] {
            scaffold::scaffold(project.path(), "Plan", "", "", scaffold::Storage::Own).unwrap();
            std::fs::write(project.path().join("README.md"), body).unwrap();
        }
        let host = RuntimeHost::open(desktop.path()).unwrap();
        let remote_host = RuntimeHost::open(remote_config.path()).unwrap();
        let id = "same-id";
        registry::add(desktop.path(), id, local_project.path().to_str().unwrap()).unwrap();
        registry::add(desktop.path(), "fork-id", fork.path().to_str().unwrap()).unwrap();
        registry::add(remote_config.path(), id, remote.path().to_str().unwrap()).unwrap();
        let local = host.local_project_address(id.into());
        let server = remote_host.local_project_address(id.into());
        let fork_address = host.local_project_address("fork-id".into());
        let registry_before = std::fs::read(desktop.path().join(registry::REGISTRY_FILE)).unwrap();
        let remote_registry =
            std::fs::read(remote_config.path().join(registry::REGISTRY_FILE)).unwrap();
        let catalog = MachineCatalog::new(desktop.path());
        catalog
            .save_machine(remote_host.identity().machine.clone(), "fixture".into())
            .unwrap();
        let snapshot = svode_runtime::project_provisioning::listed_project_info(
            &remote_host.resolve_project(&server).unwrap(),
        );
        assert!(catalog.project_copies(&host).unwrap().groups.is_empty());
        let bytes_before = std::fs::read(desktop.path().join("ssh-machines.json")).unwrap();
        assert!(
            catalog
                .save_linked_project(
                    &host,
                    local.clone(),
                    server.clone(),
                    snapshot.clone(),
                    || Err(refusal("Canceled"))
                )
                .is_err()
        );
        assert_eq!(
            std::fs::read(desktop.path().join("ssh-machines.json")).unwrap(),
            bytes_before
        );
        assert!(catalog.snapshots().unwrap().is_empty());
        let linked = catalog
            .save_linked_project(&host, local.clone(), server.clone(), snapshot, || Ok(()))
            .unwrap();
        assert_eq!(linked.groups.len(), 1);
        assert_eq!(
            linked.groups[0].members,
            vec![local.clone(), server.clone()]
        );
        assert_eq!(linked.groups[0].home, local);
        assert!(
            catalog
                .mutate_copies(
                    &host,
                    local.clone(),
                    CopyMutation::Link {
                        copy: fork_address.clone()
                    }
                )
                .is_err()
        );
        assert!(
            catalog
                .mutate_copies(
                    &host,
                    fork_address.clone(),
                    CopyMutation::Link {
                        copy: server.clone()
                    }
                )
                .is_err()
        );
        let before = std::fs::read(desktop.path().join("ssh-machines.json")).unwrap();
        let unknown = ProjectAddress {
            machine_id: server.machine_id,
            project_id: "nonexistent".into(),
        };
        assert!(
            catalog
                .mutate_copies(&host, local.clone(), CopyMutation::Link { copy: unknown })
                .is_err()
        );
        assert_eq!(
            std::fs::read(desktop.path().join("ssh-machines.json")).unwrap(),
            before
        );
        let group_id = linked.groups[0].id;
        catalog
            .mutate_copies(
                &host,
                local.clone(),
                CopyMutation::SetHome {
                    copy: server.clone(),
                },
            )
            .unwrap();
        let reopened = MachineCatalog::new(desktop.path());
        let persisted = reopened.project_copies(&host).unwrap();
        assert_eq!(persisted.groups[0].home, server);
        assert_eq!(persisted.groups[0].id, group_id);
        assert_eq!(
            reopened.snapshots().unwrap()[0].id,
            crate::runtime::copy_address::project_key(&server)
        );
        // No connection is made by a read or Home preference change. The
        // unavailable machine's snapshot and association remain.
        for _ in 0..2 {
            assert_eq!(
                reopened.project_copies(&host).unwrap().groups[0].home,
                server
            );
        }
        assert_eq!(
            std::fs::read(desktop.path().join(registry::REGISTRY_FILE)).unwrap(),
            registry_before
        );
        assert_eq!(
            std::fs::read(remote_config.path().join(registry::REGISTRY_FILE)).unwrap(),
            remote_registry
        );
        assert_eq!(
            std::fs::read_to_string(local_project.path().join("README.md")).unwrap(),
            "Local"
        );
        assert_eq!(
            std::fs::read_to_string(fork.path().join("README.md")).unwrap(),
            "Fork"
        );
        assert_eq!(
            std::fs::read_to_string(remote.path().join("README.md")).unwrap(),
            "Server"
        );
        reopened
            .mutate_copies(
                &host,
                local.clone(),
                CopyMutation::Unlink {
                    copy: server.clone(),
                },
            )
            .unwrap();
        assert!(reopened.project_copies(&host).unwrap().groups.is_empty());
        assert_eq!(
            reopened.snapshots().unwrap().len(),
            1,
            "unlink never removes the copy"
        );
        reopened
            .mutate_copies(
                &host,
                local,
                CopyMutation::Link {
                    copy: server.clone(),
                },
            )
            .unwrap();
        reopened.remove_machine(server.machine_id).unwrap();
        assert!(reopened.project_copies(&host).unwrap().groups.is_empty());
        assert!(reopened.snapshots().unwrap().is_empty());
        assert_eq!(host.projects().unwrap().spaces.len(), 2);
    }
}

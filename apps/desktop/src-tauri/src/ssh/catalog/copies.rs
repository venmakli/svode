//! Explicit associations of the Desktop's registered project copies. These
//! records are navigation preferences, never runtime addressing authority.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use svode_runtime::identity::{ProjectAddress, RuntimeHost};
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
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyGroupView {
    id: Uuid,
    members: Vec<ProjectAddress>,
    home: ProjectAddress,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectCopiesView {
    local_machine_id: Uuid,
    groups: Vec<CopyGroupView>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum CopyMutation {
    Link { copy: ProjectAddress },
    Unlink { copy: ProjectAddress },
    SetHome { copy: ProjectAddress },
}

fn refusal(message: &str) -> SshError {
    SshError::new("PROJECT_COPY_CONFLICT", message)
}

impl CopyGroup {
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

    fn known_copies(&self, host: &RuntimeHost) -> Result<HashSet<ProjectAddress>, SshError> {
        let local = host.projects().map_err(SshError::catalog)?;
        let mut copies = local
            .spaces
            .into_iter()
            .map(|entry| host.local_project_address(entry.id))
            .collect::<HashSet<_>>();
        copies.extend(
            self.projects
                .iter()
                .filter(|project| {
                    project.address.machine_id != host.identity().machine.id
                        && self
                            .machines
                            .iter()
                            .any(|machine| machine.machine.id == project.address.machine_id)
                })
                .map(|project| project.address.clone()),
        );
        Ok(copies)
    }

    fn copy_view(&self, host: &RuntimeHost) -> Result<ProjectCopiesView, SshError> {
        let local_machine_id = host.identity().machine.id;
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
                })
                .collect(),
        })
    }

    fn update_copies(
        &mut self,
        host: &RuntimeHost,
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
                        group.members.push(copy);
                    }
                } else {
                    self.copy_groups.push(CopyGroup {
                        id: Uuid::new_v4(),
                        members: vec![origin, copy],
                        home: None,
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
    pub(crate) fn project_copies(&self, host: &RuntimeHost) -> Result<ProjectCopiesView, SshError> {
        let _guard = self.lock.lock().unwrap();
        self.read()?.copy_view(host)
    }

    /// Accept the authenticated read-only snapshot and its explicit association
    /// together. A failed link leaves the saved catalog unchanged.
    pub(crate) fn save_linked_project(
        &self,
        host: &RuntimeHost,
        origin: ProjectAddress,
        address: ProjectAddress,
        mut snapshot: svode_runtime::projects::SpaceInfo,
        admit: impl FnOnce() -> Result<(), SshError>,
    ) -> Result<ProjectCopiesView, SshError> {
        if address.machine_id == host.identity().machine.id || snapshot.id != address.project_id {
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

    fn mutate_copies(
        &self,
        host: &RuntimeHost,
        origin: ProjectAddress,
        mutation: CopyMutation,
    ) -> Result<ProjectCopiesView, SshError> {
        self.change(|catalog| catalog.update_copies(host, origin, mutation))
    }
}

#[tauri::command]
pub(crate) async fn linked_project_copies(app: AppHandle) -> Result<ProjectCopiesView, SshError> {
    let host = app
        .state::<crate::runtime::identity::EmbeddedHost>()
        .get()
        .await
        .map_err(SshError::catalog)?
        .clone();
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
    let host = app
        .state::<crate::runtime::identity::EmbeddedHost>()
        .get()
        .await
        .map_err(SshError::catalog)?
        .clone();
    let handle = app.clone();
    let result = tokio::task::spawn_blocking(move || {
        handle
            .state::<MachineCatalog>()
            .mutate_copies(&host, origin, mutation)
    })
    .await
    .map_err(SshError::catalog)??;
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
        });
        assert!(catalog.validate_copy_groups().is_ok());
        catalog.copy_groups.push(CopyGroup {
            id: Uuid::new_v4(),
            members: vec![b.clone(), c.clone()],
            home: None,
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

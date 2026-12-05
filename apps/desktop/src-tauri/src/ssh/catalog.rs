//! The local Desktop's saved SSH machine and project addresses. No project
//! filesystem path from another machine is inserted into the local registry.

pub(crate) mod copies;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use svode_core::runtime::identity::MachineIdentity;
use svode_runtime::{identity::ProjectAddress, projects::SpaceInfo};
use uuid::Uuid;

use super::inspection::SshError;
use crate::runtime::copy_address::project_key;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedMachine {
    pub machine: MachineIdentity,
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedProject {
    address: ProjectAddress,
    snapshot: SpaceInfo,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Catalog {
    machines: Vec<SavedMachine>,
    projects: Vec<SavedProject>,
    #[serde(default)]
    provisions: Vec<PendingProvision>,
    #[serde(default)]
    copy_groups: Vec<copies::CopyGroup>,
}

/// Retain only the key and destination, never the repository URL or credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingProvision {
    pub machine_id: Uuid,
    pub key: svode_runtime::channel::OperationKey,
    pub operation: String,
    pub path: String,
}

pub(crate) struct MachineCatalog {
    file: PathBuf,
    lock: Mutex<()>,
}

impl MachineCatalog {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            file: dir.join("ssh-machines.json"),
            lock: Mutex::new(()),
        }
    }

    fn read(&self) -> Result<Catalog, SshError> {
        match std::fs::read(&self.file) {
            Ok(bytes) => {
                let catalog: Catalog = serde_json::from_slice(&bytes).map_err(SshError::catalog)?;
                catalog.validate_copy_groups()?;
                Ok(catalog)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Catalog::default()),
            Err(error) => Err(SshError::catalog(error)),
        }
    }

    fn change<T>(
        &self,
        update: impl FnOnce(&mut Catalog) -> Result<T, SshError>,
    ) -> Result<T, SshError> {
        let _guard = self.lock.lock().unwrap();
        let mut catalog = self.read()?;
        let value = update(&mut catalog)?;
        catalog.validate_copy_groups()?;
        let bytes = serde_json::to_value(catalog).map_err(SshError::catalog)?;
        svode_core::variables::files::atomic_write(&self.file, &bytes)
            .map_err(SshError::catalog)?;
        Ok(value)
    }

    pub(crate) fn save_machine(
        &self,
        machine: MachineIdentity,
        address: String,
    ) -> Result<(), SshError> {
        self.change(|catalog| {
            catalog
                .machines
                .retain(|item| item.machine.id != machine.id);
            catalog.machines.push(SavedMachine { machine, address });
            Ok(())
        })
    }

    /// A recovery or address edit cannot recreate a concurrently removed
    /// binding or overwrite a different address saved by another window.
    pub(crate) fn refresh_machine(
        &self,
        machine: MachineIdentity,
        previous_address: &str,
        address: String,
    ) -> Result<(), SshError> {
        self.change(|catalog| {
            let saved = catalog
                .machines
                .iter_mut()
                .find(|saved| saved.machine.id == machine.id && saved.address == previous_address)
                .ok_or_else(|| {
                    SshError::new(
                        "SSH_MACHINE_CHANGED",
                        "The machine binding changed on this Desktop. Refresh Machines.",
                    )
                })?;
            *saved = SavedMachine { machine, address };
            Ok(())
        })
    }

    /// Delete only this Desktop's machine binding and saved copy snapshots.
    pub(crate) fn remove_machine(&self, id: Uuid) -> Result<Vec<ProjectAddress>, SshError> {
        self.change(|catalog| {
            if !catalog.machines.iter().any(|saved| saved.machine.id == id) {
                return Err(SshError::new(
                    "SSH_MACHINE_UNKNOWN",
                    "The machine is not registered on this Desktop.",
                ));
            }
            catalog.machines.retain(|saved| saved.machine.id != id);
            catalog.provisions.retain(|p| p.machine_id != id);
            copies::remove_copies(&mut catalog.copy_groups, |copy| copy.machine_id == id);
            let removed = catalog
                .projects
                .iter()
                .filter(|project| project.address.machine_id == id)
                .map(|project| project.address.clone())
                .collect();
            catalog
                .projects
                .retain(|project| project.address.machine_id != id);
            Ok(removed)
        })
    }

    pub(crate) fn save_project(
        &self,
        address: ProjectAddress,
        mut snapshot: SpaceInfo,
    ) -> Result<(), SshError> {
        let key = project_key(&address);
        snapshot.id = key.clone();
        snapshot.path = key;
        self.change(|catalog| {
            if !catalog
                .machines
                .iter()
                .any(|machine| machine.machine.id == address.machine_id)
            {
                return Err(SshError::new(
                    "SSH_MACHINE_UNKNOWN",
                    "The machine binding was removed from this Desktop.",
                ));
            }
            catalog.projects.retain(|item| item.address != address);
            catalog.projects.push(SavedProject { address, snapshot });
            Ok(())
        })
    }

    pub(crate) fn remove_project(&self, address: &ProjectAddress) -> Result<(), SshError> {
        self.change(|catalog| {
            catalog.projects.retain(|item| &item.address != address);
            copies::remove_copies(&mut catalog.copy_groups, |copy| copy == address);
            Ok(())
        })
    }

    pub(crate) fn machines(&self) -> Result<Vec<SavedMachine>, SshError> {
        let _guard = self.lock.lock().unwrap();
        Ok(self.read()?.machines)
    }

    /// Compose the device's saved remote copies with the supplied local
    /// host snapshot, without connecting or selecting a remote project.
    pub(crate) fn with_saved_projects(&self, mut local: Vec<SpaceInfo>) -> Vec<SpaceInfo> {
        match self.snapshots() {
            Ok(remote) => local.extend(remote),
            Err(error) => tracing::warn!(
                "failed to read the saved machine projects: {}",
                error.message
            ),
        }
        local
    }

    pub(crate) fn snapshots(&self) -> Result<Vec<SpaceInfo>, SshError> {
        let _guard = self.lock.lock().unwrap();
        let catalog = self.read()?;
        Ok(catalog
            .projects
            .into_iter()
            .filter(|item| {
                catalog
                    .machines
                    .iter()
                    .any(|machine| machine.machine.id == item.address.machine_id)
            })
            .map(|mut item| {
                let key = project_key(&item.address);
                item.snapshot.id = key.clone();
                item.snapshot.path = key;
                if let Some(machine) = catalog
                    .machines
                    .iter()
                    .find(|machine| machine.machine.id == item.address.machine_id)
                {
                    item.snapshot.machine_name = Some(machine.machine.name.clone());
                    item.snapshot.machine_address = Some(machine.address.clone());
                }
                item.snapshot
            })
            .collect())
    }

    pub(crate) fn saved_project(
        &self,
        key: &str,
    ) -> Result<(SavedMachine, ProjectAddress), SshError> {
        let _guard = self.lock.lock().unwrap();
        let catalog = self.read()?;
        let project = catalog
            .projects
            .into_iter()
            .find(|item| project_key(&item.address) == key)
            .ok_or_else(|| {
                SshError::new(
                    "SSH_PROJECT_UNKNOWN",
                    "The saved project is not registered on this device.",
                )
            })?;
        let machine = catalog
            .machines
            .into_iter()
            .find(|item| item.machine.id == project.address.machine_id)
            .ok_or_else(|| {
                SshError::new(
                    "SSH_MACHINE_UNKNOWN",
                    "The saved machine is not registered on this device.",
                )
            })?;
        Ok((machine, project.address))
    }

    pub(crate) fn pending_provisions(
        &self,
        machine_id: Uuid,
    ) -> Result<Vec<PendingProvision>, SshError> {
        let _guard = self.lock.lock().unwrap();
        Ok(self
            .read()?
            .provisions
            .into_iter()
            .filter(|p| p.machine_id == machine_id)
            .collect())
    }

    pub(crate) fn begin_provision(&self, pending: PendingProvision) -> Result<(), SshError> {
        self.change(|catalog| {
            if !catalog
                .machines
                .iter()
                .any(|item| item.machine.id == pending.machine_id)
            {
                return Err(SshError::new(
                    "SSH_MACHINE_UNKNOWN",
                    "This machine binding was removed.",
                ));
            }
            if catalog
                .provisions
                .iter()
                .any(|p| p.machine_id == pending.machine_id && p.path == pending.path)
            {
                return Err(SshError::new(
                    "SSH_OUTCOME_UNKNOWN",
                    "Check the previous project operation for this destination first.",
                ));
            }
            catalog.provisions.push(pending);
            Ok(())
        })
    }

    pub(crate) fn finish_provision(
        &self,
        machine_id: Uuid,
        key: svode_runtime::channel::OperationKey,
    ) -> Result<(), SshError> {
        self.change(|catalog| {
            catalog
                .provisions
                .retain(|p| p.machine_id != machine_id || p.key != key);
            Ok(())
        })
    }

    pub(crate) fn saved_machine(&self, id: Uuid) -> Result<SavedMachine, SshError> {
        self.machines()?
            .into_iter()
            .find(|item| item.machine.id == id)
            .ok_or_else(|| {
                SshError::new(
                    "SSH_MACHINE_UNKNOWN",
                    "The saved machine is not registered on this device.",
                )
            })
    }
}

#[tauri::command]
pub(crate) async fn ssh_saved_machines(
    app: tauri::AppHandle,
) -> Result<Vec<SavedMachine>, SshError> {
    use tauri::Manager;
    tokio::task::spawn_blocking(move || app.state::<MachineCatalog>().machines())
        .await
        .map_err(SshError::catalog)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provision_keys_are_retained_per_machine_and_path_without_a_client_replay() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = MachineCatalog::new(directory.path());
        let machines = ["First", "Second"].map(|name| MachineIdentity {
            id: Uuid::new_v4(),
            name: name.into(),
        });
        for machine in &machines {
            catalog
                .save_machine(machine.clone(), machine.name.clone())
                .unwrap();
        }
        let key = svode_runtime::channel::OperationKey {
            instance_id: Uuid::new_v4(),
            key: Uuid::new_v4(),
        };
        let pending = PendingProvision {
            machine_id: machines[0].id,
            key,
            operation: "create_project".into(),
            path: "/same/project".into(),
        };
        catalog.begin_provision(pending.clone()).unwrap();
        assert!(catalog.begin_provision(pending.clone()).is_err());
        let second = PendingProvision {
            machine_id: machines[1].id,
            key: svode_runtime::channel::OperationKey {
                instance_id: Uuid::new_v4(),
                key: Uuid::new_v4(),
            },
            ..pending
        };
        catalog.begin_provision(second.clone()).unwrap();
        let reopened = MachineCatalog::new(directory.path());
        assert_eq!(
            reopened.pending_provisions(machines[0].id).unwrap()[0].key,
            key
        );
        assert_eq!(
            reopened.pending_provisions(machines[1].id).unwrap()[0].key,
            second.key
        );
        reopened.finish_provision(machines[0].id, key).unwrap();
        assert!(
            reopened
                .pending_provisions(machines[0].id)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reopened.pending_provisions(machines[1].id).unwrap().len(),
            1
        );
        reopened.remove_machine(machines[1].id).unwrap();
        assert!(
            reopened
                .pending_provisions(machines[1].id)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_new_machine_at_the_same_alias_keeps_the_old_project_address_after_reload() {
        let dir = tempfile::tempdir().unwrap();
        let old_id = Uuid::new_v4();
        let new_id = Uuid::new_v4();
        let old = ProjectAddress {
            machine_id: old_id,
            project_id: "same".into(),
        };
        let new = ProjectAddress {
            machine_id: new_id,
            project_id: "same".into(),
        };
        let catalog = MachineCatalog::new(dir.path());
        catalog
            .save_machine(
                MachineIdentity {
                    id: old_id,
                    name: "Old host".into(),
                },
                "alias".into(),
            )
            .unwrap();
        let old_snapshot = crate::runtime::remote::copy::project_snapshot(
            &project_key(&old),
            &serde_json::from_str(r#"{"name":"Old project","icon":""}"#).unwrap(),
        );
        catalog.save_project(old.clone(), old_snapshot).unwrap();
        catalog
            .save_machine(
                MachineIdentity {
                    id: new_id,
                    name: "New host".into(),
                },
                "alias".into(),
            )
            .unwrap();
        let new_snapshot = crate::runtime::remote::copy::project_snapshot(
            &project_key(&new),
            &serde_json::from_str(r#"{"name":"New project","icon":""}"#).unwrap(),
        );
        catalog.save_project(new.clone(), new_snapshot).unwrap();
        drop(catalog);

        let catalog = MachineCatalog::new(dir.path());
        assert_eq!(catalog.machines().unwrap().len(), 2);
        let (machine, project) = catalog.saved_project(&project_key(&old)).unwrap();
        assert_eq!(machine.machine.id, old_id);
        assert_eq!(project, old);
        assert_eq!(catalog.saved_project(&project_key(&new)).unwrap().1, new);
        let snapshots = catalog.snapshots().unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].path, project_key(&old));
        assert_eq!(snapshots[0].machine_name.as_deref(), Some("Old host"));
        assert_eq!(snapshots[1].path, project_key(&new));
        catalog.remove_project(&old).unwrap();
        let snapshots = catalog.snapshots().unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].id, project_key(&new));
        assert_eq!(catalog.machines().unwrap().len(), 2);
        let machine = catalog.saved_machine(new_id).unwrap().machine;
        catalog
            .refresh_machine(machine.clone(), "alias", "new-alias".into())
            .unwrap();
        assert_eq!(
            catalog.snapshots().unwrap()[0].machine_address.as_deref(),
            Some("new-alias")
        );
        assert!(
            catalog
                .refresh_machine(machine.clone(), "alias", "stale".into())
                .is_err()
        );
        assert_eq!(catalog.remove_machine(new_id).unwrap(), vec![new.clone()]);
        assert!(catalog.snapshots().unwrap().is_empty());
        assert_eq!(catalog.machines().unwrap().len(), 1);
        assert!(catalog.saved_project(&project_key(&new)).is_err());
        assert!(
            catalog
                .refresh_machine(machine, "new-alias", "stale".into())
                .is_err()
        );
    }
}

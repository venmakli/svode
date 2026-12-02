//! The local Desktop's saved SSH machine and project addresses. No project
//! filesystem path from another machine is inserted into the local registry.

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
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(SshError::catalog),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Catalog::default()),
            Err(error) => Err(SshError::catalog(error)),
        }
    }

    fn change(&self, update: impl FnOnce(&mut Catalog)) -> Result<(), SshError> {
        let _guard = self.lock.lock().unwrap();
        let mut catalog = self.read()?;
        update(&mut catalog);
        let bytes = serde_json::to_value(catalog).map_err(SshError::catalog)?;
        svode_core::variables::files::atomic_write(&self.file, &bytes).map_err(SshError::catalog)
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
            catalog.projects.retain(|item| item.address != address);
            catalog.projects.push(SavedProject { address, snapshot });
        })
    }

    pub(crate) fn remove_project(&self, address: &ProjectAddress) -> Result<(), SshError> {
        self.change(|catalog| catalog.projects.retain(|item| &item.address != address))
    }

    pub(crate) fn machines(&self) -> Result<Vec<SavedMachine>, SshError> {
        let _guard = self.lock.lock().unwrap();
        Ok(self.read()?.machines)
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
    }
}

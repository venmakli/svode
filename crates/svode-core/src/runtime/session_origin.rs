//! Device-local launch provenance. Provider evidence is required before a
//! launch can be found by its session key.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOrigin {
    pub project_id: String,
    pub space_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionOriginError {
    #[error("Cannot access the local session origin: {0}")]
    Io(#[from] io::Error),
    #[error("The local session origin is unreadable: {0}")]
    Json(#[from] serde_json::Error),
    #[error("The provider session already has a different origin")]
    Conflict,
}

#[derive(Clone)]
pub struct SessionOriginStore {
    root: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Binding {
    key: String,
    launch: Launch,
}

#[derive(Clone, Serialize, Deserialize)]
struct Launch {
    id: Uuid,
    origin: SessionOrigin,
}

pub struct PendingSessionOrigin {
    store: SessionOriginStore,
    file: PathBuf,
    launch: Launch,
}

impl SessionOriginStore {
    pub fn new(config_dir: &Path, machine_id: Uuid, owner_id: Uuid) -> Self {
        Self {
            root: config_dir
                .join("session-origins")
                .join(machine_id.to_string())
                .join(owner_id.to_string()),
        }
    }

    pub fn begin(&self, origin: SessionOrigin) -> Result<PendingSessionOrigin, SessionOriginError> {
        let launch = Launch {
            id: Uuid::new_v4(),
            origin,
        };
        let file = self
            .root
            .join("pending")
            .join(format!("{}.json", launch.id));
        persist(&file, &launch)?;
        Ok(PendingSessionOrigin {
            store: self.clone(),
            file,
            launch,
        })
    }

    pub fn lookup(&self, key: &str) -> Result<Option<SessionOrigin>, SessionOriginError> {
        let record = match fs::read(self.bound_file(key)) {
            Ok(bytes) => serde_json::from_slice::<Binding>(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if record.key != key {
            return Err(SessionOriginError::Conflict);
        }
        Ok(Some(record.launch.origin))
    }

    fn bound_file(&self, key: &str) -> PathBuf {
        let hash = Sha256::digest(key.as_bytes());
        self.root.join("bound").join(format!("{hash:x}.json"))
    }
}

impl PendingSessionOrigin {
    pub fn bind(&self, key: &str) -> Result<(), SessionOriginError> {
        let binding = Binding {
            key: key.to_owned(),
            launch: self.launch.clone(),
        };
        match persist(&self.store.bound_file(key), &binding) {
            Err(SessionOriginError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                if self.store.lookup(key)?.as_ref() != Some(&self.launch.origin) {
                    return Err(SessionOriginError::Conflict);
                }
            }
            result => result?,
        }
        Ok(())
    }
}

impl Drop for PendingSessionOrigin {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
    }
}

fn persist(path: &Path, value: &impl Serialize) -> Result<(), SessionOriginError> {
    let directory = path.parent().expect("an origin record has a parent");
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_survives_restart_and_distinguishes_owners_and_machines() {
        let dir = tempfile::tempdir().unwrap();
        let (machine, other_machine) = (Uuid::new_v4(), Uuid::new_v4());
        let (owner, other_owner) = (Uuid::new_v4(), Uuid::new_v4());
        let first = SessionOrigin {
            project_id: "project".into(),
            space_id: Some("first".into()),
        };
        let second = SessionOrigin {
            project_id: "project".into(),
            space_id: Some("second".into()),
        };
        let launch = SessionOriginStore::new(dir.path(), machine, owner)
            .begin(first.clone())
            .unwrap();
        let store = SessionOriginStore::new(dir.path(), machine, owner);
        assert_eq!(store.lookup("provider-id").unwrap(), None);
        launch.bind("provider-id").unwrap();
        launch.bind("provider-id").unwrap();
        drop(launch);

        let other = SessionOriginStore::new(dir.path(), machine, other_owner);
        assert_eq!(other.lookup("provider-id").unwrap(), None);
        other
            .begin(second.clone())
            .unwrap()
            .bind("provider-id")
            .unwrap();
        assert_eq!(other.lookup("provider-id").unwrap(), Some(second.clone()));

        assert!(matches!(
            store.begin(second).unwrap().bind("provider-id"),
            Err(SessionOriginError::Conflict)
        ));
        assert_eq!(store.lookup("provider-id").unwrap(), Some(first));
        assert_eq!(
            SessionOriginStore::new(dir.path(), other_machine, owner)
                .lookup("provider-id")
                .unwrap(),
            None
        );
    }
}

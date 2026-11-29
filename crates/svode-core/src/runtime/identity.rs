//! Identity of an installation's machine, personal owner and local device.

mod platform;

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const IDENTITY_FILE: &str = "runtime-identity.json";
const LOCK_FILE: &str = "runtime-identity.lock";
const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_RETRY: Duration = Duration::from_millis(10);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MachineIdentity {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallerIdentity {
    pub participant_id: Uuid,
    pub device_id: Uuid,
}

#[derive(Debug)]
pub struct RuntimeIdentity {
    pub machine: MachineIdentity,
    pub instance_id: Uuid,
    owner: CallerIdentity,
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("Cannot identify the machine or its operating-system account: {0}")]
    Platform(io::Error),
    #[error("Cannot access the local runtime identity: {0}")]
    Io(#[from] io::Error),
    #[error("The local runtime identity is unreadable: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Another Svode process is initializing the local runtime identity")]
    Busy,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredIdentity {
    binding: String,
    machine_id: Uuid,
    owner_id: Uuid,
    device_id: Uuid,
}

struct PlatformIdentity {
    machine: Uuid,
    account: Vec<u8>,
    hostname: String,
}

impl RuntimeIdentity {
    /// Start an instance from the same config directory that holds its project registry.
    pub fn load(config_dir: &Path) -> Result<Self, IdentityError> {
        Self::load_on(
            config_dir,
            platform::identity().map_err(IdentityError::Platform)?,
        )
    }

    pub fn owner(&self) -> CallerIdentity {
        self.owner
    }

    fn load_on(config_dir: &Path, platform: PlatformIdentity) -> Result<Self, IdentityError> {
        let mut fingerprint = Sha256::new();
        fingerprint.update(b"app.svode.runtime.machine-account.v1");
        fingerprint.update(platform.machine.as_bytes());
        fingerprint.update(&platform.account);
        let binding = format!("{:x}", fingerprint.finalize());
        let file = config_dir.join(IDENTITY_FILE);

        let _lock = lock(config_dir)?;
        let previous: Option<StoredIdentity> = match fs::read(&file) {
            Ok(data) => Some(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let stored = match previous {
            Some(previous) if previous.binding == binding => previous,
            _ => {
                let stored = StoredIdentity {
                    binding,
                    machine_id: Uuid::new_v4(),
                    owner_id: Uuid::new_v4(),
                    device_id: Uuid::new_v4(),
                };
                persist(config_dir, &file, &stored)?;
                stored
            }
        };

        Ok(Self {
            machine: MachineIdentity {
                id: stored.machine_id,
                name: platform.hostname,
            },
            instance_id: Uuid::new_v4(),
            owner: CallerIdentity {
                participant_id: stored.owner_id,
                device_id: stored.device_id,
            },
        })
    }
}

fn lock(config_dir: &Path) -> Result<File, IdentityError> {
    fs::create_dir_all(config_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(config_dir.join(LOCK_FILE))?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(TryLockError::WouldBlock) => return Err(IdentityError::Busy),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

fn persist(config_dir: &Path, file: &Path, identity: &StoredIdentity) -> Result<(), IdentityError> {
    let mut staged = tempfile::NamedTempFile::new_in(config_dir)?;
    staged.write_all(&serde_json::to_vec(identity)?)?;
    staged.as_file().sync_all()?;
    staged.persist(file).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(config_dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn platform(machine: u128, account: u8, hostname: &str) -> PlatformIdentity {
        PlatformIdentity {
            machine: Uuid::from_u128(machine),
            account: vec![account],
            hostname: hostname.to_owned(),
        }
    }

    #[test]
    fn copied_installation_keeps_identity_only_on_the_same_machine_and_account() {
        let original = tempfile::tempdir().unwrap();
        let copy = tempfile::tempdir().unwrap();
        let first = RuntimeIdentity::load_on(original.path(), platform(1, 1, "first")).unwrap();
        fs::copy(
            original.path().join(IDENTITY_FILE),
            copy.path().join(IDENTITY_FILE),
        )
        .unwrap();

        let renamed = RuntimeIdentity::load_on(copy.path(), platform(1, 1, "renamed")).unwrap();
        assert_eq!(first.machine.id, renamed.machine.id);
        assert_eq!(first.owner(), renamed.owner());
        assert_ne!(first.instance_id, renamed.instance_id);
        assert_eq!(renamed.machine.name, "renamed");

        let other_machine =
            RuntimeIdentity::load_on(copy.path(), platform(2, 1, "renamed")).unwrap();
        assert_ne!(first.machine.id, other_machine.machine.id);
        assert_ne!(
            first.owner().participant_id,
            other_machine.owner().participant_id
        );
        assert_ne!(first.owner().device_id, other_machine.owner().device_id);
        let restarted = RuntimeIdentity::load_on(copy.path(), platform(2, 1, "renamed")).unwrap();
        assert_eq!(other_machine.machine.id, restarted.machine.id);
        assert_eq!(other_machine.owner(), restarted.owner());
        assert_ne!(other_machine.instance_id, restarted.instance_id);

        let other_account =
            RuntimeIdentity::load_on(copy.path(), platform(2, 2, "renamed")).unwrap();
        assert_ne!(other_machine.machine.id, other_account.machine.id);
        assert_ne!(other_machine.owner(), other_account.owner());
    }

    #[test]
    fn unreadable_identity_is_never_silently_replaced() {
        let config = tempfile::tempdir().unwrap();
        let file = config.path().join(IDENTITY_FILE);
        fs::write(&file, b"{").unwrap();
        assert!(matches!(
            RuntimeIdentity::load_on(config.path(), platform(1, 1, "host")),
            Err(IdentityError::Json(_))
        ));
        assert_eq!(fs::read(file).unwrap(), b"{");
    }
}

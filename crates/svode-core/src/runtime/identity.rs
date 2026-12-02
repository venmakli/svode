//! Identity of an installation's machine, personal owner and local device.

mod platform;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const IDENTITY_FILE: &str = "runtime-identity.json";
const LOCK_FILE: &str = "runtime-identity.lock";
const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_RETRY: Duration = Duration::from_millis(10);
const MAX_LABEL_BYTES: usize = 512;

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

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceIdentity {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ParticipantProfile {
    pub name: String,
    pub email: String,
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
    #[error("The active runtime identity has changed")]
    Changed,
    #[error("The device ID or name is invalid")]
    InvalidDevice,
    #[error("The connection does not identify a registered owner device")]
    UnregisteredDevice,
    #[error("The participant name or email is invalid")]
    InvalidProfile,
    #[error("The owner has already confirmed a different profile")]
    ProfileAlreadyConfirmed,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StoredIdentity {
    binding: String,
    machine_id: Uuid,
    owner_id: Uuid,
    device_id: Uuid,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    owner_desktop_devices: BTreeMap<Uuid, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_profile: Option<ParticipantProfile>,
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

    /// Observe the existing machine identity without initializing or changing
    /// an installation. A copied identity file is not evidence of this machine.
    pub fn read_machine(config_dir: &Path) -> Result<MachineIdentity, IdentityError> {
        Self::read_machine_on(
            config_dir,
            platform::identity().map_err(IdentityError::Platform)?,
        )
    }

    fn read_machine_on(
        config_dir: &Path,
        platform: PlatformIdentity,
    ) -> Result<MachineIdentity, IdentityError> {
        let stored: StoredIdentity =
            serde_json::from_slice(&fs::read(config_dir.join(IDENTITY_FILE))?)?;
        if stored.binding != binding(&platform) {
            return Err(IdentityError::Changed);
        }
        Ok(MachineIdentity {
            id: stored.machine_id,
            name: platform.hostname,
        })
    }

    pub fn owner(&self) -> CallerIdentity {
        self.owner
    }

    /// Register a device presented by a client already authenticated as the
    /// installation owner. The client supplies neither a participant nor a role.
    pub fn register_owner_device(
        &self,
        config_dir: &Path,
        device: DeviceIdentity,
    ) -> Result<(CallerIdentity, Option<ParticipantProfile>), IdentityError> {
        let name = device.name.trim();
        if device.id.is_nil() || !valid_label(name) {
            return Err(IdentityError::InvalidDevice);
        }
        let _lock = lock(config_dir)?;
        let (file, mut stored) = self.read_current(config_dir)?;
        if stored
            .owner_desktop_devices
            .get(&device.id)
            .map(String::as_str)
            != Some(name)
        {
            stored
                .owner_desktop_devices
                .insert(device.id, name.to_owned());
            persist(config_dir, &file, &stored)?;
        }
        Ok((
            CallerIdentity {
                participant_id: stored.owner_id,
                device_id: device.id,
            },
            stored.owner_profile,
        ))
    }

    /// Confirm the initial profile. An identical retry after a lost response
    /// succeeds, while a racing confirmation cannot overwrite the first one.
    pub fn confirm_owner_profile(
        &self,
        config_dir: &Path,
        caller: CallerIdentity,
        profile: ParticipantProfile,
    ) -> Result<ParticipantProfile, IdentityError> {
        let profile = ParticipantProfile {
            name: profile.name.trim().to_owned(),
            email: profile.email.trim().to_owned(),
        };
        let valid_email = valid_label(&profile.email)
            && !profile.email.contains(char::is_whitespace)
            && profile.email.split_once('@').is_some_and(|(user, domain)| {
                !user.is_empty() && !domain.is_empty() && !domain.contains('@')
            });
        if !valid_label(&profile.name) || !valid_email {
            return Err(IdentityError::InvalidProfile);
        }
        let _lock = lock(config_dir)?;
        let (file, mut stored) = self.read_current(config_dir)?;
        if stored.owner_id != caller.participant_id
            || !stored.owner_desktop_devices.contains_key(&caller.device_id)
        {
            return Err(IdentityError::UnregisteredDevice);
        }
        match stored.owner_profile {
            Some(saved) if saved == profile => Ok(saved),
            Some(_) => Err(IdentityError::ProfileAlreadyConfirmed),
            None => {
                stored.owner_profile = Some(profile.clone());
                persist(config_dir, &file, &stored)?;
                Ok(profile)
            }
        }
    }

    fn read_current(&self, config_dir: &Path) -> Result<(PathBuf, StoredIdentity), IdentityError> {
        let file = config_dir.join(IDENTITY_FILE);
        let stored: StoredIdentity = serde_json::from_slice(&fs::read(&file)?)?;
        if (stored.machine_id, stored.owner_id, stored.device_id)
            != (
                self.machine.id,
                self.owner.participant_id,
                self.owner.device_id,
            )
        {
            return Err(IdentityError::Changed);
        }
        Ok((file, stored))
    }

    fn load_on(config_dir: &Path, platform: PlatformIdentity) -> Result<Self, IdentityError> {
        let binding = binding(&platform);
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
                    owner_desktop_devices: BTreeMap::new(),
                    owner_profile: None,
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

fn binding(platform: &PlatformIdentity) -> String {
    let mut fingerprint = Sha256::new();
    fingerprint.update(b"app.svode.runtime.machine-account.v1");
    fingerprint.update(platform.machine.as_bytes());
    fingerprint.update(&platform.account);
    format!("{:x}", fingerprint.finalize())
}

fn valid_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_LABEL_BYTES
        && !value.contains(char::is_control)
        && !value.contains(['<', '>'])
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

    #[test]
    fn observing_machine_identity_never_creates_or_rebinds_it() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path();
        assert!(RuntimeIdentity::read_machine_on(path, platform(1, 1, "host")).is_err());
        assert_eq!(fs::read_dir(path).unwrap().count(), 0);
        let host = RuntimeIdentity::load_on(path, platform(1, 1, "host")).unwrap();
        let bytes = fs::read(path.join(IDENTITY_FILE)).unwrap();
        assert_eq!(
            RuntimeIdentity::read_machine_on(path, platform(1, 1, "renamed"))
                .unwrap()
                .id,
            host.machine.id
        );
        assert!(matches!(
            RuntimeIdentity::read_machine_on(path, platform(2, 1, "other")),
            Err(IdentityError::Changed)
        ));
        assert_eq!(fs::read(path.join(IDENTITY_FILE)).unwrap(), bytes);
    }

    #[test]
    fn only_one_device_can_confirm_the_owner_profile() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path();
        let host = RuntimeIdentity::load_on(path, platform(1, 1, "host")).unwrap();
        let devices = ["second", "first"].map(|name| {
            let device = DeviceIdentity {
                id: Uuid::new_v4(),
                name: name.into(),
            };
            let (caller, profile) = host.register_owner_device(path, device.clone()).unwrap();
            assert_eq!(caller.device_id, device.id);
            assert_eq!(caller.participant_id, host.owner().participant_id);
            assert_eq!(profile, None);
            (device, caller)
        });
        let barrier = std::sync::Barrier::new(devices.len());
        let confirmations = std::thread::scope(|scope| {
            devices
                .each_ref()
                .map(|(device, caller)| {
                    let host = &host;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        host.confirm_owner_profile(
                            path,
                            *caller,
                            ParticipantProfile {
                                name: device.name.clone(),
                                email: format!("{}@example.test", device.name),
                            },
                        )
                    })
                })
                .map(|worker| worker.join().unwrap())
        });
        let saved = match confirmations {
            [Ok(profile), Err(IdentityError::ProfileAlreadyConfirmed)]
            | [Err(IdentityError::ProfileAlreadyConfirmed), Ok(profile)] => profile,
            other => panic!("exactly one confirmation must succeed: {other:?}"),
        };
        let (device, caller) = &devices[0];
        assert_eq!(
            host.confirm_owner_profile(path, *caller, saved.clone())
                .unwrap(),
            saved
        );
        assert!(matches!(
            host.confirm_owner_profile(path, host.owner(), saved.clone()),
            Err(IdentityError::UnregisteredDevice)
        ));
        let restarted = RuntimeIdentity::load_on(path, platform(1, 1, "new-name")).unwrap();
        assert_eq!(
            restarted
                .register_owner_device(path, device.clone())
                .unwrap(),
            (*caller, Some(saved))
        );
        let moved = RuntimeIdentity::load_on(path, platform(2, 1, "host")).unwrap();
        assert!(matches!(
            host.register_owner_device(path, device.clone()),
            Err(IdentityError::Changed)
        ));
        assert_eq!(
            moved.register_owner_device(path, device.clone()).unwrap().1,
            None
        );
    }
}

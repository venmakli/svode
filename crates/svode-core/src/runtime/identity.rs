//! Identity of an installation's machine, personal owner and local device.

pub mod native_observation;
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

/// Revision belongs to the persisted participant profile, not to a device or
/// runtime instance. A nil revision describes a pre-revision confirmed profile.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileSnapshot {
    pub participant_id: Uuid,
    pub profile: Option<ParticipantProfile>,
    pub revision: Uuid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProfileMutation {
    Saved { canonical: ProfileSnapshot },
    Conflict { canonical: ProfileSnapshot },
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
    #[error("Another Svode process is updating the local runtime identity")]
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
    #[serde(default)]
    owner_profile_revision: Uuid,
}

impl StoredIdentity {
    fn profile_snapshot(&self) -> ProfileSnapshot {
        ProfileSnapshot {
            participant_id: self.owner_id,
            profile: self.owner_profile.clone(),
            revision: self.owner_profile_revision,
        }
    }

    fn require_owner_device(&self, caller: CallerIdentity) -> Result<(), IdentityError> {
        if self.owner_id != caller.participant_id
            || !self.owner_desktop_devices.contains_key(&caller.device_id)
        {
            return Err(IdentityError::UnregisteredDevice);
        }
        Ok(())
    }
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

    /// First protected opening must preserve a locally bound identity.
    /// A foreign existing identity is never rebound as startup repair.
    pub fn load_preserving_binding(config_dir: &Path) -> Result<Self, IdentityError> {
        let platform = platform::identity().map_err(IdentityError::Platform)?;
        let stored = Self::load_stored(config_dir, &platform, false)?;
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

    /// A short elected operation cannot initialize even a missing identity.
    pub fn load_existing(config_dir: &Path) -> Result<Self, IdentityError> {
        let (machine, owner) = Self::read_local(config_dir)?;
        if machine.id.is_nil() || owner.participant_id.is_nil() || owner.device_id.is_nil() {
            return Err(IdentityError::Changed);
        }
        Ok(Self {
            machine,
            owner,
            instance_id: Uuid::new_v4(),
        })
    }

    /// Observe the existing machine identity without initializing or changing
    /// an installation. A copied identity file is not evidence of this machine.
    pub fn read_machine(config_dir: &Path) -> Result<MachineIdentity, IdentityError> {
        Self::read_local(config_dir).map(|(machine, _)| machine)
    }

    /// Verify the existing local machine and OS-account caller without
    /// assuming an operational instance or initializing on the client.
    pub fn read_local(
        config_dir: &Path,
    ) -> Result<(MachineIdentity, CallerIdentity), IdentityError> {
        Self::read_local_on(
            config_dir,
            platform::identity().map_err(IdentityError::Platform)?,
        )
    }

    /// An explicit device-side connection may create the durable identity
    /// before a local runtime is installed or available. This does not start
    /// or identify an operational instance, and never rebinds foreign data.
    pub fn ensure_local_device(config_dir: &Path) -> Result<DeviceIdentity, IdentityError> {
        Self::ensure_local_device_on(
            config_dir,
            platform::identity().map_err(IdentityError::Platform)?,
        )
    }

    fn ensure_local_device_on(
        config_dir: &Path,
        platform: PlatformIdentity,
    ) -> Result<DeviceIdentity, IdentityError> {
        let stored = Self::load_stored(config_dir, &platform, false)?;
        Ok(DeviceIdentity {
            id: stored.device_id,
            name: platform.hostname,
        })
    }

    fn read_local_on(
        config_dir: &Path,
        platform: PlatformIdentity,
    ) -> Result<(MachineIdentity, CallerIdentity), IdentityError> {
        let stored: StoredIdentity =
            serde_json::from_slice(&fs::read(config_dir.join(IDENTITY_FILE))?)?;
        if stored.binding != binding(&platform) {
            return Err(IdentityError::Changed);
        }
        Ok((
            MachineIdentity {
                id: stored.machine_id,
                name: platform.hostname,
            },
            CallerIdentity {
                participant_id: stored.owner_id,
                device_id: stored.device_id,
            },
        ))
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
        let profile = normalize_profile(profile)?;
        let _lock = lock(config_dir)?;
        let (file, mut stored) = self.read_current(config_dir)?;
        stored.require_owner_device(caller)?;
        match stored.owner_profile {
            Some(saved) if saved == profile => Ok(saved),
            Some(_) => Err(IdentityError::ProfileAlreadyConfirmed),
            None => {
                stored.owner_profile = Some(profile.clone());
                stored.owner_profile_revision = Uuid::new_v4();
                persist(config_dir, &file, &stored)?;
                Ok(profile)
            }
        }
    }

    /// Read the live profile for a registered owner device, never its stale handshake.
    pub fn read_owner_profile(
        &self,
        config_dir: &Path,
        caller: CallerIdentity,
    ) -> Result<ProfileSnapshot, IdentityError> {
        let (_, stored) = self.read_current(config_dir)?;
        stored.require_owner_device(caller)?;
        Ok(stored.profile_snapshot())
    }

    /// Read the owner profile for newly admitted managed host work. Local Git
    /// config consumers do not call this method.
    pub fn managed_owner_profile(
        &self,
        config_dir: &Path,
    ) -> Result<ProfileSnapshot, IdentityError> {
        let (_, stored) = self.read_current(config_dir)?;
        Ok(stored.profile_snapshot())
    }

    /// Edit only a confirmed profile, with optimistic concurrency checked
    /// under the same interprocess lock as initial confirmation. IDs and
    /// device registrations remain untouched.
    pub fn update_owner_profile(
        &self,
        config_dir: &Path,
        caller: CallerIdentity,
        expected_revision: Uuid,
        profile: ParticipantProfile,
    ) -> Result<ProfileMutation, IdentityError> {
        let profile = normalize_profile(profile)?;
        let _lock = lock(config_dir)?;
        let (file, mut stored) = self.read_current(config_dir)?;
        stored.require_owner_device(caller)?;
        if stored.owner_profile.is_none() || stored.owner_profile_revision != expected_revision {
            return Ok(ProfileMutation::Conflict {
                canonical: stored.profile_snapshot(),
            });
        }
        if stored.owner_profile.as_ref() != Some(&profile) {
            stored.owner_profile = Some(profile);
            stored.owner_profile_revision = Uuid::new_v4();
            persist(config_dir, &file, &stored)?;
        }
        Ok(ProfileMutation::Saved {
            canonical: stored.profile_snapshot(),
        })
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

    fn load_stored(
        config_dir: &Path,
        platform: &PlatformIdentity,
        allow_rebind: bool,
    ) -> Result<StoredIdentity, IdentityError> {
        let binding = binding(platform);
        let file = config_dir.join(IDENTITY_FILE);

        let _lock = lock(config_dir)?;
        let previous: Option<StoredIdentity> = match fs::read(&file) {
            Ok(data) => Some(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let stored = match previous {
            Some(previous) if previous.binding == binding => previous,
            Some(_) if !allow_rebind => return Err(IdentityError::Changed),
            _ => {
                let stored = StoredIdentity {
                    binding,
                    machine_id: Uuid::new_v4(),
                    owner_id: Uuid::new_v4(),
                    device_id: Uuid::new_v4(),
                    owner_desktop_devices: BTreeMap::new(),
                    owner_profile: None,
                    owner_profile_revision: Uuid::nil(),
                };
                persist(config_dir, &file, &stored)?;
                stored
            }
        };

        Ok(stored)
    }

    fn load_on(config_dir: &Path, platform: PlatformIdentity) -> Result<Self, IdentityError> {
        let stored = Self::load_stored(config_dir, &platform, true)?;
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

fn normalize_profile(profile: ParticipantProfile) -> Result<ParticipantProfile, IdentityError> {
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
    Ok(profile)
}

fn valid_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_LABEL_BYTES
        && !value.contains(char::is_control)
        && !value.contains(['<', '>'])
}

fn lock(config_dir: &Path) -> Result<File, IdentityError> {
    super::device::create_config_dir(config_dir)?;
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
        assert!(RuntimeIdentity::read_local_on(path, platform(1, 1, "host")).is_err());
        assert_eq!(fs::read_dir(path).unwrap().count(), 0);
        let host = RuntimeIdentity::load_on(path, platform(1, 1, "host")).unwrap();
        let bytes = fs::read(path.join(IDENTITY_FILE)).unwrap();
        let (machine, caller) =
            RuntimeIdentity::read_local_on(path, platform(1, 1, "renamed")).unwrap();
        assert_eq!(machine.id, host.machine.id);
        assert_eq!(caller, host.owner());
        assert!(matches!(
            RuntimeIdentity::read_local_on(path, platform(2, 1, "other")),
            Err(IdentityError::Changed)
        ));
        assert_eq!(fs::read(path.join(IDENTITY_FILE)).unwrap(), bytes);
    }

    #[test]
    fn explicit_device_identity_precedes_runtime_without_rebinding() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path();
        assert!(RuntimeIdentity::read_local_on(path, platform(1, 1, "host")).is_err());
        let device = RuntimeIdentity::ensure_local_device_on(path, platform(1, 1, "host")).unwrap();
        let bytes = fs::read(path.join(IDENTITY_FILE)).unwrap();
        let repeated =
            RuntimeIdentity::ensure_local_device_on(path, platform(1, 1, "renamed")).unwrap();
        assert_eq!(repeated.id, device.id);
        assert_eq!(repeated.name, "renamed");
        assert!(matches!(
            RuntimeIdentity::ensure_local_device_on(path, platform(2, 1, "other")),
            Err(IdentityError::Changed)
        ));
        assert_eq!(fs::read(path.join(IDENTITY_FILE)).unwrap(), bytes);
        let host = RuntimeIdentity::load_on(path, platform(1, 1, "host")).unwrap();
        assert_eq!(host.owner().device_id, device.id);
        assert_eq!(fs::read(path.join(IDENTITY_FILE)).unwrap(), bytes);
    }

    #[test]
    fn profile_edits_are_revisioned_owner_only_and_survive_restart() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path();
        let host = RuntimeIdentity::load_on(path, platform(1, 1, "host")).unwrap();
        let register = || {
            host.register_owner_device(
                path,
                DeviceIdentity {
                    id: Uuid::new_v4(),
                    name: "Desktop".into(),
                },
            )
            .unwrap()
            .0
        };
        let first = register();
        let second = register();
        let initial = ParticipantProfile {
            name: "Initial".into(),
            email: "owner@example.test".into(),
        };
        let new = ParticipantProfile {
            name: "Updated".into(),
            email: "new@example.test".into(),
        };
        let unconfirmed = host.read_owner_profile(path, first).unwrap();
        assert!(matches!(
            host.update_owner_profile(path, first, unconfirmed.revision, new.clone())
                .unwrap(),
            ProfileMutation::Conflict { .. }
        ));
        host.confirm_owner_profile(path, first, initial.clone())
            .unwrap();
        // Simulate a durable profile written by a pre-revision runtime.
        let file = path.join(IDENTITY_FILE);
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("ownerProfileRevision");
        fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let baseline = host.read_owner_profile(path, first).unwrap();
        assert_eq!(baseline.revision, Uuid::nil());
        assert_eq!(baseline, host.read_owner_profile(path, second).unwrap());
        assert_eq!(baseline.profile, Some(initial.clone()));
        let config_before = fs::read(&file).unwrap();
        assert!(matches!(
            host.update_owner_profile(path, host.owner(), baseline.revision, new.clone()),
            Err(IdentityError::UnregisteredDevice)
        ));
        assert!(matches!(
            host.update_owner_profile(
                path,
                first,
                baseline.revision,
                ParticipantProfile {
                    name: "Invalid\nName".into(),
                    email: "bad".into()
                }
            ),
            Err(IdentityError::InvalidProfile)
        ));
        assert_eq!(fs::read(&file).unwrap(), config_before);
        let ProfileMutation::Saved { canonical } = host
            .update_owner_profile(path, first, baseline.revision, new.clone())
            .unwrap()
        else {
            panic!("expected edit")
        };
        assert_ne!(canonical.revision, baseline.revision);
        assert_eq!(canonical.participant_id, first.participant_id);
        assert_eq!(canonical.profile, Some(new.clone()));
        assert_eq!(host.read_owner_profile(path, second).unwrap(), canonical);
        assert_eq!(
            host.update_owner_profile(path, second, baseline.revision, initial.clone())
                .unwrap(),
            ProfileMutation::Conflict {
                canonical: canonical.clone()
            }
        );
        assert!(matches!(
            host.confirm_owner_profile(path, second, initial),
            Err(IdentityError::ProfileAlreadyConfirmed)
        ));
        let restarted = RuntimeIdentity::load_on(path, platform(1, 1, "host")).unwrap();
        assert_eq!(restarted.owner(), host.owner());
        assert_eq!(restarted.managed_owner_profile(path).unwrap(), canonical);
        assert_eq!(
            restarted.read_owner_profile(path, second).unwrap(),
            canonical
        );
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

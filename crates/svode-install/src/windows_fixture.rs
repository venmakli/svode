//! Prepared Windows package-activation seam. Only the private, explicitly
//! isolated fixture directory is accepted; installed source selection and
//! legacy writer admission remain separate gates. The host must hold its
//! existing startup transaction for every mutation and prove the old owner
//! retired before publishing a replacement.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::host_inspection::{Pending, Phase, reserve_update};
use crate::{InstallError, VERSION};

const STATE: &str = "fixture-installation.json";
const PACKAGES: &str = "fixture-packages";
const BINARY: &str = "svode-server.exe";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    version: String,
    sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    enabled: bool,
    launcher: String,
    active: String,
    pending: Option<Pending>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FixtureStatus {
    pub enabled: bool,
    pub active: String,
    pub candidate: Option<String>,
    pub retiring: bool,
    pub error: Option<String>,
}

pub struct FixtureInstall {
    root: PathBuf,
}

fn invalid(message: impl Into<String>) -> InstallError {
    InstallError::new("INSTALL_UPDATE_INVALID", message)
}

fn valid_slot(slot: &str) -> bool {
    !slot.is_empty()
        && slot.len() <= 64
        && slot
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

impl FixtureInstall {
    pub fn at(directory: &Path) -> Result<Self, InstallError> {
        if !directory.is_absolute()
            || directory.file_name().and_then(|name| name.to_str()) != Some(".rt")
            || !directory
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("svode-fixture-") && valid_slot(name))
        {
            return Err(invalid(
                "Expected the private Windows fixture runtime directory",
            ));
        }
        Ok(Self {
            root: directory.to_owned(),
        })
    }

    pub fn exists(&self) -> Result<bool, InstallError> {
        match fs::symlink_metadata(self.root.join(STATE)) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => Ok(true),
            Ok(_) => Err(invalid("Invalid fixture installation record")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(InstallError::io(&self.root.join(STATE), error)),
        }
    }

    pub fn enabled(&self) -> Result<bool, InstallError> {
        if !self.exists()? {
            return Ok(false);
        }
        Ok(self.read()?.enabled)
    }

    pub fn status(&self) -> Result<FixtureStatus, InstallError> {
        let state = self.read()?;
        Ok(FixtureStatus {
            enabled: state.enabled,
            active: state.active,
            candidate: state
                .pending
                .as_ref()
                .map(|pending| pending.candidate.clone()),
            retiring: state
                .pending
                .as_ref()
                .is_some_and(|pending| matches!(pending.phase, Phase::Retiring | Phase::Booting)),
            error: state.pending.and_then(|pending| pending.error),
        })
    }

    /// A fixture may stage only the actual running Svode server, never an
    /// arbitrary executable selected by a service argument or PATH.
    fn stage_self(&self, slot: &str) -> Result<(), InstallError> {
        let source =
            std::env::current_exe().map_err(|error| InstallError::io(&self.root, error))?;
        self.copy_package(slot, &source, VERSION)
    }

    fn copy_package(&self, slot: &str, source: &Path, version: &str) -> Result<(), InstallError> {
        let directory = self.package_directory(slot)?;
        fs::create_dir_all(self.root.join(PACKAGES))
            .map_err(|error| InstallError::io(&self.root, error))?;
        fs::create_dir(&directory).map_err(|error| InstallError::io(&directory, error))?;
        let destination = directory.join(BINARY);
        (|| {
            let sha256 = hash(source)?;
            fs::copy(source, &destination)
                .map_err(|error| InstallError::io(&destination, error))?;
            if hash(&destination)? != sha256 {
                return Err(invalid("Staged server bytes changed"));
            }
            let package = Package {
                version: version.to_owned(),
                sha256,
            };
            let record = directory.join("package.json");
            let bytes = serde_json::to_vec(&package).map_err(|error| invalid(error.to_string()))?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&record)
                .map_err(|error| InstallError::io(&record, error))?;
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|error| InstallError::io(&record, error))?;
            OpenOptions::new()
                .write(true)
                .open(&destination)
                .and_then(|file| file.sync_all())
                .map_err(|error| InstallError::io(&destination, error))?;
            Ok(())
        })()
        // A failed/staged package directory is retained as evidence. Its
        // immutable name is never reused by a later attempt.
    }

    pub fn initialize(&self, slot: &str) -> Result<(), InstallError> {
        if self.exists()? {
            return Err(invalid("Fixture selection already exists"));
        }
        self.stage_self(slot)?;
        self.write(&State {
            enabled: true,
            launcher: slot.to_owned(),
            active: slot.to_owned(),
            pending: None,
        })
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), InstallError> {
        let mut state = self.read()?;
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.phase != Phase::Failed)
        {
            return Err(invalid("An installation update is pending"));
        }
        state.enabled = enabled;
        self.write(&state)
    }

    pub fn stage(&self, slot: &str) -> Result<(), InstallError> {
        let mut state = self.read()?;
        if !state.enabled
            || state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.phase != Phase::Failed)
        {
            return Err(invalid("The fixture is disabled or an update is pending"));
        }
        let active = self.record(&state.active)?;
        if semver::Version::parse(VERSION)
            .map_err(|error| invalid(error.to_string()))?
            .cmp_precedence(
                &semver::Version::parse(&active.version)
                    .map_err(|error| invalid(error.to_string()))?,
            )
            .is_lt()
        {
            return Err(InstallError::new(
                "INSTALL_DOWNGRADE",
                "A fixture replacement cannot downgrade the package",
            ));
        }
        self.stage_self(slot)?;
        state.pending = Some(Pending {
            candidate: slot.to_owned(),
            previous: Some(state.active.clone()),
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
        });
        self.write(&state)
    }

    pub fn confirm(&self, slot: &str, confirmation: String) -> Result<(), InstallError> {
        let mut state = self.read()?;
        let pending = state
            .pending
            .as_mut()
            .filter(|pending| pending.phase == Phase::Waiting && pending.candidate == slot)
            .ok_or_else(|| invalid("The staged update changed"))?;
        pending.confirm(confirmation);
        self.write(&state)
    }

    pub fn reserve(
        &self,
        decide: impl FnOnce(Option<&str>) -> bool,
        has_work: impl FnOnce() -> bool,
    ) -> Result<Option<String>, InstallError> {
        let mut state = self.read()?;
        let Some(pending) = state.pending.clone() else {
            return Ok(None);
        };
        let current = state.active.clone();
        reserve_update(
            pending,
            |pending| {
                if pending.previous.as_deref() != Some(&current) {
                    return Err(invalid("The active selection changed"));
                }
                self.binary(&pending.candidate)?;
                Ok(())
            },
            |pending| {
                state.pending = Some(pending.clone());
                self.write(&state)
            },
            decide,
            has_work,
        )
    }

    /// Caller has proved the former process, private channel and project
    /// claims gone. Publish the new pointer and Booting receipt together.
    pub fn begin_boot(&self) -> Result<bool, InstallError> {
        let mut state = self.read()?;
        let Some(mut pending) = state
            .pending
            .take()
            .filter(|pending| pending.phase == Phase::Retiring)
        else {
            return Ok(false);
        };
        if pending.previous.as_deref() != Some(&state.active) {
            return Err(invalid("The active selection changed"));
        }
        if let Err(error) = self.binary(&pending.candidate) {
            pending.fail(&error);
            state.pending = Some(pending);
            self.write(&state)?;
            return Ok(true); // restart the verified former package
        }
        state.active = pending.candidate.clone();
        pending.phase = Phase::Booting;
        state.pending = Some(pending);
        self.write(&state)?;
        Ok(true)
    }

    pub fn finish_boot(&self, executable: &Path) -> Result<(), InstallError> {
        let mut state = self.read()?;
        if !state.enabled
            || self.binary(&state.active)?.canonicalize().ok().as_deref() != Some(executable)
        {
            return Err(invalid(
                "The running server is not the verified active fixture package",
            ));
        }
        if let Some(pending) = &state.pending {
            if pending.phase == Phase::Booting && pending.candidate == state.active {
                state.pending = None;
                self.write(&state)?;
            } else if matches!(pending.phase, Phase::Booting | Phase::Retiring) {
                return Err(invalid("Another installation handoff is in progress"));
            }
        }
        Ok(())
    }

    /// Never roll back an admitted new runtime. This is called only with the
    /// same startup transaction and absence of a serving owner established.
    pub fn rollback_boot(&self, reason: &str) -> Result<bool, InstallError> {
        let mut state = self.read()?;
        let Some(mut pending) = state
            .pending
            .take()
            .filter(|pending| pending.phase == Phase::Booting)
        else {
            return Ok(false);
        };
        if state.active != pending.candidate {
            return Err(invalid("The active selection changed"));
        }
        let previous = pending
            .previous
            .as_ref()
            .ok_or_else(|| invalid("No previous package"))?;
        self.binary(previous)?;
        state.active = previous.clone();
        pending.fail(&invalid(reason));
        state.pending = Some(pending);
        self.write(&state)?;
        Ok(true)
    }

    /// A disappearing process alone does not prove the former runtime
    /// acknowledged its admission fence and drained its work. Abandon that
    /// retirement without changing the selected package.
    pub fn cancel_retirement(&self, reason: &str) -> Result<bool, InstallError> {
        let mut state = self.read()?;
        let Some(mut pending) = state
            .pending
            .take()
            .filter(|pending| pending.phase == Phase::Retiring)
        else {
            return Ok(false);
        };
        if pending.previous.as_deref() != Some(&state.active) {
            return Err(invalid("The active selection changed"));
        }
        pending.fail(&invalid(reason));
        state.pending = Some(pending);
        self.write(&state)?;
        Ok(true)
    }

    /// A prepared fixture's isolated child cannot resolve the runner's
    /// Roaming AppData from its deliberately private environment. Recover
    /// the directory only from the exact selected package image, not a path
    /// supplied by the caller. Enrollment rechecks it under the host lock.
    pub fn configuration_for_active_binary(
        executable: &Path,
        identifier: &str,
    ) -> Result<PathBuf, InstallError> {
        let binary = executable
            .canonicalize()
            .map_err(|error| InstallError::io(executable, error))?;
        let private = binary
            .ancestors()
            .nth(3)
            .ok_or_else(|| invalid("Not a fixture package image"))?;
        let config = private
            .parent()
            .filter(|path| path.file_name().and_then(|name| name.to_str()) == Some(identifier))
            .ok_or_else(|| invalid("The fixture package belongs to another installation"))?;
        let install = Self::at(private)?;
        let active = install.active_binary()?;
        if active
            .canonicalize()
            .map_err(|error| InstallError::io(&active, error))?
            != binary
        {
            return Err(invalid("Not the selected fixture package image"));
        }
        Ok(config.to_owned())
    }

    pub fn active_binary(&self) -> Result<PathBuf, InstallError> {
        self.binary(&self.read()?.active)
    }
    pub fn launcher_binary(&self) -> Result<PathBuf, InstallError> {
        self.binary(&self.read()?.launcher)
    }

    fn package_directory(&self, slot: &str) -> Result<PathBuf, InstallError> {
        if !valid_slot(slot) {
            return Err(invalid("Invalid fixture package identifier"));
        }
        Ok(self.root.join(PACKAGES).join(slot))
    }

    fn record(&self, slot: &str) -> Result<Package, InstallError> {
        let path = self.package_directory(slot)?.join("package.json");
        read_json(&path)
    }

    fn binary(&self, slot: &str) -> Result<PathBuf, InstallError> {
        let record = self.record(slot)?;
        let path = self.package_directory(slot)?.join(BINARY);
        if hash(&path)? != record.sha256 {
            return Err(invalid(
                "The staged server bytes no longer match the immutable package",
            ));
        }
        Ok(path)
    }

    fn read(&self) -> Result<State, InstallError> {
        let path = self.root.join(STATE);
        let bytes = std::fs::read(&path).map_err(|error| InstallError::io(&path, error))?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| invalid(&error.to_string()))?;
        if let Some(pending) = value.get("pending").filter(|value| !value.is_null()) {
            Pending::decode(&serde_json::to_vec(pending).map_err(|e| invalid(&e.to_string()))?)?;
        }
        serde_json::from_slice(&bytes).map_err(|e| invalid(&e.to_string()))
    }

    fn write(&self, state: &State) -> Result<(), InstallError> {
        // Same-directory replace, preserving one complete old/new state. The
        // caller holds the common startup transaction for this fixture.
        let path = self.root.join(STATE);
        let next = path.with_extension("next");
        match fs::remove_file(&next) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(InstallError::io(&next, error)),
        }
        let result = (|| {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&next)?;
            serde_json::to_writer(&mut file, state).map_err(io::Error::other)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&next, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&next);
        }
        result.map_err(|error| InstallError::io(&path, error))
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, InstallError> {
    let file = File::open(path).map_err(|error| InstallError::io(path, error))?;
    serde_json::from_reader(file).map_err(|error| invalid(error.to_string()))
}

fn hash(path: &Path) -> Result<String, InstallError> {
    let mut file = File::open(path).map_err(|error| InstallError::io(path, error))?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let size = file
            .read(&mut buffer)
            .map_err(|error| InstallError::io(path, error))?;
        if size == 0 {
            return Ok(format!("{:x}", digest.finalize()));
        }
        digest.update(&buffer[..size]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_failed_standby_schema_windows_fixture_refuses_reserved_field() {
        let tmp = tempfile::tempdir().unwrap();
        let directory = tmp.path().join("svode-fixture-standby-schema").join(".rt");
        fs::create_dir_all(&directory).unwrap();
        let install = FixtureInstall::at(&directory).unwrap();
        let state = State {
            enabled: true,
            launcher: "fixture".into(),
            active: "desktop-1.0.0-a".into(),
            pending: Some(Pending {
                candidate: "desktop-1.0.1-b".into(),
                previous: None,
                standalone: None,
                phase: Phase::Failed,
                confirmation: None,
                error: Some("fixture".into()),
            }),
        };
        install.write(&state).unwrap();
        let path = directory.join(STATE);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["pending"]["historical_standby_adjustment"] = serde_json::json!({});
        let bytes = serde_json::to_vec(&value).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(install.status().is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let mut malformed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        malformed["pending"]["historical_standby_adjustment"] = serde_json::Value::Null;
        let bytes = serde_json::to_vec(&malformed).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(install.status().is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn prepared_windows_packages_share_pending_fence_and_recover_previous() {
        let parent = tempfile::Builder::new()
            .prefix("svode-fixture-")
            .tempdir()
            .unwrap();
        let root = parent.path().join(".rt");
        fs::create_dir(&root).unwrap();
        let install = FixtureInstall::at(&root).unwrap();
        let source = parent.path().join("server-fixture-bytes");
        fs::write(&source, b"original immutable server fixture").unwrap();
        install.copy_package("v1", &source, "0.0.11").unwrap();
        fs::write(&source, b"next immutable server fixture").unwrap();
        install.copy_package("v2", &source, "0.0.12").unwrap();
        let pending = Pending {
            candidate: "v2".into(),
            previous: Some("v1".into()),
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
        };
        install
            .write(&State {
                enabled: true,
                launcher: "v1".into(),
                active: "v1".into(),
                pending: Some(pending.clone()),
            })
            .unwrap();
        let identifier = parent.path().file_name().unwrap().to_str().unwrap();
        assert_eq!(
            FixtureInstall::configuration_for_active_binary(
                &install.active_binary().unwrap(),
                identifier,
            )
            .unwrap(),
            parent.path().canonicalize().unwrap()
        );
        assert!(
            FixtureInstall::configuration_for_active_binary(
                &install.active_binary().unwrap(),
                "svode-fixture-another",
            )
            .is_err()
        );
        assert!(
            FixtureInstall::configuration_for_active_binary(
                &install.binary("v2").unwrap(),
                identifier,
            )
            .is_err()
        );
        assert_eq!(
            install
                .reserve(|_| panic!("live work has no confirmation"), || true)
                .unwrap(),
            None
        );
        install.confirm("v2", "former-instance".into()).unwrap();
        assert_eq!(
            install
                .reserve(
                    |confirmation| {
                        assert_eq!(confirmation, Some("former-instance"));
                        false
                    },
                    || true
                )
                .unwrap(),
            None
        );
        assert_eq!(install.status().unwrap().active, "v1");
        assert!(!install.status().unwrap().retiring);
        assert_eq!(
            install
                .reserve(
                    |confirmation| {
                        assert_eq!(confirmation, None);
                        true
                    },
                    || false
                )
                .unwrap()
                .as_deref(),
            Some("v2")
        );
        assert_eq!(install.status().unwrap().active, "v1");
        assert!(install.begin_boot().unwrap());
        assert_eq!(install.status().unwrap().active, "v2");
        assert!(
            install
                .rollback_boot("candidate failed before readiness")
                .unwrap()
        );
        let report = install.status().unwrap();
        assert_eq!(report.active, "v1");
        assert!(report.error.is_some());
        assert!(!install.rollback_boot("stale rollback").unwrap());
        assert_eq!(
            fs::read(install.active_binary().unwrap()).unwrap(),
            b"original immutable server fixture"
        );
        install
            .write(&State {
                enabled: true,
                launcher: "v1".into(),
                active: "v1".into(),
                pending: Some(pending.clone()),
            })
            .unwrap();
        assert_eq!(
            install.reserve(|_| true, || false).unwrap().as_deref(),
            Some("v2")
        );
        assert!(
            install
                .cancel_retirement("owner disappeared before clean retirement")
                .unwrap()
        );
        assert_eq!(install.status().unwrap().active, "v1");
        assert!(!install.begin_boot().unwrap());
        // Invalid bytes never pass the common retirement gate.
        fs::write(
            install.package_directory("v2").unwrap().join(BINARY),
            b"wrong",
        )
        .unwrap();
        install
            .write(&State {
                enabled: true,
                launcher: "v1".into(),
                active: "v1".into(),
                pending: Some(pending),
            })
            .unwrap();
        assert!(
            install
                .reserve(
                    |_| panic!("invalid package cannot close admission"),
                    || false
                )
                .is_err()
        );
        assert_eq!(install.status().unwrap().active, "v1");
        assert!(install.status().unwrap().error.is_some());
    }
}

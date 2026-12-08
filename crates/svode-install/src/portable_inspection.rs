//! The read-only inspection exchange also works before the launcher exists.

use std::collections::HashMap;

use crate::InstallError;
use crate::archive::StandaloneTarget;
use crate::host_inspection::{
    HostInspection, HostInstallation, InspectionSource, MAX_RUNTIME_RECORD_BYTES, Pending,
    PendingJournal, RuntimeEvidence, RuntimeRecord, StoredRuntime, inspect_installation,
    legacy_completion_unverified, update_in_progress,
};

pub const SCRIPT: &str = concat!(
    include_str!("select-server.sh"),
    include_str!("inspect-host.sh")
);
pub const MARKER: &[u8] = b"SVODE-HOST-INSPECTION-1\n";
pub const MAX_OUTPUT: usize = 256 * 1024;

pub fn supported_target(host: &HostInspection) -> Option<StandaloneTarget> {
    match (host.operating_system.as_str(), host.architecture.as_str()) {
        ("macos", "aarch64") => Some(StandaloneTarget::MacArm64),
        ("macos", "x86_64") => Some(StandaloneTarget::MacX64),
        ("linux", "x86_64") => Some(StandaloneTarget::LinuxX64),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Evidence<'a> {
    record: &'a str,
    has_cli: bool,
    has_mcp: bool,
    has_payload: bool,
    has_server: bool,
}

impl Evidence<'_> {
    fn runtime_record(&self) -> Result<RuntimeRecord, InstallError> {
        if self.record.len() > MAX_RUNTIME_RECORD_BYTES {
            return Err(unreadable());
        }
        let stored: StoredRuntime = serde_json::from_str(self.record).map_err(|_| unreadable())?;
        Ok(stored.record)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Snapshot<'a> {
    Absent,
    Unknown,
    Present {
        root: &'a str,
        reserved_legacy: bool,
        is_project: bool,
        current: &'a str,
        standalone: &'a str,
        pending: Option<&'a str>,
        runtimes: HashMap<&'a str, Evidence<'a>>,
    },
}

fn malformed() -> InstallError {
    InstallError::new(
        "HOST_INSPECTION_INVALID",
        "Could not read the host inspection. Check the installation state and retry.",
    )
}

fn unreadable() -> InstallError {
    InstallError::new(
        "INVALID_RUNTIME",
        "The installed bundle is incomplete or unreadable",
    )
}

fn next<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Result<&'a str, InstallError> {
    fields.next().ok_or_else(malformed)
}

fn yes<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Result<bool, InstallError> {
    match next(fields)? {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(malformed()),
    }
}

fn snapshot<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Result<Snapshot<'a>, InstallError> {
    match next(fields)? {
        "absent" => Ok(Snapshot::Absent),
        "unknown" => Ok(Snapshot::Unknown),
        status @ ("present" | "present-legacy") => {
            let root = next(fields)?;
            if !root.starts_with('/') {
                return Err(malformed());
            }
            let is_project = yes(fields)?;
            let current = next(fields)?;
            let standalone = next(fields)?;
            let pending = if yes(fields)? {
                Some(next(fields)?)
            } else {
                None
            };
            let mut runtimes = HashMap::new();
            loop {
                let id = next(fields)?;
                if id.is_empty() {
                    break;
                }
                let evidence = Evidence {
                    record: next(fields)?,
                    has_cli: yes(fields)?,
                    has_mcp: yes(fields)?,
                    has_payload: yes(fields)?,
                    has_server: yes(fields)?,
                };
                if runtimes.len() >= 128 || runtimes.insert(id, evidence).is_some() {
                    return Err(malformed());
                }
            }
            Ok(Snapshot::Present {
                root,
                reserved_legacy: status == "present-legacy",
                is_project,
                current,
                standalone,
                pending,
                runtimes,
            })
        }
        _ => Err(malformed()),
    }
}

impl InspectionSource for Snapshot<'_> {
    fn is_empty(&self) -> Result<bool, InstallError> {
        match self {
            Self::Absent => Ok(true),
            Self::Present { .. } => Ok(false),
            Self::Unknown => Err(unreadable()),
        }
    }

    fn check_not_project(&self) -> Result<(), InstallError> {
        match self {
            Self::Present {
                is_project: false, ..
            } => Ok(()),
            _ => Err(InstallError::new(
                "STABLE_LOCATION_IS_PROJECT",
                "The home directory is a Svode project, so ~/.svode cannot hold the Svode runtime",
            )),
        }
    }

    fn link(&self, name: &str) -> Result<String, InstallError> {
        let Self::Present {
            root,
            current,
            standalone,
            ..
        } = self
        else {
            return Err(unreadable());
        };
        let target = if name == "current" {
            current
        } else {
            standalone
        };
        // readlink writes exactly one trailing newline. Preserve any
        // newline actually present in the link so it cannot look valid.
        let target = target.strip_suffix('\n').ok_or_else(unreadable)?;
        let relative = target
            .strip_prefix(root)
            .and_then(|path| path.strip_prefix('/'))
            .unwrap_or(target);
        relative
            .strip_prefix("runtimes/")
            .filter(|id| !id.is_empty() && !id.contains('/'))
            .map(str::to_owned)
            .ok_or_else(unreadable)
    }

    fn pending(&self) -> Result<Option<Pending>, InstallError> {
        let Self::Present {
            pending,
            reserved_legacy,
            runtimes,
            ..
        } = self
        else {
            return Err(unreadable());
        };
        // Preserve the existing typed refusal for a legacy pending journal.
        let pending = pending
            .map(|record| {
                PendingJournal::decode(record.as_bytes())
                    .map_err(|_| unreadable())?
                    .ordinary()
            })
            .transpose()?;
        // A portable snapshot can refuse delivery but cannot attest to
        // native completion or authorize historical serving. Even metadata
        // for an unselected or staged generation can retain migration
        // lineage after the pending journal has disappeared.
        if *reserved_legacy {
            return Err(legacy_completion_unverified());
        }
        for evidence in runtimes.values() {
            if evidence.runtime_record()?.legacy_lineage_sha256.is_some() {
                return Err(legacy_completion_unverified());
            }
        }
        Ok(pending)
    }

    fn runtime(&self, id: &str) -> Result<RuntimeEvidence, InstallError> {
        let Self::Present { runtimes, .. } = self else {
            return Err(unreadable());
        };
        let evidence = runtimes.get(id).ok_or_else(unreadable)?;
        let record = evidence.runtime_record()?;
        Ok(RuntimeEvidence {
            record,
            has_cli: evidence.has_cli,
            has_mcp: evidence.has_mcp,
            has_payload: evidence.has_payload,
            has_server: evidence.has_server,
        })
    }
}

/// Decode a bounded stdout buffer after ignoring the login shell's startup lines.
/// Partial, conflicting and overlong observations never imply an absent bundle.
pub fn parse(output: &[u8]) -> Result<HostInspection, InstallError> {
    if output.len() > MAX_OUTPUT {
        return Err(malformed());
    }
    let position = output
        .split_inclusive(|b| *b == b'\n')
        .scan(0, |offset, line| {
            *offset += line.len();
            Some((line, *offset))
        })
        .find_map(|(line, end)| (line == MARKER && end <= 64 * 1024).then_some(end))
        .ok_or_else(malformed)?;
    let bytes = &output[position..];
    let data = std::str::from_utf8(bytes.strip_suffix(&[0]).ok_or_else(malformed)?)
        .map_err(|_| malformed())?;
    let mut fields = data.split('\0');
    let account = next(&mut fields)?.to_owned();
    let os = next(&mut fields)?;
    let arch = next(&mut fields)?;
    if account.is_empty() || os.is_empty() || arch.is_empty() {
        return Err(malformed());
    }
    let operating_system = match os {
        "Darwin" => "macos".to_owned(),
        "Linux" => "linux".to_owned(),
        _ => os.to_owned(),
    };
    let architecture = match arch {
        "arm64" | "aarch64" => "aarch64".to_owned(),
        _ => arch.to_owned(),
    };
    let first = snapshot(&mut fields)?;
    let second = snapshot(&mut fields)?;
    if next(&mut fields)? != "end" || fields.next().is_some() {
        return Err(malformed());
    }
    let installation = if first == second {
        inspect_installation(&first)
    } else {
        Err(update_in_progress())
    }
    .unwrap_or_else(|error| HostInstallation::Unknown {
        code: error.code.to_owned(),
        reason: error.message,
    });
    Ok(HostInspection {
        account,
        operating_system,
        architecture,
        installation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_overlong_and_conflicting_observations_do_not_claim_absence() {
        let mut prefix = MARKER.to_vec();
        prefix.extend(b"owner\0Linux\0x86_64\0");
        let mut valid = prefix.clone();
        valid.extend(b"absent\0absent\0end\0");
        let report = parse(&valid).unwrap();
        assert_eq!(report.installation, HostInstallation::Absent);
        assert_eq!(supported_target(&report), Some(StandaloneTarget::LinuxX64));
        assert!(parse(&valid[..valid.len() - 1]).is_err());
        let mut different = prefix;
        different.extend(b"absent\0unknown\0end\0");
        assert!(
            matches!(parse(&different).unwrap().installation, HostInstallation::Unknown {code, ..} if code == "INSTALL_UPDATE_IN_PROGRESS")
        );
        assert!(parse(&vec![b'x'; MAX_OUTPUT + 1]).is_err());
    }

    #[test]
    fn platform_gate_does_not_accept_linux_arm_or_windows_as_first_release_hosts() {
        for (os, arch) in [
            ("Linux", "aarch64"),
            ("Windows", "x86_64"),
            ("FreeBSD", "amd64"),
        ] {
            let mut data = MARKER.to_vec();
            data.extend(format!("owner\0{os}\0{arch}\0absent\0absent\0end\0").as_bytes());
            assert!(supported_target(&parse(&data).unwrap()).is_none());
        }
    }
}

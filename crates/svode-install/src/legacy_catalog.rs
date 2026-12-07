//! Catalog of the preserved subset of the official v0.0.11 Unix release.
//! The historical Desktop binaries are links to a mutable installed path;
//! this catalog cannot attest their old contents after package replacement.

use std::collections::HashMap;
use std::path::Path;

use crate::legacy_permissions::{
    LegacyStablePermissionObservation, ObservedContent, ObservedEntry,
};
use crate::{InstallError, LAUNCHERS, PAYLOAD};

#[derive(Clone, Copy)]
struct FilePin {
    mode: u32,
    size: u64,
    sha256: &'static str,
}

#[derive(Clone, Copy)]
struct PayloadPin {
    path: &'static str,
    mode: u32,
    size: u64,
    sha256: &'static str,
}

impl PayloadPin {
    fn file(self) -> FilePin {
        FilePin {
            mode: self.mode,
            size: self.size,
            sha256: self.sha256,
        }
    }
}

// SHA-256 of the launcher extracted from the retained official universal
// DMG and amd64 DEB respectively; this is byte identity, not a signature
// claim about the historical installed Desktop.
const MACOS_LAUNCHER: FilePin = FilePin {
    mode: 0o755,
    size: 1660224,
    sha256: "0e61f20213cae3850a87b23cafdc5caa23dd30ce544fab56a9018ff590a50d56",
};
const LINUX_LAUNCHER: FilePin = FilePin {
    mode: 0o755,
    size: 882960,
    sha256: "a5a946e3207da42bdf393b8603505a3d65b16497c59ba6eab63607c0c1365e27",
};

// All nine copied payload files and all six directories are identical in
// the two released packages (not development archives or caller manifests).
const PAYLOAD_DIRS: &[&str] = &[
    "",
    ".claude-plugin",
    "bin",
    "skills",
    "skills/svode",
    "skills/svode/references",
];
const PAYLOAD_FILES: &[PayloadPin] = &[
    PayloadPin {
        path: ".claude-plugin/plugin.json",
        mode: 0o0644,
        size: 407,
        sha256: "0704aef94011f4662eaded429d2a160c39980ad67ddf5bd37b6403b212891d4d",
    },
    PayloadPin {
        path: ".mcp.json",
        mode: 0o0644,
        size: 102,
        sha256: "a4ed8c3e508d6a802bc390a556e2c28dfe9a43fbe788df13d16ce6b936c16257",
    },
    PayloadPin {
        path: "bin/svode",
        mode: 0o0755,
        size: 405,
        sha256: "b817fb5e434fc5c9191cf719db0578fd74025b6b58013b71f1241268a0e3617b",
    },
    PayloadPin {
        path: "bin/svode-mcp",
        mode: 0o0755,
        size: 515,
        sha256: "88a1f1fc2e7959d30fdc75d072e1708d02e921fdb7cebb8afb0e6c349d802d6d",
    },
    PayloadPin {
        path: "mcp.json",
        mode: 0o0644,
        size: 177,
        sha256: "6a155d06a9ea67056d4d95520a33ef7b0ea95626c7a7f888762dc7a0431cccf5",
    },
    PayloadPin {
        path: "plugin.json",
        mode: 0o0644,
        size: 482,
        sha256: "039afb043a6c2387de2f8aa082affa30a6c7ffe6c26111c37527c75cb53b2c78",
    },
    PayloadPin {
        path: "skills/svode/SKILL.md",
        mode: 0o0644,
        size: 5686,
        sha256: "129a8381f111fc10db1e0ec1ac72413a1633838e8d4b11c9a28505ef154e8ae7",
    },
    PayloadPin {
        path: "skills/svode/references/model.md",
        mode: 0o0644,
        size: 2291,
        sha256: "a4548255df1c40f6c25b2543751e8d7fed30c80202ca271696536f0ba00e6d5b",
    },
    PayloadPin {
        path: "skills/svode/references/workflows.md",
        mode: 0o0644,
        size: 3794,
        sha256: "f96287a953ece4cf0528b7ca0efa3503449610c710dc63d3d6d986028503501f",
    },
];

struct Catalog<'a> {
    launcher: FilePin,
    payload: &'a [PayloadPin],
}

fn released_catalog() -> Result<Catalog<'static>, InstallError> {
    let launcher = if cfg!(all(
        target_os = "macos",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )) {
        MACOS_LAUNCHER
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        LINUX_LAUNCHER
    } else {
        // There is no official v0.0.11 pin for another Unix target.
        return Err(unverified());
    };
    Ok(Catalog {
        launcher,
        payload: PAYLOAD_FILES,
    })
}

/// Compare only the preserved old stable namespace from the existing
/// ownership/permission observation. The caller must still independently
/// prove the installed new package, host/account, and no known live old
/// work; a successful comparison is neither a drain receipt nor permission
/// to normalize, retire, arm a reboot, publish, or admit an owner.
pub(crate) fn verify(observed: &LegacyStablePermissionObservation) -> Result<(), InstallError> {
    compare(observed, &released_catalog()?)
}

/// The prior release's preserved-pin identity plus the exact projected
/// old physical inventory. This intentionally cannot identify the former
/// installed main binary, whose legacy link target has already changed.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn source_fingerprint(
    inventory: &crate::LegacyRetiredInventory,
) -> Result<String, InstallError> {
    use sha2::{Digest, Sha256};
    inventory.validate()?;
    let catalog = released_catalog()?;
    // Independently retained official v0.0.11 package identities used
    // for the compiled predecessor pins.
    let archive = if cfg!(target_os = "macos") {
        "7e66461010aa1c4a7fcd11e0e175dccffa38d6bd02e108973cccd416a4f45f69"
    } else {
        "f500ac059b087b31ded6c55d1af1b01be62446f35472f09653122fcb860dea66"
    };
    let mut hash = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    field(b"app.svode.legacy-preserved-source.v1");
    field(b"0.0.11");
    field(archive.as_bytes());
    let launcher = catalog.launcher;
    field(launcher.sha256.as_bytes());
    field(&launcher.size.to_le_bytes());
    field(&launcher.mode.to_le_bytes());
    for pin in catalog.payload {
        field(pin.path.as_bytes());
        field(pin.sha256.as_bytes());
        field(&pin.size.to_le_bytes());
        field(&pin.mode.to_le_bytes());
    }
    field(inventory.topology_sha256.as_bytes());
    field(inventory.rollback_sha256.as_bytes());
    Ok(format!("{:x}", hash.finalize()))
}

fn compare(
    observed: &LegacyStablePermissionObservation,
    catalog: &Catalog<'_>,
) -> Result<(), InstallError> {
    let mut entries = HashMap::new();
    for entry in &observed.entries {
        if entries.insert(entry.path.as_path(), entry).is_some() {
            return Err(unverified());
        }
    }
    // No independently trusted published standalone artifact exists for
    // v0.0.11. Do not accept or normalize a guessed standby, however
    // plausible its nominal version and layout.
    if entries.contains_key(Path::new("standalone")) {
        return Err(InstallError::new(
            "INSTALL_LEGACY_SOURCE_UNVERIFIED",
            "The legacy standalone standby has no verified released source",
        ));
    }
    let active = match &take(&mut entries, Path::new("current"))?.content {
        ObservedContent::Link { target } => target,
        _ => return Err(unverified()),
    };
    let id = active
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(unverified)?;
    if !id.starts_with("desktop-0.0.11-")
        || !crate::legacy_transition::safe_runtime_id(id)
        || *active != Path::new("runtimes").join(id)
    {
        return Err(unverified());
    }

    for directory in [
        Path::new(""),
        Path::new("bin"),
        Path::new("runtimes"),
        active.as_path(),
        &active.join("bin"),
        &active.join("plugins"),
    ] {
        require_dir(&mut entries, directory)?;
    }
    // The dynamic runtime record and link origins were already parsed and
    // validated by legacy_permissions::observe's shared recognizer. Only
    // link targets count; never follow them to the already replaced bytes.
    let record = take(&mut entries, &active.join("runtime.json"))?;
    if !matches!(record.content, ObservedContent::File { .. }) || !mode_matches(record, 0o644) {
        return Err(unverified());
    }
    for name in crate::legacy_retirement::ORIGINAL_BINARIES {
        let entry = take(&mut entries, &active.join("bin").join(name))?;
        if !matches!(&entry.content, ObservedContent::Link { target } if *target == observed.candidate_binaries.join(name))
        {
            return Err(unverified());
        }
    }

    for name in LAUNCHERS {
        require_file(&mut entries, &Path::new("bin").join(name), catalog.launcher)?;
    }
    let payload = active.join(PAYLOAD);
    for directory in PAYLOAD_DIRS {
        require_dir(&mut entries, &payload.join(directory))?;
    }
    for pin in catalog.payload {
        require_file(&mut entries, &payload.join(pin.path), pin.file())?;
    }
    if !entries.is_empty() {
        return Err(unverified());
    }
    Ok(())
}

type Entries<'a> = HashMap<&'a Path, &'a ObservedEntry>;

fn take<'a>(entries: &mut Entries<'a>, path: &Path) -> Result<&'a ObservedEntry, InstallError> {
    entries.remove(path).ok_or_else(unverified)
}

fn require_dir(entries: &mut Entries<'_>, path: &Path) -> Result<(), InstallError> {
    let entry = take(entries, path)?;
    if !matches!(entry.content, ObservedContent::Directory) || !mode_matches(entry, 0o755) {
        return Err(unverified());
    }
    Ok(())
}

fn require_file(entries: &mut Entries<'_>, path: &Path, pin: FilePin) -> Result<(), InstallError> {
    let entry = take(entries, path)?;
    if !matches!(&entry.content, ObservedContent::File { sha256 } if sha256 == pin.sha256)
        || entry.identity.size != pin.size
        || !mode_matches(entry, pin.mode)
    {
        return Err(unverified());
    }
    Ok(())
}

fn mode_matches(entry: &ObservedEntry, expected: u32) -> bool {
    let mode = entry.identity.mode & 0o7777;
    // Preserve stricter group/other permissions, but refuse wrong owner
    // access, executable bits on a non-executable file, special bits, or
    // extra access except the existing monotone group-write repair.
    mode & 0o700 == expected & 0o700 && mode & !(expected | 0o020) == 0
}

fn unverified() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_SOURCE_UNVERIFIED",
        "The preserved legacy namespace does not match the recognized released predecessor",
    )
}

// Fixed synthetic byte pins for actual filesystem transaction tests. No
// fixture can replace the compiled released pins outside the test crate.
#[cfg(test)]
pub(crate) mod test_predecessor {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    const LAUNCHER: &[u8] = b"fixed synthetic old launcher";
    const PAYLOAD: &[u8] = b"fixed synthetic copied old payload";

    fn create(path: &Path, bytes: &[u8], mode: u32) {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode | 0o020)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    pub(crate) fn write(launchers: &Path, payload: &Path) {
        for name in LAUNCHERS {
            create(&launchers.join(name), LAUNCHER, 0o755);
        }
        for relative in PAYLOAD_DIRS {
            fs::create_dir_all(payload.join(relative)).unwrap();
        }
        for pin in PAYLOAD_FILES {
            create(&payload.join(pin.path), PAYLOAD, pin.mode);
        }
    }

    pub(crate) fn verify(observed: &LegacyStablePermissionObservation) -> Result<(), InstallError> {
        let launcher_sha = "2615ed4871ef8b554f092b55912064823cb6bedcf85bd09383c1e93df85a90a8";
        let payload_sha = "5fc68c565025f5f22ed107c0677797bba3c7e0579a186ccb55cd948a26147454";
        let payload = PAYLOAD_FILES
            .iter()
            .map(|pin| PayloadPin {
                size: PAYLOAD.len() as u64,
                sha256: payload_sha,
                ..*pin
            })
            .collect::<Vec<_>>();
        compare(
            observed,
            &Catalog {
                launcher: FilePin {
                    mode: 0o755,
                    size: LAUNCHER.len() as u64,
                    sha256: launcher_sha,
                },
                payload: &payload,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObservedIdentity;
    use std::path::PathBuf;

    const FIXTURE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CHANGED_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const ACTIVE: &str = "runtimes/desktop-0.0.11-abc";

    fn fixture_catalog() -> Vec<PayloadPin> {
        PAYLOAD_FILES
            .iter()
            .map(|pin| PayloadPin {
                size: 7,
                sha256: FIXTURE_SHA,
                ..*pin
            })
            .collect()
    }

    fn fixture(payload: &[PayloadPin]) -> (LegacyStablePermissionObservation, Catalog<'_>) {
        let catalog = Catalog {
            launcher: FilePin {
                mode: 0o755,
                size: 3,
                sha256: FIXTURE_SHA,
            },
            payload,
        };
        let identity = ObservedIdentity {
            device: 1,
            inode: 0,
            uid: 1000,
            gid: 1000,
            mode: 0o700,
            links: 1,
            size: 0,
            modified: (1, 0),
            changed: (1, 0),
        };
        let binaries = PathBuf::from("/fixture/Applications/Svode.app/Contents/MacOS");
        let mut entries = Vec::new();
        let mut add = |path: PathBuf, mode: u32, size: u64, content| {
            let inode = entries.len() as u64 + 1;
            entries.push(ObservedEntry {
                path,
                identity: ObservedIdentity {
                    inode,
                    mode,
                    size,
                    ..identity.clone()
                },
                content,
            });
        };
        for path in [
            "",
            "bin",
            "runtimes",
            ACTIVE,
            "runtimes/desktop-0.0.11-abc/bin",
            "runtimes/desktop-0.0.11-abc/plugins",
        ] {
            add(path.into(), 0o775, 0, ObservedContent::Directory);
        }
        add(
            "current".into(),
            0o777,
            0,
            ObservedContent::Link {
                target: ACTIVE.into(),
            },
        );
        add(
            Path::new(ACTIVE).join("runtime.json"),
            0o664,
            1,
            ObservedContent::File {
                sha256: FIXTURE_SHA.into(),
            },
        );
        for name in crate::legacy_retirement::ORIGINAL_BINARIES {
            add(
                Path::new(ACTIVE).join("bin").join(name),
                0o777,
                0,
                ObservedContent::Link {
                    target: binaries.join(name),
                },
            );
        }
        for name in LAUNCHERS {
            add(
                Path::new("bin").join(name),
                catalog.launcher.mode,
                catalog.launcher.size,
                ObservedContent::File {
                    sha256: catalog.launcher.sha256.into(),
                },
            );
        }
        let stable_payload = Path::new(ACTIVE).join(PAYLOAD);
        for path in PAYLOAD_DIRS {
            add(
                stable_payload.join(path),
                0o775,
                0,
                ObservedContent::Directory,
            );
        }
        for pin in catalog.payload {
            add(
                stable_payload.join(pin.path),
                pin.mode,
                pin.size,
                ObservedContent::File {
                    sha256: pin.sha256.into(),
                },
            );
        }
        (
            LegacyStablePermissionObservation {
                namespace: "/fixture/home/.svode".into(),
                parent: identity,
                candidate_binaries: binaries,
                candidate_payload:
                    "/fixture/Applications/Svode.app/Contents/Resources/plugins/svode".into(),
                candidate_version: "0.0.12".into(),
                candidate_content_sha256: CHANGED_SHA.into(),
                entries,
            },
            catalog,
        )
    }

    #[test]
    fn released_catalog_requires_every_preserved_file_before_and_after_mode_closure() {
        let pins = fixture_catalog();
        let (mut observed, catalog) = fixture(&pins);
        compare(&observed, &catalog).unwrap();
        for entry in &mut observed.entries {
            if !matches!(entry.content, ObservedContent::Link { .. }) {
                entry.identity.mode &= !0o020;
            }
        }
        compare(&observed, &catalog).unwrap();
        for entry in &mut observed.entries {
            if !matches!(entry.content, ObservedContent::Link { .. }) {
                entry.identity.mode &= !0o077;
            }
        }
        compare(&observed, &catalog).unwrap();

        let paths: Vec<_> = LAUNCHERS
            .into_iter()
            .map(|name| Path::new("bin").join(name))
            .chain(
                pins.iter()
                    .map(|pin| Path::new(ACTIVE).join(PAYLOAD).join(pin.path)),
            )
            .collect();
        for path in paths {
            let mut changed = observed.clone();
            let entry = changed
                .entries
                .iter_mut()
                .find(|entry| entry.path == path)
                .unwrap();
            entry.content = ObservedContent::File {
                sha256: CHANGED_SHA.into(),
            };
            assert!(compare(&changed, &catalog).is_err(), "changed {path:?}");
            let mut missing = observed.clone();
            missing.entries.retain(|entry| entry.path != path);
            assert!(compare(&missing, &catalog).is_err(), "missing {path:?}");
        }
    }

    #[test]
    fn released_catalog_refuses_wrong_modes_kinds_unknown_links_and_standby() {
        let pins = fixture_catalog();
        let (observed, catalog) = fixture(&pins);
        for mutation in 0..10 {
            let mut wrong = observed.clone();
            let payload = Path::new(ACTIVE).join(PAYLOAD).join(".mcp.json");
            let index = wrong
                .entries
                .iter()
                .position(|entry| entry.path == payload)
                .unwrap();
            match mutation {
                0 => wrong.entries[index].identity.mode |= 0o100,
                1 => wrong.entries[index].identity.mode |= 0o4000,
                2 => wrong.entries[index].identity.size += 1,
                3 => wrong.entries[index].content = ObservedContent::Directory,
                4 => {
                    wrong.entries[index].content = ObservedContent::Link {
                        target: "unverified".into(),
                    }
                }
                5 => wrong.entries.push(wrong.entries[index].clone()),
                6 => {
                    let mut extra = wrong.entries[index].clone();
                    extra.path = Path::new(ACTIVE).join(PAYLOAD).join("unknown");
                    wrong.entries.push(extra);
                }
                7 => {
                    let mut standby = wrong.entries[index].clone();
                    standby.path = "standalone".into();
                    standby.content = ObservedContent::Link {
                        target: "runtimes/standalone-0.0.11-abc".into(),
                    };
                    wrong.entries.push(standby);
                }
                8 => {
                    wrong
                        .entries
                        .iter_mut()
                        .find(|entry| entry.path == Path::new(ACTIVE).join("bin/svode"))
                        .unwrap()
                        .content = ObservedContent::Link {
                        target: "/other/source/svode".into(),
                    };
                }
                9 => wrong.entries.retain(|entry| {
                    entry.path
                        != Path::new(ACTIVE)
                            .join(PAYLOAD)
                            .join("skills/svode/references")
                }),
                _ => unreachable!(),
            }
            assert!(compare(&wrong, &catalog).is_err(), "mutation {mutation}");
        }
    }
}

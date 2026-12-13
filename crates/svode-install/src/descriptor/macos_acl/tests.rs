use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::process::Command;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

// Only used on directories created inside a fresh TempDir in this module.
fn set_acl(path: &Path, entries: &[&str]) {
    let chmod = |args: &[&str]| {
        let output = Command::new("/bin/chmod")
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    chmod(&["-N"]);
    for entry in entries {
        chmod(&["+a", entry]);
    }
}

const GUARD: &str = "group:everyone deny delete";

#[test]
fn native_delete_guard_is_scoped_to_the_effective_config_parent() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let library = home.join("Library");
    let support = library.join("Application Support");
    let config = support.join("app.svode.desktop");
    let verify = |path: &Path| {
        verify_config_ancestor(&config, path, &File::open(path).unwrap(), || {
            Ok(home.clone())
        })
    };

    private_dir(&library);
    set_acl(&library, &[GUARD]);
    verify(&library).unwrap();
    private_dir(&support);
    assert!(verify(&library).is_err());
    set_acl(&support, &[GUARD]);
    let parent = File::open(&support).unwrap();
    let before = ObservedIdentity::from(&parent.metadata().unwrap());
    verify(&support).unwrap();
    assert_eq!(before, ObservedIdentity::from(&parent.metadata().unwrap()));
    assert!(crate::require_plain_unix_descriptor_permissions(&support, &parent).is_err());
    assert!(verify_config_ancestor(&config, &support, &parent, || Ok(home.join("other"))).is_err());
    let other = support.join("other");
    assert!(verify_config_ancestor(&other, &support, &parent, || Ok(home.clone())).is_err());

    private_dir(&config);
    fs::write(config.join("marker"), b"retained").unwrap();
    verify(&support).unwrap();
    // Nothing propagates to the config. Its own ACL and the ordinary
    // descriptor policy must still reject even the same delete guard.
    no_acl(&config, &File::open(&config).unwrap()).unwrap();
    set_acl(&support, &[]);
    let held = OwnedAppConfigDirectory::open(&config).unwrap();
    set_acl(&config, &[GUARD]);
    assert!(held.verify().is_err());
    assert!(held.normalize_controlled_legacy().is_err());
    assert!(OwnedAppConfigDirectory::open(&config).is_err());
    assert_eq!(fs::read(config.join("marker")).unwrap(), b"retained");
    set_acl(&config, &[]);
    set_acl(&library, &[]);
}

#[test]
fn native_parent_refuses_grants_other_denials_inheritance_and_mixed_acls() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let support = home.join("Library/Application Support");
    let config = support.join("app.svode.desktop");
    private_dir(&home.join("Library"));
    private_dir(&support);
    let held = File::open(&support).unwrap();
    let check = || verify_config_ancestor(&config, &support, &held, || Ok(home.clone()));
    set_acl(&support, &[GUARD]);
    check().unwrap();
    for entries in [
        &["group:everyone allow list"][..],
        &["user:root deny delete"],
        &["group:staff deny delete"],
        &["group:everyone deny delete_child"],
        &["group:everyone deny delete,delete_child"],
        &["group:everyone deny delete,file_inherit"],
        &["group:everyone deny delete,directory_inherit"],
        &[GUARD, "group:staff allow list"],
        &[GUARD, "group:staff deny delete"],
    ] {
        set_acl(&support, entries);
        assert!(check().is_err(), "{entries:?}");
        assert!(!config.exists());
    }
    set_acl(&support, &[GUARD]);
    check().unwrap();
    // Even a change during the readback has to be caught on the held fd.
    assert!(
        verify_config_ancestor(&config, &support, &held, || {
            set_acl(&support, &[GUARD, "group:staff allow list"]);
            Ok(home.clone())
        })
        .is_err()
    );
    set_acl(&support, &[GUARD]);
    assert!(
        verify_config_ancestor(&config, &support, &held, || {
            fs::set_permissions(&support, fs::Permissions::from_mode(0o755)).unwrap();
            Ok(home.clone())
        })
        .is_err()
    );
    assert!(check().is_err());
    set_acl(&support, &[]);
    fs::rename(&support, home.join("retired")).unwrap();
    private_dir(&support);
    set_acl(&support, &[GUARD]);
    assert!(check().is_err());
    // The replacement is otherwise valid. A different physical group
    // owner must still refuse it, even with 0700 and the exact guard.
    let replaced = File::open(&support).unwrap();
    let verify = || verify_config_ancestor(&config, &support, &replaced, || Ok(home.clone()));
    verify().unwrap();
    let gid = replaced.metadata().unwrap().gid();
    let group = if gid == 12 { "staff" } else { "everyone" };
    assert!(
        Command::new("/usr/bin/chgrp")
            .arg(group)
            .arg(&support)
            .status()
            .unwrap()
            .success()
    );
    assert_ne!(replaced.metadata().unwrap().gid(), gid);
    assert!(has_delete_guard(&support, &replaced).unwrap());
    assert!(verify().is_err());
    set_acl(&support, &[]);
}

#[test]
fn delete_guard_refuses_partial_malformed_or_unknown_native_evidence() {
    let size = size_of::<SingleEntry>() as isize;
    assert_eq!(size, 68);
    for length in [-1, 0, size - 1, size + 1] {
        assert!(!matches_delete_guard(&DELETE_GUARD, length));
    }
    let mutations: &[fn(&mut SingleEntry)] = &[
        |entry| entry.magic = 0,
        |entry| entry.owner[0] = 1,
        |entry| entry.group[0] = 1,
        |entry| entry.entry_count = 0,
        |entry| entry.entry_count = 2,
        |entry| entry.acl_flags = 1,
        |entry| entry.acl_flags = 1 << 17,
        |entry| entry.ace_flags |= 1 << 4,
        |entry| entry.ace_flags |= 1 << 31,
        |entry| entry.rights |= 1 << 31,
    ];
    for mutate in mutations {
        let mut entry = DELETE_GUARD;
        mutate(&mut entry);
        assert!(!matches_delete_guard(&entry, size));
    }
}

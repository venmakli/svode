use super::*;
use crate::{RUNTIME_BINARIES, ServingBundle};
use std::fs;
use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};

const READER: &str = "SVODE_TEST_SELECTION_READER";

pub(super) fn pause_reader() {
    if std::env::var_os(READER).is_some() {
        println!("image read");
        std::io::stdin().read_exact(&mut [0]).unwrap();
    }
}

#[test]
#[ignore = "spawned by delayed_image_read_allows_publication"]
fn delayed_reader() {
    let layout = Layout::at(PathBuf::from(std::env::var_os(READER).unwrap()));
    let result = if std::env::var_os("SVODE_TEST_LAUNCH").is_some() {
        select_installed_server(&layout)
    } else {
        observe_installed_peer(&layout).map(|peer| peer.executable)
    };
    assert_eq!(result.unwrap_err().code, "INSTALL_UPDATE_IN_PROGRESS");
}

#[test]
fn delayed_image_read_allows_publication() {
    let start = std::time::Instant::now();
    let home = tempfile::tempdir().unwrap();
    let layout = Layout::at(home.path().join(".svode"));
    let binaries = home.path().join("bin");
    let payload = home.path().join(PAYLOAD);
    fs::create_dir_all(&binaries).unwrap();
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    for binary in RUNTIME_BINARIES {
        svode_testkit::write_executable(binaries.join(binary), "#!/bin/sh\nexit 0\n").unwrap();
    }
    let prepare = |target: &Layout, version| {
        fs::write(payload.join(".claude-plugin/plugin.json"), version).unwrap();
        let desktop = DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version,
        };
        prepare_immutable_desktop_ownership(
            target,
            &desktop,
            &desktop.immutable_image_sha256().unwrap(),
        )
        .unwrap()
    };
    let other_home = tempfile::tempdir().unwrap();
    let other = Layout::at(other_home.path().join(".svode"));
    prepare(&other, "1.0.0");
    prepare(&layout, "1.0.0");
    let original = select_installed_server(&layout).unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&original, None).unwrap() else {
        panic!("no lease")
    };
    assert!(matches!(
        prepare(&layout, "1.1.0"),
        Ownership::Pending { .. }
    ));
    eprintln!(
        "t={:?} pid={} active={original:?}",
        start.elapsed(),
        std::process::id()
    );
    let mut readers = [false, false, true].map(|launch| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--nocapture",
                "--exact",
                "ownership::selection_tests::delayed_reader",
            ])
            .env(READER, layout.root())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if launch {
            command.env("SVODE_TEST_LAUNCH", "1");
        }
        let mut child = command.spawn().unwrap();
        let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
        assert!(
            output
                .by_ref()
                .lines()
                .any(|line| line.unwrap().ends_with("image read"))
        );
        child.stdout = Some(output.into_inner());
        eprintln!(
            "t={:?} reader {} launch={launch} paused",
            start.elapsed(),
            child.id()
        );
        child
    });
    let status = layout.try_install_status();
    let reserved = layout.reserve_restart(|_| true, || false).unwrap();
    eprintln!(
        "t={:?} status error={:?}, reserve={reserved:?}",
        start.elapsed(),
        status.as_ref().err()
    );
    let id = reserved.expect("readers must not delay retirement");
    assert_eq!(status.unwrap().pending.unwrap().id, id);
    let (writer, handoff, selected) = layout.publish_restart(&id, lease).unwrap();
    assert!(
        matches!(observe_installed_peer(&layout), Err(e) if e.code == "INSTALL_UPDATE_IN_PROGRESS")
    );
    let independent = observe_installed_peer(&other).unwrap();
    eprintln!(
        "t={:?} publishing, independent={:?}",
        start.elapsed(),
        independent.executable()
    );
    drop(writer);
    assert!(
        matches!(observe_installed_peer(&layout), Err(e) if e.code == "INSTALL_UPDATE_IN_PROGRESS")
    );
    layout.finish_restart(&id).unwrap();
    drop(handoff);
    eprintln!("t={:?} published", start.elapsed());
    for reader in &mut readers {
        reader.stdin.take().unwrap().write_all(b"+").unwrap();
        assert!(reader.wait().unwrap().success());
        eprintln!(
            "t={:?} reader {} refused old selection",
            start.elapsed(),
            reader.id()
        );
    }
    assert_eq!(
        observe_installed_peer(&layout).unwrap().executable(),
        selected.canonicalize().unwrap()
    );
}

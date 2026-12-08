//! Isolated direct-process fixtures for the prepared no-serving classifier.
//! No native-home override: the production guard still observes the actual
//! effective account in addition to this private ambient HOME.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use svode_install::{
    DesktopRuntime, Layout, LegacyRetiredInventory, LegacyTransitionBinding, take_desktop_ownership,
};

pub const PENDING: &str = "INSTALL_LEGACY_TRANSITION_PENDING";
pub const UNKNOWN: &str = "INSTALL_LEGACY_COMPLETION_UNVERIFIED";

pub struct Fixture {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub home: PathBuf,
    pub project: PathBuf,
}

impl Fixture {
    pub fn ordinary() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let project = root.join("project");
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        write(&project.join(".svode/config.json"), r#"{"name":"Project"}"#);
        write(&project.join("notes.md"), "---\ntitle: Notes\n---\nBody\n");

        let binaries = root.join("Applications/Svode.app/Contents/MacOS");
        let payload = root.join("Applications/Svode.app/Contents/Resources/plugins/svode");
        fs::create_dir_all(&binaries).unwrap();
        for name in svode_install::RUNTIME_BINARIES {
            svode_testkit::write_executable(
                binaries.join(name),
                "#!/bin/sh\nif [ -n \"$SVODE_PREHOST_CANDIDATE_MARKER\" ]; then : > \"$SVODE_PREHOST_CANDIDATE_MARKER\"; fi\ncase \"$1\" in --bridge-protocol) echo svode-desktop-bridge-v1;; *) echo 0.0.9;; esac\n",
            )
            .unwrap();
        }
        write(
            &payload.join(".claude-plugin/plugin.json"),
            r#"{"name":"svode","version":"0.0.9"}"#,
        );
        write(&payload.join("skills/svode/SKILL.md"), "Test skill");
        take_desktop_ownership(
            &Layout::at(home.join(".svode")),
            &DesktopRuntime {
                binaries: &binaries,
                payload: &payload,
                version: "0.0.9",
            },
        )
        .unwrap();
        // An existing marked but incomplete client must not be repaired
        // or disconnected while the account cannot be admitted.
        write(
            &home.join(".codex/config.toml"),
            "[mcp_servers.svode]\ncommand = \"old-svode\"\nargs = [\"--app\", \"desktop\"]\n\
[mcp_servers.svode.env]\nSVODE_MCP_MANAGED = \"svode-desktop-bridge-v1\"\n",
        );
        let shared = home.join(".agents/skills/svode");
        fs::create_dir_all(shared.parent().unwrap()).unwrap();
        symlink(
            home.join(".svode/current/plugins/svode/skills/svode"),
            &shared,
        )
        .unwrap();
        Fixture {
            _dir: dir,
            root,
            home,
            project,
        }
    }

    pub fn pending(&self) {
        let layout = Layout::at(self.home.join(".svode"));
        // Ordinary installation inherits the runner's umask. This synthetic
        // pending fixture must already have the private root required by
        // the strict transition journal owner (including under umask 0002).
        fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o700)).unwrap();
        let binding = LegacyTransitionBinding {
            legacy_source_sha256: "a".repeat(64),
            candidate_content_sha256: "b".repeat(64),
            host_identity_sha256: "c".repeat(64),
            account_identity_sha256: "d".repeat(64),
        };
        let inventory = LegacyRetiredInventory {
            topology_sha256: "e".repeat(64),
            rollback_sha256: "f".repeat(64),
        };
        layout
            .begin_legacy_transition(&binding, &inventory)
            .unwrap();
    }

    pub fn unsealed_completion(&self) {
        self.pending();
        fs::rename(
            self.home.join(".svode/pending-install.json"),
            self.home.join(".svode/.legacy-completed.json"),
        )
        .unwrap();
    }

    pub fn retained_evidence(&self) {
        fs::create_dir(self.home.join(".svode/.legacy-retired")).unwrap();
    }

    pub fn command(&self, executable: &str) -> Command {
        let mut command = Command::new(executable);
        command
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env(
                "SVODE_PRODUCT_IDENTIFIER",
                "app.svode.desktop.prehost-fixture",
            )
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("SVODE_MCP_DISCOVERY", self.root.join("discovery.json"))
            .env_remove("SVODE_MCP_PROJECT_PATH")
            .env_remove("SVODE_MCP_ROUTINE_CALLER_TOKEN")
            .stdin(Stdio::null());
        command
    }

    pub fn snapshot(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        fn walk(path: &Path, root: &Path, out: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
            for child in fs::read_dir(path).unwrap() {
                let child = child.unwrap().path();
                let metadata = fs::symlink_metadata(&child).unwrap();
                let bytes = if metadata.is_symlink() {
                    fs::read_link(&child)
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec()
                } else if metadata.is_dir() {
                    walk(&child, root, out);
                    Vec::new()
                } else {
                    fs::read(&child).unwrap()
                };
                out.insert(
                    child.strip_prefix(root).unwrap().to_path_buf(),
                    (metadata.permissions().mode(), bytes),
                );
            }
        }
        let mut files = BTreeMap::new();
        walk(&self.root, &self.root, &mut files);
        files
    }
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

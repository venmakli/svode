//! Executable fixture, not a serving server. The installer copies these exact
//! bytes into its native candidate image and uses the ordinary version checker
//! before the same-PID exec into this accepting process.

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "../src/server/update/handoff.rs"]
mod handoff;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "../src/server/update/historical.rs"]
mod historical;
#[cfg(any(target_os = "macos", target_os = "linux"))]
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Ok(case) = std::env::var("SVODE_TEST_HISTORICAL_CANDIDATE_CASE") {
        native::run(&case);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native {
    use super::*;
    use std::fs::{self, File, TryLockError};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use svode_install::Layout;

    const FAILURE: &str = "actual candidate initialization failed";

    fn env_path(key: &str) -> PathBuf {
        PathBuf::from(std::env::var_os(key).expect(key))
    }

    fn expect_shared(root: &Path) {
        // Probe EX before creating our independent SH reader; otherwise
        // the test's own reader could manufacture the apparent lease.
        let exclusive = File::open(root).unwrap();
        assert!(matches!(
            exclusive.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        File::open(root).unwrap().try_lock_shared().unwrap();
    }

    fn expect_idle(root: &Path) {
        File::open(root).unwrap().try_lock().unwrap();
    }

    fn stable(root: &Path) -> (PathBuf, Option<PathBuf>, [Vec<u8>; 2]) {
        (
            fs::read_link(root.join("current")).unwrap(),
            fs::read_link(root.join("standalone")).ok(),
            svode_install::LAUNCHERS.map(|name| fs::read(root.join("bin").join(name)).unwrap()),
        )
    }

    type Identity = (u64, u64, u32, i64, i64, i64, i64);

    fn identity(path: &Path) -> Option<Identity> {
        fs::symlink_metadata(path).ok().map(|metadata| {
            (
                metadata.dev(),
                metadata.ino(),
                metadata.mode(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        })
    }

    fn stable_identity(root: &Path) -> Vec<Option<Identity>> {
        ["current", "standalone", "bin/svode", "bin/svode-mcp"]
            .map(|name| identity(&root.join(name)))
            .to_vec()
    }

    fn replace(path: &Path) {
        let temp = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
        fs::copy(path, temp.path()).unwrap();
        // Replace the exact inode, not just the contents. This is a
        // disposable fixture, never the actual installed executable.
        temp.persist(path).unwrap();
    }

    pub(super) fn run(case: &str) {
        let root = env_path("SVODE_TEST_HISTORICAL_CANDIDATE_ROOT");
        let expected_pid: u32 = std::env::var("SVODE_TEST_HISTORICAL_CANDIDATE_PID")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(std::process::id(), expected_pid);
        let layout = Layout::at(root.clone());
        let pending = root.join("pending-install.json");
        let journal = fs::read(&pending).unwrap();
        let selection = stable(&root);
        let selection_identity = stable_identity(&root);
        let journal_identity = identity(&pending);
        let receipt_path = root.join(".legacy-completed.json");
        let receipt = fs::read(&receipt_path).unwrap();
        let receipt_identity = identity(&receipt_path);
        let entries = || {
            let mut paths: Vec<_> = fs::read_dir(root.join("runtimes"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            paths.sort();
            paths
        };
        let original_entries = entries();
        let expected_candidate = env_path("SVODE_TEST_HISTORICAL_CANDIDATE_BINARY");
        let expected_previous = env_path("SVODE_TEST_HISTORICAL_CANDIDATE_PREVIOUS");
        if case == "foreign-root" {
            expect_idle(&root); // an independently opened root is not the inherited hold
        } else {
            expect_shared(&root); // native channel keeps the real lease across exec
        }
        let accepted = historical::PreparedHistoricalRestart::from_environment(&layout);
        assert!(std::env::var_os(handoff::RESTART_ENV).is_none());
        if matches!(case, "wrong-loaded" | "wrong-candidate" | "foreign-root") {
            assert!(accepted.is_err());
            assert_eq!(fs::read(&pending).unwrap(), journal);
            assert_eq!(stable(&root), selection);
            assert_eq!(stable_identity(&root), selection_identity);
            assert_eq!(identity(&pending), journal_identity);
            assert_eq!(identity(&receipt_path), receipt_identity);
            expect_idle(&root);
            return;
        }
        let accepted = accepted.unwrap().expect("actual inherited origin");
        let source = svode_core::process::native_sources::observe_current_native_source().unwrap();
        assert_eq!(source.path(), expected_candidate);
        assert!(
            File::open(root.parent().unwrap())
                .unwrap()
                .try_lock()
                .is_err()
        );
        match case {
            "finish" => {
                let lease = accepted.finish().unwrap();
                assert!(!pending.exists());
                assert_eq!(stable(&root), selection);
                assert_eq!(stable_identity(&root), selection_identity);
                expect_shared(&root);
                File::open(root.parent().unwrap())
                    .unwrap()
                    .try_lock()
                    .unwrap();
                drop(lease);
                expect_idle(&root);
            }
            "cancel" => {
                let previous = accepted.cancel(&std::io::Error::other(FAILURE)).unwrap();
                assert_eq!(previous, expected_previous);
                let previous_runtime = expected_previous.parent().unwrap().parent().unwrap();
                assert_eq!(
                    root.join(fs::read_link(root.join("current")).unwrap()),
                    previous_runtime
                );
                let journal: serde_json::Value =
                    serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap();
                assert_eq!(journal["phase"], "failed");
                assert_eq!(journal["error"], FAILURE);
                assert!(journal.get("historical_restart_origin").is_none());
                assert_eq!(stable(&root).1, selection.1);
                for name in svode_install::LAUNCHERS {
                    assert_eq!(
                        fs::read(root.join("bin").join(name)).unwrap(),
                        fs::read(
                            previous_runtime
                                .join("bin")
                                .join(svode_install::LAUNCHER_BINARY)
                        )
                        .unwrap()
                    );
                }
                expect_idle(&root);
            }
            "busy" => {
                let other = File::open(&root).unwrap();
                other.try_lock_shared().unwrap();
                let error = accepted
                    .cancel(&std::io::Error::other(FAILURE))
                    .unwrap_err();
                assert_eq!(
                    error
                        .downcast_ref::<svode_install::InstallError>()
                        .unwrap()
                        .code,
                    "INSTALL_RUNTIME_BUSY"
                );
                assert_eq!(fs::read(&pending).unwrap(), journal);
                assert_eq!(identity(&pending), journal_identity);
                assert_eq!(stable(&root), selection);
                assert_eq!(stable_identity(&root), selection_identity);
                expect_shared(&root);
                drop(other);
                expect_idle(&root);
            }
            "journal-replaced" | "source-replaced" => {
                if case == "journal-replaced" {
                    replace(&pending);
                } else {
                    replace(&expected_candidate);
                }
                let replaced_identity = identity(&pending);
                assert!(accepted.finish().is_err());
                assert_eq!(fs::read(&pending).unwrap(), journal);
                assert_eq!(identity(&pending), replaced_identity);
                assert_eq!(stable(&root), selection);
                assert_eq!(stable_identity(&root), selection_identity);
                expect_idle(&root);
            }
            "abandoned" => {
                drop(accepted);
                assert_eq!(fs::read(&pending).unwrap(), journal);
                assert_eq!(identity(&pending), journal_identity);
                assert_eq!(stable(&root), selection);
                assert_eq!(stable_identity(&root), selection_identity);
                expect_idle(&root);
            }
            _ => panic!("unknown disposable fixture case"),
        }
        assert_eq!(
            fs::read(root.join(".legacy-completed.json")).unwrap(),
            receipt
        );
        assert_eq!(entries(), original_entries); // no GC
        assert!(layout.install_status().is_err()); // no ordinary historical activation
    }
}

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{SourceVersion, current_source_version};

const TTL: Duration = Duration::from_secs(3);

/// Pending Page writes whose exact published version can identify a watcher echo.
pub struct WriteNonceRegistry {
    entries: Mutex<HashMap<PathBuf, PendingWrite>>,
    source_publication: tokio::sync::Mutex<()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOriginMetadata {
    pub nonce: String,
    pub routine_run_id: Option<String>,
    pub origin: String,
}

struct PendingWrite {
    origin: WriteOriginMetadata,
    space: PathBuf,
    path: String,
    version: SourceVersion,
    registered: Instant,
}

impl WriteNonceRegistry {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            source_publication: tokio::sync::Mutex::new(()),
        }
    }

    /// On the dedicated watcher thread. It may synchronously wait for
    /// projection work driven by the async runtime while holding this guard.
    pub fn with_source_publication<T>(
        &self,
        operation: impl FnOnce() -> Result<T, crate::page::PageError>,
    ) -> Result<T, crate::page::PageError> {
        let _guard = self.source_publication.blocking_lock();
        operation()
    }

    /// Managed async Page mutations must yield while the watcher holds the
    /// guard: blocking an executor worker can also park the projection work
    /// that will release the watcher. Both paths lock the same publication.
    pub fn with_source_publication_async<T>(
        &self,
        operation: impl FnOnce() -> Result<T, crate::page::PageError>,
    ) -> impl std::future::Future<Output = Result<T, crate::page::PageError>> {
        // The operation can own a complete prepared Page write. Keep that
        // suspended operation off the stack of the enclosing tool dispatch
        // future while waiting for the watcher to release publication.
        Box::pin(async move {
            self.with_source_publication_retained(false, operation)
                .await
                .map(|(value, _)| value)
        })
    }

    /// The existing publication guard for the Page source phase. A permitted
    /// Routine rechecks its original action under this guard and the native
    /// repository write guard before its synchronous source apply.
    pub(crate) async fn lock_source_publication(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.source_publication.lock().await
    }

    /// A Routine's direct derived observation must precede watcher echoes
    /// of *all* its affected paths. Retain this same async guard after the
    /// source phase, but only for that publication (not another write).
    pub(crate) fn with_source_publication_retained<'a, T>(
        &'a self,
        retain: bool,
        operation: impl FnOnce() -> Result<T, crate::page::PageError> + 'a,
    ) -> impl std::future::Future<
        Output = Result<(T, Option<tokio::sync::MutexGuard<'a, ()>>), crate::page::PageError>,
    > + 'a
    where
        T: 'a,
    {
        Box::pin(async move {
            let guard = self.lock_source_publication().await;
            let value = operation()?;
            Ok((value, retain.then_some(guard)))
        })
    }

    /// Only the source for which the writer knows the published bytes can
    /// suppress a reload. Other affected paths receive ordinary invalidations.
    pub fn register(&self, space: &Path, path: &str, version: &str, nonce: String) {
        self.register_with_origin(
            space,
            path,
            version,
            WriteOriginMetadata {
                nonce,
                routine_run_id: None,
                origin: "managed".to_string(),
            },
        );
    }

    pub fn register_with_origin(
        &self,
        space: &Path,
        path: &str,
        version: &str,
        origin: WriteOriginMetadata,
    ) {
        let joined = space.join(path);
        let absolute = joined.canonicalize().unwrap_or(joined);
        let mut entries = self.entries.lock().unwrap();
        Self::sweep(&mut entries);
        entries.insert(
            absolute,
            PendingWrite {
                origin,
                space: space.to_owned(),
                path: path.to_owned(),
                version: SourceVersion::from_token(version),
                registered: Instant::now(),
            },
        );
    }

    pub fn take_metadata(&self, abs_path: &Path) -> Option<WriteOriginMetadata> {
        let pending = {
            let mut entries = self.entries.lock().unwrap();
            Self::sweep(&mut entries);
            entries.remove(abs_path)?
        };
        // One watcher batch can report both our save and a later external
        // replacement. Only the published version is our echo.
        let current = current_source_version(&pending.space, &pending.path).ok()?;
        (current == pending.version).then_some(pending.origin)
    }

    fn sweep(entries: &mut HashMap<PathBuf, PendingWrite>) {
        let now = Instant::now();
        entries.retain(|_, entry| now.duration_since(entry.registered) <= TTL);
    }
}

impl Default for WriteNonceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waiting_async_writer_does_not_park_the_runtime_the_observer_needs() {
        let registry = std::sync::Arc::new(WriteNonceRegistry::new());
        let (holding, held) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn({
            let registry = registry.clone();
            move || {
                registry
                    .with_source_publication(|| {
                        holding.send(()).unwrap();
                        released
                            .recv_timeout(Duration::from_secs(2))
                            .expect("the watcher needs executor work to finish");
                        Ok(())
                    })
                    .unwrap();
            }
        });
        held.await.unwrap();
        let write = registry.with_source_publication_async(|| Ok("saved"));
        let work = async {
            // Poll the waiting writer before this executor work releases the
            // watcher, modeling an async projection task woken by a file event.
            tokio::task::yield_now().await;
            release.send(()).unwrap();
        };
        let (saved, ()) = tokio::join!(write, work);
        assert_eq!(saved.unwrap(), "saved");
        watcher.join().unwrap();
    }

    #[test]
    fn source_publication_hides_intermediate_bytes_from_watcher() {
        let registry = std::sync::Arc::new(WriteNonceRegistry::new());
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("Page.md");
        std::fs::write(&path, "original").unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let writer_registry = registry.clone();
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            writer_registry
                .with_source_publication(|| {
                    std::fs::write(&writer_path, "intermediate")?;
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    std::fs::write(&writer_path, "original")?;
                    Ok(())
                })
                .unwrap()
        });
        started_rx.recv().unwrap();
        let (observed_tx, observed_rx) = std::sync::mpsc::channel();
        let observer = std::thread::spawn(move || {
            registry
                .with_source_publication(|| {
                    observed_tx.send(std::fs::read_to_string(path)?).unwrap();
                    Ok(())
                })
                .unwrap()
        });
        assert!(
            observed_rx
                .recv_timeout(std::time::Duration::from_millis(20))
                .is_err()
        );
        release_tx.send(()).unwrap();
        assert_eq!(observed_rx.recv().unwrap(), "original");
        writer.join().unwrap();
        observer.join().unwrap();
    }

    #[test]
    fn routine_lineage_only_matches_the_version_written_by_the_routine() {
        let registry = WriteNonceRegistry::new();
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let path = root.join("Page.md");
        std::fs::write(&path, "Routine result").unwrap();
        let version = current_source_version(&root, "Page.md").unwrap();
        let origin = WriteOriginMetadata {
            nonce: "nonce-1".to_string(),
            routine_run_id: Some("routine-run-1".to_string()),
            origin: "routine_update_properties".to_string(),
        };
        registry.register_with_origin(&root, "Page.md", version.as_str(), origin.clone());
        assert_eq!(registry.take_metadata(&path), Some(origin.clone()));
        assert!(registry.take_metadata(&path).is_none());

        std::fs::write(&path, "External edit before registration").unwrap();
        registry.register_with_origin(&root, "Page.md", version.as_str(), origin);
        assert!(registry.take_metadata(&path).is_none());
    }
}

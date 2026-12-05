//! The installation's registered project catalogue, independent of any
//! operational project store or project watcher.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use svode_core::project::registry;

use crate::{
    error::AppError, identity::RuntimeHost, project_provisioning::listed_project_info,
    projects::SpaceInfo,
};

/// The same short read used by the legacy Desktop and the server. Reading
/// the registry neither opens a Project nor registers an absent one.
pub fn list(runtime: &RuntimeHost) -> Result<Vec<SpaceInfo>, AppError> {
    Ok(runtime
        .projects()?
        .spaces
        .iter()
        .map(listed_project_info)
        .collect())
}

/// A series of writes, such as a lock and an atomic replace, is one change.
const CHANGE_DEBOUNCE: Duration = Duration::from_millis(200);

/// Watch the list in `dir` and call `on_change` once for a series of
/// changes that leaves contents other than the last ones seen; dropping the
/// watcher ends it.
pub fn follow_registry(
    dir: PathBuf,
    on_change: impl Fn() + Send + 'static,
) -> notify::Result<RecommendedWatcher> {
    std::fs::create_dir_all(&dir)?;
    let file = registry::file(&dir);
    let (changes, received) = mpsc::channel::<()>();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        let Ok(event) = result else { return };
        if !matches!(event.kind, EventKind::Access(_))
            && event.paths.iter().any(|path| is_list(path))
        {
            let _ = changes.send(());
        }
    })?;
    watcher.watch(&dir, RecursiveMode::NonRecursive)?;
    let mut seen = std::fs::read(&file).ok();
    std::thread::spawn(move || {
        while received.recv().is_ok() {
            loop {
                match received.recv_timeout(CHANGE_DEBOUNCE) {
                    Ok(()) => continue,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            let now = std::fs::read(&file).ok();
            if now != seen {
                seen = now;
                on_change();
            }
        }
    });
    Ok(watcher)
}

fn is_list(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == registry::REGISTRY_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn wait_for(count: &AtomicUsize, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while count.load(Ordering::SeqCst) < expected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(count.load(Ordering::SeqCst), expected);
    }

    /// A writer outside this Desktop registers a Project and later removes
    /// it: each change is observed once; rewriting the same contents and
    /// unrelated files of the directory are not changes.
    #[test]
    fn a_change_of_the_list_by_another_writer_is_observed_once() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("config");
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let _watcher = follow_registry(dir.clone(), move || {
            observed.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        // The watcher of some platforms starts delivering a moment later.
        std::thread::sleep(Duration::from_millis(300));

        registry::add(&dir, "external", "/projects/external").unwrap();
        wait_for(&count, 1);

        let contents = std::fs::read(registry::file(&dir)).unwrap();
        std::fs::write(registry::file(&dir), &contents).unwrap();
        std::fs::write(dir.join("settings.json"), "{}").unwrap();
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(count.load(Ordering::SeqCst), 1);

        registry::remove(&dir, "external").unwrap();
        wait_for(&count, 2);
        assert!(registry::read(&dir).unwrap().spaces.is_empty());
    }
}

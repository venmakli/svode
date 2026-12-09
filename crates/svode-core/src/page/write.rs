use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::collections::engine::{self as collections, PreparedItemFieldBatch};
use crate::git::access::{RepositoryAccessBlocker, RepositoryAccessRefusal};
use crate::index::backlinks::ModifiedLinkSource;
use crate::index::backlinks::{
    link_stem, rebase_source_links_between_moved_tree, replace_link_urls_between,
};
use crate::page::store::{self, PageWarning, WriteResult};
use crate::page::{PageError, SourceVersion, current_source_version};

mod restore;
mod restore_source;
mod runtime;
pub use restore::{PageRestore, restore};
pub use restore_source::{PageRestoreMeta, PageRestoreSource, restore_source};
pub(crate) use runtime::write_with_origin;
pub use runtime::{PageRuntime, write};

pub struct PageWrite<'a> {
    pub space: &'a str,
    pub path: &'a str,
    pub content: &'a str,
    pub title: Option<&'a str>,
    pub icon: Option<&'a str>,
    pub extra: Option<crate::page::frontmatter::FrontmatterFields>,
    pub metadata: Option<store::PageMeta>,
    pub field_batch: Option<PreparedItemFieldBatch>,
    pub skip_rename: bool,
    pub project: Option<&'a str>,
    /// Version of the source the caller prepared `content` from. The write
    /// fails with `SourceStale` when the target changed since; `None` for
    /// intents without a caller baseline.
    pub source_version: Option<&'a SourceVersion>,
}

/// Attempts of an intent without a caller baseline before a target that
/// keeps changing under other writers is reported busy. Not a public
/// contract.
const CURRENT_SOURCE_ATTEMPTS: usize = 3;

/// Failure of one attempt of an intent applied to the source it read: a
/// change of the target between that read and the write guard is not a
/// failure of the intent, which is applied again from a fresh read.
pub(crate) enum Attempt<E> {
    Changed,
    Failed(E),
}

impl<E: RepositoryAccessRefusal> RepositoryAccessRefusal for Attempt<E> {
    fn access_blockers(&self) -> Option<&[RepositoryAccessBlocker]> {
        match self {
            Self::Changed => None,
            Self::Failed(error) => error.access_blockers(),
        }
    }
}

impl<E: From<PageError>> From<PageError> for Attempt<E> {
    fn from(error: PageError) -> Self {
        match error {
            PageError::SourceStale { .. } => Self::Changed,
            error => Self::Failed(E::from(error)),
        }
    }
}

/// Applies an intent without a caller baseline, such as a metadata patch or
/// a field batch, to the current source. Each attempt reads the target,
/// plans from it and writes with the version it read, so the write guard
/// confirms that the source the intent was applied to is still current. A
/// target that keeps changing is busy.
pub(crate) async fn on_current_source<T, E, Op, Fut>(path: &str, mut attempt: Op) -> Result<T, E>
where
    E: From<PageError>,
    Op: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Attempt<E>>>,
{
    for _ in 0..CURRENT_SOURCE_ATTEMPTS {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(Attempt::Changed) => continue,
            Err(Attempt::Failed(error)) => return Err(error),
        }
    }
    Err(E::from(PageError::SourceBusy {
        path: path.to_string(),
    }))
}

fn requested_title<'a>(request: &'a PageWrite<'_>) -> Option<&'a str> {
    request
        .title
        .or_else(|| request.field_batch.as_ref().and_then(|batch| batch.title()))
}

pub struct PageWriteOutcome {
    /// The source the write addressed, in the disk spelling, before any
    /// rename.
    pub source_path: String,
    pub result: WriteResult,
    /// Version from the serialized Page bytes. A relocation may also rewrite
    /// links, so its subsequent readback alone cannot prove a watcher echo.
    pub(crate) published_version: Option<String>,
    pub changed_paths: Vec<PathBuf>,
}

struct LinkSource {
    absolute: PathBuf,
    identity: ModifiedLinkSource,
}

struct WritePlan {
    rename: Option<store::PlannedWriteRename>,
    links: Vec<LinkSource>,
    moved_sources: Vec<PathBuf>,
    link_targets: Vec<PathBuf>,
    warning: Option<PageWarning>,
    paths: Vec<PathBuf>,
    /// Parent repository whose gitlink records a rename inside a submodule
    /// Space; it is authorized with the rename but holds no Page source.
    parent_gitlink: Option<PathBuf>,
}

impl WritePlan {
    fn authorization_paths(&self) -> Vec<PathBuf> {
        let mut paths = self.paths.clone();
        paths.extend(self.parent_gitlink.clone());
        paths
    }
}

fn rename_roots(request: &PageWrite<'_>, rename: &store::PlannedWriteRename) -> (PathBuf, PathBuf) {
    let root = Path::new(request.space);
    if let Some(old) = &rename.folder_rename_old {
        (
            root.join(old),
            root.join(&rename.new_path).parent().unwrap().to_path_buf(),
        )
    } else {
        (root.join(request.path), root.join(&rename.new_path))
    }
}

pub(crate) fn mapped_path(path: &Path, roots: Option<&(PathBuf, PathBuf)>) -> PathBuf {
    match roots {
        Some((old, new)) if path == old => new.clone(),
        Some((old, new)) => path
            .strip_prefix(old)
            .map(|suffix| new.join(suffix))
            .unwrap_or_else(|_| path.to_path_buf()),
        None => path.to_path_buf(),
    }
}

/// Bytes of every file a source operation may write, keyed by the path before
/// an optional relocation of `roots` (old, new), so a failed operation is
/// restored as a whole. Also used by structural rename and move, and by
/// Collection create, which adds the paths it observed itself create.
pub(crate) struct SourceSnapshot {
    files: BTreeMap<PathBuf, Option<Vec<u8>>>,
    roots: Option<(PathBuf, PathBuf)>,
    /// Whether the new root already existed: it is not the operation's, so
    /// the rollback leaves it in place, as when the target name is taken.
    new_root_existed: bool,
    created_dirs: Vec<PathBuf>,
    removed_dirs: Vec<PathBuf>,
}

/// Whether `path` names an existing directory entry with exactly this name, so a
/// case-only relocation is told apart on a case-insensitive file system.
fn present_as_named(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return path.exists();
    };
    fs::read_dir(parent)
        .is_ok_and(|entries| entries.flatten().any(|entry| entry.file_name() == name))
}

impl SourceSnapshot {
    pub(crate) fn capture(
        paths: &[PathBuf],
        roots: Option<(PathBuf, PathBuf)>,
    ) -> Result<Self, PageError> {
        let mut files = BTreeMap::new();
        for path in paths {
            let bytes = match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            files.insert(path.clone(), bytes);
        }
        let new_root_existed = roots.as_ref().is_some_and(|(_, new)| present_as_named(new));
        Ok(Self {
            files,
            roots,
            new_root_existed,
            created_dirs: Vec::new(),
            removed_dirs: Vec::new(),
        })
    }

    /// A file the operation observed itself create: the rollback removes it.
    pub(crate) fn track_created(&mut self, path: PathBuf) {
        self.files.entry(path).or_insert(None);
    }

    /// A directory the operation observed itself create: the rollback removes
    /// it once its tracked files are gone, and never removes what else it holds.
    pub(crate) fn track_created_dir(&mut self, path: PathBuf) {
        if !self.created_dirs.contains(&path) {
            self.created_dirs.push(path);
        }
    }

    /// A directory the operation removes: the rollback recreates it before it
    /// moves or writes anything back into it.
    pub(crate) fn track_removed_dir(&mut self, path: PathBuf) {
        if !self.removed_dirs.contains(&path) {
            self.removed_dirs.push(path);
        }
    }

    /// A compound short mutation may have awaited projection or a later
    /// substep since taking the snapshot. Never restore captured paths into
    /// another physical source; report the existing recovery evidence.
    pub(crate) async fn rollback_current(
        &self,
        cause: PageError,
        updates: &crate::index::update::IndexUpdateState<'_>,
    ) -> PageError {
        if let Err(error) = updates.recheck_current_short_sources().await {
            let mut paths = self
                .files
                .keys()
                .chain(self.created_dirs.iter())
                .chain(self.removed_dirs.iter())
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>();
            if let Some((old, new)) = &self.roots {
                paths.extend([old.display().to_string(), new.display().to_string()]);
            }
            paths.sort();
            paths.dedup();
            return PageError::Recovery {
                cause: format!("{cause}; {error}; original source is unavailable for rollback"),
                paths,
            };
        }
        self.rollback(cause)
    }

    pub(crate) fn rollback(&self, cause: PageError) -> PageError {
        let mut failed = Vec::new();
        for dir in &self.removed_dirs {
            if fs::create_dir_all(dir).is_err() {
                failed.push(dir.display().to_string());
            }
        }
        if let Some((old, new)) = &self.roots {
            if !present_as_named(old) && present_as_named(new) && fs::rename(new, old).is_err() {
                failed.extend([old.display().to_string(), new.display().to_string()]);
            }
            if !self.new_root_existed && present_as_named(new) {
                failed.push(new.display().to_string());
            }
        }
        for (path, original) in &self.files {
            let restored = match original {
                Some(bytes) if fs::read(path).ok().as_ref() == Some(bytes) => Ok(()),
                Some(bytes) => fs::write(path, bytes),
                None => match fs::remove_file(path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    result => result,
                },
            };
            if restored.is_err() {
                failed.push(path.display().to_string());
            }
        }
        for dir in self.created_dirs.iter().rev() {
            match fs::remove_dir(dir) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    failed.push(dir.display().to_string());
                }
                _ => {}
            }
        }
        if failed.is_empty() {
            cause
        } else {
            failed.sort();
            failed.dedup();
            PageError::Recovery {
                cause: cause.to_string(),
                paths: failed,
            }
        }
    }

    /// Whether the relocated root has left its old path, that is whether the
    /// operation got past its filesystem rename.
    pub(crate) fn relocated(&self) -> bool {
        self.roots
            .as_ref()
            .is_some_and(|(old, _)| !present_as_named(old))
    }

    /// Current paths of the captured files whose bytes changed.
    pub(crate) fn rewritten(&self) -> Result<Vec<PathBuf>, PageError> {
        let mut rewritten = Vec::new();
        for (old, bytes) in &self.files {
            let current = mapped_path(old, self.roots.as_ref());
            match fs::read(&current) {
                Ok(now) if bytes.as_ref() != Some(&now) => rewritten.push(current),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(rewritten)
    }

    pub(crate) fn changes(&self) -> Result<Vec<PathBuf>, PageError> {
        let mut changed = Vec::new();
        for (old, bytes) in &self.files {
            let current = mapped_path(old, self.roots.as_ref());
            let now = match fs::read(&current) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            if &now != bytes || &current != old {
                changed.push(old.clone());
                if &current != old {
                    changed.push(current);
                }
            }
        }
        if let Some((old, new)) = &self.roots {
            changed.extend([old.clone(), new.clone()]);
        }
        changed.sort();
        changed.dedup();
        Ok(changed)
    }
}

fn apply_sources(
    request: PageWrite<'_>,
    plan: WritePlan,
    collect_inverse_writes: bool,
) -> Result<(PageWriteOutcome, Vec<collections::RelationSourceWrite>), PageError> {
    crate::page::naming::with_document_name_lock(request.space, || {
        if let Some(expected) = request.source_version
            && current_source_version(Path::new(request.space), request.path)? != *expected
        {
            return Err(PageError::SourceStale {
                path: request.path.to_string(),
            });
        }
        let title = requested_title(&request).map(str::to_string);
        let current = store::planned_write_rename(
            request.space,
            request.path,
            title.as_deref(),
            request.skip_rename,
        )?;
        if current != plan.rename && plan.warning.is_none() {
            return Err(PageError::General(
                "Page rename plan changed; retry the operation".into(),
            ));
        }
        if plan.warning.is_some() {
            let title = match title.as_deref() {
                Some(title) => title.to_string(),
                None => store::read(request.space, request.path)?.meta.title,
            };
            crate::page::naming::ensure_document_name_available(
                Path::new(request.space),
                request.path,
                &title,
            )?;
        }
        let roots = plan
            .rename
            .as_ref()
            .map(|rename| rename_roots(&request, rename));
        let snapshot = SourceSnapshot::capture(&plan.paths, roots.clone())?;
        let mut inverse_writes = Vec::new();
        let operation = (|| {
            if let Some(batch) = request.field_batch.as_ref() {
                if collect_inverse_writes {
                    inverse_writes =
                        collections::apply_prepared_item_field_relations_with_writes(batch)?;
                } else {
                    collections::apply_prepared_item_field_relations(batch)?;
                }
            }
            let relation_paths = if let Some((old, new)) = &roots {
                let current_paths = collections::relation_move_mutation_paths_with_project(
                    request.space,
                    request.project,
                    &old.strip_prefix(request.space).unwrap().to_string_lossy(),
                    &new.strip_prefix(request.space).unwrap().to_string_lossy(),
                )?;
                if current_paths.iter().any(|path| !plan.paths.contains(path)) {
                    return Err(PageError::General(
                        "Page related source plan changed; retry the operation".into(),
                    ));
                }
                current_paths
            } else {
                Vec::new()
            };
            let metadata = request
                .field_batch
                .map(|batch| batch.into_metadata())
                .or(request.metadata);
            let mut result = store::write_under_name_lock(
                request.space,
                request.path,
                request.content,
                title.as_deref(),
                request.icon,
                request.extra,
                metadata,
                None,
                None,
                request.skip_rename || plan.warning.is_some(),
                request.project,
                Some(&relation_paths),
            )?;
            if let Some(warning) = plan.warning {
                result.warnings.push(warning);
            }
            if let Some(rename) = plan.rename.as_ref().filter(|_| result.new_path.is_some()) {
                checkpoint("rename")?;
                let (old_root, new_root) = roots.as_ref().unwrap();
                for source in &plan.links {
                    let path = mapped_path(&source.absolute, roots.as_ref());
                    let content = fs::read_to_string(&path)?;
                    let mut updated = content.clone();
                    let mut targets = plan.link_targets.clone();
                    targets.sort();
                    targets.dedup();
                    for old in targets {
                        let new = mapped_path(&old, roots.as_ref());
                        let head = old == Path::new(request.space).join(request.path);
                        let stem = link_stem(request.path);
                        // References in moved sources are rebased below using their old location.
                        updated = replace_link_urls_between(
                            &updated,
                            &source.absolute,
                            &old,
                            &new,
                            if head {
                                title.as_deref().map(|title| (stem.as_str(), title))
                            } else {
                                None
                            },
                        );
                    }
                    if updated != content {
                        fs::write(&path, updated)?;
                    }
                }
                checkpoint("links")?;
                if rename.folder_rename_old.is_some() {
                    for old in &plan.moved_sources {
                        let new = mapped_path(old, roots.as_ref());
                        let content = fs::read_to_string(&new)?;
                        let updated = rebase_source_links_between_moved_tree(
                            &content, old, &new, old_root, new_root,
                        );
                        let updated = super::frontmatter::rebase_cover_in_moved_tree(
                            &updated,
                            Path::new(request.space),
                            old_root,
                            new_root,
                        )?;
                        if updated != content {
                            fs::write(new, updated)?;
                        }
                    }
                }
                checkpoint("relations")?;
                crate::storage::routes::rebase_managed_attachment_routes(
                    request.space,
                    request.project,
                    &old_root
                        .strip_prefix(request.space)
                        .unwrap()
                        .to_string_lossy(),
                    &new_root
                        .strip_prefix(request.space)
                        .unwrap()
                        .to_string_lossy(),
                    rename.folder_rename_old.is_some(),
                )?;
                checkpoint("routing")?;
            }
            checkpoint("order")?;
            let changed_paths = snapshot.changes()?;
            result.modified_sources = plan
                .links
                .iter()
                .filter_map(|source| {
                    let absolute = mapped_path(&source.absolute, roots.as_ref());
                    if !changed_paths.contains(&absolute) {
                        return None;
                    }
                    let mut identity = source.identity.clone();
                    if source.absolute.starts_with(request.space) {
                        identity.path = absolute
                            .strip_prefix(request.space)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                    }
                    Some(identity)
                })
                .collect();
            result.modified_files = result
                .modified_sources
                .iter()
                .map(|source| source.path.clone())
                .collect();
            let current =
                Path::new(request.space).join(result.new_path.as_deref().unwrap_or(request.path));
            let published_version = result
                .source_version
                .clone()
                .filter(|_| changed_paths.contains(&current));
            Ok(PageWriteOutcome {
                source_path: request.path.to_string(),
                published_version,
                result,
                changed_paths,
            })
        })();
        let mut outcome = operation.map_err(|error| snapshot.rollback(error))?;
        let current = outcome.result.new_path.as_deref().unwrap_or(request.path);
        if outcome.result.new_path.is_some() {
            outcome.result.source_version =
                current_source_version(Path::new(request.space), current)
                    .ok()
                    .map(|version| version.as_str().to_string());
            if outcome.result.source_version != outcome.published_version {
                outcome.published_version = None;
            }
        }
        Ok((outcome, inverse_writes))
    })
}

#[cfg(not(test))]
fn checkpoint(_: &str) -> Result<(), PageError> {
    Ok(())
}

#[cfg(test)]
thread_local! { static FAILURE: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) }; }

#[cfg(test)]
thread_local! { static FAILURE_EFFECT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) }; }

/// Make `checkpoint(stage)` fail on this thread; `effect` runs just before
/// the injected failure, such as making a written file unrestorable.
#[cfg(test)]
pub(crate) fn inject_failure(stage: Option<&'static str>, effect: Option<Box<dyn FnOnce()>>) {
    FAILURE.with(|failure| *failure.borrow_mut() = stage);
    FAILURE_EFFECT.with(|slot| *slot.borrow_mut() = effect);
}

#[cfg(test)]
thread_local! { static STAGE_EFFECT: std::cell::RefCell<Option<(&'static str, Box<dyn FnOnce()>)>> = const { std::cell::RefCell::new(None) }; }

/// Run `effect` when `checkpoint(stage)` is reached on this thread, without
/// failing it, such as a concurrent change between two steps.
#[cfg(test)]
pub(crate) fn inject_effect(stage: &'static str, effect: Box<dyn FnOnce()>) {
    STAGE_EFFECT.with(|slot| *slot.borrow_mut() = Some((stage, effect)));
}

#[cfg(test)]
pub(crate) fn checkpoint(stage: &str) -> Result<(), PageError> {
    let effect = STAGE_EFFECT.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.take() {
            Some((expected, effect)) if expected == stage => Some(effect),
            other => {
                *slot = other;
                None
            }
        }
    });
    if let Some(effect) = effect {
        effect();
    }
    if FAILURE.with(|failure| *failure.borrow() == Some(stage)) {
        if let Some(effect) = FAILURE_EFFECT.with(|slot| slot.borrow_mut().take()) {
            effect();
        }
        Err(PageError::General(format!("injected {stage} failure")))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;

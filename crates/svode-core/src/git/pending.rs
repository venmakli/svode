use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::version_context::VersionWork;

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructuralOp {
    Create(String),
    Delete(String),
    Rename { old: String, new: String },
    Move(String),
    Reorder,
    ConvertToFolder(String),
    ConvertToLeaf(String),
    MakeCollection(String),
    Duplicate { old: String, new: String },
    CreateTemplate(String),
    DeleteTemplate(String),
    DuplicateTemplate { old: String, new: String },
    InstantiateTemplate { title: String, parent: String },
}

static NEXT_OPERATION: AtomicU64 = AtomicU64::new(1);

/// Identity of one managed structural operation. Every pending item the
/// operation records, in any Space, carries it; equal labels never group
/// items of different operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OperationId(u64);

impl OperationId {
    pub fn next() -> Self {
        Self(NEXT_OPERATION.fetch_add(1, Ordering::Relaxed))
    }
}

/// The entity path an operation moved away from and the one it moved to. A
/// folder entity is represented by its directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relocation {
    pub source: PathBuf,
    pub target: PathBuf,
}

impl Relocation {
    fn endpoints(&self) -> [&PathBuf; 2] {
        [&self.source, &self.target]
    }
}

/// One registration of a managed structural operation for the next manual
/// save: its identity, history label and, for the registration owning a
/// relocated or created entity, the relocation or the created entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralChange {
    id: OperationId,
    pub op: StructuralOp,
    relocation: Option<Relocation>,
    created: Option<PathBuf>,
}

impl StructuralChange {
    /// A new operation.
    pub fn new(op: StructuralOp) -> Self {
        Self::of(OperationId::next(), op)
    }

    /// A registration of an already identified operation.
    pub fn of(id: OperationId, op: StructuralOp) -> Self {
        Self {
            id,
            op,
            relocation: None,
            created: None,
        }
    }

    pub fn relocating(mut self, relocation: Relocation) -> Self {
        self.relocation = Some(relocation);
        self
    }

    /// The content object the operation created: a Page file, or the
    /// directory of a folder or Collection. Later relocations from it
    /// continue its creation (Stage 11 1.G).
    pub fn creating(mut self, entity: PathBuf) -> Self {
        self.created = Some(entity);
        self
    }

    /// The same operation for its companion paths (backlinks, other Spaces):
    /// they share the identity but never extend a relocation chain.
    pub fn companion(&self) -> Self {
        Self::of(self.id, self.op.clone())
    }

    pub fn id(&self) -> OperationId {
        self.id
    }

    /// Where the operation moved its entity, for the registration owning it.
    pub fn relocation(&self) -> Option<&Relocation> {
        self.relocation.as_ref()
    }

    /// The content object the operation created, for the registration
    /// owning it.
    pub fn created(&self) -> Option<&Path> {
        self.created.as_deref()
    }

    /// The entity paths that link registrations of one entity: the
    /// relocation endpoints and the created object.
    fn endpoints(&self) -> impl Iterator<Item = &PathBuf> {
        self.relocation
            .iter()
            .flat_map(Relocation::endpoints)
            .chain(self.created.iter())
    }
}

#[derive(Clone)]
struct PendingItem {
    sequence: u64,
    work: Option<VersionWork>,
    content: bool,
    change: Option<StructuralChange>,
    paths: Vec<PathBuf>,
}

impl PendingItem {
    fn id(&self) -> Option<OperationId> {
        self.change.as_ref().map(StructuralChange::id)
    }

    fn endpoints(&self) -> impl Iterator<Item = &PathBuf> {
        self.change.iter().flat_map(StructuralChange::endpoints)
    }

    /// A path equal to an anchor, or an entity endpoint at or above it: a
    /// file saved inside a relocated or created folder belongs to that
    /// operation.
    fn touches(&self, anchors: &[PathBuf]) -> bool {
        let managed = self.work.is_some();
        let physical = |path: &Path| {
            super::version_context::physical_path(path).unwrap_or_else(|_| path.to_owned())
        };
        anchors.iter().any(|anchor| {
            self.paths.iter().any(|path| {
                path == anchor
                    || managed && {
                        let anchor = physical(anchor);
                        let path = physical(path);
                        anchor.starts_with(&path) || path.starts_with(&anchor)
                    }
            }) || self.endpoints().any(|endpoint| {
                anchor.starts_with(endpoint)
                    || managed && physical(anchor).starts_with(physical(endpoint))
            })
        })
    }
}

struct PendingBatch {
    items: Vec<PendingItem>,
}

pub struct PendingSave {
    pending: Arc<Mutex<HashMap<PathBuf, PendingBatch>>>,
    space: PathBuf,
    items: Vec<PendingItem>,
}

impl PendingSave {
    pub fn paths(&self) -> Vec<PathBuf> {
        dedupe_paths(self.items.iter().flat_map(|item| item.paths.clone()))
    }

    /// The taken registrations in order: the operation, when one was
    /// described, and its paths.
    pub fn registrations(
        &self,
    ) -> impl Iterator<Item = (Option<&StructuralChange>, &[PathBuf], Option<&VersionWork>)> {
        self.items.iter().map(|item| {
            (
                item.change.as_ref(),
                item.paths.as_slice(),
                item.work.as_ref(),
            )
        })
    }

    pub fn complete(&mut self) {
        self.items.clear();
    }

    /// Consume the registrations at `indices` of [`Self::registrations`];
    /// the others return to the queue when the save ends.
    pub fn settle(&mut self, indices: &[usize]) {
        let mut index = 0;
        self.items.retain(|_| {
            let keep = !indices.contains(&index);
            index += 1;
            keep
        });
    }
}

impl Drop for PendingSave {
    fn drop(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let mut map = self.pending.lock().unwrap();
        map.entry(self.space.clone())
            .or_insert_with(|| PendingBatch { items: Vec::new() })
            .items
            .append(&mut self.items);
    }
}

#[derive(Default)]
pub struct PendingPaths {
    pending: Arc<Mutex<HashMap<PathBuf, PendingBatch>>>,
    creations: Mutex<HashMap<PathBuf, HashMap<String, VersionWork>>>,
    registrations: AtomicU64,
}

impl PendingPaths {
    /// Take what a save of `anchors` (or of the whole Space when `None`)
    /// commits: items touching an anchor, every item of their operations and,
    /// transitively in both directions, operations whose relocation shares an
    /// endpoint with a selected one.
    pub fn begin_save(&self, space: &Path, anchors: Option<&[PathBuf]>) -> PendingSave {
        let mut map = self.pending.lock().unwrap();
        let mut selected = Vec::new();
        if let Some(batch) = map.get_mut(space) {
            let mut chosen = match anchors {
                Some(anchors) => lineage(&batch.items, anchors),
                None => vec![true; batch.items.len()],
            }
            .into_iter();
            batch.items.retain(|item| {
                let take = chosen.next().unwrap_or(false);
                if take {
                    selected.push(item.clone());
                }
                !take
            });
        }
        PendingSave {
            pending: self.pending.clone(),
            space: space.to_path_buf(),
            items: selected,
        }
    }

    pub fn record(&self, space: &Path, change: Option<StructuralChange>, paths: Vec<PathBuf>) {
        self.record_with_intent(space, change, paths, true);
    }

    pub(crate) fn record_system(&self, space: &Path, paths: Vec<PathBuf>) {
        self.record_with_intent(space, None, paths, false);
    }

    fn record_with_intent(
        &self,
        space: &Path,
        change: Option<StructuralChange>,
        paths: Vec<PathBuf>,
        content: bool,
    ) {
        let mut map = self.pending.lock().unwrap();
        let entry = map
            .entry(space.to_path_buf())
            .or_insert_with(|| PendingBatch { items: Vec::new() });
        entry.items.push(PendingItem {
            sequence: self.registrations.fetch_add(1, Ordering::SeqCst),
            work: VersionWork::current(),
            content,
            change,
            paths: paths
                .into_iter()
                .map(|path| {
                    if path.is_absolute() {
                        path
                    } else {
                        space.join(path)
                    }
                })
                .collect(),
        });
    }

    pub fn clear(&self) {
        self.pending.lock().unwrap().clear();
        self.creations.lock().unwrap().clear();
    }

    /// A SpaceRef may be committed later by a different caller/placement
    /// timer. The successful creation retains its original work by identity.
    pub(crate) fn record_creation(&self, project: &Path, id: &str) {
        if let Some(work) = VersionWork::current() {
            self.creations
                .lock()
                .unwrap()
                .entry(canonical(project))
                .or_default()
                .insert(id.to_owned(), work);
        }
    }

    pub(crate) fn creation_work(&self, project: &Path, id: &str) -> Option<VersionWork> {
        self.creations
            .lock()
            .unwrap()
            .get(&canonical(project))?
            .get(id)
            .cloned()
    }

    pub(crate) fn retain_creations(&self, project: &Path, ids: &HashSet<String>) {
        let mut creations = self.creations.lock().unwrap();
        let project = canonical(project);
        if let Some(entries) = creations.get_mut(&project) {
            entries.retain(|id, _| ids.contains(id));
            if entries.is_empty() {
                creations.remove(&project);
            }
        }
    }

    /// When a late writer makes the period inseparable, no previous
    /// participant owns those ambiguous bytes. Keep the structural
    /// registration and paths for review; release only its author claims.
    pub(crate) fn mark_mixed(&self, repo: &Path, paths: &[String], work: Option<&VersionWork>) {
        let Ok(root) = repo.canonicalize() else {
            return;
        };
        let paths = paths.iter().map(|path| root.join(path)).collect::<Vec<_>>();
        let mut affected = work.cloned().into_iter().collect::<Vec<_>>();
        let mut pending = self.pending.lock().unwrap();
        for (space, batch) in pending.iter_mut() {
            if super::access::local_repository_root(space).as_ref().ok() != Some(&root) {
                continue;
            }
            let mut chosen = batch
                .items
                .iter()
                .map(|item| {
                    let same_period = item
                        .work
                        .as_ref()
                        .zip(work)
                        .is_some_and(|(item, work)| item.same_work(work));
                    same_period
                        || item.paths.iter().chain(item.endpoints()).any(|path| {
                            super::version_context::physical_path(path).is_ok_and(|candidate| {
                                paths.iter().any(|path| {
                                    path.starts_with(&candidate) || candidate.starts_with(path)
                                })
                            })
                        })
                })
                .collect::<Vec<_>>();
            grow_lineage(&batch.items, &mut chosen);
            for (item, mixed) in batch.items.iter_mut().zip(chosen) {
                if mixed && let Some(work) = item.work.take() {
                    affected.push(work);
                }
            }
        }
        // A retained Work can own the SpaceRef and its creation companions
        // in separate registrations. Once one is ambiguous, the original
        // operation context cannot silently survive via the creation map
        // or another companion holding the same inseparable claim.
        for (space, batch) in pending.iter_mut() {
            if super::access::local_repository_root(space).as_ref().ok() != Some(&root) {
                continue;
            }
            for item in &mut batch.items {
                if item
                    .work
                    .as_ref()
                    .is_some_and(|work| affected.iter().any(|mixed| mixed.same_work(work)))
                {
                    item.work = None;
                }
            }
        }
        drop(pending);
        let mut creations = self.creations.lock().unwrap();
        if let Some(entries) = creations.get_mut(&root) {
            entries.retain(|_, entry| !affected.iter().any(|mixed| mixed.same_work(entry)));
        }
    }

    /// The original work of an exact manual recovery path. A manual
    /// close is not permission to substitute the current caller's author.
    pub(crate) async fn work_for_paths(
        &self,
        repo: &Path,
        paths: &[String],
    ) -> Result<Option<VersionWork>, super::GitError> {
        let root = super::access::local_repository_root(repo)?;
        let selected = paths.iter().map(|path| root.join(path)).collect::<Vec<_>>();
        let works = self
            .peek_under(repo)
            .into_iter()
            .filter(|registration| {
                super::access::local_repository_root(&registration.space)
                    .as_ref()
                    .ok()
                    == Some(&root)
                    && registration.paths.iter().any(|path| {
                        super::version_context::physical_path(path).is_ok_and(|path| {
                            selected
                                .iter()
                                .any(|candidate| candidate.starts_with(&path))
                        })
                    })
            })
            .filter_map(|registration| registration.work)
            .collect::<Vec<_>>();
        for work in &works {
            work.recover_for_closing(repo).await?;
        }
        let work = super::version_context::delivery_work(&works, repo).await?;
        if let Some(work) = &work {
            work.admit_repository_paths(repo, paths).await?;
        }
        Ok(work)
    }

    /// Capture before reading Git status so a later recorded work is never
    /// mistaken for an older clean registration.
    pub(crate) fn watermark(&self) -> u64 {
        self.registrations.load(Ordering::SeqCst)
    }

    /// A reverted/no-op managed group has no version to land. Retire only
    /// clean registrations, keeping any connected relocation/operation with
    /// real dirty paths. A registration after the status sample survives.
    pub(crate) fn settle_clean(&self, repository: &Path, dirty: &[String], before: u64) {
        let Ok(repository) = repository.canonicalize() else {
            return;
        };
        let dirty_paths = dirty
            .iter()
            .map(|path| repository.join(path))
            .collect::<Vec<_>>();
        let mut pending = self.pending.lock().unwrap();
        for (space, batch) in pending.iter_mut() {
            if super::access::local_repository_root(space).as_ref().ok() != Some(&repository) {
                continue;
            }
            let mut chosen = batch
                .items
                .iter()
                .map(|item| {
                    item.paths.iter().chain(item.endpoints()).any(|path| {
                        let path = super::version_context::physical_path(path)
                            .unwrap_or_else(|_| canonical(path));
                        dirty_paths.iter().any(|dirty| dirty.starts_with(&path))
                    })
                })
                .collect::<Vec<_>>();
            grow_lineage(&batch.items, &mut chosen);
            let mut chosen = chosen.into_iter();
            batch.items.retain(|item| {
                chosen.next().unwrap_or(false) || item.work.is_none() || item.sequence >= before
            });
        }
    }

    /// The Spaces at or under `root` with registrations waiting for a
    /// commit, and those registrations in order, without taking them.
    pub fn peek_under(&self, root: &Path) -> Vec<PeekedRegistration> {
        let map = self.pending.lock().unwrap();
        let physical_root = canonical(root);
        let mut peeked = Vec::new();
        for (space, batch) in map.iter() {
            if !space.starts_with(root) && !canonical(space).starts_with(&physical_root) {
                continue;
            }
            for item in &batch.items {
                peeked.push(PeekedRegistration {
                    space: space.clone(),
                    work: item.work.clone(),
                    content: item.content,
                    change: item.change.clone(),
                    paths: item.paths.clone(),
                });
            }
        }
        peeked
    }
}

/// One registration [`PendingPaths::peek_under`] saw, with the Space it
/// waits in.
#[derive(Debug, Clone)]
pub struct PeekedRegistration {
    pub work: Option<VersionWork>,
    pub content: bool,
    pub space: PathBuf,
    pub change: Option<StructuralChange>,
    pub paths: Vec<PathBuf>,
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Grow the anchored selection to a fixed point over operation identity and
/// entity endpoints (relocations and created objects). Companion paths such
/// as order files or backlinks never link operations.
fn lineage(items: &[PendingItem], anchors: &[PathBuf]) -> Vec<bool> {
    let mut chosen = items
        .iter()
        .map(|item| item.touches(anchors))
        .collect::<Vec<_>>();
    grow_lineage(items, &mut chosen);
    chosen
}

fn grow_lineage(items: &[PendingItem], chosen: &mut [bool]) {
    loop {
        let mut ids = HashSet::new();
        let mut endpoints = HashSet::new();
        for (item, _) in items
            .iter()
            .zip(chosen.iter())
            .filter(|(_, chosen)| **chosen)
        {
            ids.extend(item.id());
            endpoints.extend(item.endpoints().cloned());
        }
        let mut grew = false;
        for (item, chosen) in items.iter().zip(chosen.iter_mut()) {
            let related = item.id().is_some_and(|id| ids.contains(&id))
                || item
                    .endpoints()
                    .any(|endpoint| endpoints.contains(endpoint));
            if !*chosen && related {
                *chosen = true;
                grew = true;
            }
        }
        if !grew {
            return;
        }
    }
}

fn dedupe_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::new();
    for path in paths {
        if !unique.iter().any(|existing: &PathBuf| existing == &path) {
            unique.push(path);
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rename(old: &str, new: &str) -> StructuralOp {
        StructuralOp::Rename {
            old: old.to_string(),
            new: new.to_string(),
        }
    }

    /// Record a relocation of `from` to `to` in `space` with the order file
    /// and `companions`, and return the operation for further registrations.
    fn relocate(
        state: &PendingPaths,
        space: &Path,
        op: StructuralOp,
        from: &str,
        to: &str,
        companions: &[&str],
    ) -> StructuralChange {
        let change = StructuralChange::new(op).relocating(Relocation {
            source: space.join(from),
            target: space.join(to),
        });
        let mut paths = vec![
            space.join(".svode/order.json"),
            space.join(from),
            space.join(to),
        ];
        paths.extend(companions.iter().map(|path| space.join(path)));
        state.record(space, Some(change.clone()), paths);
        change
    }

    fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
        paths.sort();
        paths
    }

    fn joined(space: &Path, paths: &[&str]) -> Vec<PathBuf> {
        sorted(paths.iter().map(|path| space.join(path)).collect())
    }

    #[test]
    fn failed_save_restores_pending_and_success_retains_new_events() {
        let state = PendingPaths::default();
        let space = PathBuf::from("/space");
        state.record(
            &space,
            None,
            vec![space.join("old.md"), space.join("new.md")],
        );

        {
            let _save = state.begin_save(&space, None);
        }
        assert_eq!(state.begin_save(&space, None).paths().len(), 2);

        state.record(&space, None, vec![space.join("old.md")]);
        let mut save = state.begin_save(&space, None);
        state.record(&space, None, vec![space.join("later.md")]);
        save.complete();
        drop(save);

        assert_eq!(
            state.begin_save(&space, None).paths(),
            vec![space.join("later.md")]
        );
    }

    #[test]
    fn scoped_save_keeps_unrelated_pending_paths() {
        let state = PendingPaths::default();
        let space = PathBuf::from("/space");
        state.record(&space, None, vec![space.join("selected.md")]);
        state.record(&space, None, vec![space.join("other.md")]);

        let mut selected = state.begin_save(&space, Some(&[space.join("selected.md")]));
        assert_eq!(selected.paths(), vec![space.join("selected.md")]);
        selected.complete();

        assert_eq!(
            state.begin_save(&space, None).paths(),
            vec![space.join("other.md")]
        );
    }

    #[test]
    fn scoped_save_drains_all_items_of_the_same_operation() {
        let state = PendingPaths::default();
        let space = PathBuf::from("/space");
        let other_space = PathBuf::from("/space/child");
        let change = relocate(
            &state,
            &space,
            rename("old.md", "new.md"),
            "old.md",
            "new.md",
            &[],
        );
        state.record(
            &space,
            Some(change.companion()),
            vec![space.join("backlink.md")],
        );
        state.record(
            &other_space,
            Some(change.companion()),
            vec![other_space.join("link.md")],
        );
        state.record(
            &space,
            Some(StructuralChange::new(StructuralOp::Create(
                "other.md".into(),
            ))),
            vec![space.join("other.md")],
        );

        let mut save = state.begin_save(&space, Some(&[space.join("new.md")]));
        assert_eq!(
            sorted(save.paths()),
            joined(
                &space,
                &[".svode/order.json", "backlink.md", "new.md", "old.md"]
            )
        );
        save.complete();

        assert_eq!(
            state.begin_save(&space, None).paths(),
            vec![space.join("other.md")]
        );
        assert_eq!(
            state.begin_save(&other_space, None).paths(),
            vec![other_space.join("link.md")]
        );
    }

    #[test]
    fn scoped_save_takes_the_whole_relocation_chain_from_either_end() {
        for anchor in ["Accepted.md", "Page.md"] {
            let state = PendingPaths::default();
            let space = PathBuf::from("/space");
            for (index, (from, to)) in [
                ("Page.md", "Renamed.md"),
                ("Renamed.md", "Final.md"),
                ("Final.md", "Accepted.md"),
            ]
            .into_iter()
            .enumerate()
            {
                let change = relocate(&state, &space, rename(from, to), from, to, &[]);
                state.record(
                    &space,
                    Some(change.companion()),
                    vec![space.join(format!("link-{index}.md"))],
                );
            }
            state.record(&space, None, vec![space.join("unrelated.md")]);

            let mut save = state.begin_save(&space, Some(&[space.join(anchor)]));
            assert_eq!(
                sorted(save.paths()),
                joined(
                    &space,
                    &[
                        ".svode/order.json",
                        "Accepted.md",
                        "Final.md",
                        "Page.md",
                        "Renamed.md",
                        "link-0.md",
                        "link-1.md",
                        "link-2.md",
                    ]
                ),
                "anchor {anchor}"
            );
            save.complete();
            assert_eq!(
                state.begin_save(&space, None).paths(),
                vec![space.join("unrelated.md")]
            );
        }
    }

    #[test]
    fn a_save_of_the_final_path_takes_the_creation_the_relocations_continue() {
        let state = PendingPaths::default();
        let space = PathBuf::from("/space");
        state.record(
            &space,
            Some(
                StructuralChange::new(StructuralOp::Create("Untitled".into()))
                    .creating(space.join("Untitled.md")),
            ),
            vec![space.join(".svode/order.json"), space.join("Untitled.md")],
        );
        relocate(
            &state,
            &space,
            rename("Untitled", "Notes"),
            "Untitled.md",
            "Notes.md",
            &[],
        );
        state.record(&space, None, vec![space.join("unrelated.md")]);

        let mut save = state.begin_save(&space, Some(&[space.join("Notes.md")]));
        assert_eq!(
            sorted(save.paths()),
            joined(&space, &[".svode/order.json", "Notes.md", "Untitled.md"])
        );
        save.complete();
        assert_eq!(
            state.begin_save(&space, None).paths(),
            vec![space.join("unrelated.md")]
        );
    }

    #[test]
    fn a_file_inside_a_relocated_folder_selects_the_folder_chain() {
        let state = PendingPaths::default();
        let space = PathBuf::from("/space");
        relocate(
            &state,
            &space,
            rename("Page", "Plan"),
            "Page.md",
            "Plan.md",
            &[],
        );
        relocate(
            &state,
            &space,
            StructuralOp::Move("Plan.md".into()),
            "Plan.md",
            "Area/Plan.md",
            &[],
        );
        relocate(
            &state,
            &space,
            StructuralOp::ConvertToFolder("Plan".into()),
            "Area/Plan.md",
            "Area/Plan",
            &[],
        );

        let save = state.begin_save(&space, Some(&[space.join("Area/Plan/README.md")]));
        assert_eq!(
            sorted(save.paths()),
            joined(
                &space,
                &[
                    ".svode/order.json",
                    "Area/Plan",
                    "Area/Plan.md",
                    "Page.md",
                    "Plan.md",
                ]
            )
        );
    }

    #[test]
    fn equal_labels_and_shared_companions_do_not_join_operations() {
        let state = PendingPaths::default();
        let space = PathBuf::from("/space");
        relocate(
            &state,
            &space,
            rename("Note.md", "Plan.md"),
            "a/Note.md",
            "a/Plan.md",
            &["target.md"],
        );
        relocate(
            &state,
            &space,
            rename("Note.md", "Plan.md"),
            "b/Note.md",
            "b/Plan.md",
            &["target.md"],
        );
        let sensitive = rename("collection entry", "collection entry");
        relocate(
            &state,
            &space,
            sensitive.clone(),
            "tasks/x.md",
            "tasks/y.md",
            &[],
        );
        relocate(&state, &space, sensitive, "tasks/p.md", "tasks/q.md", &[]);

        let mut save = state.begin_save(&space, Some(&[space.join("a/Plan.md")]));
        assert_eq!(
            sorted(save.paths()),
            joined(
                &space,
                &[".svode/order.json", "a/Note.md", "a/Plan.md", "target.md"]
            )
        );
        save.complete();

        let mut save = state.begin_save(&space, Some(&[space.join("tasks/y.md")]));
        assert_eq!(
            sorted(save.paths()),
            joined(&space, &[".svode/order.json", "tasks/x.md", "tasks/y.md"])
        );
        save.complete();

        assert_eq!(
            sorted(state.begin_save(&space, None).paths()),
            joined(
                &space,
                &[
                    ".svode/order.json",
                    "b/Note.md",
                    "b/Plan.md",
                    "target.md",
                    "tasks/p.md",
                    "tasks/q.md",
                ]
            )
        );
    }

    #[test]
    fn a_failed_chain_save_restores_every_taken_item() {
        let state = PendingPaths::default();
        let space = PathBuf::from("/space");
        relocate(&state, &space, rename("A", "B"), "A.md", "B.md", &[]);
        relocate(&state, &space, rename("B", "C"), "B.md", "C.md", &[]);
        {
            let _save = state.begin_save(&space, Some(&[space.join("C.md")]));
        }
        let save = state.begin_save(&space, Some(&[space.join("C.md")]));
        assert_eq!(
            sorted(save.paths()),
            joined(&space, &[".svode/order.json", "A.md", "B.md", "C.md"])
        );
    }
}

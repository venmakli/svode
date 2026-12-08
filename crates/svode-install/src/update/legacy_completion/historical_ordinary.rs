//! Ordinary topology of an explicitly authorized historical receipt.
//! The existing journal classifier is the only entry to this observation;
//! only its transaction-borrowed reader can prepare an unselected image.

use super::*;
use crate::ObservedEntry;
use crate::legacy_permissions::observe_journal;
use crate::ownership::{create_desktop_runtime, desktop_matches, desktop_record};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Verified data in the classifier, not admission: e.g. an unlocked launcher
/// can classify this shape only to refuse it.
pub(in crate::update) struct VerifiedHistorical {
    lineage: String,
    pending: Option<Pending>,
    current: String,
    standalone: Option<String>,
    runtimes: BTreeMap<String, Runtime>,
    incomplete: BTreeSet<String>,
    cut: HistoricalCut,
}

impl VerifiedHistorical {
    pub(super) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// Private observation for the existing update owner holding its transaction.
/// Neither a durable grant nor authority to serve. The owner must re-observe
/// under the same locks before each later lifecycle boundary.
#[allow(
    dead_code,
    reason = "prepared history; ordinary publication and serving remain disabled"
)]
pub(in crate::update) struct PreparedHistoricalOrdinary<'a> {
    transaction: &'a File,
    root: &'a File,
    verified: Box<VerifiedHistorical>,
}

#[allow(
    dead_code,
    reason = "prepared history; ordinary publication and serving remain disabled"
)]
impl<'a> PreparedHistoricalOrdinary<'a> {
    pub(in crate::update) fn lineage(&self) -> &str {
        &self.verified.lineage
    }

    pub(in crate::update) fn pending(&self) -> Option<&Pending> {
        self.verified.pending.as_ref()
    }

    pub(in crate::update) fn current(&self) -> &Runtime {
        &self.verified.runtimes[&self.verified.current]
    }

    pub(in crate::update) fn standalone(&self) -> Option<&Runtime> {
        self.verified
            .standalone
            .as_ref()
            .map(|id| &self.verified.runtimes[id])
    }

    pub(in crate::update) fn runtime(&self, id: &str) -> Option<&Runtime> {
        self.verified.runtimes.get(id)
    }

    pub(in crate::update) fn incomplete_stages(&self) -> &BTreeSet<String> {
        &self.verified.incomplete
    }

    // The existing Desktop author may copy an immutable generation while
    // Work holds a shared root lease. Borrow the same parent transaction
    // and root descriptor; neither upgrade nor acquire any root lease.
    pub(in crate::update) fn author_desktop_candidate(
        self,
        layout: &Layout,
        desktop: &DesktopRuntime<'_>,
    ) -> Result<PreparedHistoricalDesktopCandidate<'a>, InstallError> {
        self.author_desktop_candidate_with(layout, desktop, |_| ())
    }

    #[cfg(test)]
    pub(in crate::update) fn author_desktop_candidate_with_interruption(
        self,
        layout: &Layout,
        desktop: &DesktopRuntime<'_>,
        after_copy: impl FnOnce(&Runtime),
    ) -> Result<PreparedHistoricalDesktopCandidate<'a>, InstallError> {
        self.author_desktop_candidate_with(layout, desktop, after_copy)
    }

    fn author_desktop_candidate_with(
        self,
        layout: &Layout,
        desktop: &DesktopRuntime<'_>,
        after_copy: impl FnOnce(&Runtime),
    ) -> Result<PreparedHistoricalDesktopCandidate<'a>, InstallError> {
        self.reobserve(layout)?;
        if self
            .pending()
            .is_some_and(|pending| matches!(pending.phase, Phase::Retiring | Phase::Booting))
        {
            // Recovery, including any selector/launcher rollback, belongs
            // to the existing ordinary writer in the next slice.
            return Err(update_in_progress());
        }
        if !desktop.binaries.is_absolute() || !desktop.payload.is_absolute() {
            return Err(unverified());
        }
        layout::check_source(desktop.binaries, desktop.payload)?;
        let image = desktop.immutable_image_sha256()?;
        let record = desktop_record(desktop, Some(self.lineage().to_owned()));
        let pending = self
            .pending()
            .and_then(applicable_pending)
            .map(|pending| self.runtime(&pending.candidate).ok_or_else(unverified))
            .transpose()?;
        self.reobserve(layout)?;
        if desktop_matches(self.current(), &record, Some(&image))
            && pending.is_none_or(|runtime| runtime.record.kind != RuntimeKind::Desktop)
        {
            require_desktop_image(desktop, &image)?;
            return Ok(PreparedHistoricalDesktopCandidate {
                observation: self.reobserve(layout)?,
                authored: None,
            });
        }
        require_newer_than(
            desktop.version,
            &parse_version(desktop.version)?,
            RuntimeKind::Desktop,
            [Some(self.current()), self.standalone(), pending],
        )?;
        let runtime_parent_path = layout.root().join(layout::RUNTIMES);
        let runtime_parent =
            open_optional_directory(self.root, c"runtimes")?.ok_or_else(unverified)?;
        if owned_directory(&runtime_parent_path, &runtime_parent)? != self.verified.cut.runtimes {
            return Err(unverified());
        }
        let candidate = create_desktop_runtime(
            layout,
            desktop,
            &record,
            Some(&image),
            layout::RuntimeDirectoryMode::Owned,
        )?;
        // The image and its exact record are never selected here. An
        // unknown post-copy result leaves any generation unselected, not
        // adopted, removed, or assumed to be safe to serve.
        crate::image::sync_unpublished_candidate(&candidate.dir)?;
        runtime_parent
            .sync_all()
            .map_err(|error| InstallError::io(&runtime_parent_path, error))?;
        layout::verify_unpublished_image(&candidate, &record, &image)?;
        let physical = crate::legacy_retirement::historical_tree_fingerprint(&candidate.dir)?;
        after_copy(&candidate);
        require_desktop_image(desktop, &image)?;
        let observation = layout.prepare_historical_ordinary(self.transaction, self.root)?;
        let id = runtime_id(&candidate)?;
        if owned_directory(&runtime_parent_path, &runtime_parent)?
            != observation.verified.cut.runtimes
            || !self
                .verified
                .cut
                .only_added_candidate(&observation.verified.cut, id, &physical)
            || observation.runtime(id).is_none_or(|runtime| {
                runtime.dir != candidate.dir
                    || runtime.record != candidate.record
                    || runtime.image_sha256 != candidate.image_sha256
            })
        {
            return Err(unverified());
        }
        Ok(PreparedHistoricalDesktopCandidate {
            observation,
            authored: Some(candidate),
        })
    }

    fn reobserve(&self, layout: &Layout) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        let observation = layout.prepare_historical_ordinary(self.transaction, self.root)?;
        if observation.verified.cut != self.verified.cut {
            return Err(unverified());
        }
        Ok(observation)
    }
}

fn require_desktop_image(desktop: &DesktopRuntime<'_>, image: &str) -> Result<(), InstallError> {
    layout::check_source(desktop.binaries, desktop.payload)?;
    if desktop.immutable_image_sha256()? != image {
        return Err(InstallError::new(
            "INSTALL_IMAGE_CHANGED",
            "The prepared Desktop source image changed",
        ));
    }
    Ok(())
}

/// The exact post-authoring read stays borrowed from the existing
/// transaction. A subsequent writer must re-observe before any mutation.
#[allow(
    dead_code,
    reason = "prepared candidate; ordinary Pending writing follows separately"
)]
pub(in crate::update) struct PreparedHistoricalDesktopCandidate<'a> {
    observation: PreparedHistoricalOrdinary<'a>,
    authored: Option<Runtime>,
}

#[allow(
    dead_code,
    reason = "prepared candidate; ordinary Pending writing follows separately"
)]
impl<'a> PreparedHistoricalDesktopCandidate<'a> {
    pub(in crate::update) fn observation(&self) -> &PreparedHistoricalOrdinary<'a> {
        &self.observation
    }

    pub(in crate::update) fn authored(&self) -> Option<&Runtime> {
        self.authored.as_ref()
    }
}

#[derive(PartialEq, Eq)]
struct Selector {
    id: String,
    identity: ObservedIdentity,
}

#[derive(PartialEq, Eq)]
struct HistoricalCut {
    root: ObservedIdentity,
    parent: ObservedIdentity,
    runtimes: ObservedIdentity,
    receipt: ObservedEntry,
    pending: Option<ObservedEntry>,
    current: Selector,
    standalone: Option<Selector>,
    entries: BTreeMap<String, String>,
    namespace: (String, String),
}

impl HistoricalCut {
    fn only_added_candidate(&self, after: &Self, id: &str, physical: &str) -> bool {
        // Only the contents of runtimes/ may change. Its own timestamps,
        // size and link count may follow the new direct child, but its
        // physical directory, owner and mode must still be the same.
        let parent_identity = |identity: &ObservedIdentity| {
            (
                identity.device,
                identity.inode,
                identity.uid,
                identity.gid,
                identity.mode,
            )
        };
        self.root == after.root
            && self.parent == after.parent
            && parent_identity(&self.runtimes) == parent_identity(&after.runtimes)
            && self.receipt == after.receipt
            && self.pending == after.pending
            && self.current == after.current
            && self.standalone == after.standalone
            && self.namespace == after.namespace
            && !self.entries.contains_key(id)
            && after.entries.len() == self.entries.len() + 1
            && after.entries.get(id).is_some_and(|entry| entry == physical)
            && self
                .entries
                .iter()
                .all(|(name, entry)| after.entries.get(name) == Some(entry))
    }
}

impl Layout {
    /// The caller already owns the ordinary installation transaction and
    /// holds the actual root descriptor (idle lease for lifecycle mutations).
    /// Do not acquire another lock or return a grant from an unlocked read.
    #[allow(dead_code, reason = "prepared reader for the later ordinary owner")]
    pub(in crate::update) fn prepare_historical_ordinary<'a>(
        &self,
        transaction: &'a File,
        root: &'a File,
    ) -> Result<PreparedHistoricalOrdinary<'a>, InstallError> {
        match self.classify_journal_with_parent(root, Some(transaction))? {
            JournalClassification::PreparedHistorical(verified) => Ok(PreparedHistoricalOrdinary {
                transaction,
                root,
                verified,
            }),
            _ => Err(unverified()),
        }
    }

    pub(super) fn require_historical_completed_local(
        &self,
        directory: &File,
        transaction: Option<&File>,
        transition: &LegacyTransition,
        pending: Option<Pending>,
    ) -> Result<VerifiedHistorical, InstallError> {
        let parent_path = self.root().parent().ok_or_else(unverified)?;
        let opened;
        let parent = match transaction {
            Some(transaction) => transaction,
            None => {
                // Ordinary guards are refusal-only and may not own a
                // transaction. Open a read-only descriptor, never lock it.
                opened = open(parent_path)?;
                &opened
            }
        };
        let verified =
            self.observe_historical_ordinary(directory, parent, transition, pending.as_ref())?;
        let after =
            self.observe_historical_ordinary(directory, parent, transition, pending.as_ref())?;
        if verified.cut != after.cut {
            return Err(unverified());
        }
        Ok(verified)
    }

    fn observe_historical_ordinary(
        &self,
        directory: &File,
        parent: &File,
        transition: &LegacyTransition,
        pending: Option<&Pending>,
    ) -> Result<VerifiedHistorical, InstallError> {
        let root = self.root();
        let parent_path = root.parent().ok_or_else(unverified)?;
        let root_identity = owned_directory(root, directory)?;
        let parent_identity = owned_directory(parent_path, parent)?;
        let require_layout = || -> Result<(), InstallError> {
            if self.legacy_layout_identity(parent, directory)? != transition.layout
                || owned_directory(root, directory)? != root_identity
                || owned_directory(parent_path, parent)? != parent_identity
            {
                return Err(unverified());
            }
            crate::require_plain_unix_descriptor_permissions(parent_path, parent)?;
            crate::require_plain_unix_descriptor_permissions(root, directory)
        };
        require_layout()?;
        let receipt = self.verify_legacy_historical_record(directory, transition)?;
        let pending_cut = observe_ordinary_pending(root, directory, pending)?;
        let current = owned_selector(root, directory, c"current")?.ok_or_else(unverified)?;
        let standalone = owned_selector(root, directory, c"standalone")?;
        let mut expected = std::collections::HashSet::from([
            b"bin".as_slice(),
            layout::RUNTIMES.as_bytes(),
            layout::CURRENT.as_bytes(),
            COMPLETED_RECEIPT.as_bytes(),
            b".legacy-retired".as_slice(),
        ]);
        if standalone.is_some() {
            expected.insert(layout::STANDALONE.as_bytes());
        }
        if pending.is_some() {
            expected.insert(PENDING.as_bytes());
        }
        visit_directory_names(directory, expected.len(), |name| {
            if !expected.remove(name.to_bytes()) {
                return Err(unverified());
            }
            Ok(())
        })
        .map_err(|_| unverified())?;
        if !expected.is_empty() {
            return Err(unverified());
        }

        let lineage = transition
            .migration_lineage_sha256
            .as_ref()
            .ok_or_else(unverified)?;
        let original = transition.candidate.as_ref().ok_or_else(unverified)?;
        let plan = transition
            .stable_retirement
            .as_ref()
            .ok_or_else(unverified)?;
        if crate::legacy_retirement::inventory(plan)? != transition.expected_retired {
            return Err(unverified());
        }
        let runtimes = open_optional_directory(directory, c"runtimes")?.ok_or_else(unverified)?;
        let path = root.join(layout::RUNTIMES);
        let runtimes_identity = owned_directory(&path, &runtimes)?;
        crate::require_plain_unix_descriptor_permissions(&path, &runtimes)?;
        if runtimes_identity.device != receipt.identity.device
            || !observable_mode(&runtimes.metadata().map_err(|_| unverified())?)
            || runtimes_identity.mode & 0o022 != 0
        {
            return Err(unverified());
        }
        let mut complete = BTreeMap::new();
        let mut incomplete = BTreeSet::new();
        let mut entries = BTreeMap::new();
        let mut ids = BTreeSet::new();
        visit_directory_names(&runtimes, MAX_RUNTIME_ENTRIES, |name| {
            let leaf = name.to_str().map_err(|_| unverified())?;
            let stage_id = leaf.strip_prefix(".staging-");
            let id = stage_id.unwrap_or(leaf);
            let (kind, version) = canonical_runtime_name(id)?;
            // A final generation and a staging directory cannot be two
            // observations of the same writer-created generation identity.
            if !ids.insert(id.to_owned()) || stage_id.is_some() && id == original.id {
                return Err(unverified());
            }
            let dir = open_optional_directory(&runtimes, name)?.ok_or_else(unverified)?;
            let dir_path = path.join(leaf);
            let identity = owned_directory(&dir_path, &dir)?;
            if identity.device != runtimes_identity.device
                || !observable_mode(&dir.metadata().map_err(|_| unverified())?)
                || identity.mode & 0o022 != 0
            {
                return Err(unverified());
            }
            let physical = crate::legacy_retirement::historical_tree_fingerprint(&dir_path)?;
            match read_runtime_metadata_at(&path, &runtimes, name)? {
                None if stage_id.is_some() => {
                    // The existing staging writer can be interrupted before
                    // writing runtime.json. Do not mistake a malformed or
                    // unreadable record for absence or select this stage.
                    require_absent_record(&dir_path, &dir)?;
                    crate::image::verify_incomplete_candidate(&dir_path)?;
                    require_absent_record(&dir_path, &dir)?;
                    incomplete.insert(leaf.to_owned());
                }
                None => return Err(unverified()),
                Some(runtime) => {
                    if runtime.record.kind != kind
                        || runtime.record.version != version
                        || runtime.record.legacy_lineage_sha256.as_ref() != Some(lineage)
                        || runtime.record.ssh_bridge != BUNDLE_HAS_SSH_BRIDGE
                        || match kind {
                            RuntimeKind::Desktop => runtime
                                .record
                                .binaries
                                .as_ref()
                                .is_none_or(|path| !path.is_absolute()),
                            RuntimeKind::Standalone => runtime.record.binaries.is_some(),
                        }
                        || id == original.id
                            && (runtime.record.kind != RuntimeKind::Desktop
                                || runtime.record.version != original.version
                                || runtime.record.binaries.as_ref() != Some(&original.binaries)
                                || runtime.image_sha256.as_deref()
                                    != Some(transition.binding.candidate_content_sha256.as_str()))
                    {
                        return Err(unverified());
                    }
                    crate::image::verify_unpublished_candidate(&runtime.dir)?;
                    layout::check_installed(&runtime)?;
                    let again =
                        read_runtime_metadata_at(&path, &runtimes, name)?.ok_or_else(unverified)?;
                    if again.record != runtime.record || again.image_sha256 != runtime.image_sha256
                    {
                        return Err(unverified());
                    }
                    if stage_id.is_none() {
                        complete.insert(id.to_owned(), runtime);
                    }
                }
            }
            if owned_directory(&dir_path, &dir)? != identity
                || crate::legacy_retirement::historical_tree_fingerprint(&dir_path)? != physical
            {
                return Err(unverified());
            }
            entries.insert(leaf.to_owned(), physical);
            Ok(())
        })
        .map_err(|_| unverified())?;

        let active = complete.get(&current.id).ok_or_else(unverified)?;
        let standby = standalone
            .as_ref()
            .map(|selector| require_standalone(&complete, &selector.id))
            .transpose()?;
        let launcher_sources = match pending {
            None => {
                if active.record.kind == RuntimeKind::Standalone
                    && standby.is_none_or(|standby| standby.dir != active.dir)
                {
                    return Err(unverified());
                }
                vec![active]
            }
            Some(pending) => verify_pending_topology(pending, &complete, active, standby)?,
        };
        // Reuse the original retained retirement/launcher proof. During an
        // ordinary publication or rollback the two stable leaves are copied
        // independently, each from a verified candidate or previous image.
        let namespace =
            crate::legacy_retirement::verify_historical_namespace(self, plan, &launcher_sources)?;
        require_layout()?;
        if owned_selector(root, directory, c"current")?.as_ref() != Some(&current)
            || owned_selector(root, directory, c"standalone")? != standalone
            || self.verify_legacy_historical_record(directory, transition)? != receipt
            || observe_ordinary_pending(root, directory, pending)? != pending_cut
            || owned_directory(&path, &runtimes)? != runtimes_identity
        {
            return Err(unverified());
        }
        let cut = HistoricalCut {
            root: root_identity,
            parent: parent_identity,
            runtimes: runtimes_identity,
            receipt,
            pending: pending_cut,
            current,
            standalone,
            entries,
            namespace,
        };
        Ok(VerifiedHistorical {
            lineage: lineage.clone(),
            pending: pending.cloned(),
            current: cut.current.id.clone(),
            standalone: cut.standalone.as_ref().map(|selector| selector.id.clone()),
            runtimes: complete,
            incomplete,
            cut,
        })
    }
}

/// The ordinary writer emits one of these kinds, the actual semver, and
/// its unique lowercase hexadecimal suffix. A staging prefix is never
/// part of the identity stored in a selector or pending journal.
fn canonical_runtime_name(id: &str) -> Result<(RuntimeKind, &str), InstallError> {
    if !crate::host_inspection::is_runtime_id(id) {
        return Err(unverified());
    }
    let (kind, rest) = if let Some(rest) = id.strip_prefix("desktop-") {
        (RuntimeKind::Desktop, rest)
    } else {
        (
            RuntimeKind::Standalone,
            id.strip_prefix("standalone-").ok_or_else(unverified)?,
        )
    };
    let (version, suffix) = rest.rsplit_once('-').ok_or_else(unverified)?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || parse_version(version).is_err()
    {
        return Err(unverified());
    }
    Ok((kind, version))
}

fn require_absent_record(path: &Path, directory: &File) -> Result<(), InstallError> {
    if !open_at(
        directory,
        c"runtime.json",
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        || !fs::symlink_metadata(path.join(layout::RECORD))
            .is_err_and(|error| error.kind() == ErrorKind::NotFound)
    {
        return Err(unverified());
    }
    Ok(())
}

fn observe_ordinary_pending(
    root: &Path,
    directory: &File,
    pending: Option<&Pending>,
) -> Result<Option<ObservedEntry>, InstallError> {
    let Some(pending) = pending else {
        if !open_at(
            directory,
            c"pending-install.json",
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            || !fs::symlink_metadata(root.join(PENDING))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        {
            return Err(unverified());
        }
        return Ok(None);
    };
    let observed = observe_journal(root, directory, JournalSlot::Pending, false)?;
    // Exact bytes emitted by the existing ordinary writer. Do not accept
    // unknown fields or a differently encoded journal once lineaged.
    let bytes = serde_json::to_vec(pending).map_err(|_| unverified())?;
    if observed.content
        != (crate::ObservedContent::File {
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        })
        || observed.identity.size != bytes.len() as u64
    {
        return Err(unverified());
    }
    Ok(Some(observed))
}

fn owned_selector(
    root: &Path,
    directory: &File,
    name: &CStr,
) -> Result<Option<Selector>, InstallError> {
    let path = root.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
    let Some(id) = read_local_runtime_link(directory, name)? else {
        if !fs::symlink_metadata(&path).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
            return Err(unverified());
        }
        return Ok(None);
    };
    let before = fs::symlink_metadata(&path).map_err(|_| unverified())?;
    crate::legacy_permissions::no_link_acl(&path)?;
    if !before.is_symlink()
        || !observable_mode(&before)
        || before.dev() != directory.metadata().map_err(|_| unverified())?.dev()
        || read_local_runtime_link(directory, name)?.as_ref() != Some(&id)
        || ObservedIdentity::from(&fs::symlink_metadata(&path).map_err(|_| unverified())?)
            != ObservedIdentity::from(&before)
    {
        return Err(unverified());
    }
    Ok(Some(Selector {
        id,
        identity: ObservedIdentity::from(&before),
    }))
}

fn require_standalone<'a>(
    complete: &'a BTreeMap<String, Runtime>,
    id: &str,
) -> Result<&'a Runtime, InstallError> {
    complete
        .get(id)
        .filter(|runtime| runtime.record.kind == RuntimeKind::Standalone)
        .ok_or_else(unverified)
}

fn verify_pending_topology<'a>(
    pending: &Pending,
    complete: &'a BTreeMap<String, Runtime>,
    active: &Runtime,
    standby: Option<&Runtime>,
) -> Result<Vec<&'a Runtime>, InstallError> {
    let previous_id = pending.previous.as_deref().ok_or_else(unverified)?;
    if previous_id == pending.candidate
        || pending.standalone.as_deref() == Some(pending.candidate.as_str())
        || (pending.phase == Phase::Failed) != pending.error.is_some()
        || pending.phase == Phase::Failed && pending.confirmation.is_some()
    {
        return Err(unverified());
    }
    let previous = complete.get(previous_id).ok_or_else(unverified)?;
    let candidate = complete.get(&pending.candidate).ok_or_else(unverified)?;
    let prior_standby = pending
        .standalone
        .as_deref()
        .map(|id| require_standalone(complete, id))
        .transpose()?;
    if previous.record.kind == RuntimeKind::Standalone
        && prior_standby.is_none_or(|standby| standby.dir != previous.dir)
        || active.dir != previous.dir && active.dir != candidate.dir
    {
        return Err(unverified());
    }
    let prior_selector =
        standby.map(|runtime| &runtime.dir) == prior_standby.map(|runtime| &runtime.dir);
    if candidate.record.kind == RuntimeKind::Desktop {
        if !prior_selector {
            return Err(unverified());
        }
    } else {
        // A Standalone archive is a standby-only change while Desktop owns
        // the installation. Its ordinary pending publication is possible
        // only when the previous standalone owns the active selection.
        if previous.record.kind != RuntimeKind::Standalone
            || !prior_selector && standby.is_none_or(|runtime| runtime.dir != candidate.dir)
        {
            return Err(unverified());
        }
        // Immediate publication (Waiting/Retiring) switches standby before
        // current. Only rollback can restore standby while current is new.
        if active.dir == candidate.dir && prior_selector {
            if pending.phase == Phase::Waiting {
                return Err(unverified());
            }
            // restore_previous copies both prior launcher leaves before
            // restoring standby, then restores current last.
            return Ok(vec![previous]);
        }
        if active.dir == previous.dir && !prior_selector && pending.phase != Phase::Booting {
            // Publication copies both candidate leaves before changing
            // standby. Only Booting recovery can start restoring leaves
            // while current is still previous and standby is candidate.
            return Ok(vec![candidate]);
        }
    }
    // Waiting/Retiring may have completed the immediate publication just
    // before pending removal; explicit restart rollback may start from any
    // of Retiring/Booting/Failed. Waiting cannot have started rollback from
    // an already swapped current.
    if pending.phase == Phase::Waiting && active.dir == candidate.dir {
        Ok(vec![candidate])
    } else {
        Ok(vec![previous, candidate])
    }
}

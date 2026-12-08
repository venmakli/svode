//! Refusal-only classification of the one legacy installation journal.
//! Prepared historical proof may be read here, never served or evolved.

use super::*;
use crate::ObservedIdentity;
use crate::candidate_tree::visit_directory_names;
use crate::host_inspection::MAX_RUNTIME_RECORD_BYTES;
pub(super) use crate::host_inspection::legacy_completion_unverified as unverified;
use crate::legacy_permissions::{observable_mode, require_same_open};
use crate::legacy_transition::LegacyTransition;
use std::os::unix::ffi::OsStrExt;

pub(crate) const COMPLETED_RECEIPT: &str = ".legacy-completed.json";

// The installation owns a small namespace and small runtime manifests,
// never a recursive scan of the user's home or the installed package.
const MAX_ROOT_ENTRIES: usize = 256;
const MAX_RUNTIME_ENTRIES: usize = 128;

pub(super) enum JournalClassification {
    PendingOrOrdinary(Option<PendingJournal>),
    PreparedCompleted,
    PreparedHistorical,
}

impl JournalClassification {
    pub(super) fn pending(self) -> Result<Option<PendingJournal>, InstallError> {
        match self {
            Self::PendingOrOrdinary(pending) => Ok(pending),
            // Even a sealed completed receipt remains denied to ordinary
            // callers. Only the locked receipt owner can verify the actual
            // source and initial final proof; no serving authority here.
            Self::PreparedCompleted | Self::PreparedHistorical => Err(unverified()),
        }
    }
}

/// Refuse prehost ingress on migration evidence or an unknown native
/// account/layout. Read-only and intentionally not a serving credential:
/// actual admission must still use the existing installation/host owner.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn guard_effective_account_ingress() -> Result<(), InstallError> {
    let home = crate::effective_home()?;
    guard_ingress_layouts(&home, Layout::user().ok())?;
    if crate::effective_home()? != home {
        return Err(unverified());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn guard_ingress_layouts(native_home: &Path, ambient: Option<Layout>) -> Result<(), InstallError> {
    let native = Layout::at(native_home.join(".svode"));
    native.guard_prehost_ingress()?;
    if let Some(ambient) = ambient.filter(|layout| layout.root() != native.root()) {
        ambient.guard_prehost_ingress()?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Layout {
    pub(super) fn guard_prehost_ingress(&self) -> Result<(), InstallError> {
        if self.root().file_name() != Some(std::ffi::OsStr::new(".svode")) {
            return Err(unverified());
        }
        let parent = self.root().parent().ok_or_else(unverified)?;
        let transaction = self.try_shared_installation_lock()?;
        let observe_parent = || {
            let metadata = require_same_open(parent, &transaction)?;
            // SAFETY: geteuid has no pointer arguments.
            if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
                return Err(unverified());
            }
            let canonical = fs::canonicalize(parent).map_err(|_| unverified())?;
            Ok((physical_directory(&metadata), canonical))
        };
        let before = observe_parent()?;
        // Every path comes from a home Layout. Resolve the root through
        // the locked containing directory, not through another pathname.
        match open_optional_directory(&transaction, c".svode")? {
            Some(directory) => {
                // Legacy pending/completed/historical and missing lineage
                // evidence retain the existing ordinary refusal policy.
                // Ordinary pending still follows the existing update owner.
                // A Home project is not installation authority; no
                // installation-specific project exclusion is imposed here.
                self.read_pending_journal_at(&directory)?
                    .map(PendingJournal::ordinary)
                    .transpose()?;
            }
            None => {
                // The parent and its lock must be real even for an absent
                // root. Confirm absence by path and the same descriptor.
                if !fs::symlink_metadata(self.root())
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound)
                    || open_optional_directory(&transaction, c".svode")?.is_some()
                {
                    return Err(unverified());
                }
            }
        }
        if observe_parent()? != before {
            return Err(unverified());
        }
        Ok(())
    }
}

impl Layout {
    /// Classify only within the existing root descriptor. Ordinary callers
    /// use this under the existing lock or as a bounded read-only launcher
    /// guard; no new lock, cache, sync, repair or acquisition is involved.
    pub(super) fn classify_installation_journal(
        &self,
        directory: &File,
    ) -> Result<JournalClassification, InstallError> {
        let root = self.root();
        let before = owned_directory(root, directory)?;
        let pending = self.read_journal_at(directory, JournalSlot::Pending)?;
        let completed = self.read_journal_at(directory, JournalSlot::Completed)?;
        let result = match (pending, completed) {
            (Some(_), Some(_)) => return Err(unverified()),
            (None, Some(PendingJournal::Legacy(record))) => {
                let transition = &record.legacy_transition;
                if transition.completion.as_ref().is_some_and(|completion| {
                    completion.historical_authorization != UNSEALED_CONTINUITY
                }) {
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    {
                        self.require_historical_completed_local(directory, transition)?;
                        JournalClassification::PreparedHistorical
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                    return Err(unverified());
                } else {
                    self.require_prepared_completed_local(directory, transition)?;
                    JournalClassification::PreparedCompleted
                }
            }
            (None, Some(PendingJournal::Ordinary(_))) => return Err(unverified()),
            (pending @ Some(PendingJournal::Legacy(_)), None) => {
                // The exact pending owner must continue to re-observe its
                // native source and topology before progressing. Ordinary
                // readers always refuse this legacy envelope.
                JournalClassification::PendingOrOrdinary(pending)
            }
            (ordinary, None) => {
                // A lost journal must not open a fresh/ordinary path when
                // any legacy artifact or lineaged generation still exists.
                // Include unselected/orphan staged runtime records, not
                // merely the currently selected pointer.
                self.require_no_legacy_evidence(directory)?;
                JournalClassification::PendingOrOrdinary(ordinary)
            }
        };
        if owned_directory(root, directory)? != before {
            return Err(unverified());
        }
        Ok(result)
    }

    fn require_no_legacy_evidence(&self, directory: &File) -> Result<(), InstallError> {
        visit_directory_names(directory, MAX_ROOT_ENTRIES, |name| {
            if name.to_bytes().starts_with(b".legacy-") {
                return Err(unverified());
            }
            Ok(())
        })
        .map_err(|_| unverified())?;
        for name in [c"current", c"standalone"] {
            require_local_runtime_link(directory, name)?;
        }
        let Some(runtimes) = open_optional_directory(directory, c"runtimes")? else {
            return Ok(());
        };
        let path = self.root().join(layout::RUNTIMES);
        let before = owned_directory(&path, &runtimes)?;
        visit_directory_names(&runtimes, MAX_RUNTIME_ENTRIES, |name| {
            let observed = read_runtime_metadata_at(&path, &runtimes, name)?;
            if observed.is_some_and(|runtime| runtime.record.legacy_lineage_sha256.is_some()) {
                return Err(unverified());
            }
            Ok(())
        })
        .map_err(|error| {
            if error.code == "INVALID_RUNTIME" {
                error
            } else {
                unverified()
            }
        })?;
        if owned_directory(&path, &runtimes)? != before {
            return Err(unverified());
        }
        Ok(())
    }

    /// The original exact final seal is no longer a permanent topology
    /// lock after explicit history authorization. Re-observe the actual
    /// local installation, stable selectors, and current immutable record.
    /// Ordinary pending/recovery, update, GC and fallback writers are not
    /// enabled here; a legacy or ordinary pending entry still denies.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn require_historical_completed_local(
        &self,
        directory: &File,
        transition: &LegacyTransition,
    ) -> Result<(), InstallError> {
        let receipt = self.verify_legacy_historical_record(directory, transition)?;
        let root = self.root();
        let parent_path = root.parent().ok_or_else(unverified)?;
        let parent = open(parent_path)?;
        let require_layout = || -> Result<(), InstallError> {
            if self.legacy_layout_identity(&parent, directory)? != transition.layout {
                return Err(unverified());
            }
            crate::require_plain_unix_descriptor_permissions(parent_path, &parent)?;
            crate::require_plain_unix_descriptor_permissions(root, directory)
        };
        require_layout()?;

        let current = required_owned_link(root, directory, c"current")?.ok_or_else(unverified)?;
        let standalone = required_owned_link(root, directory, c"standalone")?;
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
        let before = owned_directory(&path, &runtimes)?;
        crate::require_plain_unix_descriptor_permissions(&path, &runtimes)?;
        if before.device != receipt.identity.device {
            return Err(unverified());
        }
        let mut active = None;
        let mut found_standalone = false;
        visit_directory_names(&runtimes, MAX_RUNTIME_ENTRIES, |name| {
            let id = name.to_str().map_err(|_| unverified())?;
            if !crate::host_inspection::is_runtime_id(id) {
                return Err(unverified());
            }
            let runtime =
                read_runtime_metadata_at(&path, &runtimes, name)?.ok_or_else(unverified)?;
            let kind = match runtime.record.kind {
                RuntimeKind::Desktop
                    if runtime
                        .record
                        .binaries
                        .as_ref()
                        .is_some_and(|path| path.is_absolute()) =>
                {
                    "desktop"
                }
                RuntimeKind::Standalone if runtime.record.binaries.is_none() => "standalone",
                _ => return Err(unverified()),
            };
            if runtime.record.legacy_lineage_sha256.as_ref() != Some(lineage)
                || runtime.record.ssh_bridge != BUNDLE_HAS_SSH_BRIDGE
                || id == original.id
                    && (runtime.record.kind != RuntimeKind::Desktop
                        || runtime.record.version != original.version
                        || runtime.record.binaries.as_ref() != Some(&original.binaries)
                        || runtime.image_sha256.as_deref()
                            != Some(transition.binding.candidate_content_sha256.as_str()))
                || !id.starts_with(&format!("{kind}-{}-", runtime.record.version))
                || parse_version(&runtime.record.version).is_err()
                || fs::symlink_metadata(&runtime.dir)
                    .map_err(|_| unverified())?
                    .dev()
                    != before.device
            {
                return Err(unverified());
            }
            let physical = crate::legacy_retirement::historical_tree_fingerprint(&runtime.dir)?;
            crate::image::verify_unpublished_candidate(&runtime.dir)?;
            layout::check_installed(&runtime)?;
            let again = read_runtime_metadata_at(&path, &runtimes, name)?.ok_or_else(unverified)?;
            if again.record != runtime.record
                || again.image_sha256 != runtime.image_sha256
                || crate::legacy_retirement::historical_tree_fingerprint(&runtime.dir)? != physical
            {
                return Err(unverified());
            }
            if standalone.as_deref() == Some(id) {
                if runtime.record.kind != RuntimeKind::Standalone {
                    return Err(unverified());
                }
                found_standalone = true;
            }
            if id == current {
                active = Some(runtime);
            }
            Ok(())
        })
        .map_err(|_| unverified())?;
        let active = active.ok_or_else(unverified)?;
        if standalone.is_some() != found_standalone
            || active.record.kind == RuntimeKind::Standalone
                && standalone.as_deref() != Some(current.as_str())
            || owned_directory(&path, &runtimes)? != before
        {
            return Err(unverified());
        }
        // Old retained rollback bytes are still the exact inventory; do
        // not reopen the original mutable package or selected generation.
        crate::legacy_retirement::verify_historical_namespace(self, plan, &active)?;
        require_layout()?;
        if required_owned_link(root, directory, c"current")?.as_ref() != Some(&current)
            || required_owned_link(root, directory, c"standalone")? != standalone
            || self.verify_legacy_historical_record(directory, transition)? != receipt
            || owned_directory(&path, &runtimes)? != before
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn require_prepared_completed_local(
        &self,
        directory: &File,
        transition: &LegacyTransition,
    ) -> Result<(), InstallError> {
        // Structural validity is validated by the journal reader. Even
        // an exact local shape cannot establish the actual final proof.
        let lineage = transition
            .migration_lineage_sha256
            .as_ref()
            .ok_or_else(unverified)?;
        let candidate = transition.candidate.as_ref().ok_or_else(unverified)?;
        if transition.completion.is_none()
            || transition.boot_baseline.is_none()
            || transition.selection.as_ref().is_none_or(|selection| {
                selection.activation_intent == crate::legacy_transition::UNSEALED_INTENT
                    || selection.selection_seal == UNSEALED_CONTINUITY
            })
            || transition.progress != LegacyTransitionProgress::RetiredTopology
        {
            return Err(unverified());
        }
        let root = self.root();
        let parent_path = root.parent().ok_or_else(unverified)?;
        // A read-only physical parent descriptor; never acquire a second
        // installation lock, including on the launcher's fast path.
        let parent = open(parent_path)?;
        if self.legacy_layout_identity(&parent, directory)? != transition.layout {
            return Err(unverified());
        }
        crate::require_plain_unix_descriptor_permissions(parent_path, &parent)?;
        crate::require_plain_unix_descriptor_permissions(root, directory)?;
        let mut expected = std::collections::HashSet::from([
            b"bin".as_slice(),
            layout::RUNTIMES.as_bytes(),
            layout::CURRENT.as_bytes(),
            COMPLETED_RECEIPT.as_bytes(),
            b".legacy-retired".as_slice(),
        ]);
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
        for leaf in [c"bin", c".legacy-retired"] {
            let opened = open_optional_directory(directory, leaf)?.ok_or_else(unverified)?;
            let path = root.join(std::ffi::OsStr::from_bytes(leaf.to_bytes()));
            owned_directory(&path, &opened)?;
            crate::require_plain_unix_descriptor_permissions(&path, &opened)?;
        }
        let expected_target = Path::new(layout::RUNTIMES).join(&candidate.id);
        require_exact_link(directory, c"current", &expected_target)?;
        let runtimes = open_optional_directory(directory, c"runtimes")?.ok_or_else(unverified)?;
        let path = root.join(layout::RUNTIMES);
        let before = owned_directory(&path, &runtimes)?;
        crate::require_plain_unix_descriptor_permissions(&path, &runtimes)?;
        let name = CString::new(candidate.id.as_str()).map_err(|_| unverified())?;
        let mut seen = false;
        visit_directory_names(&runtimes, 1, |observed| {
            if observed != name.as_c_str() {
                return Err(unverified());
            }
            seen = true;
            Ok(())
        })
        .map_err(|_| unverified())?;
        if !seen {
            return Err(unverified());
        }
        let actual = read_runtime_metadata_at(&path, &runtimes, &name)?.ok_or_else(unverified)?;
        let record = RuntimeRecord {
            kind: RuntimeKind::Desktop,
            version: candidate.version.clone(),
            binaries: Some(candidate.binaries.clone()),
            ssh_bridge: BUNDLE_HAS_SSH_BRIDGE,
            legacy_lineage_sha256: Some(lineage.clone()),
        };
        if actual.record != record
            || actual.image_sha256.as_deref()
                != Some(transition.binding.candidate_content_sha256.as_str())
            || owned_directory(&path, &runtimes)? != before
        {
            return Err(unverified());
        }
        require_exact_link(directory, c"current", &expected_target)?;
        Ok(())
    }
}

pub(super) fn owned_directory(
    path: &Path,
    directory: &File,
) -> Result<ObservedIdentity, InstallError> {
    let metadata = require_same_open(path, directory)?;
    // SAFETY: geteuid takes no arguments.
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(unverified());
    }
    // Ordinary existing installations may have the supported historical
    // group-write mode. This refusal classifier never repairs permissions.
    Ok(ObservedIdentity::from(&metadata))
}

pub(super) fn open_optional_directory(
    parent: &File,
    name: &CStr,
) -> Result<Option<File>, InstallError> {
    match open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unverified()),
    }
}

fn read_runtime_metadata_at(
    runtimes_path: &Path,
    runtimes: &File,
    name: &CStr,
) -> Result<Option<Runtime>, InstallError> {
    let path = runtimes_path.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
    let directory = open_optional_directory(runtimes, name)?.ok_or_else(unverified)?;
    let before_directory = owned_directory(&path, &directory)?;
    let record_path = path.join(layout::RECORD);
    let mut file = match open_at(
        &directory,
        c"runtime.json",
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(file) => file,
        // An incomplete ordinary staging directory need not contain a
        // record yet. Existing ordinary recovery/cleanup remains valid.
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if owned_directory(&path, &directory)? != before_directory {
                return Err(unverified());
            }
            return Ok(None);
        }
        Err(_) => return Err(unverified()),
    };
    let before = require_same_open(&record_path, &file)?;
    if !before.is_file() || before.nlink() != 1 || before.len() > MAX_RUNTIME_RECORD_BYTES as u64 {
        return Err(unverified());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_RUNTIME_RECORD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unverified())?;
    if bytes.len() > MAX_RUNTIME_RECORD_BYTES {
        return Err(unverified());
    }
    let runtime = layout::decode_runtime_record(path.clone(), &bytes)?;
    if runtime.record.legacy_lineage_sha256.is_some() {
        // The actual lineaged immutable record was created privately and
        // canonically. A substituted/rewritten record cannot carry proof.
        let image = runtime.image_sha256.as_deref().ok_or_else(unverified)?;
        if !observable_mode(&before)
            || before.mode() & 0o7777 != 0o600
            || before.dev() != before_directory.device
            || layout::runtime_record_bytes(&runtime.record, Some(image))? != bytes
        {
            return Err(unverified());
        }
        crate::legacy_transition::validate_digest(image)?;
        crate::require_plain_unix_descriptor_permissions(&record_path, &file)?;
        crate::require_plain_unix_descriptor_permissions(&path, &directory)?;
    }
    if ObservedIdentity::from(&require_same_open(&record_path, &file)?)
        != ObservedIdentity::from(&before)
        || owned_directory(&path, &directory)? != before_directory
    {
        return Err(unverified());
    }
    Ok(Some(runtime))
}

/// The ordinary selectors written by Layout are a single relative runtime
/// leaf. Do not follow an arbitrary external path in order to decide that
/// its lineage is absent. A missing or broken local ordinary link retains
/// the existing recovery/fallback policy.
fn require_local_runtime_link(root: &File, name: &CStr) -> Result<(), InstallError> {
    read_local_runtime_link(root, name).map(|_| ())
}

pub(super) fn read_local_runtime_link(
    root: &File,
    name: &CStr,
) -> Result<Option<String>, InstallError> {
    let mut bytes = [0u8; 512];
    // SAFETY: valid directory, constant leaf and bounded output buffer.
    let count = unsafe {
        libc::readlinkat(
            root.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if count < 0 {
        return if std::io::Error::last_os_error().kind() == ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(unverified())
        };
    }
    if count as usize >= bytes.len() {
        return Err(unverified());
    }
    let target = std::str::from_utf8(&bytes[..count as usize]).map_err(|_| unverified())?;
    let id = target.strip_prefix("runtimes/").ok_or_else(unverified)?;
    if !crate::host_inspection::is_runtime_id(id) {
        return Err(unverified());
    }
    Ok(Some(id.to_owned()))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn required_owned_link(
    root: &Path,
    directory: &File,
    name: &CStr,
) -> Result<Option<String>, InstallError> {
    let path = root.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
    let id = read_local_runtime_link(directory, name)?;
    if id.is_some() {
        let before = fs::symlink_metadata(&path).map_err(|_| unverified())?;
        crate::legacy_permissions::no_link_acl(&path)?;
        // SAFETY: geteuid has no arguments.
        if !before.is_symlink()
            || before.uid() != unsafe { libc::geteuid() }
            || before.nlink() != 1
            || before.dev() != directory.metadata().map_err(|_| unverified())?.dev()
            || read_local_runtime_link(directory, name)? != id
            || ObservedIdentity::from(&fs::symlink_metadata(&path).map_err(|_| unverified())?)
                != ObservedIdentity::from(&before)
        {
            return Err(unverified());
        }
    }
    Ok(id)
}

fn require_exact_link(root: &File, name: &CStr, expected: &Path) -> Result<(), InstallError> {
    let target = expected.as_os_str().as_encoded_bytes();
    let mut bytes = vec![0u8; target.len() + 1];
    // SAFETY: held directory and NUL-terminated leaf, valid output buffer;
    // readlinkat never traverses the symlink and does not append a NUL.
    let count = unsafe {
        libc::readlinkat(
            root.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if count < 0 || count as usize != target.len() || &bytes[..target.len()] != target {
        return Err(unverified());
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "legacy_completion/prehost_tests.rs"]
mod prehost_tests;

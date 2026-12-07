//! Read-only exact candidate package filesystem comparison. An accepting
//! native owner must supply the trusted canonical root and ownership policy,
//! and independently prove official release provenance, actual native
//! installation/loaded image, known-live absence and journal continuity.
//! This observation itself grants no retirement, repair or startup authority.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{CStr, CString},
    fs::{self, File, Metadata, OpenOptions},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
};

use sha2::{Digest, Sha256};

use crate::{
    InstallError, ObservedIdentity,
    legacy_permissions::{no_acl, open_child, require_plain_mode_filesystem, require_same_open},
    release_catalog::{
        CatalogEntry, CatalogEntryKind, DesktopReleaseTarget, LINUX_PRIVATE,
        VerifiedDesktopReleaseCatalog, fingerprint_field as field,
    },
};

const MAX_DIRECTORY_DEPTH: usize = 128;

/// The trusted native installation owner selects the supported ownership
/// class, never a requester UID. A system installed Linux package must use
/// System; CurrentAccount also supports isolated unprivileged fixtures.
/// No arbitrary third-party owner is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateTreeOwnership {
    System,
    CurrentAccount,
}

impl CandidateTreeOwnership {
    fn matches(self, target: DesktopReleaseTarget, meta: &Metadata) -> bool {
        // SAFETY: native uid/gid reads take no arguments.
        let (uid, gid) = match self {
            Self::System => (0, 0),
            Self::CurrentAccount => unsafe { (libc::geteuid(), libc::getegid()) },
        };
        // An ordinary Mac app may have staff, admin or wheel group; that
        // group gains no write permission in this comparison. Linux package
        // ownership is the exact expected account/group.
        meta.uid() == uid && (target == DesktopReleaseTarget::MacosUniversal || meta.gid() == gid)
    }
}

/// Exact catalog/content/physical source fingerprint from the compared
/// descriptors. There is deliberately no constructor, wire decoder, mutation
/// capability or native provenance claim.
#[derive(Clone, PartialEq, Eq)]
pub struct CandidateTreeObservation {
    root: PathBuf,
    catalog_sha256: String,
    content_sha256: String,
    source_sha256: String,
    main_executable: ObservedIdentity,
}

impl std::fmt::Debug for CandidateTreeObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CandidateTreeObservation")
            .field("catalog_sha256", &self.catalog_sha256)
            .field("content_sha256", &self.content_sha256)
            .field("source_sha256", &self.source_sha256)
            .finish_non_exhaustive()
    }
}

impl CandidateTreeObservation {
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn catalog_sha256(&self) -> &str {
        &self.catalog_sha256
    }
    pub fn content_sha256(&self) -> &str {
        &self.content_sha256
    }
    pub fn source_sha256(&self) -> &str {
        &self.source_sha256
    }
    pub fn main_executable_identity(&self) -> &ObservedIdentity {
        &self.main_executable
    }
}

/// Compare exactly the trusted root against independently validated catalog
/// content. On Linux only declared entries and the app-private tree are
/// inspected; unrelated shared system directory children are never listed.
/// The caller still owes actual native installed source and loaded-image proof.
pub fn compare_candidate_tree(
    catalog: &VerifiedDesktopReleaseCatalog,
    root: &Path,
    ownership: CandidateTreeOwnership,
) -> Result<CandidateTreeObservation, InstallError> {
    compare_with_readback(catalog, root, ownership, || Ok(())).map_err(|_| unverified())
}

fn unverified() -> InstallError {
    InstallError::new(
        "INSTALL_CANDIDATE_TREE_UNVERIFIED",
        "The exact candidate package filesystem contents or physical source could not be verified.",
    )
}

/// Shared directories are physical traversal anchors, not exclusive parts
/// of this package. Ignore their unrelated children's changes, but bind
/// exact device/inode/owner/mode and independently check ACL/local FS.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AnchorIdentity {
    device: u64,
    inode: u64,
    uid: u32,
    gid: u32,
    mode: u32,
}

impl AnchorIdentity {
    fn from_meta(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
        }
    }
    fn fingerprint(&self, digest: &mut Sha256) {
        digest.update(self.device.to_le_bytes());
        digest.update(self.inode.to_le_bytes());
        digest.update(self.uid.to_le_bytes());
        digest.update(self.gid.to_le_bytes());
        digest.update(self.mode.to_le_bytes());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryIdentity {
    Owned(ObservedIdentity),
    Shared(AnchorIdentity),
}

impl EntryIdentity {
    fn from_meta(meta: &Metadata, exclusive: bool) -> Self {
        if exclusive {
            Self::Owned(ObservedIdentity::from(meta))
        } else {
            Self::Shared(AnchorIdentity::from_meta(meta))
        }
    }

    fn fingerprint(&self, digest: &mut Sha256) {
        match self {
            Self::Owned(meta) => {
                digest.update([1]);
                digest.update(meta.device.to_le_bytes());
                digest.update(meta.inode.to_le_bytes());
                digest.update(meta.uid.to_le_bytes());
                digest.update(meta.gid.to_le_bytes());
                digest.update(meta.mode.to_le_bytes());
                digest.update(meta.links.to_le_bytes());
                digest.update(meta.size.to_le_bytes());
                digest.update(meta.modified.0.to_le_bytes());
                digest.update(meta.modified.1.to_le_bytes());
                digest.update(meta.changed.0.to_le_bytes());
                digest.update(meta.changed.1.to_le_bytes());
            }
            Self::Shared(meta) => {
                digest.update([2]);
                meta.fingerprint(digest);
            }
        }
    }
}

struct OpenAnchor {
    path: PathBuf,
    file: File,
    identity: AnchorIdentity,
}

/// Hold every canonical absolute ancestor, opening every component with
/// directory/no-follow flags. Ancestors *outside* the supplied package
/// root are not package-owned entries: e.g. standard macOS /Applications
/// may be group-writable. Their native path policy is owned by the actual
/// native installed-source resolver, not by this pure comparator.
fn open_root_chain(root: &Path) -> Result<Vec<OpenAnchor>, InstallError> {
    if !root.is_absolute() || fs::canonicalize(root).map_err(|_| unverified())? != root {
        return Err(unverified());
    }
    let path = Path::new("/");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| unverified())?;
    let identity = AnchorIdentity::from_meta(&require_same_open(path, &file)?);
    let mut chain = vec![OpenAnchor {
        path: path.to_owned(),
        file,
        identity,
    }];
    for component in root.components().skip(1) {
        let Component::Normal(leaf) = component else {
            return Err(unverified());
        };
        let previous = chain.last().ok_or_else(unverified)?;
        let path = previous.path.join(leaf);
        let file = open_child(&previous.file, leaf.as_encoded_bytes(), &path, true)?;
        let identity = AnchorIdentity::from_meta(&require_same_open(&path, &file)?);
        chain.push(OpenAnchor {
            path,
            file,
            identity,
        });
    }
    if chain.last().ok_or_else(unverified)?.path != root {
        return Err(unverified());
    }
    Ok(chain)
}

fn readback_anchors(root: &Path, chain: &[OpenAnchor]) -> Result<(), InstallError> {
    for anchor in chain {
        if AnchorIdentity::from_meta(&require_same_open(&anchor.path, &anchor.file)?)
            != anchor.identity
        {
            return Err(unverified());
        }
    }
    if fs::canonicalize(root).map_err(|_| unverified())? != root {
        return Err(unverified());
    }
    Ok(())
}

struct TreePlan<'a> {
    target: DesktopReleaseTarget,
    children: HashMap<&'a Path, Vec<&'a CatalogEntry>>,
}

impl<'a> TreePlan<'a> {
    fn new(catalog: &'a VerifiedDesktopReleaseCatalog) -> Result<Self, InstallError> {
        let mut children = HashMap::<&Path, Vec<&CatalogEntry>>::new();
        for entry in catalog.entries() {
            let path = Path::new(&entry.path);
            if path.components().count() > MAX_DIRECTORY_DEPTH {
                return Err(unverified());
            }
            let parent = path.parent().ok_or_else(unverified)?;
            children.entry(parent).or_default().push(entry);
        }
        Ok(Self {
            target: catalog.target(),
            children,
        })
    }

    fn children(&self, relative: &Path) -> &[&'a CatalogEntry] {
        self.children
            .get(relative)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn exclusive_directory(&self, path: &Path) -> bool {
        self.target == DesktopReleaseTarget::MacosUniversal || path.starts_with(LINUX_PRIVATE)
    }
}

struct Scan<'a> {
    root: &'a Path,
    plan: &'a TreePlan<'a>,
    ownership: CandidateTreeOwnership,
    // A second metadata/ACL/topology pass ensures that no entry changed
    // after its first verified hash while the remaining files were read.
    verify_content: bool,
    seen: HashSet<(u64, u64)>,
    fingerprint: BTreeMap<PathBuf, EntryIdentity>,
}

impl Scan<'_> {
    fn run(
        root: &Path,
        file: &File,
        plan: &TreePlan<'_>,
        ownership: CandidateTreeOwnership,
        verify_content: bool,
    ) -> Result<BTreeMap<PathBuf, EntryIdentity>, InstallError> {
        let mut scan = Scan {
            root,
            plan,
            ownership,
            verify_content,
            seen: HashSet::new(),
            fingerprint: BTreeMap::new(),
        };
        scan.directory(Path::new(""), file, None, None)?;
        Ok(scan.fingerprint)
    }

    fn accept(
        &mut self,
        relative: &Path,
        meta: &Metadata,
        exclusive: bool,
    ) -> Result<EntryIdentity, InstallError> {
        let id = EntryIdentity::from_meta(meta, exclusive);
        if !self.seen.insert((meta.dev(), meta.ino()))
            || self
                .fingerprint
                .insert(relative.to_owned(), id.clone())
                .is_some()
        {
            return Err(unverified());
        }
        Ok(id)
    }

    fn check_metadata(
        &self,
        relative: &Path,
        file: &File,
        entry: Option<&CatalogEntry>,
        parent_device: Option<u64>,
    ) -> Result<Metadata, InstallError> {
        let path = if relative.as_os_str().is_empty() {
            self.root.to_owned()
        } else {
            self.root.join(relative)
        };
        let meta = require_same_open(&path, file)?;
        if !self.ownership.matches(self.plan.target, &meta)
            || meta.mode() & 0o7022 != 0
            || !(meta.is_dir() || (meta.is_file() && meta.nlink() == 1))
        {
            return Err(unverified());
        }
        let is_shared = meta.is_dir() && !self.plan.exclusive_directory(relative);
        if parent_device.is_some_and(|dev| dev != meta.dev())
            && !is_shared
            && !(self.plan.target == DesktopReleaseTarget::LinuxAmd64
                && relative == Path::new(LINUX_PRIVATE))
        {
            // All Mac app/private Linux contents are one physical local
            // tree. Separate supported local shared Linux directory mounts
            // (and the private root itself) may be independent anchors.
            return Err(unverified());
        }
        require_plain_mode_filesystem(&path, file)?;
        no_acl(&path, file)?;
        match entry {
            None if meta.is_dir() => {}
            Some(entry) => {
                if (!is_shared && meta.mode() & 0o7777 != u32::from(entry.mode))
                    || match &entry.kind {
                        CatalogEntryKind::Directory => !meta.is_dir(),
                        CatalogEntryKind::File { size, .. } => {
                            !meta.is_file() || meta.size() != *size
                        }
                    }
                {
                    return Err(unverified());
                }
            }
            _ => return Err(unverified()),
        }
        Ok(meta)
    }

    fn directory(
        &mut self,
        relative: &Path,
        file: &File,
        entry: Option<&CatalogEntry>,
        parent_device: Option<u64>,
    ) -> Result<(), InstallError> {
        let before = self.check_metadata(relative, file, entry, parent_device)?;
        if !before.is_dir() {
            return Err(unverified());
        }
        let exclusive = self.plan.exclusive_directory(relative);
        let id = self.accept(relative, &before, exclusive)?;
        let plan = self.plan;
        let children = plan.children(relative);
        if exclusive {
            require_exact_children(file, children)?;
        }
        for child in children {
            let relative = Path::new(&child.path);
            let path = self.root.join(relative);
            let leaf = relative.file_name().ok_or_else(unverified)?;
            let directory = matches!(child.kind, CatalogEntryKind::Directory);
            // Do not open an already visible symlink, device, fifo or
            // other non-catalogued kind. openat uses O_NOFOLLOW and
            // O_NONBLOCK; the descriptor and original path are rechecked.
            let observed = observe_leaf(file, leaf.as_encoded_bytes(), directory)?;
            let mut opened = open_child(file, leaf.as_encoded_bytes(), &path, directory)?;
            if observed != ObservedIdentity::from(&require_same_open(&path, &opened)?) {
                return Err(unverified());
            }
            if directory {
                self.directory(relative, &opened, Some(child), Some(before.dev()))?;
            } else {
                self.file(relative, &mut opened, child, before.dev())?;
            }
            if observe_leaf(file, leaf.as_encoded_bytes(), directory)?
                != ObservedIdentity::from(&require_same_open(&path, &opened)?)
            {
                return Err(unverified());
            }
        }
        if EntryIdentity::from_meta(
            &self.check_metadata(relative, file, entry, parent_device)?,
            exclusive,
        ) != id
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn file(
        &mut self,
        relative: &Path,
        file: &mut File,
        entry: &CatalogEntry,
        parent_device: u64,
    ) -> Result<(), InstallError> {
        let before = self.check_metadata(relative, file, Some(entry), Some(parent_device))?;
        let id = self.accept(relative, &before, true)?;
        let CatalogEntryKind::File { size, sha256 } = &entry.kind else {
            return Err(unverified());
        };
        if self.verify_content && hash_exact_size(file, *size)? != *sha256 {
            return Err(unverified());
        }
        if EntryIdentity::from_meta(
            &self.check_metadata(relative, file, Some(entry), Some(parent_device))?,
            true,
        ) != id
        {
            return Err(unverified());
        }
        Ok(())
    }
}

/// Check the actual named child relative to its held parent, without opening
/// a visible non-ordinary object or traversing an intermediate symlink.
#[allow(clippy::unnecessary_cast)] // libc stat field widths differ across Mac and Linux.
fn observe_leaf(
    parent: &File,
    leaf: &[u8],
    directory: bool,
) -> Result<ObservedIdentity, InstallError> {
    let name = CString::new(leaf).map_err(|_| unverified())?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid parent descriptor, NUL-terminated leaf, and kernel
    // initializes stat on successful no-follow fstatat.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(unverified());
    }
    let stat = unsafe { stat.assume_init() };
    let expected = if directory {
        libc::S_IFDIR
    } else {
        libc::S_IFREG
    };
    if stat.st_mode & libc::S_IFMT != expected || (!directory && stat.st_nlink != 1) {
        return Err(unverified());
    }
    Ok(ObservedIdentity {
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
        uid: stat.st_uid,
        gid: stat.st_gid,
        mode: stat.st_mode as u32,
        links: stat.st_nlink as u64,
        size: u64::try_from(stat.st_size).map_err(|_| unverified())?,
        modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
        changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
    })
}

fn hash_exact_size(file: &mut File, size: u64) -> Result<String, InstallError> {
    let mut hash = Sha256::new();
    let mut remaining = size;
    let mut buffer = [0; 64 * 1024];
    while remaining > 0 {
        let limit = remaining.min(buffer.len() as u64) as usize;
        let count = file.read(&mut buffer[..limit]).map_err(|_| unverified())?;
        if count == 0 {
            return Err(unverified());
        }
        hash.update(&buffer[..count]);
        remaining -= count as u64;
    }
    // Refuse growth instead of reading unbounded replacement bytes.
    if file.read(&mut buffer[..1]).map_err(|_| unverified())? != 0 {
        return Err(unverified());
    }
    Ok(format!("{:x}", hash.finalize()))
}

struct DirectoryStream(*mut libc::DIR);
impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this owned DIR was returned by fdopendir and is only
        // closed here (also closes the transferred descriptor).
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(target_os = "macos")]
fn errno_address() -> *mut libc::c_int {
    // SAFETY: native thread-local errno storage.
    unsafe { libc::__error() }
}
#[cfg(target_os = "linux")]
fn errno_address() -> *mut libc::c_int {
    // SAFETY: native thread-local errno storage.
    unsafe { libc::__errno_location() }
}

/// Exact set defined by the validated catalog.
fn require_exact_children(file: &File, children: &[&CatalogEntry]) -> Result<(), InstallError> {
    let mut expected = HashSet::new();
    for child in children {
        let leaf = Path::new(&child.path).file_name().ok_or_else(unverified)?;
        expected.insert(leaf.as_encoded_bytes());
    }
    visit_directory_names(file, expected.len(), |name| {
        if !expected.remove(name.to_bytes()) {
            return Err(unverified());
        }
        Ok(())
    })?;
    if !expected.is_empty() {
        return Err(unverified());
    }
    Ok(())
}

/// Bounded native enumeration of the held directory itself, not from a
/// mutable absolute path. Used by exact catalog and installation guards.
pub(crate) fn visit_directory_names(
    file: &File,
    maximum: usize,
    mut visit: impl FnMut(&CStr) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    // Open "." relative to the held descriptor rather than dup: fdopendir
    // has its own offset, so the readback pass can enumerate again.
    let names = crate::update::open_at(
        file,
        c".",
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .map_err(|_| unverified())?;
    // SAFETY: fdopendir takes ownership on success only.
    let stream = unsafe { libc::fdopendir(names.as_raw_fd()) };
    if stream.is_null() {
        return Err(unverified());
    }
    std::mem::forget(names);
    let stream = DirectoryStream(stream);
    let mut count = 0usize;
    loop {
        let errno = errno_address();
        // SAFETY: readdir reports errors via errno, returns a valid entry
        // until the next invocation on this owned stream.
        let next = unsafe {
            *errno = 0;
            libc::readdir(stream.0)
        };
        if next.is_null() {
            if unsafe { *errno } != 0 {
                return Err(unverified());
            }
            break;
        }
        // SAFETY: POSIX dirent name is NUL-terminated and valid until
        // the next readdir on this stream.
        let name = unsafe { CStr::from_ptr((*next).d_name.as_ptr()) };
        if name == c"." || name == c".." {
            continue;
        }
        if count == maximum {
            return Err(unverified());
        }
        count += 1;
        visit(name)?;
    }
    Ok(())
}

fn compare_with_readback(
    catalog: &VerifiedDesktopReleaseCatalog,
    root: &Path,
    ownership: CandidateTreeOwnership,
    after_hashing: impl FnOnce() -> Result<(), InstallError>,
) -> Result<CandidateTreeObservation, InstallError> {
    let plan = TreePlan::new(catalog)?;
    let chain = open_root_chain(root)?;
    let file = &chain.last().ok_or_else(unverified)?.file;
    let before = Scan::run(root, file, &plan, ownership, true)?;
    after_hashing()?;
    readback_anchors(root, &chain)?;
    if Scan::run(root, file, &plan, ownership, false)? != before {
        return Err(unverified());
    }
    readback_anchors(root, &chain)?;

    let main = match catalog.target() {
        DesktopReleaseTarget::MacosUniversal => "Contents/MacOS/svode-desktop",
        DesktopReleaseTarget::LinuxAmd64 => "usr/bin/svode-desktop",
    };
    let Some(EntryIdentity::Owned(main_executable)) = before.get(Path::new(main)) else {
        return Err(unverified());
    };
    let content_sha256 = catalog.content_fingerprint();
    let mut source = Sha256::new();
    field(&mut source, b"svode-candidate-tree-source-v1");
    field(&mut source, catalog.catalog_asset().sha256.as_bytes());
    field(&mut source, content_sha256.as_bytes());
    for anchor in &chain {
        field(&mut source, anchor.path.as_os_str().as_encoded_bytes());
        anchor.identity.fingerprint(&mut source);
    }
    for (relative, id) in &before {
        field(&mut source, relative.as_os_str().as_encoded_bytes());
        id.fingerprint(&mut source);
    }
    Ok(CandidateTreeObservation {
        root: root.to_owned(),
        catalog_sha256: catalog.catalog_asset().sha256.clone(),
        content_sha256,
        source_sha256: format!("{:x}", source.finalize()),
        main_executable: main_executable.clone(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::release_catalog::{ReleaseAssetIdentity, verify_desktop_release_catalog};
    use serde_json::{Value, json};
    use std::os::unix::fs::{PermissionsExt, symlink};

    const VERSION: &str = "0.0.12";

    fn mac() -> DesktopReleaseTarget {
        DesktopReleaseTarget::MacosUniversal
    }
    fn linux() -> DesktopReleaseTarget {
        DesktopReleaseTarget::LinuxAmd64
    }

    pub(crate) struct Fixture {
        _temp: tempfile::TempDir,
        pub(crate) root: PathBuf,
        pub(crate) catalog: VerifiedDesktopReleaseCatalog,
    }

    impl Fixture {
        fn new(target: DesktopReleaseTarget) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join(if target == mac() {
                "Svode.app"
            } else {
                "package"
            });
            fs::create_dir(&root).unwrap();
            set_mode(&root, 0o755);
            let root = fs::canonicalize(root).unwrap();
            let (bin, payload, extra) = if target == mac() {
                (
                    "Contents/MacOS",
                    "Contents/Resources/plugins/svode",
                    vec![
                        "Contents/Info.plist",
                        "Contents/Resources/icon.icns",
                        "Contents/_CodeSignature/CodeResources",
                        "Contents/Resources/speech/library.dylib",
                    ],
                )
            } else {
                (
                    "usr/bin",
                    "usr/lib/Svode/plugins/svode",
                    vec![
                        "usr/share/applications/Svode.desktop",
                        "usr/lib/Svode/speech/libggml.so.0",
                        "usr/lib/Svode/speech/libtranscribe.so.0.3",
                        "usr/lib/Svode/speech/extra-lib.so",
                        "usr/share/icons/hicolor/32x32/apps/svode-desktop.png",
                    ],
                )
            };
            let files = [
                "svode-desktop",
                "svode",
                "svode-mcp",
                "svode-launcher",
                "svode-lfs",
                "svode-server",
                "svode-speech",
            ]
            .into_iter()
            .map(|leaf| (format!("{bin}/{leaf}"), 0o755))
            .chain(
                [
                    ".claude-plugin/plugin.json",
                    ".mcp.json",
                    "bin/svode",
                    "bin/svode-mcp",
                    "mcp.json",
                    "plugin.json",
                    "skills/svode/SKILL.md",
                    "skills/svode/references/model.md",
                    "skills/svode/references/workflows.md",
                ]
                .into_iter()
                .map(|leaf| (format!("{payload}/{leaf}"), 0o644)),
            )
            .chain(extra.into_iter().map(|path| (path.to_owned(), 0o644)));
            let mut entries = BTreeMap::<String, Value>::new();
            for (path, mode) in files {
                let absolute = root.join(&path);
                fs::create_dir_all(absolute.parent().unwrap()).unwrap();
                let bytes = format!("harmless test bytes:{path}");
                fs::write(&absolute, &bytes).unwrap();
                set_mode(&absolute, mode);
                let mut parent = Path::new(&path).parent().unwrap();
                while !parent.as_os_str().is_empty() {
                    set_mode(&root.join(parent), 0o755);
                    let parent_str = parent.to_str().unwrap();
                    entries.insert(
                        parent_str.to_owned(),
                        json!({"path":parent_str,"kind":"dir","mode":"0755"}),
                    );
                    parent = parent.parent().unwrap();
                }
                entries.insert(
                    path.clone(),
                    json!({
                        "path":path,"kind":"file","mode":format!("{mode:04o}"),
                        "size":bytes.len(),"sha256":format!("{:x}",Sha256::digest(bytes.as_bytes()))
                    }),
                );
            }
            let artifact = ReleaseAssetIdentity {
                name: target.archive_name(VERSION),
                size: 321,
                sha256: "a".repeat(64),
            };
            let bytes = serde_json::to_vec(&json!({
                "schema":1,"version":VERSION,"target":target.as_str(),"buildCommit":"b".repeat(40),
                "artifact":{"name":artifact.name,"size":artifact.size,"sha256":artifact.sha256},
                "entries":entries.into_values().collect::<Vec<_>>(),
            }))
            .unwrap();
            let catalog = verify_desktop_release_catalog(
                &bytes,
                VERSION,
                target,
                &ReleaseAssetIdentity {
                    name: target.catalog_name(VERSION),
                    size: bytes.len() as u64,
                    sha256: format!("{:x}", Sha256::digest(&bytes)),
                },
                &artifact,
            )
            .unwrap();
            Self {
                _temp: tmp,
                root,
                catalog,
            }
        }
        pub(crate) fn compare(&self) -> Result<CandidateTreeObservation, InstallError> {
            compare_candidate_tree(
                &self.catalog,
                &self.root,
                CandidateTreeOwnership::CurrentAccount,
            )
        }
        fn main(&self) -> PathBuf {
            self.root.join(if self.catalog.target() == mac() {
                "Contents/MacOS/svode-desktop"
            } else {
                "usr/bin/svode-desktop"
            })
        }
        fn private(&self) -> PathBuf {
            if self.catalog.target() == mac() {
                self.root.join("Contents")
            } else {
                self.root.join(LINUX_PRIVATE)
            }
        }
        fn refused(&self) {
            assert_eq!(
                self.compare().unwrap_err().code,
                "INSTALL_CANDIDATE_TREE_UNVERIFIED"
            );
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    pub(crate) fn receipt_fixture() -> Fixture {
        Fixture::new(DesktopReleaseTarget::native().expect("native receipt target"))
    }

    pub(crate) fn receipt_desktop(fixture: &Fixture) -> (PathBuf, PathBuf) {
        (
            fixture
                .root
                .join(fixture.catalog.target().binary_directory()),
            fixture
                .root
                .join(fixture.catalog.target().payload_directory()),
        )
    }

    fn receipt_layout() -> (tempfile::TempDir, crate::Layout) {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::Layout::at(tmp.path().join(".svode"));
        fs::create_dir(layout.root()).unwrap();
        (tmp, layout)
    }

    pub(crate) fn receipt_intent(
        desktop: &crate::DesktopRuntime<'_>,
    ) -> (
        crate::LegacyTransitionBinding,
        crate::LegacyRetiredInventory,
    ) {
        (
            crate::LegacyTransitionBinding {
                legacy_source_sha256: "a".repeat(64),
                candidate_content_sha256: desktop.immutable_image_sha256().unwrap(),
                host_identity_sha256: "b".repeat(64),
                account_identity_sha256: "c".repeat(64),
            },
            crate::LegacyRetiredInventory {
                topology_sha256: "d".repeat(64),
                rollback_sha256: "e".repeat(64),
            },
        )
    }

    pub(crate) fn replace_fixture_catalog_bytes(fixture: &mut Fixture, bytes: &[u8]) {
        fixture.catalog = verify_desktop_release_catalog(
            bytes,
            fixture.catalog.version(),
            fixture.catalog.target(),
            &ReleaseAssetIdentity {
                name: fixture.catalog.catalog_asset().name.clone(),
                size: bytes.len() as u64,
                sha256: format!("{:x}", Sha256::digest(bytes)),
            },
            fixture.catalog.archive_asset(),
        )
        .unwrap();
    }

    #[test]
    fn legacy_catalog_receipt_reopens_original_asset_and_requires_exact_reobservation() {
        let mut fixture = receipt_fixture();
        let mut noncanonical = b" \n\t".to_vec();
        noncanonical.extend(fixture.catalog.original_bytes());
        noncanonical.extend(b"\r\n ");
        replace_fixture_catalog_bytes(&mut fixture, &noncanonical);
        let observed = fixture.compare().unwrap();
        let (binaries, payload) = receipt_desktop(&fixture);
        let desktop = crate::DesktopRuntime {
            version: fixture.catalog.version(),
            binaries: &binaries,
            payload: &payload,
        };
        let (binding, inventory) = receipt_intent(&desktop);
        let (_tmp, layout) = receipt_layout();
        assert!(
            layout
                .load_legacy_transition_receipt(&binding, &inventory)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            layout
                .begin_legacy_transition_with_receipt(
                    &binding,
                    &inventory,
                    &desktop,
                    &fixture.catalog,
                    &observed,
                )
                .unwrap(),
            crate::LegacyTransitionProgress::Retiring,
        );
        let journal = layout.root().join("pending-install.json");
        let first = fs::read(&journal).unwrap();
        // A complete but unrenamed staged journal from an interrupted
        // attempt is never a second committed receipt.
        let orphan = layout.root().join(".pending-install.json.interrupted");
        fs::write(&orphan, &first).unwrap();
        let reopened = crate::Layout::at(layout.root().to_owned());
        let receipt = reopened
            .load_legacy_transition_receipt(&binding, &inventory)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.catalog().original_bytes(), noncanonical);
        assert_eq!(
            receipt.catalog().catalog_asset(),
            fixture.catalog.catalog_asset()
        );
        assert_eq!(
            receipt.catalog().archive_asset(),
            fixture.catalog.archive_asset()
        );
        assert_eq!(receipt.catalog().version(), fixture.catalog.version());
        assert_eq!(receipt.catalog().target(), fixture.catalog.target());
        assert_eq!(
            receipt.catalog().build_commit(),
            fixture.catalog.build_commit()
        );
        assert_eq!(receipt.source_root(), fixture.root);
        receipt
            .require_same_tree(&fixture.compare().unwrap())
            .unwrap();
        assert!(
            reopened
                .begin_legacy_transition(&binding, &inventory)
                .is_err()
        );
        reopened
            .begin_legacy_transition_with_receipt(
                &binding,
                &inventory,
                &desktop,
                receipt.catalog(),
                &fixture.compare().unwrap(),
            )
            .unwrap();
        assert_eq!(fs::read(&journal).unwrap(), first);
        assert_eq!(fs::read(&orphan).unwrap(), first);
        // The receipt is neither an immutable runtime generation nor
        // permission to publish it.
        assert!(!layout.root().join("current").exists());
        assert!(!layout.root().join("bin").exists());
        assert!(!layout.root().join("runtimes").exists());
    }

    #[test]
    fn legacy_catalog_receipt_restart_inspects_recorded_intent_after_retired_progress() {
        let fixture = receipt_fixture();
        let observed = fixture.compare().unwrap();
        let (binaries, payload) = receipt_desktop(&fixture);
        let desktop = crate::DesktopRuntime {
            version: fixture.catalog.version(),
            binaries: &binaries,
            payload: &payload,
        };
        let (binding, inventory) = receipt_intent(&desktop);
        let (_tmp, layout) = receipt_layout();
        assert!(
            layout
                .inspect_legacy_transition_receipt()
                .unwrap()
                .is_none()
        );
        layout
            .begin_legacy_transition_with_receipt(
                &binding,
                &inventory,
                &desktop,
                &fixture.catalog,
                &observed,
            )
            .unwrap();
        let initial = layout.inspect_legacy_transition_receipt().unwrap().unwrap();
        assert_eq!(initial.recorded_binding(), &binding);
        assert_eq!(initial.recorded_inventory(), &inventory);
        assert_eq!(
            initial.recorded_progress(),
            crate::LegacyTransitionProgress::Retiring
        );

        // Record only prepared fixture progress, not actual retirement or
        // cessation. The reopen operation must not need a caller to supply
        // observations of old live paths that may already be gone.
        layout
            .record_legacy_retired_topology(&binding, &inventory)
            .unwrap();
        let path = layout.root().join("pending-install.json");
        let bytes = fs::read(&path).unwrap();
        let reopened = crate::Layout::at(layout.root().to_owned());
        let recorded = reopened
            .inspect_legacy_transition_receipt()
            .unwrap()
            .unwrap();
        assert_eq!(recorded.recorded_binding(), &binding);
        assert_eq!(recorded.recorded_inventory(), &inventory);
        assert_eq!(
            recorded.recorded_progress(),
            crate::LegacyTransitionProgress::RetiredTopology
        );
        recorded
            .require_same_tree(&fixture.compare().unwrap())
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        // Even when no expected intent is provided, a changed recorded
        // binding cannot replace the exact receipt-bearing transition.
        let mut changed: Value = serde_json::from_slice(&bytes).unwrap();
        changed["legacy_transition"]["binding"]["legacy_source_sha256"] = "f".repeat(64).into();
        fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(reopened.inspect_legacy_transition_receipt().is_err());
    }

    #[test]
    fn legacy_catalog_receipt_cannot_promote_unbound_journal_or_accept_wrong_intent() {
        let fixture = receipt_fixture();
        let observed = fixture.compare().unwrap();
        let (binaries, payload) = receipt_desktop(&fixture);
        let desktop = crate::DesktopRuntime {
            version: fixture.catalog.version(),
            binaries: &binaries,
            payload: &payload,
        };
        let (binding, inventory) = receipt_intent(&desktop);
        let (_tmp, layout) = receipt_layout();
        let journal = layout.root().join("pending-install.json");
        let wrong_image = crate::LegacyTransitionBinding {
            candidate_content_sha256: "f".repeat(64),
            ..binding.clone()
        };
        let wrong_location = crate::DesktopRuntime {
            binaries: &payload,
            ..desktop.clone()
        };
        let wrong_version = crate::DesktopRuntime {
            version: "0.0.99",
            ..desktop.clone()
        };
        for (intent, image) in [
            (&wrong_image, &desktop),
            (&binding, &wrong_location),
            (&binding, &wrong_version),
        ] {
            assert!(
                layout
                    .begin_legacy_transition_with_receipt(
                        intent,
                        &inventory,
                        image,
                        &fixture.catalog,
                        &observed,
                    )
                    .is_err()
            );
            assert!(!journal.exists());
        }
        layout
            .begin_legacy_transition(&binding, &inventory)
            .unwrap();
        let old = fs::read(&journal).unwrap();
        assert!(layout.inspect_legacy_transition_receipt().is_err());
        assert!(
            layout
                .load_legacy_transition_receipt(&binding, &inventory)
                .is_err()
        );
        assert!(
            layout
                .begin_legacy_transition_with_receipt(
                    &binding,
                    &inventory,
                    &desktop,
                    &fixture.catalog,
                    &observed,
                )
                .is_err()
        );
        assert_eq!(fs::read(&journal).unwrap(), old);
    }

    #[test]
    fn legacy_catalog_receipt_binds_layout_source_tree_and_unpublished_image() {
        let fixture = receipt_fixture();
        let observed = fixture.compare().unwrap();
        let (binaries, payload) = receipt_desktop(&fixture);
        let desktop = crate::DesktopRuntime {
            version: fixture.catalog.version(),
            binaries: &binaries,
            payload: &payload,
        };
        let (binding, inventory) = receipt_intent(&desktop);
        let (_tmp, layout) = receipt_layout();
        layout
            .begin_legacy_transition_with_receipt(
                &binding,
                &inventory,
                &desktop,
                &fixture.catalog,
                &observed,
            )
            .unwrap();
        let journal = layout.root().join("pending-install.json");
        let first = fs::read(&journal).unwrap();
        for changed in [
            crate::LegacyTransitionBinding {
                legacy_source_sha256: "f".repeat(64),
                ..binding.clone()
            },
            crate::LegacyTransitionBinding {
                host_identity_sha256: "f".repeat(64),
                ..binding.clone()
            },
            crate::LegacyTransitionBinding {
                account_identity_sha256: "f".repeat(64),
                ..binding.clone()
            },
        ] {
            assert!(
                layout
                    .load_legacy_transition_receipt(&changed, &inventory)
                    .is_err()
            );
        }
        let changed_inventory = crate::LegacyRetiredInventory {
            rollback_sha256: "f".repeat(64),
            ..inventory.clone()
        };
        assert!(
            layout
                .load_legacy_transition_receipt(&binding, &changed_inventory)
                .is_err()
        );

        // Same catalog and image content at a different physical root never
        // substitute for the originally observed source.
        let other = receipt_fixture();
        let (other_binaries, other_payload) = receipt_desktop(&other);
        let other_desktop = crate::DesktopRuntime {
            version: other.catalog.version(),
            binaries: &other_binaries,
            payload: &other_payload,
        };
        assert_eq!(
            fixture.catalog.original_bytes(),
            other.catalog.original_bytes()
        );
        assert_eq!(
            desktop.immutable_image_sha256().unwrap(),
            other_desktop.immutable_image_sha256().unwrap()
        );
        let receipt = layout
            .load_legacy_transition_receipt(&binding, &inventory)
            .unwrap()
            .unwrap();
        let other_tree = other.compare().unwrap();
        assert!(receipt.require_same_tree(&other_tree).is_err());
        assert!(
            layout
                .begin_legacy_transition_with_receipt(
                    &binding,
                    &inventory,
                    &other_desktop,
                    &other.catalog,
                    &other_tree,
                )
                .is_err()
        );
        assert!(
            layout
                .prepare_legacy_candidate(&binding, &inventory, &other_desktop)
                .is_err()
        );
        assert_eq!(fs::read(&journal).unwrap(), first);

        // A receipt copied into a different layout is not that layout's
        // transition. Its immutable checksum includes physical layout identity.
        let (_foreign_tmp, foreign) = receipt_layout();
        fs::copy(&journal, foreign.root().join("pending-install.json")).unwrap();
        assert!(
            foreign
                .load_legacy_transition_receipt(&binding, &inventory)
                .is_err()
        );
        assert_eq!(fs::read(&journal).unwrap(), first);

        // The existing preparation may stage the exact approved image and
        // preserves the receipt in the same journal without publishing.
        layout
            .prepare_legacy_candidate(&binding, &inventory, &desktop)
            .unwrap();
        let staged = layout
            .load_legacy_transition_receipt(&binding, &inventory)
            .unwrap()
            .unwrap();
        staged
            .require_same_tree(&fixture.compare().unwrap())
            .unwrap();
        let before: Value = serde_json::from_slice(&first).unwrap();
        let after: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(
            before["legacy_transition"]["catalog_receipt"],
            after["legacy_transition"]["catalog_receipt"],
        );
        assert!(!layout.root().join("current").exists());
    }

    #[test]
    fn legacy_catalog_receipt_refuses_corrupt_null_unknown_and_changed_records_without_rewriting() {
        let fixture = receipt_fixture();
        let observed = fixture.compare().unwrap();
        let (binaries, payload) = receipt_desktop(&fixture);
        let desktop = crate::DesktopRuntime {
            version: fixture.catalog.version(),
            binaries: &binaries,
            payload: &payload,
        };
        let (binding, inventory) = receipt_intent(&desktop);
        let (_tmp, layout) = receipt_layout();
        layout
            .begin_legacy_transition_with_receipt(
                &binding,
                &inventory,
                &desktop,
                &fixture.catalog,
                &observed,
            )
            .unwrap();
        let journal = layout.root().join("pending-install.json");
        let first = fs::read(&journal).unwrap();
        let original: Value = serde_json::from_slice(&first).unwrap();
        let mut edits = vec![];
        for field in ["tree_content_sha256", "tree_source_sha256"] {
            let mut changed = original.clone();
            changed["legacy_transition"]["catalog_receipt"]["data"][field] = "f".repeat(64).into();
            edits.push(changed);
        }
        for field in ["archive_asset", "catalog_asset"] {
            let mut changed = original.clone();
            changed["legacy_transition"]["catalog_receipt"]["data"][field]["sha256"] =
                "f".repeat(64).into();
            edits.push(changed);
        }
        let mut changed = original.clone();
        changed["legacy_transition"]["catalog_receipt"]["data"]["catalog_utf8"] = "{}".into();
        edits.push(changed);
        let mut changed = original.clone();
        changed["legacy_transition"]["catalog_receipt"]["data"]["build_commit"] =
            "f".repeat(40).into();
        edits.push(changed);
        let mut changed = original.clone();
        changed["legacy_transition"]["catalog_receipt"]["extra"] = true.into();
        edits.push(changed);
        let mut changed = original.clone();
        changed["legacy_transition"]["catalog_receipt"] = Value::Null;
        edits.push(changed);
        let mut changed = original.clone();
        changed["legacy_transition"]["binding"]["account_identity_sha256"] = "f".repeat(64).into();
        edits.push(changed);
        for value in edits {
            let changed = serde_json::to_vec(&value).unwrap();
            fs::write(&journal, &changed).unwrap();
            assert!(
                layout
                    .load_legacy_transition_receipt(&binding, &inventory)
                    .is_err()
            );
            assert!(
                layout
                    .begin_legacy_transition_with_receipt(
                        &binding,
                        &inventory,
                        &desktop,
                        &fixture.catalog,
                        &observed,
                    )
                    .is_err()
            );
            assert_eq!(fs::read(&journal).unwrap(), changed);
        }
        fs::write(&journal, &first).unwrap();
        assert!(
            layout
                .load_legacy_transition_receipt(&binding, &inventory)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn legacy_catalog_receipt_accepts_bounded_lossless_maximum_size_and_rejects_overlong_journal() {
        let mut fixture = receipt_fixture();
        let mut bytes = fixture.catalog.original_bytes().to_vec();
        bytes.resize(crate::release_catalog::MAX_CATALOG_BYTES, b'\n');
        replace_fixture_catalog_bytes(&mut fixture, &bytes);
        let observed = fixture.compare().unwrap();
        let (binaries, payload) = receipt_desktop(&fixture);
        let desktop = crate::DesktopRuntime {
            version: fixture.catalog.version(),
            binaries: &binaries,
            payload: &payload,
        };
        let (binding, inventory) = receipt_intent(&desktop);
        let (_tmp, layout) = receipt_layout();
        layout
            .begin_legacy_transition_with_receipt(
                &binding,
                &inventory,
                &desktop,
                &fixture.catalog,
                &observed,
            )
            .unwrap();
        let receipt = layout
            .load_legacy_transition_receipt(&binding, &inventory)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.catalog().original_bytes(), bytes);
        let path = layout.root().join("pending-install.json");
        let overlong = vec![b' '; crate::host_inspection::MAX_PENDING_JOURNAL_BYTES + 1];
        fs::write(&path, &overlong).unwrap();
        assert!(
            layout
                .load_legacy_transition_receipt(&binding, &inventory)
                .is_err()
        );
        assert!(
            layout
                .begin_legacy_transition_with_receipt(
                    &binding,
                    &inventory,
                    &desktop,
                    &fixture.catalog,
                    &observed,
                )
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), overlong);
    }

    #[test]
    fn complete_real_tree_produces_stable_exact_catalog_content_and_source_observation() {
        for target in [mac(), linux()] {
            let fixture = Fixture::new(target);
            let observed = fixture.compare().unwrap();
            assert_eq!(observed.root(), fixture.root);
            assert_eq!(
                observed.catalog_sha256(),
                fixture.catalog.catalog_asset().sha256
            );
            assert_eq!(observed.content_sha256().len(), 64);
            assert_eq!(observed.source_sha256().len(), 64);
            assert_ne!(observed.content_sha256(), observed.source_sha256());
            assert_ne!(observed.content_sha256(), observed.catalog_sha256());
            assert_eq!(
                observed.main_executable_identity(),
                &ObservedIdentity::from(&fs::symlink_metadata(fixture.main()).unwrap())
            );
            assert_eq!(fixture.compare().unwrap(), observed);
        }
    }

    #[test]
    fn exact_tree_refuses_missing_extra_changed_special_mode_symlink_and_hardlink() {
        for target in [mac(), linux()] {
            let fixture = Fixture::new(target);
            let main = fixture.main();
            let expected = fs::read(&main).unwrap();
            fs::write(&main, vec![b'x'; expected.len()]).unwrap();
            fixture.refused();
            fs::write(&main, &expected).unwrap();

            set_mode(&main, 0o755 | 0o020);
            fixture.refused();
            set_mode(&main, 0o644);
            fixture.refused();
            set_mode(&main, 0o1755);
            fixture.refused();
            set_mode(&main, 0o755);

            // Hard link in the same isolated fixture, even outside the
            // app-private subtree for Linux, is never an ordinary file.
            let alias = fixture.root.join("alias");
            fs::hard_link(&main, &alias).unwrap();
            fixture.refused();
            fs::remove_file(alias).unwrap();

            fs::remove_file(&main).unwrap();
            fixture.refused();
            let alternate = fixture._temp.path().join("alternate");
            fs::write(&alternate, &expected).unwrap();
            set_mode(&alternate, 0o755);
            symlink(&alternate, &main).unwrap();
            fixture.refused();
            fs::remove_file(&main).unwrap();
            fs::write(&main, &expected).unwrap();
            set_mode(&main, 0o755);

            let extra = fixture.private().join("unknown");
            fs::create_dir(&extra).unwrap();
            fixture.refused();
            fs::remove_dir(&extra).unwrap();
            symlink(&alternate, &extra).unwrap();
            fixture.refused();
            fs::remove_file(&extra).unwrap();
            set_mode(&fixture.private(), 0o750);
            fixture.refused();
            set_mode(&fixture.private(), 0o755);
            assert!(fixture.compare().is_ok());
        }
    }

    #[test]
    fn linux_shared_anchors_never_scan_unrelated_or_assume_archive_directory_modes() {
        let fixture = Fixture::new(linux());
        let original = fixture.compare().unwrap();
        let shared = fixture.root.join("usr/share");
        let unrelated = shared.join("other-package");
        fs::create_dir(&unrelated).unwrap();
        symlink(
            "/no-such-fixture-target",
            unrelated.join("unrelated-symlink"),
        )
        .unwrap();
        fs::write(fixture.root.join("usr/bin/non-svode"), b"unrelated").unwrap();
        assert_eq!(fixture.compare().unwrap(), original);
        set_mode(&shared, 0o750);
        let changed = fixture.compare().unwrap();
        assert_eq!(changed.content_sha256(), original.content_sha256());
        assert_ne!(changed.source_sha256(), original.source_sha256());
        set_mode(&shared, 0o775);
        fixture.refused();
    }

    #[test]
    fn exact_content_replacement_and_root_replacement_during_readback_refuse() {
        let fixture = Fixture::new(linux());
        let main = fixture.main();
        let prior = fixture.compare().unwrap();
        let same = fs::read(&main).unwrap();
        let result = compare_with_readback(
            &fixture.catalog,
            &fixture.root,
            CandidateTreeOwnership::CurrentAccount,
            || {
                let new = main.with_file_name("replacement");
                fs::write(&new, &same).unwrap();
                set_mode(&new, 0o755);
                fs::rename(new, &main).unwrap();
                Ok(())
            },
        );
        assert!(result.is_err());
        let replaced = fixture.compare().unwrap();
        assert_eq!(replaced.content_sha256(), prior.content_sha256());
        assert_ne!(replaced.source_sha256(), prior.source_sha256());
        assert_ne!(
            replaced.main_executable_identity(),
            prior.main_executable_identity()
        );

        let fixture = Fixture::new(mac());
        let result = compare_with_readback(
            &fixture.catalog,
            &fixture.root,
            CandidateTreeOwnership::CurrentAccount,
            || {
                fs::rename(&fixture.root, fixture.root.with_file_name("parked.app")).unwrap();
                fs::create_dir(&fixture.root).unwrap();
                Ok(())
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn canonical_ordinary_root_and_exact_owner_policy_are_required() {
        let fixture = Fixture::new(mac());
        let link = fixture._temp.path().join("linked.app");
        symlink(&fixture.root, &link).unwrap();
        assert!(
            compare_candidate_tree(
                &fixture.catalog,
                &link,
                CandidateTreeOwnership::CurrentAccount
            )
            .is_err()
        );

        // System owner is not a fallback for the unprivileged fixture's
        // current-account ownership; no chown or privilege needed.
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                compare_candidate_tree(
                    &fixture.catalog,
                    &fixture.root,
                    CandidateTreeOwnership::System
                )
                .is_err()
            );
        }
        set_mode(&fixture.root, 0o775);
        fixture.refused();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_macos_discretionary_acl_refuses_unchanged_file_bytes() {
        let fixture = Fixture::new(mac());
        let main = fixture.main();
        let before = fs::read(&main).unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone deny write"])
            .arg(&main)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::metadata(&main).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(fs::read(&main).unwrap(), before);
        fixture.refused();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_linux_discretionary_acl_refuses_unchanged_file_bytes() {
        let fixture = Fixture::new(linux());
        let main = fixture.main();
        let before = fs::read(&main).unwrap();
        // Native POSIX ACL xattr format from linux/posix_acl_xattr.h.
        // Add one read-only named user without changing the existing mode.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 7u16, u32::MAX),
            (2, 4, 65534),
            (4, 5, u32::MAX),
            (16, 5, u32::MAX),
            (32, 5, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let file = File::open(&main).unwrap();
        // SAFETY: live descriptor, fixed valid xattr name and bounded bytes.
        let result = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                c"system.posix_acl_access".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(fs::metadata(&main).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(fs::read(&main).unwrap(), before);
        fixture.refused();
    }

    /// Explicit, isolated native artifact evidence. The supplied fixture
    /// catalog is a test pin only, not official publisher provenance.
    #[test]
    #[ignore = "requires isolated native package tree and matching recorded v1 test catalog"]
    fn native_catalogued_archive_fixture() {
        let root = PathBuf::from(
            std::env::var_os("SVODE_TEST_CANDIDATE_ROOT").expect("isolated artifact root"),
        );
        assert!(root.is_absolute() && root != Path::new("/"));
        let catalog_path = PathBuf::from(
            std::env::var_os("SVODE_TEST_CANDIDATE_CATALOG").expect("fixture catalog"),
        );
        let bytes = fs::read(catalog_path).unwrap();
        let raw: Value = serde_json::from_slice(&bytes).unwrap();
        let target = DesktopReleaseTarget::native().unwrap();
        let version = raw["version"].as_str().unwrap();
        let artifact: ReleaseAssetIdentity =
            serde_json::from_value(raw["artifact"].clone()).unwrap();
        let asset = ReleaseAssetIdentity {
            name: target.catalog_name(version),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        };
        let catalog =
            verify_desktop_release_catalog(&bytes, version, target, &asset, &artifact).unwrap();
        let ownership = if fs::symlink_metadata(&root).unwrap().uid() == 0 {
            CandidateTreeOwnership::System
        } else {
            CandidateTreeOwnership::CurrentAccount
        };
        let observed = compare_candidate_tree(&catalog, &root, ownership).unwrap();
        assert_eq!(observed.catalog_sha256(), asset.sha256);
        assert_eq!(observed.main_executable_identity().links, 1);
        assert_eq!(observed.source_sha256().len(), 64);
    }
}

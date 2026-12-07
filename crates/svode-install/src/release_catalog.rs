//! Exact final Desktop package catalogue, independently pinned by official
//! release asset metadata. No HTTP, filesystem access or admission authority
//! lives here. The later installed-source verifier must still compare the full
//! native package against the validated entries.

use crate::InstallError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{cmp::Ordering, collections::HashMap};
use unicode_normalization::is_nfc;

/// Bounds apply before JSON parsing or download allocation. Native v1 package
/// catalogues are small lists, not archives or an unbounded file inventory.
pub const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const MAX_PATH_BYTES: usize = 4096;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
pub(crate) const LINUX_PRIVATE: &str = "usr/lib/Svode";

const BINARIES: [&str; 7] = [
    "svode-desktop",
    "svode",
    "svode-mcp",
    "svode-launcher",
    "svode-lfs",
    "svode-server",
    "svode-speech",
];
const PAYLOAD_FILES: [&str; 9] = [
    ".claude-plugin/plugin.json",
    ".mcp.json",
    "bin/svode",
    "bin/svode-mcp",
    "mcp.json",
    "plugin.json",
    "skills/svode/SKILL.md",
    "skills/svode/references/model.md",
    "skills/svode/references/workflows.md",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopReleaseTarget {
    #[serde(rename = "macos-universal")]
    MacosUniversal,
    #[serde(rename = "linux-amd64")]
    LinuxAmd64,
}

impl DesktopReleaseTarget {
    /// No fallback target for unsupported native packaging.
    pub const fn native() -> Option<Self> {
        if cfg!(all(
            target_os = "macos",
            any(target_arch = "aarch64", target_arch = "x86_64")
        )) {
            Some(Self::MacosUniversal)
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Self::LinuxAmd64)
        } else {
            None
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacosUniversal => "macos-universal",
            Self::LinuxAmd64 => "linux-amd64",
        }
    }

    pub fn archive_name(self, version: &str) -> String {
        match self {
            Self::MacosUniversal => format!("Svode_{version}_universal.dmg"),
            Self::LinuxAmd64 => format!("Svode_{version}_amd64.deb"),
        }
    }

    pub fn catalog_name(self, version: &str) -> String {
        format!(
            "svode-{version}-{}-installed-catalog-v1.json",
            self.as_str()
        )
    }

    /// Exact binary location in the supported native package, not an
    /// arbitrary executable catalog entry or a stable launcher alias.
    pub fn is_installed_binary(self, relative: &std::path::Path) -> bool {
        relative.parent() == Some(std::path::Path::new(self.binary_directory()))
            && relative
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| BINARIES.contains(&name))
    }

    pub fn binary_directory(self) -> &'static str {
        match self {
            Self::MacosUniversal => "Contents/MacOS",
            Self::LinuxAmd64 => "usr/bin",
        }
    }

    pub fn payload_directory(self) -> &'static str {
        match self {
            Self::MacosUniversal => "Contents/Resources/plugins/svode",
            Self::LinuxAmd64 => "usr/lib/Svode/plugins/svode",
        }
    }

    /// Exact native executable names shared by package comparison and
    /// the installation owner's negative known-live observation.
    pub fn installed_binary_names(self) -> &'static [&'static str] {
        &BINARIES
    }

    fn required_files(self) -> impl Iterator<Item = (String, bool)> {
        let bin = self.binary_directory();
        let payload = self.payload_directory();
        let platform = match self {
            Self::MacosUniversal => [
                "Contents/Info.plist",
                "Contents/Resources/icon.icns",
                "Contents/_CodeSignature/CodeResources",
            ],
            Self::LinuxAmd64 => [
                "usr/share/applications/Svode.desktop",
                "usr/lib/Svode/speech/libggml.so.0",
                "usr/lib/Svode/speech/libtranscribe.so.0.3",
            ],
        };
        BINARIES
            .into_iter()
            .map(move |name| (format!("{bin}/{name}"), true))
            .chain(
                PAYLOAD_FILES
                    .into_iter()
                    .map(move |name| (format!("{payload}/{name}"), false)),
            )
            .chain(platform.into_iter().map(|name| (name.to_owned(), false)))
    }
}

/// Independently observed release-asset identity; the parser validates all
/// fields and compares rather than treating this input as an installed proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAssetIdentity {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl ReleaseAssetIdentity {
    pub fn matches_name(&self, expected: &str) -> bool {
        self.name == expected
            && (1..=MAX_SAFE_INTEGER).contains(&self.size)
            && is_lower_hex(&self.sha256, 64)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogEntryKind {
    Directory,
    File { size: u64, sha256: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub path: String,
    pub mode: u16,
    pub kind: CatalogEntryKind,
}

/// Opaque, in-process result of checking the complete schema against the two
/// independently supplied asset identities. This is neither an installed
/// package comparison nor even a claim about which process image was loaded.
/// It has no wire decoder; the production source of asset identities belongs
/// to the fixed official HTTPS acquisition seam in the common host.
pub struct VerifiedDesktopReleaseCatalog {
    version: String,
    target: DesktopReleaseTarget,
    build_commit: String,
    catalog: ReleaseAssetIdentity,
    archive: ReleaseAssetIdentity,
    entries: Vec<CatalogEntry>,
    original_bytes: Vec<u8>,
}

impl std::fmt::Debug for VerifiedDesktopReleaseCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never include raw untrusted catalogue entry paths in diagnostics.
        f.debug_struct("VerifiedDesktopReleaseCatalog")
            .field("target", &self.target)
            .field("entry_count", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl VerifiedDesktopReleaseCatalog {
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn target(&self) -> DesktopReleaseTarget {
        self.target
    }
    pub fn build_commit(&self) -> &str {
        &self.build_commit
    }
    pub fn catalog_asset(&self) -> &ReleaseAssetIdentity {
        &self.catalog
    }
    pub fn archive_asset(&self) -> &ReleaseAssetIdentity {
        &self.archive
    }
    pub fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }

    /// The exact bounded asset bytes whose digest was verified, not a
    /// re-encoding of parsed JSON. A later durable receipt owner needs this
    /// immutable representation to reproduce the official asset identity.
    pub fn original_bytes(&self) -> &[u8] {
        &self.original_bytes
    }

    // The catalog describes the deterministic content of the full tree.
    // Only an actual comparison can supply the distinct physical-source digest.
    pub(crate) fn content_fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        fingerprint_field(&mut digest, b"svode-candidate-tree-content-v1");
        fingerprint_field(&mut digest, self.target.as_str().as_bytes());
        for entry in &self.entries {
            fingerprint_field(&mut digest, entry.path.as_bytes());
            match &entry.kind {
                CatalogEntryKind::Directory => {
                    digest.update([1]);
                    // Shared directory modes are independent observed
                    // anchors, not claimed modes of Linux archive entries.
                    if self.target == DesktopReleaseTarget::MacosUniversal
                        || entry.path == LINUX_PRIVATE
                        || entry
                            .path
                            .strip_prefix(LINUX_PRIVATE)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                    {
                        digest.update(entry.mode.to_le_bytes());
                    }
                }
                CatalogEntryKind::File { size, sha256 } => {
                    digest.update([2]);
                    digest.update(entry.mode.to_le_bytes());
                    digest.update(size.to_le_bytes());
                    fingerprint_field(&mut digest, sha256.as_bytes());
                }
            }
        }
        format!("{:x}", digest.finalize())
    }
}

pub(crate) fn fingerprint_field(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawCatalog {
    schema: u32,
    version: String,
    target: DesktopReleaseTarget,
    build_commit: String,
    artifact: ReleaseAssetIdentity,
    entries: Vec<RawEntry>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RawEntry {
    Dir {
        path: String,
        mode: String,
    },
    File {
        path: String,
        mode: String,
        size: u64,
        sha256: String,
    },
}

fn unverified() -> InstallError {
    InstallError::new(
        "INSTALL_RELEASE_CATALOG_UNVERIFIED",
        "The exact Desktop release catalog could not be verified.",
    )
}

fn is_lower_hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && is_nfc(part)
                && !part
                    .chars()
                    .any(|c| matches!(c, '\\' | ':' | '\u{0}'..='\u{1f}' | '\u{7f}' | '\u{fffd}'))
        })
}

fn parse_mode(value: &str) -> Option<u16> {
    // Same width and ordinary permission bits as the JS artifact generator.
    if value.len() != 4
        || !value.starts_with('0')
        || !value.bytes().all(|b| (b'0'..=b'7').contains(&b))
    {
        return None;
    }
    u16::from_str_radix(value, 8).ok()
}

impl RawEntry {
    fn verify(self) -> Result<CatalogEntry, InstallError> {
        let (path, mode, kind) = match self {
            Self::Dir { path, mode } => (path, mode, CatalogEntryKind::Directory),
            Self::File {
                path,
                mode,
                size,
                sha256,
            } => {
                if size > MAX_SAFE_INTEGER || !is_lower_hex(&sha256, 64) {
                    return Err(unverified());
                }
                (path, mode, CatalogEntryKind::File { size, sha256 })
            }
        };
        if !safe_relative_path(&path) {
            return Err(unverified());
        }
        Ok(CatalogEntry {
            path,
            mode: parse_mode(&mode).ok_or_else(unverified)?,
            kind,
        })
    }
}

/// Verify v1 catalogue bytes from the independently identified official asset
/// against the corresponding independent archive identity. The value must
/// describe the exact expected version/target and complete mandatory paths.
/// All additional safe artifact entries are retained for exact comparison by
/// the later native installed-source verifier; they are never silently dropped.
pub fn verify_desktop_release_catalog(
    bytes: &[u8],
    expected_version: &str,
    target: DesktopReleaseTarget,
    catalog_asset: &ReleaseAssetIdentity,
    archive_asset: &ReleaseAssetIdentity,
) -> Result<VerifiedDesktopReleaseCatalog, InstallError> {
    let version = semver::Version::parse(expected_version).map_err(|_| unverified())?;
    if !version.build.is_empty()
        || version.to_string() != expected_version
        || !catalog_asset.matches_name(&target.catalog_name(expected_version))
        || !archive_asset.matches_name(&target.archive_name(expected_version))
        || bytes.len() > MAX_CATALOG_BYTES
        || catalog_asset.size != bytes.len() as u64
        || catalog_asset.sha256 != format!("{:x}", Sha256::digest(bytes))
    {
        return Err(unverified());
    }
    let raw: RawCatalog = serde_json::from_slice(bytes).map_err(|_| unverified())?;
    if raw.schema != 1
        || raw.version != expected_version
        || raw.target != target
        || !is_lower_hex(&raw.build_commit, 40)
        || &raw.artifact != archive_asset
        || raw.entries.len() > MAX_ENTRIES
    {
        return Err(unverified());
    }
    let entries: Vec<CatalogEntry> = raw
        .entries
        .into_iter()
        .map(RawEntry::verify)
        .collect::<Result<_, _>>()?;
    let mut by_path: HashMap<&str, &CatalogEntry> = HashMap::new();
    let mut previous: Option<&str> = None;
    for entry in &entries {
        let path = entry.path.as_str();
        // JS string sort uses UTF-16 code units, not Rust's UTF-8 ordering.
        if previous
            .is_some_and(|prev| prev.encode_utf16().cmp(path.encode_utf16()) != Ordering::Less)
        {
            return Err(unverified());
        }
        if let Some((parent, _)) = path.rsplit_once('/')
            && !by_path
                .get(parent)
                .is_some_and(|e| matches!(e.kind, CatalogEntryKind::Directory))
        {
            return Err(unverified());
        }
        by_path.insert(path, entry);
        previous = Some(path);
    }
    for (required, executable) in target.required_files() {
        let Some(entry) = by_path.get(required.as_str()) else {
            return Err(unverified());
        };
        if !matches!(entry.kind, CatalogEntryKind::File { size, .. } if size > 0)
            || (executable && entry.mode & 0o111 == 0)
        {
            return Err(unverified());
        }
    }
    Ok(VerifiedDesktopReleaseCatalog {
        version: raw.version,
        target,
        build_commit: raw.build_commit,
        catalog: catalog_asset.clone(),
        archive: archive_asset.clone(),
        entries,
        original_bytes: bytes.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn exact_native_installed_binary_paths_only() {
        use std::path::Path;
        for (target, dir) in [
            (DesktopReleaseTarget::MacosUniversal, "Contents/MacOS"),
            (DesktopReleaseTarget::LinuxAmd64, "usr/bin"),
        ] {
            for binary in BINARIES {
                assert!(target.is_installed_binary(&Path::new(dir).join(binary)));
            }
            for wrong in [
                "svode",
                "bin/svode",
                "foo/usr/bin/svode",
                ".svode/active/bin/svode",
                "Contents/Resources/plugins/svode/bin/svode",
            ] {
                assert!(!target.is_installed_binary(Path::new(wrong)));
            }
            assert!(!target.is_installed_binary(&Path::new(dir).join("svode-remote-agent")));
        }
    }

    const VERSION: &str = "0.0.12";
    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const COMMIT: &str = "1234567890abcdef1234567890abcdef12345678";

    fn archive(target: DesktopReleaseTarget) -> ReleaseAssetIdentity {
        ReleaseAssetIdentity {
            name: target.archive_name(VERSION),
            size: 123_456_789,
            sha256: SHA.to_owned(),
        }
    }

    fn catalog(target: DesktopReleaseTarget, bytes: &[u8]) -> ReleaseAssetIdentity {
        ReleaseAssetIdentity {
            name: target.catalog_name(VERSION),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        }
    }

    // The v1 generator records all explicit parents and every file, including
    // platform extras. This is a synthetic catalogue, not a published release.
    fn fixture(target: DesktopReleaseTarget) -> Value {
        let mut entries: HashMap<String, Value> = HashMap::new();
        for (path, executable) in target.required_files().chain([
            ("extras/é".to_owned(), false),
            ("extras/😀".to_owned(), false),
            ("extras/\u{e000}".to_owned(), false),
        ]) {
            let mut child = path.as_str();
            while let Some((parent, _)) = child.rsplit_once('/') {
                entries.insert(
                    parent.to_owned(),
                    json!({"path": parent, "kind": "dir", "mode": "0755"}),
                );
                child = parent;
            }
            entries.insert(
                path.clone(),
                json!({"path": path, "kind": "file", "mode": if executable {"0755"} else {"0644"}, "size": 42, "sha256": SHA}),
            );
        }
        let mut entries: Vec<Value> = entries.into_values().collect();
        entries.sort_by(|a, b| {
            a["path"]
                .as_str()
                .unwrap()
                .encode_utf16()
                .cmp(b["path"].as_str().unwrap().encode_utf16())
        });
        let archive = archive(target);
        json!({
            "schema": 1,
            "version": VERSION,
            "target": target.as_str(),
            "buildCommit": COMMIT,
            "artifact": {"name": archive.name, "size": archive.size, "sha256": archive.sha256},
            "entries": entries,
        })
    }

    fn verify_fixture(
        target: DesktopReleaseTarget,
        value: &Value,
    ) -> Result<VerifiedDesktopReleaseCatalog, InstallError> {
        let bytes = serde_json::to_vec(value).unwrap();
        verify_desktop_release_catalog(
            &bytes,
            VERSION,
            target,
            &catalog(target, &bytes),
            &archive(target),
        )
    }

    fn entry_mut<'a>(value: &'a mut Value, path: &str) -> &'a mut Value {
        value["entries"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["path"] == path)
            .unwrap()
    }

    fn mac() -> DesktopReleaseTarget {
        DesktopReleaseTarget::MacosUniversal
    }

    #[test]
    fn exact_v1_catalog_retains_all_entries_for_both_native_targets() {
        for target in [mac(), DesktopReleaseTarget::LinuxAmd64] {
            let value = fixture(target);
            let receipt = verify_fixture(target, &value).unwrap();
            assert_eq!(receipt.version(), VERSION);
            assert_eq!(receipt.target(), target);
            assert_eq!(receipt.build_commit(), COMMIT);
            assert_eq!(receipt.archive_asset(), &archive(target));
            assert_eq!(
                receipt.catalog_asset(),
                &catalog(target, &serde_json::to_vec(&value).unwrap())
            );
            assert_eq!(
                receipt.entries().len(),
                value["entries"].as_array().unwrap().len()
            );
            let paths: Vec<_> = receipt.entries().iter().map(|e| e.path.as_str()).collect();
            // Supplementary scalar comes before U+E000 in JS UTF-16 order.
            assert!(
                paths.iter().position(|p| *p == "extras/😀").unwrap()
                    < paths.iter().position(|p| *p == "extras/\u{e000}").unwrap()
            );
            assert!(receipt.entries().iter().any(|e| e.path == "extras/é"
                && matches!(e.kind, CatalogEntryKind::File { size: 42, .. })
                && e.mode == 0o644));
        }
        assert_eq!(mac().archive_name(VERSION), "Svode_0.0.12_universal.dmg");
        assert_eq!(
            mac().catalog_name(VERSION),
            "svode-0.0.12-macos-universal-installed-catalog-v1.json"
        );
        assert_eq!(
            DesktopReleaseTarget::LinuxAmd64.archive_name(VERSION),
            "Svode_0.0.12_amd64.deb"
        );
        assert_eq!(
            DesktopReleaseTarget::LinuxAmd64.catalog_name(VERSION),
            "svode-0.0.12-linux-amd64-installed-catalog-v1.json"
        );
    }

    #[test]
    fn exact_original_asset_bytes_survive_validation_without_json_reencoding() {
        let value = fixture(mac());
        let mut bytes = serde_json::to_vec_pretty(&value).unwrap();
        bytes.extend_from_slice(b"\n\n");
        let asset = catalog(mac(), &bytes);
        let receipt =
            verify_desktop_release_catalog(&bytes, VERSION, mac(), &asset, &archive(mac()))
                .unwrap();
        assert_eq!(receipt.original_bytes(), bytes);
        assert_eq!(
            format!("{:x}", Sha256::digest(receipt.original_bytes())),
            asset.sha256
        );
        assert_ne!(
            receipt.original_bytes(),
            serde_json::to_vec(&value).unwrap()
        );
        bytes.fill(0);
        assert_ne!(receipt.original_bytes(), bytes);
    }

    #[test]
    fn exact_independent_asset_digest_size_name_and_version_required() {
        let value = fixture(mac());
        let bytes = serde_json::to_vec(&value).unwrap();
        let asset = catalog(mac(), &bytes);
        let expected_archive = archive(mac());
        let verify = |version: &str,
                      target,
                      asset: &ReleaseAssetIdentity,
                      archive: &ReleaseAssetIdentity| {
            verify_desktop_release_catalog(&bytes, version, target, asset, archive).is_ok()
        };
        assert!(verify(VERSION, mac(), &asset, &expected_archive));
        for bad in [
            ReleaseAssetIdentity {
                sha256: "f".repeat(64),
                ..asset.clone()
            },
            ReleaseAssetIdentity {
                sha256: asset.sha256.to_uppercase(),
                ..asset.clone()
            },
            ReleaseAssetIdentity {
                size: asset.size + 1,
                ..asset.clone()
            },
            ReleaseAssetIdentity {
                size: 0,
                ..asset.clone()
            },
            ReleaseAssetIdentity {
                name: "another.json".to_owned(),
                ..asset.clone()
            },
        ] {
            assert!(!verify(VERSION, mac(), &bad, &expected_archive));
        }
        for bad in [
            ReleaseAssetIdentity {
                sha256: "f".repeat(64),
                ..expected_archive.clone()
            },
            ReleaseAssetIdentity {
                size: expected_archive.size + 1,
                ..expected_archive.clone()
            },
            ReleaseAssetIdentity {
                size: MAX_SAFE_INTEGER + 1,
                ..expected_archive.clone()
            },
            ReleaseAssetIdentity {
                name: "another.dmg".to_owned(),
                ..expected_archive.clone()
            },
        ] {
            assert!(!verify(VERSION, mac(), &asset, &bad));
        }
        assert!(!verify("0.0.11", mac(), &asset, &expected_archive));
        assert!(!verify("0.0.12+local", mac(), &asset, &expected_archive));
        assert!(!verify(
            VERSION,
            DesktopReleaseTarget::LinuxAmd64,
            &asset,
            &expected_archive
        ));
        let oversized = vec![b' '; MAX_CATALOG_BYTES + 1];
        assert!(
            verify_desktop_release_catalog(
                &oversized,
                VERSION,
                mac(),
                &catalog(mac(), &oversized),
                &expected_archive
            )
            .is_err()
        );
    }

    #[test]
    fn strict_schema_and_archive_metadata_refuse_partial_or_unrecognized_values() {
        for (field, bad) in [
            ("schema", json!(2)),
            ("schema", json!(1.0)),
            ("version", json!("0.0.11")),
            ("target", json!("windows-x64")),
            ("target", json!("linux-amd64")),
            ("buildCommit", json!("default")),
            ("unknown", json!(true)),
        ] {
            let mut value = fixture(mac());
            value[field] = bad;
            assert!(verify_fixture(mac(), &value).is_err(), "{field}");
        }
        for field in [
            "schema",
            "version",
            "target",
            "buildCommit",
            "artifact",
            "entries",
        ] {
            let mut missing = fixture(mac());
            missing.as_object_mut().unwrap().remove(field);
            assert!(verify_fixture(mac(), &missing).is_err(), "{field}");
        }
        for (field, bad) in [
            ("name", json!("other.dmg")),
            ("size", json!(0)),
            ("sha256", json!("f".repeat(64))),
            ("unknown", json!(true)),
        ] {
            let mut value = fixture(mac());
            value["artifact"][field] = bad;
            assert!(verify_fixture(mac(), &value).is_err(), "{field}");
        }
        let duplicate = serde_json::to_string(&fixture(mac()))
            .unwrap()
            .replace("\"schema\":1", "\"schema\":1,\"schema\":1");
        assert!(
            verify_desktop_release_catalog(
                duplicate.as_bytes(),
                VERSION,
                mac(),
                &catalog(mac(), duplicate.as_bytes()),
                &archive(mac())
            )
            .is_err()
        );
        let mut malformed = serde_json::to_vec(&fixture(mac())).unwrap();
        malformed.truncate(malformed.len() - 1);
        assert!(
            verify_desktop_release_catalog(
                &malformed,
                VERSION,
                mac(),
                &catalog(mac(), &malformed),
                &archive(mac())
            )
            .is_err()
        );
    }

    #[test]
    fn explicit_parent_required_files_modes_and_unique_sorted_paths_are_checked() {
        for (path, _) in mac().required_files().chain([
            ("Contents".to_owned(), false),
            ("Contents/MacOS".to_owned(), false),
        ]) {
            let mut missing = fixture(mac());
            missing["entries"]
                .as_array_mut()
                .unwrap()
                .retain(|entry| entry["path"] != path);
            assert!(verify_fixture(mac(), &missing).is_err(), "{path}");
        }
        for (path, key, bad) in [
            ("Contents/MacOS", "kind", json!("file")),
            ("Contents/MacOS", "size", json!(1)),
            ("Contents/MacOS", "mode", json!("1755")),
            ("Contents/MacOS/svode-desktop", "mode", json!("0644")),
            ("Contents/MacOS/svode-desktop", "mode", json!("755")),
            ("Contents/MacOS/svode-desktop", "mode", json!("0788")),
            ("Contents/MacOS/svode-desktop", "mode", json!(493)),
            ("Contents/MacOS/svode-desktop", "size", json!(0)),
            ("Contents/MacOS/svode-desktop", "size", json!(1.0)),
            (
                "Contents/MacOS/svode-desktop",
                "size",
                json!(MAX_SAFE_INTEGER + 1),
            ),
            (
                "Contents/MacOS/svode-desktop",
                "sha256",
                json!("f".repeat(63)),
            ),
            (
                "Contents/MacOS/svode-desktop",
                "sha256",
                json!("F".repeat(64)),
            ),
            (
                "Contents/MacOS/svode-desktop",
                "sha256",
                json!("g".repeat(64)),
            ),
            ("Contents/MacOS/svode-desktop", "kind", json!("symlink")),
            ("Contents/MacOS/svode-desktop", "unknown", json!(true)),
        ] {
            let mut value = fixture(mac());
            entry_mut(&mut value, path)[key] = bad;
            assert!(verify_fixture(mac(), &value).is_err(), "{path} {key}");
        }
        let mut file_parent = fixture(mac());
        *entry_mut(&mut file_parent, "Contents/MacOS") =
            json!({"path":"Contents/MacOS","kind":"file","mode":"0755","size":1,"sha256":SHA});
        assert!(verify_fixture(mac(), &file_parent).is_err());

        let mut unsorted = fixture(mac());
        unsorted["entries"].as_array_mut().unwrap().swap(0, 1);
        assert!(verify_fixture(mac(), &unsorted).is_err());
        let mut duplicate = fixture(mac());
        let entries = duplicate["entries"].as_array_mut().unwrap();
        entries.insert(0, entries[0].clone());
        assert!(verify_fixture(mac(), &duplicate).is_err());
    }

    #[test]
    fn path_encoding_and_inventory_bounds_match_safe_generator_subset() {
        for path in [
            "",
            "/",
            "/absolute",
            "contents//main",
            "contents/./main",
            "contents/../main",
            "contents\\main",
            "contents/main:foo",
            "contents/main\u{0}",
            "contents/main\u{1f}",
            "contents/main\u{7f}",
            "contents/main\u{fffd}",
            "contents/main/e\u{301}",
            "contents/main/",
        ] {
            assert!(!safe_relative_path(path), "{path:?}");
            let mut value = fixture(mac());
            entry_mut(&mut value, "extras/é")["path"] = json!(path);
            assert!(verify_fixture(mac(), &value).is_err(), "{path:?}");
        }
        assert!(safe_relative_path("Contents/é/😀"));
        assert!(!safe_relative_path(&"a".repeat(MAX_PATH_BYTES + 1)));

        let mut excessive = fixture(mac());
        let entries = excessive["entries"].as_array_mut().unwrap();
        for n in 0..MAX_ENTRIES {
            entries.push(json!({"path":format!("extra{n:04}"),"kind":"dir","mode":"0755"}));
        }
        assert!(serde_json::to_vec(&excessive).unwrap().len() < MAX_CATALOG_BYTES);
        assert!(verify_fixture(mac(), &excessive).is_err());
    }
}

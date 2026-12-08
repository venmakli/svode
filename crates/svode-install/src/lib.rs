//! Installation of the Svode runtime for the current user.
//!
//! A user has one active installation: the desktop app bundle or the
//! standalone runtime, and the desktop app wins while it is installed. Agent
//! clients reach the active one through the stable location `~/.svode`,
//! whose address never changes between versions; switching a version
//! changes what it points to:
//!
//! ```text
//! ~/.svode/
//!   bin/svode, bin/svode-mcp      launchers (copies of svode-launcher)
//!   current -> runtimes/<id>      the active runtime, switched by rename(2)
//!   standalone -> runtimes/<id>   the installed standalone runtime, if any
//!   runtimes/<id>/
//!     runtime.json                kind and version
//!     bin/svode, bin/svode-mcp, bin/svode-lfs, bin/svode-launcher, bin/svode-server
//!     bin/svode-remote-agent -> svode-server (compatibility for existing clients and services)
//!     plugins/svode/              the plugin payload of that version
//! ```
//!
//! The ordinary (legacy) Desktop takeover links binaries into its app bundle.
//! Standalone and opt-in immutable Desktop generations hold their own copies.
//! The payload is always a copy; after a linked Desktop app is removed the
//! skill stays loaded and the launchers can tell the agent what happened. `~/.svode/config.json` is
//! never created: it would make the home directory a Svode project.

pub mod archive;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod candidate_tree;
#[cfg(unix)]
pub mod diagnostic;
mod error;
pub mod host_inspection;
#[cfg(unix)]
mod image;
#[cfg(unix)]
mod layout;
#[cfg(unix)]
mod legacy_catalog;
#[cfg(unix)]
mod legacy_permissions;
#[cfg(unix)]
mod legacy_retirement;
mod legacy_transition;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native_account;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use native_account::effective_home;
#[cfg(unix)]
mod ownership;
pub mod portable_inspection;
pub mod release_catalog;
#[cfg(unix)]
pub mod shell_path;
#[cfg(unix)]
mod update;
#[cfg(any(windows, test))]
pub mod windows_fixture;

pub use error::InstallError;
pub use host_inspection::{PendingUpdate, RuntimeKind, RuntimeRecord};
#[cfg(unix)]
pub use layout::{Layout, Runtime};
#[cfg(unix)]
pub use legacy_permissions::{
    LegacyAppConfigPermissionObservation, LegacyStablePermissionObservation, ObservedContent,
    ObservedEntry,
};
#[cfg(unix)]
pub use legacy_transition::ObservedIdentity;
pub use legacy_transition::{
    LegacyBootBoundary, LegacyBootGeneration, LegacyBootObservation, LegacyBootPlatform,
    LegacyReceiptAdvance, LegacyRetiredInventory, LegacyTransitionBinding,
    LegacyTransitionProgress, StoredLegacyTransitionCatalog,
};
#[cfg(unix)]
pub use ownership::{
    DesktopRuntime, Ownership, StandaloneInstall, StandaloneRemoval, Unavailable,
    install_delivered, install_delivered_with_consent, install_standalone,
    prepare_immutable_desktop_ownership, resolve_launch, take_desktop_ownership,
    uninstall_standalone,
};
#[cfg(unix)]
pub use update::{InstallStatus, RuntimeLease, ServingBundle};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use update::{
    LegacyCatalogOrigin, LegacyConfigTargetProvider, LegacyReceiptPreparation,
    LegacyReceiptProvider, LegacyReceiptScope, PreparedHistoricalInheritedOrigin,
    guard_effective_account_ingress,
};

/// The existing native descriptor permission check, also usable by an
/// installation-local runtime owner. The path is for error context only;
/// both filesystem and ACL evidence are obtained from the supplied file.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn require_plain_unix_descriptor_permissions(
    path: &std::path::Path,
    file: &std::fs::File,
) -> Result<(), InstallError> {
    legacy_permissions::require_plain_mode_filesystem(path, file)?;
    legacy_permissions::no_acl(path, file)
}

/// Launchers of the stable location, by the file name they run as.
pub const LAUNCHERS: [&str; 2] = ["svode", "svode-mcp"];
/// Binaries of every runtime, next to each other.
pub const RUNTIME_BINARIES: [&str; 5] = [
    "svode",
    "svode-mcp",
    "svode-lfs",
    LAUNCHER_BINARY,
    SERVER_BINARY,
];
/// The binary that the launchers are copies of.
pub const LAUNCHER_BINARY: &str = "svode-launcher";
/// The separately served runtime, executable through the active runtime.
pub const SERVER_BINARY: &str = "svode-server";
/// Previous name, retained only for installed paths and their consumers.
pub const LEGACY_SERVER_BINARY: &str = "svode-remote-agent";
/// Fixed POSIX shell selection used by read-only inspection and SSH commands.
pub const SELECT_SERVER_SH: &str = include_str!("select-server.sh");
/// Whether the runtime distributed with this installer has the stdio bridge.
#[cfg(unix)]
const BUNDLE_HAS_SSH_BRIDGE: bool = true;
/// Plugin payload inside a runtime and inside an unpacked archive.
pub const PAYLOAD: &str = "plugins/svode";
/// Version of this installation code, the product version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

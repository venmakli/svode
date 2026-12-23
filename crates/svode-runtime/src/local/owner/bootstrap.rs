//! Explicit first admission, on the actual native installed server source.
//! This operation neither launches a service nor publishes a writer. A
//! missing election file is never repaired by it.

use super::*;
use crate::installed_source::InstalledFirstOpen;
use crate::lifecycle::Guarantees;
use crate::project_runtime::{ProjectRuntime, StartupRecoveryState};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use svode_core::{project::registry, runtime::device};
use svode_install::OwnedAppConfigDirectory;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy)]
pub enum FirstOpenMode {
    Fresh,
    #[cfg(unix)]
    FreshStandalone,
    /// The maintainer has completed the separately documented, offline
    /// retirement/cessation or reboot and backup/readback checks. This
    /// is an explicit invocation, not an automatic startup alternative.
    ControlledLegacyAfterOfflineVerification,
}

impl FirstOpenMode {
    fn legacy(self) -> bool {
        matches!(self, Self::ControlledLegacyAfterOfflineVerification)
    }
}

impl LocalStartup {
    fn publish_server(&self) -> Result<()> {
        if !self.dir.matches_lock("start", &self._lock)? {
            return Err(ProjectStartupError::Unverified.into());
        }
        self.dir.publish_election()?;
        Ok(())
    }
}

impl LocalOwner {
    pub(crate) fn require_prepared_server(config: &Path) -> std::result::Result<(), LocalError> {
        let dir = StateDir::existing(config)?;
        dir.lock_file("d", false)?;
        Ok(())
    }

    pub(crate) fn verify_preparation(
        &self,
        host: &RuntimeHost,
        startup: &LocalStartup,
        keys: impl IntoIterator<Item = String>,
    ) -> std::result::Result<(), ProjectStartupError> {
        use std::collections::BTreeSet;
        let (dir, _, physical) = self.verified_namespace(host, host.config_dir())?;
        let transaction = lock_ownership_transaction(dir.lock_file("p", false)?)?;
        if startup.dir.physical_folder()? != physical
            || !dir.matches_lock("start", &startup._lock)?
            || !dir.matches_lock("p", &transaction)?
        {
            return Err(ProjectStartupError::Unverified);
        }
        let mut expected = BTreeSet::from([
            "start".to_owned(),
            "p".to_owned(),
            instance_file(self.identity().instance_id),
        ]);
        #[cfg(unix)]
        expected.extend(keys);
        #[cfg(windows)]
        for key in keys {
            expected.insert(format!("{key}.owner"));
            expected.insert(key);
        }
        let actual = fs::read_dir(dir.directory())?
            .map(|entry| {
                entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| io::Error::other("unknown owner evidence"))
            })
            .collect::<io::Result<BTreeSet<_>>>()?;
        if actual != expected {
            return Err(ProjectStartupError::Unverified);
        }
        Ok(())
    }
}

#[cfg(unix)]
impl LocalOwner {
    /// Run before RuntimeHost or the startup lock can create any files.
    /// Only an explicit start may bootstrap an absent native scope. The
    /// supervisor and restart handoffs must find the original scope.
    pub async fn prepare_server_start(config: &Path, fresh: Option<Guarantees>) -> Result<()> {
        match fs::symlink_metadata(config) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let guarantees = fresh.ok_or(ProjectStartupError::Unverified)?;
                if device::config_dir().as_deref() != Some(config) {
                    return Err(ProjectStartupError::Unverified.into());
                }
                prepare_installed_first_open(FirstOpenMode::FreshStandalone, guarantees).await?;
            }
            Err(error) => return Err(error.into()),
        }
        Self::verify_server_start(config)
    }
}

impl LocalOwner {
    /// Check the installed profile before RuntimeHost can create any files.
    /// The elected server verifies the project catalogue afterwards.
    pub fn verify_server_start(config: &Path) -> Result<()> {
        let directory = OwnedAppConfigDirectory::open(config)?;
        Self::require_prepared_server(config)?;
        let identity = HeldFile::read(&config.join("runtime-identity.json"))?;
        verify_existing_identity(config)?;
        identity.verify()?;
        directory.verify()?;
        Ok(())
    }
}

/// Prepare the candidate from the native package's own server, without
/// opening the legacy embedded runtime or mutating its data.
pub async fn prepare_controlled_installed_generation() -> Result<()> {
    svode_install::guard_effective_account_ingress()?;
    let home = svode_install::effective_home()?;
    let config = device::installed_config_dir(&home)
        .filter(|path| Some(path) == device::config_dir().as_ref())
        .ok_or(ProjectStartupError::Unverified)?;
    let directory = OwnedAppConfigDirectory::open(&config)?;
    let registry_before = HeldFile::read(&registry::file(&config))?;
    registry::read_existing(&config)?;
    require_absent(&config.join(".rt"))?;
    require_absent(&config.join("session-attachments"))?;

    let identity = config.join("runtime-identity.json");
    let identity_before = match fs::symlink_metadata(&identity) {
        Ok(_) => {
            let held = HeldFile::read(&identity)?;
            verify_existing_identity(&config)?;
            Some(held)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    crate::installed_source::prepare_controlled_generation(&config).await?;
    directory.verify()?;
    registry_before.verify()?;
    match identity_before {
        Some(held) => held.verify()?,
        None => require_absent(&identity)?,
    }
    require_absent(&config.join(".rt"))?;
    require_absent(&config.join("session-attachments"))?;

    Ok(())
}

/// The only native production entry for first opening. It derives the
/// actual native package, immutable generation and effective account itself.
pub async fn prepare_installed_first_open(
    mode: FirstOpenMode,
    guarantees: Guarantees,
) -> Result<()> {
    let installed = InstalledFirstOpen::acquire(mode).await?;
    let config = installed.config();
    let data = device::data_dir().ok_or(ProjectStartupError::Unverified)?;
    let data_scope = if data == config {
        None
    } else {
        match fs::symlink_metadata(&data) {
            Ok(_) if mode.legacy() => Some(OwnedAppConfigDirectory::open(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                verify_native_absence(&data)?;
                None
            }
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(ProjectStartupError::Unverified.into()),
        }
    };
    // Keep an ordinary installer from publishing Pending after mkdir
    // but before publishing the election file. The runtime lease pins only selection.
    // Declared before startup so the transaction also covers its release.
    let _publication = if mode.legacy() {
        None
    } else {
        #[cfg(target_os = "linux")]
        {
            // Only a positively absent config and data scope permits the
            // Linux fresh-process policy, before even parent creation.
            verify_native_absence(config)?;
            installed.require_no_known_live_source()?;
        }
        let publication = installed.begin_fresh_publication()?;
        if device::data_dir().as_ref() != Some(&data) {
            return Err(ProjectStartupError::Unverified.into());
        }
        if data != config {
            verify_native_absence(&data)?;
        }
        Some(publication)
    };
    let directory = if mode.legacy() {
        OwnedAppConfigDirectory::open(config)?
    } else {
        // Native parent directories may have been absent on a clean
        // installation. Verify absence again under the transaction before
        // creating even that known parent. Never adopt an existing leaf.
        ensure_native_parent(config)?;
        OwnedAppConfigDirectory::create_new(config)?
    };
    let registry_before = if mode.legacy() {
        Some(HeldFile::read(&registry::file(config))?)
    } else {
        None
    };
    let identity_path = config.join("runtime-identity.json");
    let identity_before = if mode.legacy() {
        match fs::symlink_metadata(&identity_path) {
            Ok(_) => Some(HeldFile::read(&identity_path)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    let scope_recheck = || -> Result<()> {
        installed.recheck()?;
        directory.verify()?;
        // This v0.0.11 predecessor cannot contain the later R2 attachment
        // store. Do not let RuntimeHost's ordinary attachment recovery
        // mutate prior/partial unknown state during first admission.
        require_absent(&config.join("session-attachments"))?;
        if data != config {
            if device::data_dir().as_ref() != Some(&data) {
                return Err(ProjectStartupError::Unverified.into());
            }
            if let Some(scope) = &data_scope {
                if scope.verify()? & 0o7022 != 0 {
                    return Err(ProjectStartupError::Unverified.into());
                }
            } else {
                verify_native_absence(&data)?;
            }
        }
        if let Some(registry) = &registry_before {
            registry.verify()?;
        }
        if let Some(identity) = &identity_before {
            identity.verify()?;
        }
        Ok(())
    };
    scope_recheck()?;
    // v0.0.11's documented namespace had no protected runtime ownership.
    // Anything here is prior/partial/unknown evidence, not a fresh case.
    require_absent(&config.join(".rt"))?;
    require_absent(&config.join("session-attachments"))?;

    if mode.legacy() {
        registry::read_existing(config)?;
        if identity_before.is_some() {
            verify_existing_identity(config)?;
        }
        // Verify lock path before the existing identity owner takes it.
        verify_optional_lock(&config.join("runtime-identity.lock"))?;
        installed.require_no_known_live_source()?;
        directory.normalize_controlled_legacy()?;
    } else if fs::read_dir(config)?.next().is_some() {
        return Err(ProjectStartupError::Unverified.into());
    }
    scope_recheck()?;

    let startup = lock_startup(config).await?;
    let namespace_recheck = || -> std::result::Result<(), ProjectStartupError> {
        scope_recheck().map_err(|_| ProjectStartupError::Unverified)?;
        if directory
            .verify()
            .map_err(|_| ProjectStartupError::Unverified)?
            & 0o7022
            != 0
        {
            return Err(ProjectStartupError::Unverified);
        }
        // Offline migration must also exclude a legacy writer across each
        // imported source. Clean startup only samples at the boundaries.
        if mode.legacy() {
            installed
                .require_no_known_live_source()
                .map_err(|error| ProjectStartupError::Io(io::Error::other(error.to_string())))?;
        }
        Ok(())
    };
    let (host, projects, lifecycle) =
        prepare_first_owned_namespace(config, &startup, mode, guarantees, &namespace_recheck)
            .await?;
    installed.recheck_native_package().await?;
    namespace_recheck()?;
    let report = projects.refresh_project_catalogue().await?;
    if report.state != StartupRecoveryState::Clean {
        return Err(ProjectStartupError::Unverified.into());
    }
    namespace_recheck()?;
    if !mode.legacy() {
        installed.require_no_known_live_source()?;
    }
    // Publish the ordinary election lock last. Nothing else can create it
    // while the first opening holds the private startup namespace.
    startup.publish_server()?;
    drop((projects, lifecycle, host));
    Ok(())
}

async fn prepare_first_owned_namespace(
    config: &Path,
    startup: &LocalStartup,
    mode: FirstOpenMode,
    guarantees: Guarantees,
    recheck: &(dyn Fn() -> std::result::Result<(), ProjectStartupError> + Sync),
) -> Result<(
    Arc<RuntimeHost>,
    ProjectRuntime,
    crate::lifecycle::Lifecycle,
)> {
    recheck()?;
    require_absent(&config.join("session-attachments"))?;

    // The actual startup lock has created the first ownership directory.
    // Refuse unknown prior instance/claim/marker evidence even if free.
    let state = fs::read_dir(startup.directory())?.collect::<io::Result<Vec<_>>>()?;
    if state.len() != 1 || state[0].file_name() != "start" {
        return Err(ProjectStartupError::Unverified.into());
    }
    if !mode.legacy() {
        let entries = fs::read_dir(config)?.collect::<io::Result<Vec<_>>>()?;
        if entries.len() != 1 || entries[0].file_name() != ".rt" {
            return Err(ProjectStartupError::Unverified.into());
        }
    }
    let host = Arc::new(RuntimeHost::open_preserving_binding(config)?);
    verify_existing_identity(config)?;
    let opened_identity = HeldFile::read(&config.join("runtime-identity.json"))?;
    recheck()?;
    if !mode.legacy() {
        registry::initialize_new_registry(config)?;
        if registry::read_existing(config)? != registry::ProjectRegistry::default() {
            return Err(ProjectStartupError::Unverified.into());
        }
    }
    let opened_registry = HeldFile::read(&registry::file(config))?;
    let bound_recheck = || {
        recheck()?;
        opened_identity
            .verify()
            .map_err(|_| ProjectStartupError::Unverified)?;
        opened_registry
            .verify()
            .map_err(|_| ProjectStartupError::Unverified)?;
        Ok(())
    };
    bound_recheck()?;
    let owner = LocalOwner::new(
        &host,
        startup.dir.clone(),
        Placement::Standalone,
        Some(("start", startup._lock.clone())),
        None,
    )?;
    let (projects, lifecycle) =
        ProjectRuntime::prepared_startup_recovery(host.clone(), owner.clone(), guarantees)?;
    if mode.legacy() {
        projects
            .prepare_controlled_legacy_sources(&lifecycle, startup, &bound_recheck)
            .await?;
    } else {
        if registry::read_existing(config)? != registry::ProjectRegistry::default() {
            return Err(ProjectStartupError::Unverified.into());
        }
        bound_recheck()?;
        owner.verify_preparation(&host, startup, [])?;
    }
    bound_recheck()?;
    Ok((host, projects, lifecycle))
}

fn require_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(format!("Unexpected existing runtime state at {}", path.display()).into()),
    }
}

fn verify_native_absence(scope: &Path) -> Result<()> {
    let parent = scope.parent().ok_or(ProjectStartupError::Unverified)?;
    // A genuinely absent final product leaf, not an empty surviving one.
    require_absent(scope)?;
    #[cfg(unix)]
    let valid_components = scope.is_absolute()
        && scope.components().all(|part| {
            matches!(
                part,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        });
    #[cfg(windows)]
    let valid_components = scope.is_absolute()
        && scope.components().all(|part| {
            matches!(
                part,
                std::path::Component::Prefix(_)
                    | std::path::Component::RootDir
                    | std::path::Component::Normal(_)
            )
        });
    if !valid_components {
        return Err(ProjectStartupError::Unverified.into());
    }
    let ancestor = parent
        .ancestors()
        .find(|p| fs::symlink_metadata(p).is_ok())
        .ok_or(ProjectStartupError::Unverified)?;
    #[cfg(unix)]
    {
        let metadata = fs::symlink_metadata(ancestor)?;
        // SAFETY: actual effective account.
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o7022 != 0
            || ancestor.canonicalize()? != ancestor
        {
            return Err(ProjectStartupError::Unverified.into());
        }
        let held = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(ancestor)?;
        let physical = held.metadata()?;
        if physical.dev() != metadata.dev() || physical.ino() != metadata.ino() {
            return Err(ProjectStartupError::Unverified.into());
        }
        #[cfg(target_os = "macos")]
        OwnedAppConfigDirectory::verify_macos_config_ancestor(scope, ancestor, &held)?;
        #[cfg(not(target_os = "macos"))]
        svode_install::require_plain_unix_descriptor_permissions(ancestor, &held)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
        };
        let canonical = ancestor.canonicalize()?;
        if canonical != ancestor
            && svode_core::system_path::user_facing_path(&canonical)
                != svode_core::system_path::user_facing_path(ancestor)
        {
            return Err(ProjectStartupError::Unverified.into());
        }
        let owner = crate::local::platform::profile::current_owner_sid()?;
        let held = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(ancestor)?;
        crate::local::platform::profile::verify_directory(&held, ancestor, &owner, false)?;
    }
    require_absent(scope)
}

fn ensure_native_parent(config: &Path) -> Result<()> {
    verify_native_absence(config)?;
    let parent = config.parent().ok_or(ProjectStartupError::Unverified)?;
    device::create_config_dir(parent)?;
    let canonical = parent.canonicalize()?;
    #[cfg(unix)]
    if canonical != parent {
        return Err(ProjectStartupError::Unverified.into());
    }
    #[cfg(windows)]
    if canonical != parent
        && svode_core::system_path::user_facing_path(&canonical)
            != svode_core::system_path::user_facing_path(parent)
    {
        return Err(ProjectStartupError::Unverified.into());
    }
    Ok(())
}

fn verify_existing_identity(config: &Path) -> Result<()> {
    let (machine, caller) = svode_core::runtime::identity::RuntimeIdentity::read_local(config)?;
    if machine.id.is_nil() || caller.participant_id.is_nil() || caller.device_id.is_nil() {
        return Err(ProjectStartupError::Unverified.into());
    }
    Ok(())
}

fn verify_optional_lock(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => {
            HeldFile::read(path)?;
            Ok(())
        }
    }
}

/// Hold and compare the original existing native file (including bytes),
/// not a reconstructed registry or copied machine identity.
pub(super) struct HeldFile {
    path: PathBuf,
    file: File,
    bytes: Vec<u8>,
}

impl HeldFile {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;

    #[cfg(unix)]
    fn open(path: &Path) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        // SAFETY: actual effective account.
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o7022 != 0
            || metadata.nlink() != 1
            || metadata.len() > Self::MAX_BYTES
        {
            return Err(ProjectStartupError::Unverified.into());
        }
        svode_install::require_plain_unix_descriptor_permissions(path, &file)?;
        Ok(file)
    }

    #[cfg(windows)]
    fn open(path: &Path) -> Result<File> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let owner = crate::local::platform::profile::current_owner_sid()?;
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        crate::local::platform::profile::verify_profile_file(&file, path, &owner)?;
        if file.metadata()?.len() > Self::MAX_BYTES {
            return Err(ProjectStartupError::Unverified.into());
        }
        Ok(file)
    }

    pub(super) fn read(path: &Path) -> Result<Self> {
        let mut file = Self::open(path)?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(Self::MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        let held = Self {
            path: path.to_owned(),
            file,
            bytes,
        };
        held.verify()?;
        Ok(held)
    }

    pub(super) fn verify(&self) -> Result<()> {
        let mut current = Self::open(&self.path)?;
        let mut bytes = Vec::new();
        (&mut current)
            .take(Self::MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        #[cfg(unix)]
        let same_file = {
            let original = self.file.metadata()?;
            let actual = current.metadata()?;
            original.dev() == actual.dev() && original.ino() == actual.ino()
        };
        #[cfg(windows)]
        let same_file = crate::local::platform::profile::identity(&self.file, &self.path)?
            == crate::local::platform::profile::identity(&current, &self.path)?;
        if !same_file || bytes != self.bytes || bytes.len() as u64 > Self::MAX_BYTES {
            return Err(ProjectStartupError::Unverified.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{
        BootStart, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
    };

    fn guarantees() -> Guarantees {
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        }
    }

    fn private_parent() -> tempfile::TempDir {
        let parent = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        parent
    }

    #[tokio::test]
    async fn first_open_publishes_election_last_and_preserves_a_clean_registry() {
        let temp = private_parent();
        let config = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("app.svode.desktop");
        let directory = OwnedAppConfigDirectory::create_new(&config).unwrap();
        let startup = lock_startup(&config).await.unwrap();
        let check = || {
            directory
                .verify()
                .map(|_| ())
                .map_err(|_| ProjectStartupError::Unverified)
        };
        let (host, projects, lifecycle) = prepare_first_owned_namespace(
            &config,
            &startup,
            FirstOpenMode::Fresh,
            guarantees(),
            &check,
        )
        .await
        .unwrap();
        let report = projects.refresh_project_catalogue().await.unwrap();
        assert_eq!(report.state, StartupRecoveryState::Clean);

        assert_eq!(
            registry::read_existing(&config).unwrap(),
            registry::ProjectRegistry::default()
        );
        assert!(LocalOwner::verify_server_start(&config).is_err());
        assert!(try_elect(&host, &startup.dir).is_err());
        assert!(LocalOwner::require_prepared_server(&config).is_err());
        startup.publish_server().unwrap();
        assert!(startup.publish_server().is_err());
        LocalOwner::verify_server_start(&config).unwrap();
        let identity = host.identity().machine.id;
        drop((projects, lifecycle, host, startup));
        assert!(OwnedAppConfigDirectory::create_new(&config).is_err());
        #[cfg(unix)]
        for fresh in [None, Some(guarantees())] {
            LocalOwner::prepare_server_start(&config, fresh)
                .await
                .unwrap();
        }

        // A later owner uses the normal continuity and startup driver,
        // with no transition flag.
        let startup = lock_startup(&config).await.unwrap();
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        assert_eq!(host.identity().machine.id, identity);
        let owner = try_elect(&host, &startup.dir).unwrap().unwrap();
        let (projects, _lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host, owner, guarantees()).unwrap();
        let report = projects.refresh_project_catalogue().await.unwrap();
        assert_eq!(report.state, StartupRecoveryState::Clean);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn first_open_standalone_never_creates_a_profile_for_a_handoff_or_repairs_a_partial_one()
    {
        let temp = private_parent();
        let config = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("app.svode.desktop");
        assert!(
            LocalOwner::prepare_server_start(&config, None)
                .await
                .is_err()
        );
        // Even explicit startup cannot initialize an arbitrary profile.
        assert!(
            LocalOwner::prepare_server_start(&config, Some(guarantees()))
                .await
                .is_err()
        );
        assert!(!config.exists());

        let directory = OwnedAppConfigDirectory::create_new(&config).unwrap();
        for fresh in [None, Some(guarantees())] {
            assert!(
                LocalOwner::prepare_server_start(&config, fresh)
                    .await
                    .is_err()
            );
            assert!(fs::read_dir(&config).unwrap().next().is_none());
        }
        let startup = lock_startup(&config).await.unwrap();
        let host = RuntimeHost::open_preserving_binding(&config).unwrap();
        let machine = host.identity().machine.id;
        drop((host, startup));
        for fresh in [None, Some(guarantees())] {
            assert!(
                LocalOwner::prepare_server_start(&config, fresh)
                    .await
                    .is_err()
            );
            assert!(LocalOwner::require_prepared_server(&config).is_err());
            assert!(!registry::file(&config).exists());
            assert_eq!(
                svode_core::runtime::identity::RuntimeIdentity::read_machine(&config)
                    .unwrap()
                    .id,
                machine
            );
        }
        directory.verify().unwrap();
    }

    #[tokio::test]
    async fn first_open_refuses_partial_native_evidence_without_publishing_election() {
        let temp = private_parent();
        let config = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("app.svode.desktop");
        let directory = OwnedAppConfigDirectory::create_new(&config).unwrap();
        let startup = lock_startup(&config).await.unwrap();
        fs::write(startup.directory().join("unknown-prior"), b"prior").unwrap();
        let check = || {
            directory
                .verify()
                .map(|_| ())
                .map_err(|_| ProjectStartupError::Unverified)
        };
        assert!(
            prepare_first_owned_namespace(
                &config,
                &startup,
                FirstOpenMode::Fresh,
                guarantees(),
                &check,
            )
            .await
            .is_err()
        );
        assert!(LocalOwner::require_prepared_server(&config).is_err());
        assert!(OwnedAppConfigDirectory::create_new(&config).is_err());
        assert!(!registry::file(&config).exists());
    }

    #[tokio::test]
    async fn controlled_legacy_empty_registry_preserves_existing_native_identity_and_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("app.svode.desktop");
        let directory = OwnedAppConfigDirectory::create_new(&config).unwrap();
        let host = RuntimeHost::open_preserving_binding(&config).unwrap();
        let identity = host.identity().owner();
        drop(host);
        let data = br#"{"spaces":[],"lastActive":null,"retained":true}"#;
        fs::write(registry::file(&config), data).unwrap();
        let original = HeldFile::read(&registry::file(&config)).unwrap();
        let identity_file = HeldFile::read(&config.join("runtime-identity.json")).unwrap();
        let startup = lock_startup(&config).await.unwrap();
        let check = || {
            directory
                .verify()
                .map_err(|_| ProjectStartupError::Unverified)?;
            original
                .verify()
                .map_err(|_| ProjectStartupError::Unverified)?;
            identity_file
                .verify()
                .map_err(|_| ProjectStartupError::Unverified)?;
            Ok(())
        };
        let (host, projects, _lifecycle) = prepare_first_owned_namespace(
            &config,
            &startup,
            FirstOpenMode::ControlledLegacyAfterOfflineVerification,
            guarantees(),
            &check,
        )
        .await
        .unwrap();
        assert_eq!(host.identity().owner(), identity);
        let report = projects.refresh_project_catalogue().await.unwrap();
        assert_eq!(report.state, StartupRecoveryState::Clean);
        assert!(LocalOwner::require_prepared_server(&config).is_err());
        startup.publish_server().unwrap();
        assert!(startup.publish_server().is_err());
        LocalOwner::require_prepared_server(&config).unwrap();
        original.verify().unwrap();
        identity_file.verify().unwrap();
    }

    #[tokio::test]
    async fn controlled_legacy_registered_source_uses_actual_claim_store_and_recovery_driver() {
        prepare_registered_legacy_source(true).await;
    }

    #[tokio::test]
    async fn controlled_legacy_rejects_unobserved_history_with_database_and_run() {
        prepare_registered_legacy_source(false).await;
    }

    async fn prepare_registered_legacy_source(observed: bool) {
        use svode_core::routines::{authority, operational, storage};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let config = root.join("app.svode.desktop");
        let directory = OwnedAppConfigDirectory::create_new(&config).unwrap();
        let project = root.join("project");
        fs::create_dir_all(project.join(".svode")).unwrap();
        fs::write(
            project.join(".svode/config.json"),
            br#"{"name":"Original","spaces":[]}"#,
        )
        .unwrap();
        let registered = registry::ProjectRegistry {
            spaces: vec![registry::RegistryEntry::new(
                "original-project",
                project.to_str().unwrap(),
            )],
            ..Default::default()
        };
        registry::write(&config, &registered).unwrap();
        let original = HeldFile::read(&registry::file(&config)).unwrap();
        let db = storage::database_path(&project);
        let pool = storage::open_pool(&db, false).await.unwrap().pool;
        // The existing base v1 schema is unchanged. Remove only the later
        // additive columns/indexes/tables to represent the exact old catalog.
        for ddl in [
            "DROP TABLE routine_automatic_admissions",
            "DROP TABLE routine_latest_skip",
            "DROP INDEX idx_routine_runs_operation_key",
            "DROP INDEX idx_routine_runs_unsettled",
            "ALTER TABLE routine_runs DROP COLUMN admission_json",
            "ALTER TABLE routine_runs DROP COLUMN operation_key",
            "ALTER TABLE routine_runs DROP COLUMN first_prompt_at",
            "ALTER TABLE routine_runs DROP COLUMN reason_code_json",
            "ALTER TABLE routine_runs DROP COLUMN execution_scope_json",
            "ALTER TABLE routine_runs DROP COLUMN scope_cessation_at",
        ] {
            sqlx::query(ddl).execute(&pool).await.unwrap();
        }
        sqlx::query("INSERT INTO routine_schedule_state VALUES ('.','original','fp','old','next')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO routine_runs(routine_run_id, routine_id, owner_path, trigger_type, definition_fingerprint, definition_json, launch_id, source, agent_session_id, created_at, terminal_status, terminal_observed_at, launch_transport, updated_at) VALUES ('old-run','r','.','schedule','fp','{}','launch','agent','session','old','unknown','2026-09-01T10:01:00Z','acp','old')")
            .execute(&pool).await.unwrap();
        if !observed {
            sqlx::query("UPDATE routine_runs SET terminal_observed_at=NULL, terminal_reason='secret detail'").execute(&pool).await.unwrap();
        }
        pool.close().await;
        authority::mark_storage_ready(&project).unwrap();
        #[cfg(unix)]
        let before = fs::metadata(&db).unwrap();
        #[cfg(windows)]
        let before = {
            let file = File::open(&db).unwrap();
            crate::local::platform::profile::identity(&file, &db).unwrap()
        };
        let startup = lock_startup(&config).await.unwrap();
        let check = || {
            directory
                .verify()
                .map_err(|_| ProjectStartupError::Unverified)?;
            original
                .verify()
                .map_err(|_| ProjectStartupError::Unverified)?;
            Ok(())
        };
        let prepared = prepare_first_owned_namespace(
            &config,
            &startup,
            FirstOpenMode::ControlledLegacyAfterOfflineVerification,
            guarantees(),
            &check,
        )
        .await;
        if !observed {
            let error = prepared
                .err()
                .expect("unobserved legacy outcome")
                .to_string();
            assert!(error.contains(db.to_str().unwrap()), "{error}");
            assert!(
                error.contains("old-run") && error.contains("terminal_observed_at"),
                "{error}"
            );
            assert!(!error.contains("secret detail"));
            assert!(LocalOwner::require_prepared_server(&config).is_err());
            return;
        }
        let (host, projects, _lifecycle) = prepared.unwrap();
        let report = projects.refresh_project_catalogue().await.unwrap();
        assert_eq!(report.state, StartupRecoveryState::Clean);
        assert_eq!(report.projects.len(), 1);
        assert_eq!(report.projects[0].address.project_id, "original-project");
        assert!(projects.claimed_project_for_path(&project).is_some());
        assert_eq!(registry::read_existing(&config).unwrap(), registered);
        assert!(LocalOwner::require_prepared_server(&config).is_err());
        startup.publish_server().unwrap();
        assert!(startup.publish_server().is_err());
        LocalOwner::require_prepared_server(&config).unwrap();
        assert!(
            svode_core::runtime::identity::RuntimeIdentity::read_local(host.config_dir()).is_ok()
        );
        #[cfg(unix)]
        {
            let after = fs::metadata(&db).unwrap();
            assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        }
        #[cfg(windows)]
        {
            let file = File::open(&db).unwrap();
            let after = crate::local::platform::profile::identity(&file, &db).unwrap();
            assert_eq!(before, after);
        }
        drop(projects);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&db)
                    .read_only(true),
            )
            .await
            .unwrap();
        let old_run = operational::read_run_by_id(&pool, "old-run")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            old_run.terminal_status,
            Some(svode_core::routines::model::RoutineRunTerminalStatus::Unknown)
        );
        assert!(old_run.admission.is_none());
        assert!(
            operational::read_recovery_blockers(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        let value: String = sqlx::query_scalar(
            "SELECT checkpoint_at FROM routine_schedule_state WHERE routine_id='original'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(value, "old");
        pool.close().await;
    }
}

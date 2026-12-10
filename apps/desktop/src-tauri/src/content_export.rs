//! A user-selected device destination. The viewer's issued source is the
//! only authority to read; the host never receives a destination path.
use crate::runtime::remote::{RemoteProject, RemoteRoutes};
use same_file::Handle;
use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};
use svode_runtime::{
    RuntimeError,
    content_source::{
        ContentSourceState,
        media::{FULL_RESPONSE_LIMIT, RANGE_RESPONSE_LIMIT},
        range::ReadWindow,
    },
};
use tauri::{AppHandle, Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{oneshot, watch},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExportExtent {
    pub length: u64,
    pub playback: bool,
}

/// All bytes, in order. Playback uses the same bounded windows the host
/// already admits, but a copy does not have the viewer's full-response cap.
pub(crate) fn export_windows(extent: ExportExtent) -> impl Iterator<Item = ReadWindow> {
    let mut offset = 0;
    let mut first = true;
    let partial = extent.playback && extent.length > FULL_RESPONSE_LIMIT;
    std::iter::from_fn(move || {
        if !first && offset == extent.length {
            return None;
        }
        first = false;
        let length = if partial {
            (extent.length - offset).min(RANGE_RESPONSE_LIMIT)
        } else {
            extent.length
        };
        let window = ReadWindow {
            offset,
            length,
            total: extent.length,
            partial,
            playback: extent.playback,
        };
        offset += length;
        Some(window)
    })
}

pub(crate) fn source_changed() -> RuntimeError {
    svode_runtime::content_source::source_changed_error()
}
fn failure(kind: &str) -> RuntimeError {
    RuntimeError::Operation {
        code: "content_export".into(),
        evidence: serde_json::json!({"kind":kind}),
    }
}
pub(crate) fn destination_error() -> RuntimeError {
    failure("destination_unavailable")
}
fn destination_changed() -> RuntimeError {
    failure("destination_changed")
}

// The only retained attempt state is a cancellation fence for this window.
// The native selection and the source capability never become another registry.
#[derive(Default)]
pub(crate) struct ExportAttempts(Mutex<HashMap<(String, Uuid), AttemptEntry>>);
struct AttemptEntry {
    cancel: watch::Sender<bool>,
    started: bool,
    created: std::time::Instant,
}
struct Attempt<'a> {
    state: &'a ExportAttempts,
    key: (String, Uuid),
    cancelled: watch::Receiver<bool>,
}
impl ExportAttempts {
    fn begin(&self, label: &str, id: Uuid) -> Result<Attempt<'_>, RuntimeError> {
        let mut active = self.0.lock().unwrap();
        active.retain(|_, entry| {
            entry.started || entry.created.elapsed() < std::time::Duration::from_secs(60)
        });
        let key = (label.into(), id);
        if let Some(entry) = active.get(&key) {
            if entry.started {
                return Err(RuntimeError::TransportBusy);
            }
            active.remove(&key);
            return Err(failure("cancelled"));
        }
        // One chooser/transfer per window; don't queue a second download.
        if active
            .iter()
            .any(|((owner, _), entry)| owner == label && entry.started)
        {
            return Err(RuntimeError::TransportBusy);
        }
        let (cancel, cancelled) = watch::channel(false);
        active.insert(
            key.clone(),
            AttemptEntry {
                cancel,
                started: true,
                created: std::time::Instant::now(),
            },
        );
        Ok(Attempt {
            state: self,
            key,
            cancelled,
        })
    }
    fn cancel(&self, label: &str, id: Uuid) {
        let mut active = self.0.lock().unwrap();
        active.retain(|_, entry| {
            entry.started || entry.created.elapsed() < std::time::Duration::from_secs(60)
        });
        let key = (label.into(), id);
        if let Some(attempt) = active.get(&key) {
            attempt.cancel.send_replace(true);
        } else if active.keys().filter(|(owner, _)| owner == label).count() < 32 {
            // Async IPC may start after a subsequently dispatched Cancel.
            active.insert(
                key,
                AttemptEntry {
                    cancel: watch::channel(true).0,
                    started: false,
                    created: std::time::Instant::now(),
                },
            );
        }
    }
}
impl Attempt<'_> {
    fn check(&self) -> Result<(), RuntimeError> {
        if *self.cancelled.borrow() {
            Err(failure("cancelled"))
        } else {
            Ok(())
        }
    }
    fn publish<T>(
        &self,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let active = self.state.0.lock().unwrap();
        if !active
            .get(&self.key)
            .is_some_and(|entry| entry.started && !*entry.cancel.borrow())
        {
            return Err(failure("cancelled"));
        }
        action()
    }
}
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.state.0.lock().unwrap().remove(&self.key);
    }
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExportOutcome {
    Saved,
    Cancelled,
}

// Bind this intent before the picker. A new active project or source with a
// matching filename is not a substitute for the opened viewer.
enum Placement {
    Remote(Arc<RemoteProject>),
    Embedded(PathBuf),
    Session(Arc<crate::runtime::remote::session_content::SessionContentBinding>),
}
struct Source {
    placement: Placement,
    epoch: u64,
    token: String,
    extent: ExportExtent,
}
impl Source {
    async fn capture(app: &AppHandle, label: &str, token: String) -> Result<Self, RuntimeError> {
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RuntimeError::AddressDenied);
        }
        let sources = app.state::<ContentSourceState>();
        let epoch = sources.epoch(label);
        let routes = app.state::<RemoteRoutes>();
        let placement = if let Some(binding) = routes.session_content.get(label, &token)? {
            Placement::Session(binding)
        } else if let Some(route) = routes.window(label) {
            Placement::Remote(route)
        } else if routes.allows_embedded_content(label) {
            let embedded = app.state::<crate::runtime::identity::EmbeddedHost>();
            let host = embedded
                .get()
                .await
                .map_err(|_| RuntimeError::RuntimeUnavailable)?;
            let project = app
                .state::<crate::app_windows::AppWindowState>()
                .bound_content_project(host, label)
                .ok_or(RuntimeError::AddressDenied)?;
            Placement::Embedded(project)
        } else {
            return Err(RuntimeError::AddressDenied);
        };
        let mut source = Self {
            placement,
            epoch,
            token,
            extent: ExportExtent {
                length: 0,
                playback: false,
            },
        };
        source.extent = source.current_extent(app, label).await?;
        Ok(source)
    }
    fn current_window(&self, app: &AppHandle, label: &str) -> Result<(), RuntimeError> {
        let routes = app.state::<RemoteRoutes>();
        if app.get_webview_window(label).is_none()
            || app.state::<ContentSourceState>().epoch(label) != self.epoch
        {
            return Err(RuntimeError::AddressDenied);
        }
        match &self.placement {
            Placement::Session(binding) => binding.current(app),
            Placement::Remote(route) if routes.current(label, route) => Ok(()),
            Placement::Embedded(_) if routes.allows_embedded_content(label) => Ok(()),
            _ => Err(RuntimeError::AddressDenied),
        }
    }
    async fn current_extent(
        &self,
        app: &AppHandle,
        label: &str,
    ) -> Result<ExportExtent, RuntimeError> {
        self.current_window(app, label)?;
        let extent = match &self.placement {
            Placement::Remote(route) => route.export_extent(&self.token).await?,
            Placement::Session(binding) => binding.extent(app).await?,
            Placement::Embedded(project) => {
                let embedded = app.state::<crate::runtime::identity::EmbeddedHost>();
                let host = embedded
                    .get()
                    .await
                    .map_err(|_| RuntimeError::RuntimeUnavailable)?;
                if !app
                    .state::<crate::app_windows::AppWindowState>()
                    .admits_content_project(host, label, project)
                {
                    return Err(RuntimeError::AddressDenied);
                }
                let facts =
                    app.state::<ContentSourceState>()
                        .metadata(label, project, &self.token)?;
                ExportExtent {
                    length: facts.size(),
                    playback: facts.playback(),
                }
            }
        };
        self.current_window(app, label)?;
        Ok(extent)
    }
    async fn validate(&self, app: &AppHandle, label: &str) -> Result<(), RuntimeError> {
        if self.current_extent(app, label).await? != self.extent {
            return Err(source_changed());
        }
        Ok(())
    }
    async fn write(
        &self,
        app: &AppHandle,
        label: &str,
        writer: &mut tokio::fs::File,
    ) -> Result<(), RuntimeError> {
        self.validate(app, label).await?;
        match &self.placement {
            Placement::Session(binding) => binding.write_export(app, self.extent, writer).await?,
            Placement::Remote(route) => {
                route.write_export(&self.token, self.extent, writer).await?
            }
            Placement::Embedded(project) => {
                let state = app.state::<ContentSourceState>();
                for window in export_windows(self.extent) {
                    let mut file = if window.partial {
                        state.open_range(
                            label,
                            project,
                            &self.token,
                            window.offset,
                            window.length,
                        )?
                    } else {
                        state.open(label, project, &self.token)?
                    };
                    if file.length() != window.length {
                        return Err(source_changed());
                    }
                    let cancelled = file.cancelled();
                    let written = tokio::select! {biased; _=cancelled=>return Err(source_changed()), result=copy_guarded(&mut file,writer)=>result?};
                    if written != window.length {
                        return Err(source_changed());
                    }
                }
            }
        }
        self.validate(app, label).await
    }
    // No await between the last route/consumer check and atomic replacement.
    async fn publish(
        &self,
        app: &AppHandle,
        label: &str,
        attempt: &Attempt<'_>,
        stage: Stage,
    ) -> Result<(), RuntimeError> {
        self.validate(app, label).await?;
        if let Placement::Session(binding) = &self.placement {
            return binding.publish_export(app, || attempt.publish(|| stage.publish()));
        }
        let routes = app.state::<RemoteRoutes>();
        let embedded = matches!(&self.placement, Placement::Embedded(_))
            .then(|| app.state::<crate::runtime::identity::EmbeddedHost>());
        let host = if let Some(embedded) = &embedded {
            Some(
                embedded
                    .get()
                    .await
                    .map_err(|_| RuntimeError::RuntimeUnavailable)?,
            )
        } else {
            None
        };
        self.current_window(app, label)?;
        let expected = match &self.placement {
            Placement::Remote(route) => Some(route.as_ref()),
            _ => None,
        };
        routes.publish_content_export(label, expected, || {
            attempt.publish(|| match &self.placement {
                Placement::Remote(route) => {
                    app.state::<ContentSourceState>()
                        .with_current_epoch(label, self.epoch, || {
                            route.publish_export(&self.token, || stage.publish())
                        })
                }
                Placement::Session(_) => Err(RuntimeError::AddressDenied),
                Placement::Embedded(project) => app
                    .state::<crate::app_windows::AppWindowState>()
                    .with_content_project(host.unwrap(), label, project, || {
                        app.state::<ContentSourceState>().with_current_file(
                            label,
                            project,
                            &self.token,
                            self.epoch,
                            || stage.publish(),
                        )
                    }),
            })
        })
    }
}

pub(crate) async fn copy_guarded(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<u64, RuntimeError> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(|_| source_changed())?;
        if count == 0 {
            break;
        }
        writer
            .write_all(&buffer[..count])
            .await
            .map_err(|_| destination_error())?;
        written = written
            .checked_add(count as u64)
            .ok_or_else(source_changed)?;
    }
    Ok(written)
}

// A replacement is consent to this exact destination instance/metadata, not
// to any file that appears at its pathname while the dialog or copy is open.
#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    identity: Handle,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}
impl Stamp {
    fn file(path: &Path) -> Result<Option<Self>, RuntimeError> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(destination_error()),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(destination_changed());
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options
                .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0);
        }
        // Never follow a replacement symlink (or block on a swapped FIFO)
        // in the gap between the directory entry check and the handle open.
        let file = options.open(path).map_err(|_| destination_changed())?;
        let metadata = file.metadata().map_err(|_| destination_error())?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(destination_changed());
        }
        let identity = Handle::from_file(file).map_err(|_| destination_error())?;
        if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
            return Err(destination_changed());
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Some(Self {
            identity,
            size: metadata.len(),
            modified: metadata.modified().map_err(|_| destination_error())?,
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }))
    }
}
struct Destination {
    chosen_parent: PathBuf,
    parent: PathBuf,
    parent_identity: Handle,
    path: PathBuf,
    original: Option<Stamp>,
}
impl Destination {
    fn capture(chosen: PathBuf) -> Result<Self, RuntimeError> {
        if !chosen.is_absolute() {
            return Err(destination_error());
        }
        let name = chosen.file_name().ok_or_else(destination_error)?;
        let chosen_parent = chosen.parent().ok_or_else(destination_error)?.to_path_buf();
        let parent = fs::canonicalize(&chosen_parent).map_err(|_| destination_error())?;
        if !parent.is_dir() {
            return Err(destination_error());
        }
        let parent_identity = Handle::from_path(&parent).map_err(|_| destination_error())?;
        let path = parent.join(name);
        let original = Stamp::file(&path)?;
        let result = Self {
            chosen_parent,
            parent,
            parent_identity,
            path,
            original,
        };
        result.current()?;
        Ok(result)
    }
    fn current(&self) -> Result<(), RuntimeError> {
        if fs::canonicalize(&self.chosen_parent).ok().as_ref() != Some(&self.parent)
            || Handle::from_path(&self.parent).ok().as_ref() != Some(&self.parent_identity)
            || Stamp::file(&self.path)? != self.original
        {
            return Err(destination_changed());
        }
        Ok(())
    }
    fn stage(self) -> Result<Stage, RuntimeError> {
        self.current()?;
        let mut temp = tempfile::Builder::new()
            .prefix(".svode-export-")
            .tempfile_in(&self.parent)
            .map_err(|_| destination_error())?;
        let identity = Handle::from_file(
            temp.as_file()
                .try_clone()
                .map_err(|_| destination_error())?,
        )
        .map_err(|_| destination_error())?;
        // From this point cleanup must be identity-checked. A parent path
        // can be replaced while bytes are in flight; TempPath's default
        // drop by pathname alone could unlink a different file.
        temp.disable_cleanup(true);
        let stage = Stage {
            destination: self,
            temp: Some(temp),
            identity,
        };
        stage.destination.current()?;
        if !stage.own_path(stage.temp.as_ref().unwrap()) {
            return Err(destination_changed());
        }
        Ok(stage)
    }
}
struct Stage {
    destination: Destination,
    temp: Option<tempfile::NamedTempFile>,
    identity: Handle,
}
impl Stage {
    fn writer(&self) -> Result<tokio::fs::File, RuntimeError> {
        Ok(tokio::fs::File::from_std(
            self.temp
                .as_ref()
                .unwrap()
                .as_file()
                .try_clone()
                .map_err(|_| destination_error())?,
        ))
    }
    fn own_path(&self, temp: &tempfile::NamedTempFile) -> bool {
        Stamp::file(temp.path())
            .is_ok_and(|stamp| stamp.is_some_and(|stamp| stamp.identity == self.identity))
    }
    fn publish(mut self) -> Result<(), RuntimeError> {
        self.destination.current()?;
        if !self.own_path(self.temp.as_ref().unwrap()) {
            return Err(destination_changed());
        }
        let temp = self.temp.take().unwrap();
        // On the same filesystem: never truncate the old file or remove it
        // before replacement. An initially absent destination is no-clobber.
        let result = if self.destination.original.is_some() {
            temp.persist(&self.destination.path)
        } else {
            temp.persist_noclobber(&self.destination.path)
        };
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                self.temp = Some(error.file);
                if self.destination.current().is_err() {
                    Err(destination_changed())
                } else {
                    Err(destination_error())
                }
            }
        }
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        let Some(temp) = self.temp.take() else { return };
        // Unix can remove the recorded child from the originally opened
        // directory even after that directory was moved. On all platforms
        // refuse cleanup if the stage name no longer proves our file.
        #[cfg(unix)]
        {
            use std::os::unix::{ffi::OsStrExt, fs::MetadataExt, io::AsRawFd};
            let name = std::ffi::CString::new(temp.path().file_name().unwrap().as_bytes());
            let metadata = temp.as_file().metadata();
            if let (Ok(name), Ok(metadata)) = (name, metadata) {
                let parent = self.destination.parent_identity.as_file().as_raw_fd();
                let mut observed = std::mem::MaybeUninit::<libc::stat>::uninit();
                // SAFETY: the directory handle is held for this Stage's
                // lifetime, the NUL-terminated child name is our temp file,
                // and fstatat initializes stat on success.
                let found = unsafe {
                    libc::fstatat(
                        parent,
                        name.as_ptr(),
                        observed.as_mut_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if found == 0 {
                    let observed = unsafe { observed.assume_init() };
                    // libc dev_t/ino_t widths differ by Unix target, unlike MetadataExt.
                    #[allow(clippy::unnecessary_cast)]
                    let same = observed.st_dev as u64 == metadata.dev()
                        && observed.st_ino as u64 == metadata.ino();
                    if same && unsafe { libc::unlinkat(parent, name.as_ptr(), 0) } == 0 {
                        return;
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
            use windows::Win32::{
                Foundation::HANDLE,
                Storage::FileSystem::{FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW},
            };
            let mut buffer = vec![0u16; 32768];
            // SAFETY: the directory handle belongs to the retained parent,
            // and the output buffer is writable for the call.
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    HANDLE(self.destination.parent_identity.as_file().as_raw_handle()),
                    &mut buffer,
                    FILE_NAME_NORMALIZED,
                )
            } as usize;
            if length > 0 && length < buffer.len() {
                let parent = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length]));
                let path = parent.join(temp.path().file_name().unwrap());
                if Handle::from_path(&parent).ok().as_ref()
                    == Some(&self.destination.parent_identity)
                    && Stamp::file(&path).is_ok_and(|stamp| {
                        stamp.is_some_and(|stamp| stamp.identity == self.identity)
                    })
                    && fs::remove_file(path).is_ok()
                {
                    return;
                }
            }
        }
        // A directory may have changed during the initial tempfile create.
        // The original name may still denote our exact file in that case.
        // Never remove it merely because the name happens to match.
        if self.own_path(&temp) && fs::remove_file(temp.path()).is_ok() {
            return;
        }
        // An external rename/replacement can remove our ability to name
        // the exact file safely. Do not search or remove a coincident name.
        tracing::warn!("could not safely remove the exact device export stage");
    }
}

fn safe_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or("");
    if name.is_empty() || name == "." || name == ".." || name.chars().any(char::is_control) {
        "Copy".into()
    } else {
        name.to_owned()
    }
}

async fn choose(window: &WebviewWindow, name: &str) -> Result<Option<PathBuf>, RuntimeError> {
    let (send, recv) = oneshot::channel();
    window
        .dialog()
        .file()
        .set_parent(window)
        .set_file_name(safe_name(name))
        .save_file(move |path| {
            let _ = send.send(path);
        });
    recv.await
        .map_err(|_| destination_error())?
        .map(|p| p.into_path().map_err(|_| destination_error()))
        .transpose()
}
async fn confirm_replace(
    window: &WebviewWindow,
    destination: &Destination,
    locale: &str,
) -> Result<bool, RuntimeError> {
    let name = destination
        .path
        .file_name()
        .ok_or_else(destination_error)?
        .to_string_lossy();
    let (title, message) = if locale == "ru" {
        (
            "Заменить файл?",
            format!("Файл «{name}» уже существует. Заменить его копией?"),
        )
    } else {
        (
            "Replace file?",
            format!("The file ‘{name}’ already exists. Replace it with the copy?"),
        )
    };
    let (send, recv) = oneshot::channel();
    window
        .dialog()
        .message(message)
        .parent(window)
        .title(title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::YesNo)
        .show(move |confirmed| {
            let _ = send.send(confirmed);
        });
    recv.await.map_err(|_| destination_error())
}

#[tauri::command]
pub(crate) async fn save_content_copy(
    window: WebviewWindow,
    capability_token: String,
    filename: String,
    attempt_id: Uuid,
    locale: String,
) -> Result<ExportOutcome, RuntimeError> {
    let app = window.app_handle();
    let label = window.label();
    let attempts = app.state::<ExportAttempts>();
    let attempt = match attempts.begin(label, attempt_id) {
        Err(RuntimeError::Operation {
            ref code,
            ref evidence,
        }) if code == "content_export" && evidence["kind"] == "cancelled" => {
            return Ok(ExportOutcome::Cancelled);
        }
        other => other?,
    };
    let result = async {
        let source = Source::capture(app, label, capability_token).await?;
        attempt.check()?;
        let Some(chosen) = choose(&window, &filename).await? else {
            return Ok(ExportOutcome::Cancelled);
        };
        attempt.check()?;
        source.validate(app, label).await?;
        let destination = Destination::capture(chosen)?;
        if destination.original.is_some()
            && !confirm_replace(&window, &destination, &locale).await?
        {
            return Ok(ExportOutcome::Cancelled);
        }
        attempt.check()?;
        destination.current()?;
        source.validate(app, label).await?;
        let stage = destination.stage()?;
        let mut writer = stage.writer()?;
        let mut cancel = attempt.cancelled.clone();
        let transfer = tokio::select! {
            biased;
            _ = cancel.wait_for(|value| *value) => Err(failure("cancelled")),
            result = async {
                source.write(app,label,&mut writer).await?;
                writer.flush().await.map_err(|_|destination_error())?;
                writer.sync_all().await.map_err(|_|destination_error())
            } => result,
        };
        // Drain any uncancellable OS write to the private stage on error;
        // the dropped byte stream has already stopped issuing further credit.
        if transfer.is_err() {
            let _ = writer.flush().await;
        }
        drop(writer);
        transfer?;
        source.publish(app, label, &attempt, stage).await?;
        Ok(ExportOutcome::Saved)
    }
    .await;
    match result {
        Err(RuntimeError::Operation {
            ref code,
            ref evidence,
        }) if code == "content_export" && evidence["kind"] == "cancelled" => {
            Ok(ExportOutcome::Cancelled)
        }
        result => result,
    }
}
#[tauri::command]
pub(crate) fn cancel_content_copy(window: WebviewWindow, attempt_id: Uuid) {
    window
        .state::<ExportAttempts>()
        .cancel(window.label(), attempt_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn unbound_client_only_content_never_admits_embedded_capture_or_revalidation() {
        let fixture = tempfile::tempdir().unwrap();
        let routes = RemoteRoutes::client_only(fixture.path().into());
        assert!(routes.window("unbound").is_none());
        assert!(!routes.allows_embedded_content("unbound"));
        assert!(!routes.allows_embedded_content("retired"));
        assert!(RemoteRoutes::default().allows_embedded_content("legacy"));
    }

    fn stage(path: &Path, bytes: &[u8]) -> Stage {
        let mut stage = Destination::capture(path.into()).unwrap().stage().unwrap();
        stage.temp.as_mut().unwrap().write_all(bytes).unwrap();
        stage
    }
    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn stage_publishes_complete_replacement_or_cleans_partial() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("copy.pdf");
        fs::write(&path, b"old").unwrap();
        let partial = stage(&path, b"unfinished");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        drop(partial);
        assert_eq!(
            entries(fixture.path()),
            vec![std::ffi::OsString::from("copy.pdf")]
        );
        let complete = stage(&path, b"complete copy");
        complete.publish().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"complete copy");
        let new = fixture.path().join("new.pdf");
        stage(&new, b"new source").publish().unwrap();
        assert_eq!(fs::read(new).unwrap(), b"new source");
    }
    #[test]
    fn destination_race_and_noclobber_preserve_the_replacement() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("copy.pdf");
        fs::write(&path, b"prior").unwrap();
        let staged = stage(&path, b"copy bytes");
        let replacement = fixture.path().join("replacement.pdf");
        fs::write(&replacement, b"new file").unwrap();
        fs::rename(replacement, &path).unwrap();
        assert!(staged.publish().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new file");
        let absent = fixture.path().join("new.pdf");
        let staged = stage(&absent, b"copy bytes");
        fs::write(&absent, b"another writer").unwrap();
        assert!(staged.publish().is_err());
        assert_eq!(fs::read(&absent).unwrap(), b"another writer");
        assert_eq!(entries(fixture.path()).len(), 2);
    }
    #[cfg(unix)]
    #[test]
    fn symlink_and_replaced_parent_do_not_remove_another_file() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().join("folder");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("copy.pdf");
        fs::write(&path, b"old copy").unwrap();
        let link = parent.join("link.pdf");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Destination::capture(link).is_err());
        let staged = stage(&path, b"partial");
        let stage_name = staged
            .temp
            .as_ref()
            .unwrap()
            .path()
            .file_name()
            .unwrap()
            .to_owned();
        let old = fixture.path().join("moved");
        fs::rename(&parent, &old).unwrap();
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("copy.pdf"), b"new destination").unwrap();
        fs::write(parent.join(&stage_name), b"unrelated file").unwrap();
        assert!(staged.publish().is_err());
        assert_eq!(fs::read(old.join("copy.pdf")).unwrap(), b"old copy");
        assert!(!old.join(&stage_name).exists());
        assert_eq!(
            fs::read(parent.join(&stage_name)).unwrap(),
            b"unrelated file"
        );
        assert_eq!(fs::read(path).unwrap(), b"new destination");
    }
    #[test]
    fn early_cancel_and_live_cancel_are_exact_and_prevent_publication() {
        let attempts = ExportAttempts::default();
        let id = Uuid::new_v4();
        attempts.cancel("a", id);
        assert!(attempts.begin("a", id).is_err());
        let other = attempts.begin("b", id).unwrap();
        assert!(other.check().is_ok());
        drop(other);
        let live = attempts.begin("a", Uuid::new_v4()).unwrap();
        assert!(attempts.begin("a", Uuid::new_v4()).is_err());
        attempts.cancel("a", live.key.1);
        assert!(
            live.publish::<()>(|| panic!("cancelled work cannot publish"))
                .is_err()
        );
    }
    #[tokio::test]
    async fn a_destination_write_failure_never_publishes_partial_bytes() {
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };
        struct Cutoff {
            file: tokio::fs::File,
            remaining: usize,
        }
        impl tokio::io::AsyncWrite for Cutoff {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buffer: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                if self.remaining == 0 {
                    return Poll::Ready(Err(std::io::Error::other("fixture disk full")));
                }
                let count = self.remaining.min(buffer.len());
                let result = Pin::new(&mut self.file).poll_write(cx, &buffer[..count]);
                if let Poll::Ready(Ok(written)) = result {
                    self.remaining -= written;
                }
                result
            }
            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.file).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.file).poll_shutdown(cx)
            }
        }
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("copy.pdf");
        fs::write(&path, b"existing").unwrap();
        let stage = Destination::capture(path.clone()).unwrap().stage().unwrap();
        let mut writer = Cutoff {
            file: stage.writer().unwrap(),
            remaining: 3,
        };
        let mut bytes = b"new contents".as_slice();
        assert!(
            matches!(copy_guarded(&mut bytes,&mut writer).await,Err(RuntimeError::Operation{code,..}) if code=="content_export")
        );
        writer.flush().await.unwrap();
        drop(writer);
        drop(stage);
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        assert_eq!(entries(fixture.path()).len(), 1);
    }

    #[test]
    fn windows_cover_exact_original_length_without_preview_limit() {
        let extent = ExportExtent {
            length: FULL_RESPONSE_LIMIT + 123,
            playback: true,
        };
        let windows = export_windows(extent).collect::<Vec<_>>();
        let mut next = 0;
        for window in &windows {
            assert_eq!(window.offset, next);
            assert!(window.partial && window.length <= RANGE_RESPONSE_LIMIT);
            next += window.length;
        }
        assert_eq!(next, extent.length);
        assert_eq!(windows.last().unwrap().length, 123);
        let zero = export_windows(ExportExtent {
            length: 0,
            playback: false,
        })
        .collect::<Vec<_>>();
        assert_eq!(zero.len(), 1);
        assert_eq!(zero[0].length, 0);
    }
}

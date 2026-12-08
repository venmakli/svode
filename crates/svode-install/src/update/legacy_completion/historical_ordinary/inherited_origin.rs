//! Private one-use origin of the already-owned native historical restart.
//! The anonymous socket carries a kernel duplicate of the actual root open
//! description, not an independently opened same-directory descriptor.

use super::*;
use crate::host_inspection::HistoricalRestartOrigin;
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::{fs::FileTypeExt, net::UnixStream};

const SECRET_BYTES: usize = 32;
const CUT_BYTES: usize = 32;
const MESSAGE_BYTES: usize = SECRET_BYTES + CUT_BYTES;

pub(super) struct RestartOriginWriter {
    sender: UnixStream,
    receiver: File,
    secret: [u8; SECRET_BYTES],
}

impl RestartOriginWriter {
    /// Only the actual .3b publisher calls this after acquiring and
    /// verifying its exclusive root, before writing the exact Booting
    /// journal. The unsealed secret has no pathname or public encoding.
    pub(super) fn prepare(
        read: &PreparedHistoricalOrdinary<'_>,
        pending: &Pending,
    ) -> Result<(Self, HistoricalRestartOrigin), InstallError> {
        if pending.phase != Phase::Booting || pending.historical_restart_origin.is_some() {
            return Err(unverified());
        }
        let (sender, receiver) = UnixStream::pair().map_err(|_| unverified())?;
        let receiver = File::from(OwnedFd::from(receiver));
        let channel = receiver.metadata().map_err(|_| unverified())?;
        let root = read.root.metadata().map_err(|_| unverified())?;
        let mut secret = [0; SECRET_BYTES];
        // Both supported native platforms provide getentropy. Failure is
        // a refusal before any Booting effect; no fallback random source.
        // SAFETY: secret is a writable 32-byte array.
        if unsafe { libc::getentropy(secret.as_mut_ptr().cast(), secret.len()) } != 0 {
            return Err(unverified());
        }
        let mut origin = HistoricalRestartOrigin {
            pid: std::process::id(),
            root_fd: read.root.as_raw_fd(),
            root: physical_directory(&root),
            channel_fd: receiver.as_raw_fd(),
            channel_device: channel.dev(),
            channel_inode: channel.ino(),
            digest: String::new(),
        };
        if !channel.file_type().is_socket()
            || origin.root_fd < 3
            || origin.channel_fd < 3
            || origin.channel_fd == origin.root_fd
            || origin.root.inode == 0
            || origin.channel_inode == 0
        {
            return Err(unverified());
        }
        origin.digest = origin_digest(&secret, &origin, pending, read.lineage())?;
        Ok((
            Self {
                sender,
                receiver,
                secret,
            },
            origin,
        ))
    }

    /// The actual shared root is still owned by the publisher here. Queue
    /// exactly one native right only after its final positive publication
    /// and same-descriptor EX→SH. Keeping the queue alive keeps that very
    /// open-file description alive, even when the original fd closes on
    /// exec. No permissions are inferred from a later directory pathname.
    pub(super) fn seal(self, read: &PreparedHistoricalOrdinary<'_>) -> Result<File, InstallError> {
        let mut message = [0; MESSAGE_BYTES];
        message[..SECRET_BYTES].copy_from_slice(&self.secret);
        message[SECRET_BYTES..].copy_from_slice(&cut_digest(&read.verified.cut)?);
        send_right(self.sender.as_raw_fd(), &message, read.root.as_raw_fd())?;
        // EOF proves this is a complete one-message handoff. The private
        // writer is never inherited or made available to other callers.
        drop(self.sender);
        Ok(self.receiver)
    }
}

/// Result of a current, one-use, exact origin observation. It owns the
/// real kernel-carried shared root and current existing parent transaction.
/// Only a prepared accepting server can supply its separate loaded-source
/// verification before finish/cancel; this type never elects or serves.
pub struct PreparedHistoricalInheritedOrigin {
    pub(super) layout: Layout,
    pub(super) transaction: File,
    pub(super) root: File,
    pub(super) verified: Box<VerifiedHistorical>,
}

impl PreparedHistoricalInheritedOrigin {
    pub fn candidate_binary(&self) -> PathBuf {
        self.verified.runtimes[&self.verified.current].server_binary()
    }

    pub fn recheck(&self) -> Result<(), InstallError> {
        self.read().map(|_| ())
    }

    pub(super) fn read(&self) -> Result<PreparedHistoricalOrdinary<'_>, InstallError> {
        let current = self
            .layout
            .prepare_historical_ordinary(&self.transaction, &self.root)?;
        if current.verified.cut != self.verified.cut
            || current.pending().is_none_or(|pending| {
                pending.phase != Phase::Booting
                    || pending.historical_restart_origin.is_none()
                    || pending.candidate != current.verified.current
            })
            || !current.incomplete_stages().is_empty()
        {
            return Err(unverified());
        }
        Ok(current)
    }

    #[cfg(test)]
    pub(in crate::update) fn root(&self) -> &File {
        &self.root
    }
}

impl Layout {
    /// Consume only the anonymous inherited channel. A caller root fd,
    /// root path, runtime ID or durable witness alone cannot yield a hold.
    /// The accepting server owner must consume this before starting the
    /// executor or any descendant: macOS cannot atomically set CLOEXEC
    /// on SCM_RIGHTS receipt. Its verified loaded native image is a
    /// separate gate before finish/cancel.
    pub fn take_historical_restart_origin(
        &self,
        candidate: &str,
        channel: File,
    ) -> Result<PreparedHistoricalInheritedOrigin, InstallError> {
        let channel_fd = channel.as_raw_fd();
        if channel_fd < 3 {
            return Err(unverified());
        }
        cloexec(channel_fd)?;
        let channel_identity = channel.metadata().map_err(|_| unverified())?;
        if !channel_identity.file_type().is_socket() {
            return Err(unverified());
        }
        let mut message = [0; MESSAGE_BYTES];
        let root = receive_right(channel_fd, &mut message)?;
        // Nothing caller-provided can acquire the shared root. Only the
        // actual parent lock is reacquired, by its ordinary owner after
        // the old transaction closed on exec.
        let transaction = self.try_installation_lock()?.ok_or_else(unverified)?;
        let read = self.prepare_historical_ordinary(&transaction, &root)?;
        let pending = read.pending().ok_or_else(unverified)?;
        let origin = pending
            .historical_restart_origin
            .as_ref()
            .ok_or_else(unverified)?;
        let secret: &[u8; SECRET_BYTES] = message[..SECRET_BYTES]
            .try_into()
            .map_err(|_| unverified())?;
        if pending.phase != Phase::Booting
            || pending.candidate != candidate
            || read.verified.current != candidate
            || !read.verified.incomplete.is_empty()
            || origin.pid != std::process::id()
            || origin.channel_fd != channel_fd
            || origin.channel_device != channel_identity.dev()
            || origin.channel_inode != channel_identity.ino()
            || origin.root != physical_directory(&root.metadata().map_err(|_| unverified())?)
            || origin.digest != origin_digest(secret, origin, pending, read.lineage())?
            || message[SECRET_BYTES..] != cut_digest(&read.verified.cut)?
        {
            return Err(unverified());
        }
        let verified = read.reobserve(self)?.verified;
        drop(read);
        // EOF was consumed; closing the inherited endpoint is an ordinary
        // one-use close. Its delivered native root alone retains the hold.
        drop(channel);
        Ok(PreparedHistoricalInheritedOrigin {
            layout: self.clone(),
            transaction,
            root,
            verified,
        })
    }
}

fn origin_digest(
    secret: &[u8; SECRET_BYTES],
    origin: &HistoricalRestartOrigin,
    pending: &Pending,
    lineage: &str,
) -> Result<String, InstallError> {
    let mut hash = Sha256::new();
    hash.update(b"svode-historical-restart-origin-v1\0");
    hash.update(secret);
    let mut witness = origin.clone();
    witness.digest.clear();
    bytes(
        &mut hash,
        &serde_json::to_vec(&witness).map_err(|_| unverified())?,
    );
    let mut booting = pending.clone();
    booting.historical_restart_origin = None;
    bytes(
        &mut hash,
        &serde_json::to_vec(&booting).map_err(|_| unverified())?,
    );
    bytes(&mut hash, lineage.as_bytes());
    Ok(format!("{:x}", hash.finalize()))
}

// Bind the complete *actual post-publication* observation through this
// same private channel. It cannot be included in the earlier Booting
// digest (the selector/launcher and journal inodes do not exist yet).
// An exact comparison here rejects even a same-content replacement of a
// previously checked leaf/receipt/image. No additional snapshot on disk.
fn cut_digest(cut: &HistoricalCut) -> Result<[u8; CUT_BYTES], InstallError> {
    if cut.staged.is_some() || cut.adjustment_stage.is_some() {
        return Err(unverified());
    }
    let mut hash = Sha256::new();
    hash.update(b"svode-historical-restart-published-cut-v1\0");
    for identity in [&cut.root, &cut.parent, &cut.runtimes] {
        observed_identity(&mut hash, identity);
    }
    observed_file(&mut hash, &cut.receipt)?;
    observed_file(&mut hash, cut.pending.as_ref().ok_or_else(unverified)?)?;
    selector(&mut hash, &cut.current);
    match &cut.standalone {
        Some(standby) => {
            hash.update([1]);
            selector(&mut hash, standby);
        }
        None => hash.update([0]),
    }
    hash.update((cut.entries.len() as u64).to_le_bytes());
    for (id, fingerprint) in &cut.entries {
        bytes(&mut hash, id.as_bytes());
        bytes(&mut hash, fingerprint.as_bytes());
    }
    bytes(&mut hash, cut.namespace.0.as_bytes());
    observed_identity(&mut hash, &cut.namespace.1.directory);
    hash.update((cut.namespace.1.leaves.len() as u64).to_le_bytes());
    for (name, (identity, digest)) in &cut.namespace.1.leaves {
        bytes(&mut hash, name.as_bytes());
        observed_identity(&mut hash, identity);
        bytes(&mut hash, digest.as_bytes());
    }
    Ok(hash.finalize().into())
}

fn bytes(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

fn observed_identity(hash: &mut Sha256, value: &ObservedIdentity) {
    hash.update(value.device.to_le_bytes());
    hash.update(value.inode.to_le_bytes());
    hash.update(value.uid.to_le_bytes());
    hash.update(value.gid.to_le_bytes());
    hash.update(value.mode.to_le_bytes());
    hash.update(value.links.to_le_bytes());
    hash.update(value.size.to_le_bytes());
    hash.update(value.modified.0.to_le_bytes());
    hash.update(value.modified.1.to_le_bytes());
    hash.update(value.changed.0.to_le_bytes());
    hash.update(value.changed.1.to_le_bytes());
}

fn observed_file(hash: &mut Sha256, value: &ObservedEntry) -> Result<(), InstallError> {
    use std::os::unix::ffi::OsStrExt;
    let crate::ObservedContent::File { sha256 } = &value.content else {
        return Err(unverified());
    };
    bytes(hash, value.path.as_os_str().as_bytes());
    observed_identity(hash, &value.identity);
    bytes(hash, sha256.as_bytes());
    Ok(())
}

fn selector(hash: &mut Sha256, value: &Selector) {
    bytes(hash, value.id.as_bytes());
    observed_identity(hash, &value.identity);
}

fn cloexec(fd: RawFd) -> Result<(), InstallError> {
    // SAFETY: fcntl acts only on an owned, live native descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(unverified());
    }
    Ok(())
}

// Ancillary records must be suitably aligned for either native cmsghdr.
// A bounded receive buffer can collect or safely refuse unexpected extras;
// the kernel discards undisclosed rights when MSG_CTRUNC is raised.
#[repr(align(16))]
struct Control([u8; 4096]);

fn send_right(
    channel: RawFd,
    message: &[u8; MESSAGE_BYTES],
    root: RawFd,
) -> Result<(), InstallError> {
    send_message(channel, message, &[root])
}

fn send_message(channel: RawFd, message: &[u8], rights: &[RawFd]) -> Result<(), InstallError> {
    let mut iov = libc::iovec {
        iov_base: message.as_ptr().cast_mut().cast(),
        iov_len: message.len(),
    };
    let mut control = Control([0; 4096]);
    let payload = u32::try_from(std::mem::size_of_val(rights)).map_err(|_| unverified())?;
    if rights.is_empty() || payload as usize > control.0.len() {
        return Err(unverified());
    }
    // SAFETY: the payload is bounded by the control buffer, leaving
    // CMSG_SPACE's native alignment arithmetic well within c_uint.
    let length = unsafe { libc::CMSG_SPACE(payload) };
    if length as usize > control.0.len() {
        return Err(unverified());
    }
    // SAFETY: zero initialization is valid for msghdr, and the live
    // aligned buffer and iovec outlive this bounded native sendmsg call.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.0.as_mut_ptr().cast();
    header.msg_controllen = length as _;
    // SAFETY: the buffer has at least CMSG_SPACE(payload) initialized
    // bytes, and SCM_RIGHTS carries the live borrowed native fd(s).
    let sent = unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&header);
        if cmsg.is_null() {
            return Err(unverified());
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(payload) as _;
        let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
        for (index, fd) in rights.iter().enumerate() {
            std::ptr::write_unaligned(data.add(index), *fd);
        }
        libc::sendmsg(channel, &header, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
    };
    if sent != message.len() as isize {
        return Err(unverified());
    }
    Ok(())
}

fn receive_right(channel: RawFd, message: &mut [u8; MESSAGE_BYTES]) -> Result<File, InstallError> {
    let (count, mut rights) = receive_message(channel, message)?;
    if count != MESSAGE_BYTES || rights.len() != 1 {
        return Err(unverified());
    }
    let mut extra = [0u8; 1];
    let (tail, extra_rights) = receive_message(channel, &mut extra)?;
    if tail != 0 || !extra_rights.is_empty() {
        return Err(unverified());
    }
    let root = rights.pop().ok_or_else(unverified)?;
    if !root.metadata().map_err(|_| unverified())?.is_dir() {
        return Err(unverified());
    }
    Ok(root)
}

#[allow(
    clippy::unnecessary_cast,
    reason = "native cmsghdr size fields differ on macOS and Linux"
)]
fn receive_message(channel: RawFd, bytes: &mut [u8]) -> Result<(usize, Vec<File>), InstallError> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut control = Control([0; 4096]);
    // SAFETY: zero initialization is valid, both supplied buffers are
    // live and sized for exactly their declared lengths.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.0.as_mut_ptr().cast();
    header.msg_controllen = control.0.len() as _;
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    #[cfg(target_os = "macos")]
    let flags = libc::MSG_DONTWAIT;
    let count = unsafe { libc::recvmsg(channel, &mut header, flags) };
    if count < 0 {
        return Err(unverified());
    }
    let mut files = Vec::new();
    let mut valid = header.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) == 0;
    let mut rights_messages = 0;
    // SAFETY: recvmsg produced native ancillary structures; all reads
    // are checked against the actual returned control-buffer bounds.
    // Take ownership of every delivered SCM_RIGHTS fd, including extras
    // in a refused message, so all such descriptors are closed on error.
    unsafe {
        let used = header.msg_controllen as usize;
        if used > control.0.len() {
            return Err(unverified());
        }
        let base = control.0.as_ptr() as usize;
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            let offset = (cmsg as usize).checked_sub(base).ok_or_else(unverified)?;
            let minimum = libc::CMSG_LEN(0) as usize;
            if offset.checked_add(minimum).is_none_or(|end| end > used) {
                return Err(unverified());
            }
            let length = (*cmsg).cmsg_len as usize;
            if length < minimum || offset.checked_add(length).is_none_or(|end| end > used) {
                return Err(unverified());
            }
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                rights_messages += 1;
                let payload = length - minimum;
                let width = std::mem::size_of::<RawFd>();
                valid &= payload.is_multiple_of(width);
                for index in 0..(payload / width) {
                    let fd =
                        std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>().add(index));
                    if fd < 0 {
                        valid = false;
                        continue;
                    }
                    let file = File::from_raw_fd(fd);
                    valid &= cloexec(fd).is_ok();
                    files.push(file);
                }
            } else {
                valid = false;
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
    }
    if !valid || rights_messages > 1 || (rights_messages == 1 && files.len() != 1) {
        return Err(unverified());
    }
    Ok((count as usize, files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_restart_origin_rejects_malformed_rights_without_native_hold_leak() {
        // Match the real prehost handoff boundary: no other test thread
        // may spawn while the receiving process sets native CLOEXEC on
        // newly delivered rights (macOS has no atomic recvmsg flag).
        const CHILD: &str = "SVODE_TEST_HISTORICAL_ORIGIN_MALFORMED_CHILD";
        let name = format!(
            "{}::historical_restart_origin_rejects_malformed_rights_without_native_hold_leak",
            module_path!().split_once("::").unwrap().1
        );
        if std::env::var(CHILD).as_deref() != Ok(&name) {
            assert!(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &name, "--include-ignored"])
                    .env(CHILD, &name)
                    .status()
                    .unwrap()
                    .success()
            );
            return;
        }
        for malformed in [
            "extra rights",
            "extra message",
            "missing eof",
            "short message",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = File::open(dir.path()).unwrap();
            root.lock_shared().unwrap();
            let competing = File::open(dir.path()).unwrap();
            let (sender, receiver) = UnixStream::pair().unwrap();
            let message = [0; MESSAGE_BYTES]; // synthetic test-only payload
            let fd = root.as_raw_fd();
            match malformed {
                "extra rights" => send_message(sender.as_raw_fd(), &message, &[fd, fd]).unwrap(),
                "extra message" => {
                    send_right(sender.as_raw_fd(), &message, fd).unwrap();
                    send_right(sender.as_raw_fd(), &message, fd).unwrap();
                }
                "short message" => send_message(sender.as_raw_fd(), &message[..1], &[fd]).unwrap(),
                _ => send_right(sender.as_raw_fd(), &message, fd).unwrap(),
            }
            drop(root);
            assert!(matches!(
                competing.try_lock(),
                Err(TryLockError::WouldBlock)
            ));
            let sender = if malformed == "missing eof" {
                Some(sender)
            } else {
                drop(sender);
                None
            };
            let mut received = [0; MESSAGE_BYTES];
            assert!(
                receive_right(receiver.as_raw_fd(), &mut received).is_err(),
                "{malformed}"
            );
            // The native rights actually delivered to recvmsg must be
            // closed on every error; a live transferred lock would fail
            // this independent EX acquisition. Closing only the channel
            // would not close accidentally leaked already-received rights.
            competing.try_lock().unwrap();
            drop((sender, receiver, competing));
        }
    }
}

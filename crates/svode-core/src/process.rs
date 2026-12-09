//! Process trees: a child process together with everything it starts, ended
//! as one. Agent connections and the bounded Git calls run their processes
//! this way (DF-218, DF-365, DF-370).

use std::io;
use std::process::ExitStatus;
use std::sync::{Arc, Weak};

use tokio::process::{Child, Command};

pub mod execution_scope;
pub mod native_sources;
use execution_scope::ExecutionScopeWitness;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use native_sources::{
    NativeExecutableSource, NativeProcessObservation, observe_same_account_process,
};

#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// A child process together with the descendants it starts: the leader of
/// its own process group on Unix, in a Job Object that ends its processes
/// when closed on Windows. Killing or dropping the tree ends all of them,
/// except a process that left the group or Job itself (DF-218 R1, R6).
pub struct ProcessTree {
    child: Child,
    signal: Arc<TreeSignal>,
    execution_scope: Option<ExecutionScopeWitness>,
    #[cfg(target_os = "linux")]
    linux_scope: Option<execution_scope::LinuxScopeHandle>,
}

/// Kills every process of one tree at once: its group, while the unreaped
/// root's pid still names it, on Unix; its Job on Windows.
struct TreeSignal {
    /// The root's pid until the root may be reaped, so that a reused pid is
    /// never signalled. Held only for the signal itself.
    #[cfg(unix)]
    group: std::sync::Mutex<Option<u32>>,
    #[cfg(windows)]
    job: job::Job,
}

impl TreeSignal {
    fn kill(&self) {
        #[cfg(unix)]
        if let Some(group) = *self.group() {
            unix::kill_group(group);
        }
        #[cfg(windows)]
        self.job.terminate();
    }

    /// Kills the group one last time before the root may be reaped; later
    /// kills do nothing.
    #[cfg(unix)]
    fn release(&self) {
        if let Some(group) = self.group().take() {
            unix::kill_group(group);
        }
    }

    /// The group even after a panic elsewhere, for a host that stops its
    /// agents on that path.
    #[cfg(unix)]
    fn group(&self) -> std::sync::MutexGuard<'_, Option<u32>> {
        self.group
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Kills a tree without its owner: synchronous, without waiting for any
/// process and without a lock a task holds across an await, so a host can
/// stop its agents from a thread that must not wait (DF-365 R4). It does
/// nothing once the tree is gone.
#[derive(Clone)]
pub struct TreeStop(Weak<TreeSignal>);

impl TreeStop {
    /// Sends the kill to the root and its descendants and returns at once;
    /// the owner still collects the root.
    pub fn kill(&self) {
        if let Some(signal) = self.0.upgrade() {
            signal.kill();
        }
    }
}

/// Sampled native root evidence from the existing tree's owned child.
/// It keeps neither the process nor its owner alive. A changed native
/// generation or loaded image refuses; an unseen same-image exec is not
/// certified absent. This is not evidence of unique work or cessation.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone)]
pub struct ProcessTreeRootObservation {
    tree: Weak<TreeSignal>,
    process: NativeProcessObservation,
    image: NativeExecutableSource,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ProcessTreeRootObservation {
    /// Equality of sampled root generations, not session attribution.
    /// Currentness still requires the actual owning ProcessTree.
    pub fn same_root_generation(&self, other: &Self) -> bool {
        self.tree.ptr_eq(&other.tree) && self.process == other.process && self.image == other.image
    }

    /// Sample the existing bounded native ancestry relation to this exact
    /// root. This is not a proof that the owning tree or its turn is live;
    /// the actual owner must recheck those on both sides of this observation.
    pub fn has_current_peer_ancestry(&self, peer: &NativeProcessObservation) -> bool {
        peer.has_current_ancestor(&self.process)
    }
}

impl ProcessTree {
    /// Spawns `command` as the root of a new tree, without a console window
    /// on Windows.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        Self::start(command, false, false)
    }

    /// [`Self::spawn`] in a new session on Unix, so that nothing of the tree
    /// has a controlling terminal: a process that would read one, such as
    /// SSH asking for a passphrase, fails at once instead of stopping in a
    /// background group, and the signals of the terminal reach only the
    /// owner (DF-370 R3). On Windows it is [`Self::spawn`], whose processes
    /// have no console either.
    pub fn spawn_without_terminal(command: &mut Command) -> io::Result<Self> {
        Self::start(command, true, false)
    }

    fn start(command: &mut Command, new_session: bool, hold_start: bool) -> io::Result<Self> {
        command.kill_on_drop(true);
        #[cfg(unix)]
        {
            let _ = hold_start; // Unix gates are in the prepared command.
            if new_session {
                // SAFETY: `setsid` is async-signal-safe and touches no memory
                // of the parent. A session leader also leads its own group.
                unsafe {
                    command.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            } else {
                command.process_group(0);
            }
            let child = command.spawn()?;
            let signal = Arc::new(TreeSignal {
                group: std::sync::Mutex::new(child.id()),
            });
            Ok(Self {
                child,
                signal,
                execution_scope: None,
                #[cfg(target_os = "linux")]
                linux_scope: None,
            })
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

            let _ = new_session;
            // Suspended until it is in the Job, so nothing it starts escapes.
            command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
            let mut child = command.spawn()?;
            match job::Job::new().and_then(|job| {
                job.assign(&child)?;
                if !hold_start {
                    job::resume(&child)?;
                }
                Ok(job)
            }) {
                Ok(job) => Ok(Self {
                    child,
                    signal: Arc::new(TreeSignal { job }),
                    execution_scope: None,
                }),
                Err(error) => {
                    let _ = child.start_kill();
                    Err(error)
                }
            }
        }
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Observes the actual live root of this tree, not a caller-supplied
    /// PID or its launch description. The tree's child remains owned and
    /// unreaped during the sample. Unknown native evidence refuses.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn observe_root_generation(&self) -> Option<ProcessTreeRootObservation> {
        let child = self.child.id()?;
        if *self.signal.group() != Some(child) {
            return None;
        }
        let pid = libc::pid_t::try_from(child).ok()?;
        let process = observe_same_account_process(pid)?;
        // SAFETY: this is the actual observing process, not a supplied PID.
        let parent = observe_same_account_process(unsafe { libc::getpid() })?;
        if process.process_group() != pid || !process.is_direct_child_of(&parent) {
            return None;
        }
        let image = NativeExecutableSource::observe_loaded(&process)?;
        process.is_current().then(|| ProcessTreeRootObservation {
            tree: Arc::downgrade(&self.signal),
            process,
            image,
        })
    }

    /// Recheck this same actual tree and root image/generation.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn is_current_root_generation(&self, observed: &ProcessTreeRootObservation) -> bool {
        observed.tree.ptr_eq(&Arc::downgrade(&self.signal))
            && self
                .observe_root_generation()
                .is_some_and(|current| observed.same_root_generation(&current))
    }

    pub fn execution_scope(&self) -> Option<&ExecutionScopeWitness> {
        self.execution_scope.as_ref()
    }

    /// A handle that kills this tree without its owner.
    pub fn stop(&self) -> TreeStop {
        TreeStop(Arc::downgrade(&self.signal))
    }

    /// Resolves once the root has exited, even while a descendant holds its
    /// pipes (DF-218 R2). It never collects the root's status, so on Unix
    /// the root stays unreaped and keeps naming its group until `kill`; on
    /// Windows it holds a duplicate of the root's handle until the root
    /// exits. A root already collected is never reported.
    pub fn root_exit(&self) -> impl Future<Output = ()> + Send + 'static {
        #[cfg(unix)]
        let root = self.child.id();
        #[cfg(windows)]
        let root = self.child.raw_handle().and_then(|raw| {
            // SAFETY: the handle stays open while `self.child` lives, which
            // outlasts this call.
            unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(raw) }
                .try_clone_to_owned()
                .ok()
        });
        async move {
            match root {
                #[cfg(unix)]
                Some(pid) => unix::exited(pid).await,
                #[cfg(windows)]
                Some(handle) => job::exited(handle).await,
                None => std::future::pending().await,
            }
        }
    }

    /// Non-blocking counterpart of `wait` for owners which poll process
    /// readiness. On Unix keep the root waitable until its group is killed,
    /// so a reused pid cannot be signalled.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        {
            if let Some(pid) = self.child.id() {
                if !unix::has_exited(pid) {
                    return Ok(None);
                }
                self.kill_descendants();
            }
            self.child.try_wait()
        }
        #[cfg(windows)]
        {
            let status = self.child.try_wait()?;
            if status.is_some() {
                self.kill_descendants();
                self.observe_job_cessation();
            }
            Ok(status)
        }
    }

    /// Kills every process of the tree and waits for the root.
    pub async fn kill(mut self) {
        if let Some(scope) = &self.execution_scope {
            scope.end_preparation();
        }
        let group = self.child.id();
        let scope_empty = self.stop_execution_scope().await;
        self.kill_descendants();
        let _ = self.child.start_kill();
        let reaped = if self.execution_scope.is_some() {
            // Closing a scoped provider must not hang indefinitely on a
            // kernel-stalled process. Timeout leaves its witness unknown.
            tokio::time::timeout(std::time::Duration::from_secs(5), self.child.wait())
                .await
                .is_ok_and(|result| result.is_ok())
        } else {
            self.child.wait().await.is_ok()
        };
        if reaped {
            self.observe_execution_cessation(group, scope_empty).await;
        }
    }

    async fn stop_execution_scope(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(scope) = &self.execution_scope {
            return scope.stop_linux_scope(self.linux_scope.as_ref()).await;
        }
        false
    }

    async fn observe_execution_cessation(&self, _group: Option<u32>, _scope_empty: bool) {
        #[cfg(unix)]
        if let Some(scope) = &self.execution_scope {
            use execution_scope::ExecutionScopeKind;
            let confirmed = match scope.observation().kind {
                ExecutionScopeKind::UnixBootOnly => {
                    if let Some(group) = _group {
                        let deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_secs(2);
                        loop {
                            match unix::group_absent(group) {
                                Ok(true) => break true,
                                Ok(false) if tokio::time::Instant::now() < deadline => {
                                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                }
                                _ => break false,
                            }
                        }
                    } else {
                        false
                    }
                }
                ExecutionScopeKind::LinuxSystemd(_) => _scope_empty,
                ExecutionScopeKind::WindowsJob => false,
            };
            if confirmed {
                scope.confirm();
            }
        }
        #[cfg(windows)]
        if self.execution_scope.is_some() {
            // TerminateJobObject is asynchronous. Root exit alone cannot
            // prove that its separately running descendants have ended.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while !self.observe_job_cessation() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }

    #[cfg(windows)]
    fn observe_job_cessation(&self) -> bool {
        let Some(scope) = &self.execution_scope else {
            return false;
        };
        if self
            .signal
            .job
            .active_processes()
            .is_ok_and(|count| count == 0)
        {
            scope.confirm();
            true
        } else {
            false
        }
    }

    /// Waits for the root to exit, then kills what is left of the tree and
    /// collects the root's status. Dropped before that, it leaves the tree
    /// whole to its owner.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let group = self.child.id();
        self.root_exit().await;
        let scope_empty = self.stop_execution_scope().await;
        self.kill_descendants();
        let status = self.child.wait().await?;
        self.observe_execution_cessation(group, scope_empty).await;
        Ok(status)
    }

    /// Kills the group or Job while the root's id still names it: an
    /// unreaped root keeps its pid, and with it its group, from reuse. The
    /// root is reaped only after this, by `kill` or `kill_on_drop`.
    fn kill_descendants(&mut self) {
        #[cfg(unix)]
        self.signal.release();
        #[cfg(windows)]
        self.signal.kill();
    }
}

impl Drop for ProcessTree {
    /// The root ends through `kill_on_drop`, the rest of a Job when its
    /// last handle closes, the rest of a group here.
    fn drop(&mut self) {
        if let Some(scope) = &self.execution_scope {
            scope.end_preparation();
        }
        #[cfg(unix)]
        self.kill_descendants();
    }
}

#[cfg(unix)]
mod unix {
    use std::io;

    use tokio::signal::unix::{SignalKind, signal};

    /// Kills every process of group `group`.
    pub(super) fn kill_group(group: u32) {
        // SAFETY: `killpg` only sends a signal; the group exists while its
        // unreaped leader does.
        unsafe {
            libc::killpg(group as libc::pid_t, libc::SIGKILL);
        }
    }

    /// A read-only check after the exact owned root has been reaped.
    /// Permission errors and other unknown observations do not prove absence.
    pub(super) fn group_absent(group: u32) -> io::Result<bool> {
        let group = libc::pid_t::try_from(group).map_err(io::Error::other)?;
        if group <= 1 {
            return Err(io::Error::other("invalid process group"));
        }
        // SAFETY: signal zero only queries the named process group.
        if unsafe { libc::kill(-group, 0) } == 0 {
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(true)
        } else {
            Err(error)
        }
    }

    /// Waits for child `pid` to exit, looking again on every SIGCHLD.
    pub(super) async fn exited(pid: u32) {
        // Subscribed before the first look, so a later exit is heard.
        let Ok(mut children) = signal(SignalKind::child()) else {
            return std::future::pending().await;
        };
        while !has_exited(pid) {
            if children.recv().await.is_none() {
                return std::future::pending().await;
            }
        }
    }

    /// Whether child `pid` has exited, leaving it a zombie to be collected.
    /// A pid that is no longer a child was collected already.
    pub(super) fn has_exited(pid: u32) -> bool {
        loop {
            // SAFETY: a zeroed `siginfo_t` is valid, and `waitid` only writes
            // it; `WNOWAIT` leaves the child waitable.
            let (result, info) = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let result = libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                );
                (result, info)
            };
            if result == 0 {
                // SAFETY: `waitid` filled the child fields or left them zero.
                return unsafe { info.si_pid() } != 0;
            }
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                error => return error == Some(libc::ECHILD),
            }
        }
    }
}

#[cfg(windows)]
mod job {
    use std::io;
    use std::os::windows::io::{AsRawHandle, OwnedHandle};

    use tokio::process::Child;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    /// A Job Object that ends its processes when its handle closes.
    pub(super) struct Job(HANDLE);

    // SAFETY: a kernel object handle may be used and closed from any thread.
    unsafe impl Send for Job {}
    // SAFETY: `terminate` and `processes` may run on one handle from several
    // threads at once.
    unsafe impl Sync for Job {}

    impl Job {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: null attributes and name create an unnamed Job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `limits` is the structure of this information class and
            // outlives the call.
            let set = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        pub(super) fn assign(&self, child: &Child) -> io::Result<()> {
            let process = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("the process has exited"))?;
            // SAFETY: both handles are open for the duration of the call.
            if unsafe { AssignProcessToJobObject(self.0, process as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn terminate(&self) {
            // SAFETY: the handle is open until drop.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }

        pub(super) fn active_processes(&self) -> io::Result<u32> {
            use windows_sys::Win32::System::JobObjects::{
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
                QueryInformationJobObject,
            };
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: the exact owned Job handle and the properly sized
            // accounting-information output remain live for the query.
            if unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of_val(&info) as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(info.ActiveProcesses)
        }

        #[cfg(test)]
        pub(super) fn processes(&self) -> Vec<u32> {
            use windows_sys::Win32::System::JobObjects::{
                JOBOBJECT_BASIC_PROCESS_ID_LIST, JobObjectBasicProcessIdList,
                QueryInformationJobObject,
            };

            // Room for the header and 64 ids, aligned for the structure.
            let mut buffer = [0usize; 66];
            // SAFETY: the buffer is large enough and aligned for the list.
            unsafe {
                let list = buffer
                    .as_mut_ptr()
                    .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
                if QueryInformationJobObject(
                    self.0,
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    size_of_val(&buffer) as u32,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Vec::new();
                }
                let count = (*list).NumberOfProcessIdsInList as usize;
                let ids = (&raw const (*list).ProcessIdList).cast::<usize>();
                (0..count).map(|index| *ids.add(index) as u32).collect()
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// Waits for the process of `root` to exit, then closes the handle.
    pub(super) async fn exited(root: OwnedHandle) {
        use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};

        let _ = tokio::task::spawn_blocking(move || {
            // SAFETY: `root` keeps the handle open until it drops after the
            // wait.
            unsafe {
                WaitForSingleObject(root.as_raw_handle() as HANDLE, INFINITE);
            }
        })
        .await;
    }

    /// Resumes the threads of a process started suspended.
    pub(super) fn resume(child: &Child) -> io::Result<()> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the process has exited"))?;
        // SAFETY: the snapshot handle is checked and closed below; each
        // thread handle is checked and closed after use.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry = THREADENTRY32 {
                dwSize: size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let mut resumed = false;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed |= ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            if resumed {
                Ok(())
            } else {
                Err(io::Error::other("the process did not resume"))
            }
        }
    }
}

/// Probes for tests of process trees, here and in the crates that run their
/// processes as trees.
#[cfg(any(test, feature = "test-support"))]
pub mod probes {
    use std::time::{Duration, Instant};

    /// Whether process `pid` still exists, a zombie included.
    #[cfg(unix)]
    pub fn exists(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        let signalled = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        signalled || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    /// Whether process `pid` still runs.
    #[cfg(windows)]
    pub fn exists(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        // SAFETY: the handle is checked and closed after the wait.
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if process.is_null() {
                return false;
            }
            let running = WaitForSingleObject(process, 0) == WAIT_TIMEOUT;
            CloseHandle(process);
            running
        }
    }

    /// Whether process `pid` is gone within a few seconds, for a descendant
    /// that its new parent reaps.
    pub async fn ends(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while exists(pid) {
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    /// Whether process group `group` is gone within a few seconds.
    #[cfg(unix)]
    pub async fn group_ends(group: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // SAFETY: signal 0 only checks that the group has a process.
            let signalled = unsafe { libc::killpg(group as libc::pid_t, 0) } == 0;
            if !signalled && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;
    use std::time::Duration;
    #[cfg(windows)]
    use std::time::Instant;

    use super::probes::{ends, exists};
    use super::*;

    /// A shell that leaves a `sleep` running in the background, with the
    /// pid of the `sleep` from its first stdout line.
    #[cfg(unix)]
    async fn tree_with_descendant() -> (ProcessTree, Vec<u32>) {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 600 & echo $!; wait"])
            .stdout(Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let stdout = tree.child().stdout.take().unwrap();
        let line = BufReader::new(stdout).lines().next_line().await.unwrap();
        (tree, vec![line.unwrap().trim().parse().unwrap()])
    }

    /// A shell that keeps a `ping` of its own running, with the pids of the
    /// Job once the `ping` is in it.
    #[cfg(windows)]
    async fn tree_with_descendant() -> (ProcessTree, Vec<u32>) {
        let mut command = Command::new("cmd");
        command
            .args(["/d", "/c", "ping -n 600 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let tree = ProcessTree::spawn(&mut command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let processes = tree.signal.job.processes();
            if processes.len() >= 2 {
                return (tree, processes);
            }
            assert!(Instant::now() < deadline, "the shell starts its ping");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A shell that leaves a `sleep` running without its pipes and exits,
    /// with the pid of the `sleep`; the root is not waited for yet.
    #[cfg(unix)]
    async fn exited_root_with_descendant() -> (ProcessTree, Vec<u32>) {
        use tokio::io::AsyncReadExt;

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 600 </dev/null >/dev/null 2>&1 & echo $!"])
            .stdout(Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let mut output = String::new();
        // EOF: the shell has exited.
        let mut stdout = tree.child().stdout.take().unwrap();
        stdout.read_to_string(&mut output).await.unwrap();
        (tree, vec![output.trim().parse().unwrap()])
    }

    /// A shell that starts a `ping` of its own and exits, with the pid of
    /// the `ping` left in the Job.
    #[cfg(windows)]
    async fn exited_root_with_descendant() -> (ProcessTree, Vec<u32>) {
        let mut command = Command::new("cmd");
        command
            .args(["/d", "/c", "start /b ping -n 600 127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let root = tree.child().id().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let processes = tree.signal.job.processes();
            if !processes.is_empty() && !processes.contains(&root) {
                return (tree, processes);
            }
            assert!(Instant::now() < deadline, "the shell exits after its ping");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A shell that leaves a silent `sleep` holding its stdin and stdout and
    /// exits, with the pid of the `sleep`; the pipes stay with the root's
    /// handle, open at both ends.
    #[cfg(unix)]
    async fn exiting_root_with_descendant_on_its_pipes() -> (ProcessTree, Vec<u32>) {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut command = Command::new("/bin/sh");
        command
            // An asynchronous list reads /dev/null unless given fd 3.
            .args(["-c", "exec 3<&0; sleep 600 <&3 3<&- & echo $!"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let mut stdout = BufReader::new(tree.child().stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).await.unwrap();
        tree.child().stdout = Some(stdout.into_inner());
        (tree, vec![line.trim().parse().unwrap()])
    }

    /// A shell that starts a `ping` on its pipes and exits, with the pid of
    /// the `ping` once it is in the Job.
    #[cfg(windows)]
    async fn exiting_root_with_descendant_on_its_pipes() -> (ProcessTree, Vec<u32>) {
        let mut command = Command::new("cmd");
        command
            .args(["/d", "/c", "start /b ping -n 600 127.0.0.1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut command).unwrap();
        let root = tree.child().id().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let descendants: Vec<u32> = tree
                .signal
                .job
                .processes()
                .into_iter()
                .filter(|pid| *pid != root)
                .collect();
            if !descendants.is_empty() {
                return (tree, descendants);
            }
            assert!(Instant::now() < deadline, "the shell starts its ping");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn the_exit_of_a_root_whose_descendant_holds_its_pipes_is_heard_before_it_is_collected() {
        let (mut tree, descendants) = exiting_root_with_descendant_on_its_pipes().await;
        let root = tree.child().id().unwrap();
        tokio::time::timeout(Duration::from_secs(5), tree.root_exit())
            .await
            .expect("the exit of the root is heard");
        // Still a zombie, so its pid keeps naming its group until the kill.
        #[cfg(unix)]
        assert!(exists(root));
        for pid in &descendants {
            assert!(exists(*pid), "process {pid} keeps the pipes open");
        }
        tree.kill().await;
        assert!(!exists(root));
        for pid in descendants {
            assert!(ends(pid).await, "process {pid} of the tree still runs");
        }
    }

    #[tokio::test]
    async fn polling_an_exited_root_reaps_it_and_ends_its_descendants() {
        let (mut tree, descendants) = exited_root_with_descendant().await;
        let root = tree.child().id().unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = tree.try_wait().unwrap() {
                break status;
            }
            assert!(tokio::time::Instant::now() < deadline, "root did not exit");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(status.success());
        assert!(!exists(root));
        for pid in descendants {
            assert!(ends(pid).await, "descendant still runs");
        }
        assert!(tree.try_wait().unwrap().unwrap().success());
    }

    #[tokio::test]
    async fn a_running_root_is_not_heard_as_exited() {
        let (tree, _) = tree_with_descendant().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), tree.root_exit())
                .await
                .is_err()
        );
        tree.kill().await;
    }

    #[tokio::test]
    async fn killing_a_tree_whose_root_exited_ends_its_descendants_and_waits_for_the_root() {
        let (mut tree, descendants) = exited_root_with_descendant().await;
        let root = tree.child().id().unwrap();
        tree.kill().await;
        assert!(!exists(root));
        for pid in descendants {
            assert!(ends(pid).await, "process {pid} of the tree still runs");
        }
    }

    #[tokio::test]
    async fn killing_a_tree_ends_its_descendants_and_waits_for_the_root() {
        let (mut tree, descendants) = tree_with_descendant().await;
        let root = tree.child().id().unwrap();
        tree.kill().await;
        // Reaped by the kill itself, not left a zombie.
        assert!(!exists(root));
        for pid in descendants {
            assert!(ends(pid).await, "process {pid} of the tree still runs");
        }
    }

    #[tokio::test]
    async fn dropping_a_tree_ends_its_descendants() {
        let (tree, descendants) = tree_with_descendant().await;
        drop(tree);
        for pid in descendants {
            assert!(ends(pid).await, "process {pid} of the tree still runs");
        }
    }

    #[tokio::test]
    async fn a_stop_ends_the_whole_tree_at_once_while_its_owner_waits() {
        let (mut tree, descendants) = tree_with_descendant().await;
        let root = tree.child().id().unwrap();
        tree.stop().kill();
        tokio::time::timeout(Duration::from_secs(5), tree.root_exit())
            .await
            .expect("the root ends");
        for pid in &descendants {
            assert!(ends(*pid).await, "process {pid} of the tree still runs");
        }
        // Not collected by the stop: still a zombie for its owner.
        #[cfg(unix)]
        assert!(exists(root));
        tree.kill().await;
        assert!(!exists(root));
    }

    #[tokio::test]
    async fn a_stop_does_nothing_once_its_tree_is_gone() {
        let (tree, _) = tree_with_descendant().await;
        let stop = tree.stop();
        tree.kill().await;
        assert!(stop.0.upgrade().is_none());
        stop.kill();
    }

    #[tokio::test]
    async fn a_command_that_cannot_start_leaves_no_tree() {
        let mut command = Command::new("svode-no-such-agent");
        assert!(ProcessTree::spawn(&mut command).is_err());
        let mut command = Command::new("svode-no-such-agent");
        assert!(ProcessTree::spawn_without_terminal(&mut command).is_err());
    }

    #[tokio::test]
    async fn waiting_for_a_tree_collects_the_status_of_its_root_and_ends_what_it_left() {
        let (mut tree, descendants) = exited_root_with_descendant().await;
        let root = tree.child().id().unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), tree.wait())
            .await
            .expect("the root has exited")
            .unwrap();
        assert!(status.success());
        assert!(!exists(root));
        for pid in descendants {
            assert!(ends(pid).await, "process {pid} of the tree still runs");
        }
    }

    #[tokio::test]
    async fn waiting_for_a_running_root_can_be_given_up_and_the_tree_killed() {
        let (mut tree, descendants) = tree_with_descendant().await;
        let root = tree.child().id().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), tree.wait())
                .await
                .is_err()
        );
        tree.kill().await;
        assert!(!exists(root));
        for pid in descendants {
            assert!(ends(pid).await, "process {pid} of the tree still runs");
        }
    }

    /// The root leads a session of its own, without the terminal of the
    /// owner, and the tree still ends as a whole.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tree_without_a_terminal_leads_a_session_of_its_own() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 600 & echo $!; wait"])
            .stdout(Stdio::piped());
        let mut tree = ProcessTree::spawn_without_terminal(&mut command).unwrap();
        let root = tree.child().id().unwrap();
        let stdout = tree.child().stdout.take().unwrap();
        let line = BufReader::new(stdout).lines().next_line().await.unwrap();
        let descendant: u32 = line.unwrap().trim().parse().unwrap();
        // SAFETY: `getsid` only reads the session of a process.
        let (session, own) = unsafe { (libc::getsid(root as libc::pid_t), libc::getsid(0)) };
        assert_eq!(session, root as libc::pid_t);
        assert_ne!(session, own);
        tree.kill().await;
        assert!(!exists(root));
        assert!(ends(descendant).await, "the descendant still runs");
    }
}

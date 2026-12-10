//! Prepared execution scopes of the existing ProcessTree owner. None of the
//! observations here are permission to settle a Routine run or to start a
//! second one. That authority belongs to the accepting host and its store.

use std::ffi::OsStr;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use uuid::Uuid;

use super::ProcessTree;

#[cfg(any(target_os = "linux", test))]
mod linux_scope;
#[cfg(target_os = "linux")]
pub(super) use linux_scope::LinuxScopeHandle;

/// A one-shot plan generated before admission. The accepting host can bind
/// this identity to its durable work record before preparing the process.
/// It cannot be recreated from a caller-supplied UUID.
pub struct ExecutionScopePlan(Uuid);

impl Default for ExecutionScopePlan {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionScopePlan {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn id(&self) -> Uuid {
        self.0
    }

    /// Construct the actual launch command, preserving argv boundaries. On
    /// Unix the shell is a fixed pre-exec gate; the agent program and its
    /// arguments are positional parameters, never interpreted as shell text.
    /// On Windows the root is created suspended and assigned to its Job
    /// before becoming runnable.
    pub fn command(self, program: &OsStr, args: &[String]) -> PreparedExecutionCommand {
        #[cfg(target_os = "linux")]
        {
            // A host without a systemd user manager uses the same pre-exec
            // gate in a native process group. Select before starting any
            // process; a failed attempted scope launch is never retried.
            if !linux_scope::manager_available() {
                let mut command = Command::new("/bin/sh");
                command
                    .args(["-c", UNIX_GATE, "svode-execution-scope"])
                    .arg(program)
                    .args(args);
                return PreparedExecutionCommand {
                    plan: self,
                    command,
                    systemd: false,
                };
            }
            let mut command = Command::new("/usr/bin/systemd-run");
            // The scope launcher must pass the gate and agent argv
            // verbatim; systemd's default environment expansion would
            // otherwise reinterpret even positional shell arguments.
            command
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "--expand-environment=no",
                    "--unit",
                ])
                .arg(linux_scope::unit_name(self.0))
                .args([
                    "--property=KillMode=control-group",
                    "--property=SendSIGKILL=yes",
                    "--property=TimeoutStopSec=3s",
                    "--property=Delegate=no",
                    "--",
                    "/bin/sh",
                    "-c",
                    UNIX_GATE,
                    "svode-execution-scope",
                ])
                .arg(program)
                .args(args);
            PreparedExecutionCommand {
                plan: self,
                command,
                systemd: true,
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", UNIX_GATE, "svode-execution-scope"])
                .arg(program)
                .args(args);
            PreparedExecutionCommand {
                plan: self,
                command,
            }
        }
        #[cfg(windows)]
        {
            let mut command = Command::new(program);
            command.args(args);
            PreparedExecutionCommand {
                plan: self,
                command,
            }
        }
    }
}

pub struct PreparedExecutionCommand {
    plan: ExecutionScopePlan,
    command: Command,
    #[cfg(target_os = "linux")]
    systemd: bool,
}

impl PreparedExecutionCommand {
    pub fn configure(&mut self) -> &mut Command {
        &mut self.command
    }

    /// Prepare but do not execute the agent program. The scoped variant of
    /// ProcessTree uses the same process owner and can be activated only
    /// once by consuming the returned preparation. No ACP input can go to
    /// the process before the host's exact binding has been committed.
    pub async fn prepare(mut self) -> io::Result<PreparedExecutionTree> {
        use std::process::Stdio;

        self.command.stdin(Stdio::piped());
        let mut tree = ProcessTree::start(&mut self.command, false, true)?;
        #[cfg(target_os = "linux")]
        let kind = if self.systemd {
            match linux_scope::observe_live(self.plan.id(), &mut tree).await {
                Ok((scope, handle)) => {
                    tree.linux_scope = Some(handle);
                    ExecutionScopeKind::LinuxSystemd(scope)
                }
                Err(error) => {
                    tree.kill().await;
                    return Err(error);
                }
            }
        } else {
            ExecutionScopeKind::UnixBootOnly
        };
        #[cfg(all(unix, not(target_os = "linux")))]
        let kind = ExecutionScopeKind::UnixBootOnly;
        #[cfg(windows)]
        let kind = ExecutionScopeKind::WindowsJob;

        let witness = ExecutionScopeWitness(Arc::new(ExecutionScopeState {
            observation: ExecutionScopeObservation {
                id: self.plan.id(),
                kind,
            },
            confirmed: AtomicBool::new(false),
            gate_pending: AtomicBool::new(true),
        }));
        tree.execution_scope = Some(witness.clone());
        Ok(PreparedExecutionTree { tree, witness })
    }
}

#[cfg(unix)]
const UNIX_GATE: &str =
    r#"IFS= read -r svode_gate && [ "$svode_gate" = svode-start ] || exit 125; exec "$@""#;

/// The typed observation of the exact scope established before executing an
/// external program. Persist only as operational evidence from the actual
/// process owner, never from an untrusted input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExecutionScopeObservation {
    pub id: Uuid,
    pub kind: ExecutionScopeKind,
}

impl ExecutionScopeObservation {
    pub fn valid(&self) -> bool {
        if self.id.is_nil() {
            return false;
        }
        match &self.kind {
            ExecutionScopeKind::WindowsJob | ExecutionScopeKind::UnixBootOnly => true,
            ExecutionScopeKind::LinuxSystemd(scope) => scope.valid_for(self.id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionScopeKind {
    WindowsJob,
    /// Native Unix process group. Its live owner can confirm group cessation;
    /// after owner loss this durable kind still requires bound boot evidence.
    UnixBootOnly,
    LinuxSystemd(LinuxScopeObservation),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LinuxScopeObservation {
    unit: String,
    invocation: String,
    control_group: String,
}

impl LinuxScopeObservation {
    fn valid_for(&self, id: Uuid) -> bool {
        let expected_unit = format!("svode-execution-{}.scope", id.simple());
        self.unit == expected_unit
            && self.invocation.len() == 32
            && self
                .invocation
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && Uuid::parse_str(&self.invocation).is_ok_and(|id| !id.is_nil())
            && self.control_group.starts_with('/')
            && self
                .control_group
                .split('/')
                .all(|part| part != "." && part != "..")
            && self.control_group.rsplit('/').next() == Some(self.unit.as_str())
    }
}

struct ExecutionScopeState {
    observation: ExecutionScopeObservation,
    confirmed: AtomicBool,
    gate_pending: AtomicBool,
}

/// Non-persistable, one-generation proof reader. It retains no process
/// handle, no Job Object, no lease, and cannot transfer scope authority to
/// another connection. Dropping an owner without positive observation
/// never turns this witness into a confirmed cessation.
#[derive(Clone)]
pub struct ExecutionScopeWitness(Arc<ExecutionScopeState>);

impl ExecutionScopeWitness {
    pub fn observation(&self) -> &ExecutionScopeObservation {
        &self.0.observation
    }

    /// Only the still-gated process can be bound to a durable admission.
    pub fn awaiting_activation(&self) -> bool {
        self.0.gate_pending.load(Ordering::Acquire)
    }

    pub(super) fn end_preparation(&self) {
        self.0.gate_pending.store(false, Ordering::Release);
    }

    pub fn confirmed_cessation(&self) -> Option<ConfirmedExecutionCessation> {
        self.0
            .confirmed
            .load(Ordering::Acquire)
            .then(|| ConfirmedExecutionCessation(self.0.clone()))
    }

    pub fn is_same_generation(&self, proof: &ConfirmedExecutionCessation) -> bool {
        Arc::ptr_eq(&self.0, &proof.0)
    }

    pub(super) fn confirm(&self) {
        self.0.confirmed.store(true, Ordering::Release);
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn stop_linux_scope(&self, handle: Option<&LinuxScopeHandle>) -> bool {
        if let (ExecutionScopeKind::LinuxSystemd(scope), Some(handle)) =
            (&self.observation().kind, handle)
        {
            return linux_scope::stop_exact(scope, handle).await;
        }
        false
    }
}

/// Can only be obtained from a positive observation of this exact live
/// process owner's generation. This is not a durable recovery token.
pub struct ConfirmedExecutionCessation(Arc<ExecutionScopeState>);

pub struct PreparedExecutionTree {
    tree: ProcessTree,
    witness: ExecutionScopeWitness,
}

impl PreparedExecutionTree {
    pub fn witness(&self) -> &ExecutionScopeWitness {
        &self.witness
    }

    /// Release the pre-execution gate once the accepting host durably
    /// records this exact observation. Dropping a preparation aborts it.
    pub async fn activate(mut self) -> io::Result<ProcessTree> {
        #[cfg(target_os = "linux")]
        if let ExecutionScopeKind::LinuxSystemd(scope) = &self.witness.observation().kind {
            if !linux_scope::matches_live(scope, &mut self.tree).await {
                self.abort().await;
                return Err(io::Error::other(
                    "the prepared execution scope changed before release",
                ));
            }
        }
        self.witness.end_preparation();
        #[cfg(unix)]
        {
            use tokio::io::AsyncWriteExt;
            let stdin = self
                .tree
                .child()
                .stdin
                .as_mut()
                .ok_or_else(|| io::Error::other("execution gate has no stdin"))?;
            stdin.write_all(b"svode-start\n").await?;
        }
        #[cfg(windows)]
        super::job::resume(self.tree.child())?;
        Ok(self.tree)
    }

    /// Cancel a prepared process without releasing the execution gate.
    pub async fn abort(self) {
        self.tree.kill().await;
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn prepared_gate_does_not_start_the_program_until_release() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("started");
        let plan = ExecutionScopePlan::new();
        let mut command = plan.command(
            OsStr::new("/bin/sh"),
            &[
                "-c".into(),
                "printf '%s' \"$1\" > \"$2\"; read -r line; printf '%s' \"$line\"".into(),
                "agent".into(),
                "not shell; executed".into(),
                marker.to_string_lossy().into_owned(),
            ],
        );
        command.configure().stdout(Stdio::piped());
        let prepared = command.prepare().await.unwrap();
        let witness = prepared.witness().clone();
        assert!(!marker.exists(), "agent started before activation");
        assert!(witness.confirmed_cessation().is_none());
        let mut tree = prepared.activate().await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tree.child()
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"real agent input\n")
            .await
            .unwrap();
        let mut output = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tree.child()
                .stdout
                .as_mut()
                .unwrap()
                .read_to_string(&mut output),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(tree.wait().await.unwrap().success());
        assert_eq!(output, "real agent input");
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "not shell; executed"
        );
        assert!(witness.confirmed_cessation().is_some());
    }

    #[tokio::test]
    async fn active_group_and_unobserved_drop_do_not_prove_cessation() {
        let plan = ExecutionScopePlan::new();
        let prepared = plan
            .command(OsStr::new("/bin/sleep"), &["30".into()])
            .prepare()
            .await
            .unwrap();
        let witness = prepared.witness().clone();
        let mut tree = prepared.activate().await.unwrap();
        let group = tree.child().id().unwrap();
        assert!(!super::super::unix::group_absent(group).unwrap());
        assert!(witness.confirmed_cessation().is_none());
        // ProcessTree drop signals cleanup but has not reaped and observed
        // the original group after root exit.
        drop(tree);
        assert!(witness.confirmed_cessation().is_none());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn live_group_member_across_kill_window_retains_unconfirmed_witness() {
        let plan = ExecutionScopePlan::new();
        let prepared = plan
            .command(OsStr::new("/bin/sleep"), &["30".into()])
            .prepare()
            .await
            .unwrap();
        let witness = prepared.witness().clone();
        let mut tree = prepared.activate().await.unwrap();
        let group = tree.child().id().unwrap();
        let pgid = libc::pid_t::try_from(group).unwrap();

        // Place another process controlled by the same process group and
        // keep it unreaped across kill()'s 2s group_absent observation
        // window so kill(-pgid, 0) observes a non-empty group.
        let mut member = Command::new("/bin/sleep");
        member.arg("30");
        // SAFETY: `setpgid` is async-signal-safe and touches no parent memory.
        unsafe {
            member.pre_exec(move || {
                if libc::setpgid(0, pgid) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut member = member.spawn().unwrap();
        // Wait until the helper has actually joined `pgid` before killing.
        let join_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let member_pid = libc::pid_t::try_from(member.id().unwrap()).unwrap();
        while unsafe { libc::getpgid(member_pid) } != pgid {
            assert!(
                tokio::time::Instant::now() < join_deadline,
                "helper did not join controlled process group"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(!super::super::unix::group_absent(group).unwrap());

        // kill() reaps the root and kills the group, but because `member`
        // remains unreaped in `pgid`, kill(-pgid, 0) does not return ESRCH
        // (macOS reports EPERM for a group with an unreaped zombie), so the
        // witness must stay unconfirmed fail-closed.
        tree.kill().await;
        assert!(
            witness.confirmed_cessation().is_none(),
            "non-empty controlled process group must keep witness unconfirmed"
        );
        assert!(!matches!(super::super::unix::group_absent(group), Ok(true)));

        // Reaping the remaining member clears the process group.
        let _ = member.wait().await.unwrap();
        assert!(super::super::unix::group_absent(group).unwrap());
        // A failed/unconfirmed witness stays unconfirmed permanently.
        assert!(witness.confirmed_cessation().is_none());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn aborted_preparation_never_executes_program() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("started");
        let plan = ExecutionScopePlan::new();
        let mut command = plan.command(
            OsStr::new("/usr/bin/touch"),
            &[marker.to_string_lossy().into_owned()],
        );
        command.configure().stdout(Stdio::null());
        let prepared = command.prepare().await.unwrap();
        let witness = prepared.witness().clone();
        prepared.abort().await;
        assert!(!marker.exists());
        assert!(witness.confirmed_cessation().is_some());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn job_gate_and_positive_cessation_belong_to_only_that_generation() {
        let prepare = || {
            let plan = ExecutionScopePlan::new();
            plan.command(
                OsStr::new("cmd"),
                &["/d".into(), "/c".into(), "ping -n 60 127.0.0.1 >nul".into()],
            )
        };
        let prepared = prepare().prepare().await.unwrap();
        let witness = prepared.witness().clone();
        assert_eq!(prepared.tree.signal.job.active_processes().unwrap(), 1);
        let other = prepare().prepare().await.unwrap();
        let independent = other.witness().clone();
        assert_ne!(witness.observation().id, independent.observation().id);
        let tree = prepared.activate().await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tree.signal.job.active_processes().unwrap() < 2 {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(witness.confirmed_cessation().is_none());
        tree.kill().await;
        let proof = witness
            .confirmed_cessation()
            .expect("observed empty owned Job");
        assert!(witness.is_same_generation(&proof));
        assert!(!independent.is_same_generation(&proof));
        assert_eq!(other.tree.signal.job.active_processes().unwrap(), 1);
        assert!(independent.confirmed_cessation().is_none());
        // Dropping the final process owner initiates KILL_ON_JOB_CLOSE, but
        // has not queried the post-termination accounting information.
        drop(other);
        assert!(independent.confirmed_cessation().is_none());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod native_linux_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "requires an ordinary native Linux account and live systemd user manager"]
    async fn native_gated_scope_has_an_exact_live_invocation_and_confirms_controlled_scope_cessation()
     {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("started");
        let plan = ExecutionScopePlan::new();
        let id = plan.id();
        let literal = "${SVODE_SCOPE_LITERAL} $$ $NOT_A_VARIABLE ${id%%,*}";
        let mut command = plan.command(
            OsStr::new("/bin/sh"),
            &[
                "-c".into(),
                "printf '%s' \"$2\" > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; sleep 30".into(),
                "agent".into(),
                marker.to_string_lossy().into_owned(),
                literal.into(),
            ],
        );
        command
            .configure()
            .env("SVODE_SCOPE_LITERAL", "would-have-expanded");
        let prepared = command.prepare().await.unwrap();
        let witness = prepared.witness().clone();
        assert_eq!(witness.observation().id, id);
        assert!(matches!(
            witness.observation().kind,
            ExecutionScopeKind::LinuxSystemd(_)
        ));
        assert!(!marker.exists());
        let tree = prepared.activate().await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while !marker.exists() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), literal);
        tree.kill().await;
        assert!(witness.confirmed_cessation().is_some());
    }
}

//! Evidence for Desktop's explicit cold launch. Only fixed vocabulary crosses
//! the helper boundary. Neither stderr nor server error strings belong here.
use super::{ChannelError, ControlError, Instant, LocalError};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Launch,
    ProcessStarted,
    Manager,
    Submitted,
    Channel,
    Authenticated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    Timeout,
    ProcessExited,
    Disconnected,
    LaunchFailed,
    ManagerFailed,
    BridgeRefused,
    OwnerUnverified,
    Installation,
    SourceUnverified,
    Downgrade,
    Legacy,
    FirstOpen,
    Updating,
    UpdateHost,
    UpdateClient,
}

impl Cause {
    pub fn installation(code: &str) -> Self {
        match code {
            "INSTALL_IMAGE_CHANGED" | "INSTALL_SOURCE_UNVERIFIED" => Self::SourceUnverified,
            "INSTALL_DOWNGRADE" => Self::Downgrade,
            "INSTALL_LEGACY_DESKTOP" => Self::Legacy,
            "INSTALL_FIRST_OPEN_UNVERIFIED" => Self::FirstOpen,
            "INSTALL_UPDATE_IN_PROGRESS" => Self::Updating,
            _ => Self::Installation,
        }
    }

    pub fn channel(error: &ChannelError) -> Self {
        match error {
            ChannelError::Rejected(svode_protocol::Rejection::IncompatibleGenerations {
                client,
                runtime,
            }) => {
                if runtime.max < client.min {
                    Self::UpdateHost
                } else {
                    Self::UpdateClient
                }
            }
            ChannelError::Rejected(_) => Self::OwnerUnverified,
            _ => Self::Disconnected,
        }
    }

    pub fn local(error: &LocalError) -> Self {
        match error {
            LocalError::WrongPeer | LocalError::UnsafePath(_) | LocalError::UnknownOwner(_) => {
                Self::OwnerUnverified
            }
            _ => Self::Disconnected,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("stage={stage:?}, elapsed={elapsed_ms} ms, cause={cause:?}, exit={exit_code:?}")]
pub struct Failure {
    pub stage: Stage,
    pub elapsed_ms: u64,
    pub cause: Cause,
    pub exit_code: Option<i32>,
}

pub(super) fn failed(
    start: Instant,
    stage: Stage,
    cause: Cause,
    exit_code: Option<i32>,
) -> ControlError {
    ControlError::Startup(Failure {
        stage,
        cause,
        elapsed_ms: start.elapsed().as_millis() as u64,
        exit_code,
    })
}

pub(super) fn describe(start: Instant, stage: Stage, error: ControlError) -> ControlError {
    let cause = match &error {
        ControlError::Timeout(_) => Cause::Timeout,
        ControlError::Channel(e) => Cause::channel(e),
        ControlError::Transport(e) => Cause::local(e),
        ControlError::UnknownOwner | ControlError::Identity(_) | ControlError::MachineChanged => {
            Cause::OwnerUnverified
        }
        ControlError::InstalledSource(_) => Cause::SourceUnverified,
        ControlError::Installation(e) => Cause::installation(e.code),
        ControlError::OwnerUnavailable => Cause::Disconnected,
        _ => return error,
    };
    failed(start, stage, cause, None)
}

#[cfg(unix)]
pub const PREFIX: &[u8] = b"SVODE-START ";

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
pub enum Signal {
    Progress(Stage),
    Failed(Cause),
}

#[cfg(unix)]
pub(super) async fn marker(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    deadline: Instant,
    stage: &mut Stage,
) -> Result<(), Cause> {
    let mut refusal = None;
    let result = tokio::time::timeout_at(
        deadline,
        crate::ssh_bridge::read_preamble(reader, |line| {
            if let Some(bytes) = line.strip_prefix(PREFIX)
                && let Ok(signal) = serde_json::from_slice(bytes)
            {
                match signal {
                    Signal::Progress(progress) => *stage = progress,
                    Signal::Failed(cause) => {
                        refusal = Some(match (*stage, cause) {
                            (Stage::Manager, Cause::BridgeRefused) => Cause::ManagerFailed,
                            _ => cause,
                        });
                        return Err(std::io::ErrorKind::ConnectionAborted.into());
                    }
                }
            }
            Ok(())
        }),
    )
    .await;
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(refusal.unwrap_or(Cause::Disconnected)),
        Err(_) => Err(Cause::Timeout),
    }
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use crate::ssh_bridge::READY_LINE;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, BufReader};

    #[tokio::test]
    async fn desktop_preamble_keeps_the_first_frame_and_rejects_free_form_details() {
        let mut stage = Stage::ProcessStarted;
        let stream = [
            &b"SVODE-START {\"Failed\":\"private stderr\"}\n"[..],
            b"SVODE-START {\"Progress\":\"channel\"}\n",
            READY_LINE,
            b"frame",
        ]
        .concat();
        let mut reader = BufReader::with_capacity(3, stream.as_slice());
        marker(
            &mut reader,
            Instant::now() + Duration::from_secs(2),
            &mut stage,
        )
        .await
        .unwrap();
        assert_eq!(stage, Stage::Channel);
        let mut frame = Vec::new();
        reader.read_to_end(&mut frame).await.unwrap();
        assert_eq!(frame, b"frame");
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_preserves_last_confirmed_stage_and_eof_does_not_prove_server_exit() {
        use tokio::io::AsyncWriteExt;
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut stage = Stage::ProcessStarted;
        let (mut output, input) = tokio::io::duplex(1024);
        output
            .write_all(b"SVODE-START {\"Progress\":\"channel\"}\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(input);
        assert_eq!(
            marker(&mut reader, deadline, &mut stage).await,
            Err(Cause::Timeout)
        );
        assert_eq!(stage, Stage::Channel);
        assert_eq!(Instant::now(), deadline);
        drop(output);
        assert_eq!(
            marker(&mut reader, deadline + Duration::from_secs(1), &mut stage).await,
            Err(Cause::Disconnected)
        );
    }

    #[tokio::test]
    async fn manager_refusal_does_not_wait_for_eof_or_include_stderr() {
        use tokio::io::AsyncWriteExt;
        let (mut output, input) = tokio::io::duplex(1024);
        output.write_all(b"SVODE-START {\"Progress\":\"manager\"}\nsecret\nSVODE-START {\"Failed\":\"bridge_refused\"}\n").await.unwrap();
        let start = Instant::now();
        let mut stage = Stage::ProcessStarted;
        let cause = marker(
            &mut BufReader::new(input),
            start + Duration::from_secs(2),
            &mut stage,
        )
        .await
        .unwrap_err();
        assert_eq!(cause, Cause::ManagerFailed);
        let detail = failed(start, stage, cause, Some(12)).to_string();
        assert!(detail.contains("ManagerFailed") && detail.contains("12"));
        assert!(!detail.contains("secret"));
    }
}

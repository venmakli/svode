//! Run only the installation-selected CLI. Its protocol is independent of
//! Desktop's channel generation and it alone can commit an update decision.

use super::{STATUS_TIMEOUT, SshError};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use svode_runtime::lifecycle::ActiveWork;

#[derive(Debug, Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum UpdateResult {
    Waiting {
        work: Vec<ActiveWork>,
        update_confirmation: String,
    },
    Blocked {
        work: Vec<ActiveWork>,
    },
    Updating,
    CheckStatus,
}

fn unavailable() -> SshError {
    SshError::new(
        "LOCAL_UPDATE_UNAVAILABLE",
        "Could not verify local update status.",
    )
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) async fn selected(confirmation: Option<String>) -> Result<UpdateResult, SshError> {
    let path = tokio::task::spawn_blocking(|| {
        let home = svode_install::effective_home()?;
        let layout = svode_install::Layout::user()?;
        if layout.root() != home.join(".svode") {
            return Err(svode_install::InstallError::new(
                "INSTALL_SOURCE_UNVERIFIED",
                "Installation does not belong to the effective account.",
            ));
        }
        svode_install::select_installed_server(&layout)
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|error| SshError::new(error.code, error.message))?;
    run(&path, confirmation.as_deref()).await
}

async fn run(path: &Path, confirmation: Option<&str>) -> Result<UpdateResult, SshError> {
    let mut command = tokio::process::Command::new(path);
    if let Some(token) = confirmation {
        if token.is_empty() || token.len() > 512 {
            return Err(unavailable());
        }
        command.args(["update", "--confirm", token]);
    } else {
        command.arg("status");
    }
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let output = tokio::time::timeout(
        STATUS_TIMEOUT,
        command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|_| unavailable())?;
    match (confirmation, output.status.code()) {
        (Some(_), Some(0)) if value["outcome"] == "updating" => Ok(UpdateResult::Updating),
        (Some(_), Some(2)) if value["outcome"] == "check_status" => Ok(UpdateResult::CheckStatus),
        (None, Some(0)) | (Some(_), Some(2)) => read_inventory(value),
        _ => Err(unavailable()),
    }
}

fn read_inventory(value: Value) -> Result<UpdateResult, SshError> {
    if value["outcome"] == "not_running" {
        return Ok(UpdateResult::CheckStatus);
    }
    let work = serde_json::from_value(value["work"].clone()).map_err(|_| unavailable())?;
    if !value["shutdownFence"].is_null() || value["stopping"] != false {
        return Ok(UpdateResult::Blocked { work });
    }
    let Some(token) = value["updateConfirmation"]
        .as_str()
        .filter(|s| !s.is_empty())
    else {
        return Ok(UpdateResult::CheckStatus);
    };
    Ok(UpdateResult::Waiting {
        work,
        update_confirmation: token.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refuses_incomplete_or_fenced_inventory_even_with_a_token() {
        for fence in [
            "routine_execution_fenced",
            "routine_startup_recovery_fenced",
        ] {
            assert!(matches!(
                read_inventory(
                    json!({"work":[],"stopping":false,"shutdownFence":fence,"updateConfirmation":"fake"})
                ),
                Ok(UpdateResult::Blocked { .. })
            ));
        }
        assert!(read_inventory(json!({"updateConfirmation":"token","stopping":false})).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incompatible_generation_uses_selected_cli_and_returns_changed_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active server");
        svode_testkit::write_executable(&path, r#"#!/bin/sh
case "$*" in
status) echo '{"protocolGeneration":999,"work":[],"stopping":false,"updateConfirmation":"active:one"}' ;;
"update --confirm active:one") echo '{"work":[{"id":2,"kind":"operation","operation":"sync","address":{"scope":"host"}}],"stopping":false,"updateConfirmation":"active:two"}'; exit 2 ;;
"update --confirm active:fenced") echo '{"work":[],"stopping":false,"shutdownFence":"routine_startup_recovery_fenced"}'; exit 2 ;;
"update --confirm active:two") echo '{"outcome":"updating"}' ;;
*) exit 1 ;;
esac
"#).unwrap();
        let UpdateResult::Waiting {
            update_confirmation,
            ..
        } = run(&path, None).await.unwrap()
        else {
            panic!()
        };
        let UpdateResult::Waiting {
            work,
            update_confirmation,
        } = run(&path, Some(&update_confirmation)).await.unwrap()
        else {
            panic!()
        };
        assert_eq!(work[0].id, 2);
        assert!(matches!(
            run(&path, Some("active:fenced")).await.unwrap(),
            UpdateResult::Blocked { .. }
        ));
        assert!(matches!(
            run(&path, Some(&update_confirmation)).await.unwrap(),
            UpdateResult::Updating
        ));
    }
}

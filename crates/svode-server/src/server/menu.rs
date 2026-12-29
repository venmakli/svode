//! Installation-side input to the shared native menu model.
use std::path::Path;
use svode_runtime::lifecycle::BootStart;
use svode_runtime::local::observation::{ServerState, menu::MenuSummary};

#[cfg(unix)]
async fn login(config: &Path) -> BootStart {
    use super::service::Config;

    match Config::read(config) {
        Ok(record) if !record.enabled() => BootStart::NotStarted,
        Ok(record) => record
            .configured_guarantees()
            .await
            .map(|guarantees| guarantees.boot_start)
            .unwrap_or(BootStart::Unknown),
        Err(_) => BootStart::Unknown,
    }
}

#[cfg(windows)]
async fn login(_: &Path) -> BootStart {
    // The installed Windows owner currently offers on-demand service only.
    BootStart::NotStarted
}

pub(super) async fn summary(config: &Path, state: &ServerState) -> MenuSummary {
    MenuSummary::from_state(state, login(config).await)
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn menu_reads_next_login_without_join_or_repair() {
    use std::fs;
    use svode_runtime::local::observation::menu::Phase;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path();
    let stopped = summary(config, &ServerState::Stopped).await;
    assert_eq!(stopped.phase, Phase::Stopped);
    assert_eq!(stopped.login, BootStart::NotStarted);
    assert!(!config.join(".rt").exists());
    fs::create_dir(config.join(".rt")).unwrap();
    for (record, expected) in [
        #[cfg(target_os = "macos")]
        (
            r#"{"enabled":true,"supervisor":"launchd_aqua","projects":[]}"#,
            BootStart::AfterLogin,
        ),
        #[cfg(target_os = "linux")]
        (
            r#"{"enabled":true,"supervisor":"detached","projects":[]}"#,
            BootStart::NotStarted,
        ),
        (
            r#"{"enabled":true,"supervisor":"launchd_background","projects":[]}"#,
            BootStart::Unknown,
        ),
        (
            r#"{"enabled":false,"supervisor":"launchd_aqua","projects":[]}"#,
            BootStart::NotStarted,
        ),
        ("broken", BootStart::Unknown),
    ] {
        let path = config.join(".rt/service.json");
        fs::write(&path, record).unwrap();
        assert_eq!(summary(config, &ServerState::Stopped).await.login, expected);
        assert_eq!(fs::read_to_string(path).unwrap(), record);
    }
}

use std::path::PathBuf;
use std::sync::Arc;

use svode_runtime::identity::RuntimeHost;
use tauri::{AppHandle, Manager};
use tokio::sync::OnceCell;

use crate::error::AppError;

pub(crate) struct EmbeddedHost {
    config_dir: PathBuf,
    host: OnceCell<Arc<RuntimeHost>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    owner: OnceCell<svode_runtime::local::LocalOwner>,
}

impl EmbeddedHost {
    pub(crate) fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            host: OnceCell::new(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            owner: OnceCell::new(),
        }
    }

    pub(crate) fn prepare(app: &AppHandle) {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) = app.state::<Self>().get().await {
                tracing::warn!("failed to prepare the embedded runtime identity: {error}");
            }
        });
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) async fn local_owner(&self) -> Result<&svode_runtime::local::LocalOwner, AppError> {
        self.owner
            .get_or_try_init(|| async {
                let host = self.get().await?.clone();
                crate::commands::blocking(move || {
                    Ok(svode_runtime::local::LocalOwner::embedded(&host)?)
                })
                .await
            })
            .await
    }

    pub(crate) async fn get(&self) -> Result<&Arc<RuntimeHost>, AppError> {
        self.host
            .get_or_try_init(|| async {
                let config = self.config_dir.clone();
                crate::commands::blocking(move || {
                    RuntimeHost::open(&config)
                        .map(Arc::new)
                        .map_err(|error| AppError::General(error.to_string()))
                })
                .await
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn embedded_host_uses_one_instance_for_all_callers() {
        let directory = tempfile::tempdir().unwrap();
        let embedded = EmbeddedHost::new(directory.path().to_path_buf());

        let (first, second) = tokio::join!(embedded.get(), embedded.get());
        let first = first.unwrap();
        assert!(Arc::ptr_eq(first, second.unwrap()));
        let independent = RuntimeHost::open(directory.path()).unwrap();
        assert_eq!(first.identity().machine, independent.identity().machine);
        assert_eq!(
            first.embedded_connection().identity(),
            independent.embedded_connection().identity(),
        );
        assert_ne!(
            first.identity().instance_id,
            independent.identity().instance_id
        );
    }
}

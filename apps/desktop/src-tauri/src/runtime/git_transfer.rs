use svode_runtime::git::GitTransferOperations;
use tauri::Manager;

use super::{LocalRuntime, RuntimeSignals};
use crate::AppError;

impl GitTransferOperations for LocalRuntime<'_> {
    async fn subscribe_git_transfer(&self, project_path: String) -> Result<u64, AppError> {
        let stream = self
            .stream
            .clone()
            .ok_or_else(|| AppError::General("A Git transfer channel is required".into()))?;
        let subscriber = self
            .subscriber
            .as_ref()
            .ok_or_else(|| AppError::General("Runtime signal channel is closed".into()))?;
        let signals = self.app.state::<RuntimeSignals>();
        signals
            .subscriptions
            .with_subscriber(self.webview_label, subscriber.id(), |_| {
                signals
                    .git_transfers
                    .subscribe(subscriber.id(), project_path, stream)
            })
            .ok_or_else(|| AppError::General("Runtime signal channel is closed".into()))?
    }

    async fn unsubscribe_git_transfer(
        &self,
        subscription_id: u64,
        _project_path: Option<String>,
    ) -> Result<(), AppError> {
        if let Some(subscriber) = &self.subscriber {
            self.app
                .state::<RuntimeSignals>()
                .git_transfers
                .unsubscribe(subscriber.id(), subscription_id);
        }
        Ok(())
    }
}

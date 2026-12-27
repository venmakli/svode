//! Explicit device export consumes the same issued source and byte channel as
//! the viewer, without materializing its response in the window.
use super::{ChannelSource, RemoteProject, channel_error};
use crate::content_export::source_changed;
use svode_client::content::export::{ExportExtent, export_windows};

use svode_protocol::{Capability, RuntimeError, stream::StreamEnd};
use svode_runtime::channel::ChannelError;
use tokio::io::{AsyncWrite, AsyncWriteExt};

impl RemoteProject {
    fn export_binding(&self, token: &str, session: bool) -> Result<ChannelSource, RuntimeError> {
        let binding = self
            .content_sources
            .lock()
            .unwrap()
            .export(token, session)?;
        if binding.client.is_closed() {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(binding)
    }
    pub(crate) async fn export_extent(&self, token: &str) -> Result<ExportExtent, RuntimeError> {
        self.bound_export_extent(token, false).await
    }
    pub(super) async fn session_export_extent(
        &self,
        token: &str,
    ) -> Result<ExportExtent, RuntimeError> {
        self.bound_export_extent(token, true).await
    }
    async fn bound_export_extent(
        &self,
        token: &str,
        session: bool,
    ) -> Result<ExportExtent, RuntimeError> {
        let binding = self.export_binding(token, session)?;
        self.ensure_content_binding_current(token, &binding).await?;
        binding
            .client
            .call(
                self.project_target(),
                "content_source_validate",
                svode_client::content::params(token),
            )
            .await
            .map_err(channel_error)?;
        self.ensure_content_binding_current(token, &binding).await?;
        Ok(binding.extent())
    }

    pub(crate) async fn write_export<W: AsyncWrite + Unpin>(
        &self,
        token: &str,
        extent: ExportExtent,
        writer: &mut W,
    ) -> Result<(), RuntimeError> {
        self.write_bound_export(token, extent, writer, false).await
    }
    pub(super) async fn write_session_export<W: AsyncWrite + Unpin>(
        &self,
        token: &str,
        extent: ExportExtent,
        writer: &mut W,
    ) -> Result<(), RuntimeError> {
        self.write_bound_export(token, extent, writer, true).await
    }
    async fn write_bound_export<W: AsyncWrite + Unpin>(
        &self,
        token: &str,
        extent: ExportExtent,
        writer: &mut W,
        session: bool,
    ) -> Result<(), RuntimeError> {
        let binding = self.export_binding(token, session)?;
        if extent != binding.extent() {
            return Err(source_changed());
        }
        self.ensure_content_binding_current(token, &binding).await?;
        let client = &binding.client;
        let mut retired = binding.wake.retired.subscribe();
        let write = async {
            let _permit = if binding.playback {
                Some(
                    self.playback_reads
                        .clone()
                        .try_acquire_owned()
                        .map_err(|_| RuntimeError::TransportBusy)?,
                )
            } else {
                None
            };
            for window in export_windows(extent) {
                self.ensure_content_binding_current(token, &binding).await?;
                let mut stream = if window.partial {
                    client
                        .open_range_bytes(
                            self.project_target(),
                            Capability::ContentSource,
                            token.into(),
                            window.offset,
                            window.length,
                        )
                        .await
                } else {
                    client
                        .open_bytes(
                            self.project_target(),
                            Capability::ContentSource,
                            token.into(),
                        )
                        .await
                }
                .map_err(channel_error)?;
                let mut remaining =
                    svode_client::content::ExactBytes::open(window.length, stream.length())
                        .map_err(|_| source_changed())?;
                let failed = stream.failed();
                tokio::pin!(failed);
                loop {
                    let block = stream
                        .read_unconfirmed()
                        .await
                        .map_err(|error| match error {
                            ChannelError::StreamClosed(StreamEnd::SourceFailed) => source_changed(),
                            error => channel_error(error),
                        })?;
                    let Some((bytes, confirmation)) = block else {
                        break;
                    };
                    remaining.accept(&bytes).map_err(|_| source_changed())?;
                    // Credit acknowledges accepted destination bytes, never a
                    // block still waiting for a write or a retired source.
                    tokio::select! {
                        biased;
                        _ = &mut failed => return Err(source_changed()),
                        result = writer.write_all(&bytes) => result.map_err(|_| crate::content_export::destination_error())?,
                    }
                    self.ensure_content_binding_current(token, &binding).await?;
                    confirmation.confirm();
                }
                remaining.finish().map_err(|_| source_changed())?;
            }
            Ok(())
        };
        tokio::select! {
            biased;
            _ = retired.wait_for(|value| *value) => Err(RuntimeError::AddressDenied),
            result = write => result,
        }?;
        if self.bound_export_extent(token, session).await? != extent {
            return Err(source_changed());
        }
        Ok(())
    }

    // Serialize the final client-side publication against removal/replacement
    // of its exact source binding. Remote scope is revalidated just before it.
    pub(crate) fn publish_export<T>(
        &self,
        token: &str,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        self.publish_bound_export(token, false, action)
    }
    pub(super) fn publish_session_export<T>(
        &self,
        token: &str,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        self.publish_bound_export(token, true, action)
    }
    fn publish_bound_export<T>(
        &self,
        token: &str,
        session: bool,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let sources = self.content_sources.lock().unwrap();
        self.can_connect()?;
        let binding = sources.export(token, session)?;
        if binding.client.is_closed() {
            return Err(RuntimeError::AddressDenied);
        }
        action()
    }
}

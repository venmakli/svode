//! Explicit device export consumes the same issued source and byte channel as
//! the viewer, without materializing its response in the window.
use super::{ContentBinding, RemoteProject, channel_error};
use crate::content_export::{ExportExtent, export_windows, source_changed};
use serde_json::json;
use svode_protocol::{Capability, RuntimeError, stream::StreamEnd};
use svode_runtime::channel::ChannelError;
use tokio::io::{AsyncWrite, AsyncWriteExt};

impl RemoteProject {
    fn export_binding(&self, token: &str, session: bool) -> Result<ContentBinding, RuntimeError> {
        let sources = self.content_sources.lock().unwrap();
        sources
            .get(token)
            .filter(|binding| {
                !binding.web
                    && Self::content_binding_current(&sources, binding)
                    && binding.session == session
                    && !*binding.retired.borrow()
                    && !binding.client.is_closed()
                    && (binding.playback
                        || binding.length
                            <= svode_runtime::content_source::media::FULL_RESPONSE_LIMIT)
            })
            .cloned()
            .ok_or(RuntimeError::AddressDenied)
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
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        binding
            .client
            .call(
                self.project_target(),
                "content_source_validate",
                serde_json::Map::from_iter([("capabilityToken".into(), json!(token))]),
            )
            .await
            .map_err(channel_error)?;
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        Ok(ExportExtent {
            length: binding.length,
            playback: binding.playback,
        })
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
        if extent
            != (ExportExtent {
                length: binding.length,
                playback: binding.playback,
            })
        {
            return Err(source_changed());
        }
        self.ensure_content_binding_current(token, &binding.client)
            .await?;
        let client = &binding.client;
        let mut retired = binding.retired.subscribe();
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
                self.ensure_content_binding_current(token, client).await?;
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
                if stream.length() != Some(window.length) {
                    return Err(source_changed());
                }
                let mut written = 0u64;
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
                    written = written
                        .checked_add(bytes.len() as u64)
                        .filter(|total| *total <= window.length)
                        .ok_or_else(source_changed)?;
                    // Credit acknowledges accepted destination bytes, never a
                    // block still waiting for a write or a retired source.
                    tokio::select! {
                        biased;
                        _ = &mut failed => return Err(source_changed()),
                        result = writer.write_all(&bytes) => result.map_err(|_| crate::content_export::destination_error())?,
                    }
                    confirmation.confirm();
                }
                if written != window.length {
                    return Err(source_changed());
                }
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
        let binding = sources.get(token).ok_or(RuntimeError::AddressDenied)?;
        if binding.web
            || !Self::content_binding_current(&sources, binding)
            || binding.session != session
            || *binding.retired.borrow()
            || binding.client.is_closed()
        {
            return Err(RuntimeError::AddressDenied);
        }
        action()
    }
}

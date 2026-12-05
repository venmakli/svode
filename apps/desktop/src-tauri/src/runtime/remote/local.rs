//! Prepared Client Only composition. No local host, registry or project owner
//! is created in the client; the production default changes only in 7.6.

mod catalogue;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use svode_runtime::channel::{ChannelClient, ChannelError, RequestAddress};
use svode_runtime::identity::ProjectAddress;
use svode_runtime::local::control::{ControlError, LocalControl};
use svode_runtime::{Address, Capability, Kind, RuntimeError, Scope};

use super::{RemoteProject, RemoteRoutes, channel_error, decode, external_channel_open_error};

#[allow(dead_code, reason = "prepared target, used by later 7.3 consumers")]
pub(crate) enum LocalHostIntent<'a> {
    JoinOnly,
    /// The caller supplies the pinned executable of the isolated bundle.
    /// Installed executable selection remains in 7.5.
    ExplicitStart(&'a Path),
}

/// A verified direct Interface channel retained from host admission through
/// the first host action or exact project opening. This is a client hold,
/// not a second machine, project registry or recovery lifecycle.
#[allow(dead_code, reason = "prepared target, used by later 7.3 consumers")]
pub(crate) struct LocalHostRoute {
    control: Arc<LocalControl>,
    channel: ChannelClient,
}

// Dormant entrypoints consumed by the following 7.3/7.4 slices and activated
// together with removal of embedded placement in 7.6. No hidden mode switch.
#[allow(dead_code)]
impl RemoteRoutes {
    pub(crate) fn client_only(config: PathBuf) -> Self {
        Self {
            local_control: Some(Arc::new(LocalControl::new(
                config,
                env!("CARGO_PKG_VERSION"),
            ))),
            ..Self::default()
        }
    }

    pub(crate) async fn local_host(
        &self,
        intent: LocalHostIntent<'_>,
    ) -> Result<LocalHostRoute, RuntimeError> {
        let control = self
            .local_control
            .as_ref()
            .ok_or(RuntimeError::AddressDenied)?
            .clone();
        let channel = match intent {
            LocalHostIntent::JoinOnly => control
                .join_only()
                .await
                .map_err(control_error)?
                .ok_or(RuntimeError::RuntimeUnavailable)?,
            LocalHostIntent::ExplicitStart(executable) => control
                .start_or_join(executable)
                .await
                .map_err(control_error)?,
        };
        Ok(LocalHostRoute { control, channel })
    }

    /// Open the exact selected local folder using the retained host channel,
    /// then bind a normal project route. No window binding is published before
    /// capability, address and Space hydration have succeeded.
    pub(crate) async fn open_local_project(
        &self,
        window: &str,
        host: LocalHostRoute,
        path: PathBuf,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        if !self
            .local_control
            .as_ref()
            .is_some_and(|control| Arc::ptr_eq(control, &host.control))
            || !path.is_absolute()
        {
            return Err(RuntimeError::AddressDenied);
        }
        let LocalHostRoute { control, channel } = host;
        for capability in [
            Capability::LocalProjectOpen,
            Capability::ProjectDetails,
            Capability::Pages,
        ] {
            if !channel.hello().capabilities.contains(&capability) {
                return Err(RuntimeError::CapabilityUnavailable);
            }
        }
        let attempt = self.begin_copy_opening(window);
        let opened = async {
            // Native folder intent: resolve the local selected path for client
            // presentation/alias translation only. Server admission still owns
            // the registered address and project lease.
            let selected = path.clone();
            let canonical = tokio::task::spawn_blocking(move || selected.canonicalize().ok())
                .await
                .map_err(|_| RuntimeError::RuntimeUnavailable)?;
            // When native path normalization fails, still let the server report
            // its own missing/invalid-folder error instead of synthesizing one.
            let request_path = canonical.as_ref().unwrap_or(&path);
            let key = channel.operation_key();
            let reply = channel
                .call_keyed(
                    RequestAddress::Host,
                    svode_runtime::project_open::OPEN_OPERATION,
                    Map::from_iter([("path".into(), json!(request_path))]),
                    key,
                )
                .await
                .map_err(|error| match error {
                    ChannelError::Closed | ChannelError::UnexpectedReply => {
                        RuntimeError::CreationOutcomeUnknown { key }
                    }
                    error => channel_error(error),
                })?;
            let address = decode::<ProjectAddress>(reply)?;
            if address.machine_id != channel.hello().machine.id {
                return Err(RuntimeError::AddressDenied);
            }
            let canonical = match canonical {
                Some(canonical) => canonical,
                None => {
                    let selected = path.clone();
                    tokio::task::spawn_blocking(move || selected.canonicalize())
                        .await
                        .map_err(|_| RuntimeError::RuntimeUnavailable)?
                        .map_err(|_| RuntimeError::AddressDenied)?
                }
            };
            let route = Arc::new(RemoteProject::local(
                path, canonical, address, control, None,
            ));
            {
                let mut state = route.state.lock().await;
                route.install_channel(&mut state, channel, None).await?;
            }
            Ok::<_, RuntimeError>(route)
        }
        .await;
        self.finish_copy_opening(window, attempt, || {
            let route = opened?;
            self.bind(window, route.clone());
            Ok(route)
        })
    }
}

#[allow(dead_code)]
impl LocalHostRoute {
    /// Explicit own-installation host actions are independent of the active
    /// project window. Accept only direct host-scoped registry declarations;
    /// projection-specific streams/holds and other consumers migrate in their
    /// own slices.
    pub(crate) async fn call(&self, operation: &str, params: Value) -> Result<Value, RuntimeError> {
        let declaration =
            svode_runtime::inspect_operation(operation, &params, |address, route| {
                (matches!(address, Address::Host)
                    && matches!(route.scope, Scope::Host | Scope::HostOrProject)
                    && route.kind != Kind::Subscription
                    && route.channel_fields == Some(&[])
                    && route.relative_fields.is_empty()
                    && !route.channel_stream)
                    .then_some(route)
            })?
            .ok_or(RuntimeError::AddressDenied)?;
        if !self
            .channel
            .hello()
            .capabilities
            .contains(&declaration.capability)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let Value::Object(params) = params else {
            return Err(RuntimeError::AddressDenied);
        };
        let key = (declaration.kind == Kind::Create).then(|| self.channel.operation_key());
        let reply = match key {
            Some(key) => {
                self.channel
                    .call_keyed(RequestAddress::Host, operation, params, key)
                    .await
            }
            None => {
                self.channel
                    .call(RequestAddress::Host, operation, params)
                    .await
            }
        };
        reply.map_err(|error| match error {
            ChannelError::Closed | ChannelError::UnexpectedReply => match (key, declaration.kind) {
                (Some(key), _) => RuntimeError::CreationOutcomeUnknown { key },
                (_, Kind::Read) => RuntimeError::RuntimeUnavailable,
                _ => RuntimeError::OperationOutcomeUnknown,
            },
            error => channel_error(error),
        })
    }
}

pub(super) fn control_error(error: ControlError) -> RuntimeError {
    match error {
        ControlError::Channel(error) => external_channel_open_error(error),
        ControlError::UnknownOwner | ControlError::Identity(_) => RuntimeError::AddressDenied,
        ControlError::Transport(svode_runtime::local::LocalError::WrongPeer) => {
            RuntimeError::AddressDenied
        }
        error => {
            tracing::debug!(%error, "local runtime unavailable");
            RuntimeError::RuntimeUnavailable
        }
    }
}

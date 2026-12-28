use std::sync::{Arc, Mutex};
use svode_client::interests::Inbox;

use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::Notify;

use crate::signals::{ProjectSignal, RelocationSignal, Signal, SignalScope, SignalTarget};
use crate::subscriptions::{SignalSubscriber, SignalSubscriptions};
use svode_protocol::{Capability, framing::Frame};

use super::{ChannelError, ResolvedAddress};
use svode_protocol::{
    RequestAddress, ServerMessage, SignalNotification,
    framing::{control_frame, fits_control},
};

const MAX_INTEREST_SCOPES: usize = 32;

#[derive(Default)]
pub(super) struct SignalQueue {
    pending: Mutex<Inbox>,
    changed: Notify,
}

impl SignalQueue {
    pub(super) fn push(&self, event: SignalNotification) {
        self.pending.lock().unwrap().push(event);
        self.changed.notify_one();
    }

    pub(super) async fn next(&self) -> SignalNotification {
        loop {
            if let Some(event) = self.pending.lock().unwrap().pop() {
                return event;
            }
            self.changed.notified().await;
        }
    }
}

pub(super) fn signal_frame(event: SignalNotification) -> Result<Frame, ChannelError> {
    let frame = control_frame(&ServerMessage::Signal { event })?;
    if fits_control(&frame)? {
        Ok(frame)
    } else {
        Ok(control_frame(&ServerMessage::Signal {
            event: SignalNotification::Refresh,
        })?)
    }
}

struct Interest {
    issued: RequestAddress,
    resolved: SignalScope,
    capability: Capability,
}

pub(super) struct Interests<'a> {
    subscriptions: &'a SignalSubscriptions,
    subscriber: Arc<SignalSubscriber>,
    client: String,
    executor: Handle,
    targets: Arc<Mutex<Vec<Interest>>>,
}

impl<'a> Interests<'a> {
    pub(super) fn connect(subscriptions: &'a SignalSubscriptions, queue: Arc<SignalQueue>) -> Self {
        let client = uuid::Uuid::new_v4().to_string();
        let executor = Handle::current();
        let targets = Arc::new(Mutex::new(Vec::<Interest>::new()));
        let delivered = targets.clone();
        let (generation, _) = subscriptions.connect(&executor, &client, move |signal| {
            for interest in delivered.lock().unwrap().iter() {
                if interest.capability == signal.capability()
                    && signal.matches_target(|target| matches_scope(&interest.resolved, &target))
                {
                    queue.push(notification(
                        interest.issued.clone(),
                        &interest.resolved,
                        signal,
                    ));
                }
            }
        });
        let subscriber = subscriptions
            .subscriber(&client, generation)
            .expect("new connection");
        Self {
            subscriptions,
            subscriber,
            client,
            executor,
            targets,
        }
    }

    pub(super) fn subscriber(&self) -> Arc<SignalSubscriber> {
        self.subscriber.clone()
    }

    pub(super) fn set(
        &self,
        issued: RequestAddress,
        resolved: &ResolvedAddress,
        capability: Capability,
        enabled: bool,
    ) -> Result<(), svode_protocol::RuntimeError> {
        let resolved = resolved.signal_scope()?;
        let mut targets = self.targets.lock().unwrap();
        let existing = targets
            .iter()
            .position(|interest| interest.issued == issued && interest.capability == capability);
        if enabled {
            if existing.is_some() {
                return Ok(());
            }
            // A Space can now hold both Pages and attachment interests.
            // Keep the address bound; adding a capability to an already
            // held address must not halve the number of Spaces a window can
            // observe. The capability enum bounds entries for each address.
            if !targets.iter().any(|interest| interest.issued == issued) {
                let count = targets
                    .iter()
                    .enumerate()
                    .filter(|(index, interest)| {
                        !targets[..*index]
                            .iter()
                            .any(|earlier| earlier.issued == interest.issued)
                    })
                    .count();
                if count >= MAX_INTEREST_SCOPES {
                    return Err(svode_protocol::RuntimeError::TransportBusy);
                }
            }
            self.subscriber
                .set_signal_interest(resolved.clone(), true)?;
            let is_files = capability == Capability::Pages;
            if let SignalScope::Space { space, .. } = &resolved
                && is_files
            {
                self.subscriber.set_passive_file_interest(space, true);
            }
            targets.push(Interest {
                issued,
                resolved,
                capability,
            });
        } else if let Some(index) = existing {
            let removed = targets.remove(index);
            if !targets
                .iter()
                .any(|interest| interest.resolved == removed.resolved)
            {
                self.subscriber
                    .set_signal_interest(removed.resolved.clone(), false)?;
            }
            if let SignalScope::Space { space, .. } = &removed.resolved
                && removed.capability == Capability::Pages
                && !targets.iter().any(|interest| {
                    interest.capability == Capability::Pages
                        && matches!(&interest.resolved, SignalScope::Space { space: other, .. } if other == space)
                })
            {
                self.subscriber.set_passive_file_interest(space, false);
            }
        }
        Ok(())
    }
}

impl Drop for Interests<'_> {
    fn drop(&mut self) {
        self.subscriptions.disconnect(&self.executor, &self.client);
    }
}

fn matches_scope(scope: &SignalScope, target: &SignalTarget<'_>) -> bool {
    match (scope, target) {
        (SignalScope::Host | SignalScope::ExecutionHost, SignalTarget::Host) => true,
        (SignalScope::Project { project }, SignalTarget::Project(target))
        | (
            SignalScope::Project { project },
            SignalTarget::ProjectSpace {
                project: target, ..
            },
        ) => project == target,
        (
            SignalScope::Space { project, space },
            SignalTarget::ProjectSpace {
                project: owner,
                space: child,
            },
        ) => project == owner && space == child,
        (SignalScope::Space { space, .. }, SignalTarget::FileWatch(child)) => space == child,
        _ => false,
    }
}

fn notification(
    issued: RequestAddress,
    resolved: &SignalScope,
    signal: &Signal,
) -> SignalNotification {
    let (name, evidence) = match signal {
        Signal::File { name, payload } => (
            serde_json::to_value(name)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned)),
            json!({
                "path": payload.path,
                "kind": payload.kind,
                "isDir": payload.is_dir,
                "parentPath": payload.parent_path,
                "affectsTree": payload.affects_tree,
                "affectsMetadata": payload.affects_metadata,
                "writeNonce": payload.write_nonce,
            }),
        ),
        Signal::Relocation { name, payload } => (
            Some((*name).to_owned()),
            match payload {
                RelocationSignal::Started { .. } => json!({ "phase": "started" }),
                RelocationSignal::Finished { relocations, .. } => {
                    json!({ "phase": "finished", "relocations": relocations })
                }
            },
        ),
        Signal::Project(ProjectSignal::ProjectRetired { .. }) => {
            (Some("project:retired".into()), Value::Null)
        }
        Signal::Project(ProjectSignal::SpaceListChanged { .. }) => {
            (Some("spaces:list_changed".into()), json!({}))
        }
        Signal::Project(ProjectSignal::SpaceAdded {
            space_id, status, ..
        }) => (
            Some("space:added".into()),
            json!({ "spaceId": space_id, "status": status }),
        ),
        Signal::Project(ProjectSignal::SpaceRemoved { space_id, .. }) => {
            (Some("space:removed".into()), json!({ "spaceId": space_id }))
        }
        Signal::Project(ProjectSignal::SpaceStatusChanged {
            space_id,
            old_status,
            new_status,
            ..
        }) => (
            Some("space:status_changed".into()),
            json!({ "spaceId": space_id, "oldStatus": old_status, "newStatus": new_status }),
        ),
        Signal::Git(crate::git::GitSignal::RepositoryAccessChanged { repository_id }) => (
            Some("git:repository-access-changed".into()),
            json!({ "repositoryId": repository_id }),
        ),
        Signal::Git(signal) => {
            let Ok(mut wire) = serde_json::to_value(signal) else {
                return SignalNotification::Refresh;
            };
            let project = match resolved {
                SignalScope::Project { project } | SignalScope::Space { project, .. } => {
                    Some(project)
                }
                _ => None,
            };
            if let Some(project) = project
                && crate::git::channel_projection::project_paths(
                    std::path::Path::new(project),
                    &mut wire["payload"],
                )
                .is_err()
            {
                return SignalNotification::Refresh;
            }
            (
                wire["name"].as_str().map(str::to_owned),
                wire["payload"].take(),
            )
        }
        Signal::AppProcess { payload, .. } => (
            Some("app-process:changed".into()),
            json!({ "ownerPath": payload.relative_owner }),
        ),
        Signal::WebSource { payload, .. } => (
            Some("content:web-changed".into()),
            json!({ "capabilityToken": payload.capability_token, "invalid": payload.invalid }),
        ),
        Signal::Attachments { payload, .. } => (
            Some("attachments:invalidated".into()),
            json!({
                "ownerPath": payload.evidence.owner_path,
                "generation": payload.evidence.generation,
                "changes": payload.evidence.changes,
            }),
        ),
        Signal::Actors(crate::signals::ActorSignal::CatalogInvalidated {
            project_path,
            evidence,
        }) => (
            Some("actors:invalidated".into()),
            json!({ "projectPath": project_path, "repositoryId": evidence.repository_id, "generation": evidence.generation }),
        ),
        Signal::Actors(crate::signals::ActorSignal::AgentActorsInvalidated {
            project_path,
            owner_path,
        }) => (
            Some("agent-actors:invalidated".into()),
            json!({ "projectPath": project_path, "ownerPath": owner_path }),
        ),
        Signal::AgentContext { payload, .. } => {
            (Some("agent-context:changed".into()), json!(payload))
        }
        Signal::Routine { payload, .. } => (Some("routines:invalidated".into()), json!(payload)),
        Signal::DeviceAgents(signal) => (
            serde_json::to_value(signal)
                .ok()
                .and_then(|value| value["name"].as_str().map(str::to_owned)),
            Value::Null,
        ),
        Signal::Variables { .. } => (Some("app-settings:variables-changed".into()), Value::Null),
        Signal::Storage(crate::signals::StorageSignal::LfsStateChanged(payload)) => (
            Some("space:lfs_state_changed".into()),
            json!({ "spaceId": payload.space_id, "status": payload.status }),
        ),
        Signal::Storage(crate::signals::StorageSignal::AssetsChanged(payload)) => {
            let evidence = if matches!(&issued, RequestAddress::Project { .. }) {
                // A project interest receives changes from every registered
                // Space. Supply a portable relative identifier, never the
                // absolute host path.
                use svode_core::git::path::{RootMode, repo_relative_from_base};
                let Ok(relative) = repo_relative_from_base(
                    std::path::Path::new(&payload.project_path),
                    std::path::Path::new(&payload.space),
                    RootMode::Allow,
                ) else {
                    return SignalNotification::Refresh;
                };
                json!({ "relativePath": relative })
            } else {
                Value::Null
            };
            (Some("space:assets_changed".into()), evidence)
        }
        Signal::Mcp { name, .. } => (Some((*name).into()), Value::Null),
        // The remaining payloads are local evidence. The typed address and
        // event name are sufficient to reload the appropriate source.
        _ => {
            let name = serde_json::to_value(signal).ok().and_then(|mut value| {
                value
                    .get_mut("name")
                    .and_then(|name| name.take().as_str().map(str::to_owned))
            });
            (name, Value::Null)
        }
    };
    match name {
        Some(name) => SignalNotification::Changed {
            address: issued,
            name,
            evidence,
        },
        None => SignalNotification::Refresh,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{git::GitSignal, signals::ActorSignal};
    use svode_core::actors::resolver::ActorInvalidationPayload;
    use svode_protocol::ProjectAddress;

    #[tokio::test]
    async fn auto_version_signal_and_snapshot_share_the_issued_project_address() {
        use crate::git::{AutoVersionOutcome, AutoVersionSnapshot};
        let paths: &[(&str, &str)] = if cfg!(windows) {
            &[
                (r"C:\Project", r"\\?\C:\Project"),
                (r"\\?\C:\Project", r"C:\Project"),
            ]
        } else {
            &[("/project", "/project")]
        };
        for &(root, observed) in paths {
            let subscriptions = SignalSubscriptions::default();
            let queue = Arc::new(SignalQueue::default());
            let interests = Interests::connect(&subscriptions, queue.clone());
            let issued = RequestAddress::Project {
                project: ProjectAddress {
                    machine_id: uuid::Uuid::new_v4(),
                    project_id: "A".into(),
                },
            };
            interests
                .set(
                    issued.clone(),
                    &ResolvedAddress::Project(root.into()),
                    Capability::Git,
                    true,
                )
                .unwrap();
            let child = std::path::Path::new(observed).join("notes");
            let mut snapshot = serde_json::to_value(AutoVersionSnapshot {
                repository: child.to_string_lossy().into_owned(),
                outcome: AutoVersionOutcome::Cleared,
            })
            .unwrap();
            crate::git::channel_projection::project_paths(
                std::path::Path::new(root),
                &mut snapshot,
            )
            .unwrap();
            assert_eq!(snapshot["repository"], "./notes");
            for path in [format!("{observed}B"), observed.to_owned()] {
                subscriptions.publish(&Signal::Git(GitSignal::AutoVersion {
                    project_path: path.clone(),
                    repository: child.to_string_lossy().into_owned(),
                    error: None,
                }));
                let event = queue.pending.lock().unwrap().pop();
                if path == observed {
                    assert!(
                        matches!(event, Some(SignalNotification::Changed { address, name, evidence })
                        if address == issued && name == "git:auto-version" && evidence["projectPath"] == "./"
                            && evidence["repository"] == snapshot["repository"] && evidence["error"].is_null())
                    );
                } else {
                    assert!(event.is_none());
                }
            }
        }
    }

    #[tokio::test]
    async fn git_observer_drive_paths_match_only_the_issued_interests() {
        let subscriptions = SignalSubscriptions::default();
        let queue = Arc::new(SignalQueue::default());
        let interests = Interests::connect(&subscriptions, queue.clone());
        let project = ProjectAddress {
            machine_id: uuid::Uuid::new_v4(),
            project_id: "A".into(),
        };
        let issued = RequestAddress::Project {
            project: project.clone(),
        };
        let watched = RequestAddress::Space {
            project,
            space_id: None,
        };
        let canonical = r"\\?\C:\Root\A";
        let resolved = ResolvedAddress::Space {
            project: canonical.into(),
            space: canonical.into(),
        };
        interests
            .set(
                issued.clone(),
                &ResolvedAddress::Project(canonical.into()),
                Capability::Actors,
                true,
            )
            .unwrap();
        interests
            .set(watched.clone(), &resolved, Capability::Pages, true)
            .unwrap();
        let pop = || queue.pending.lock().unwrap().pop();
        let actors = |path: &str| {
            Signal::Actors(ActorSignal::CatalogInvalidated {
                project_path: path.into(),
                evidence: ActorInvalidationPayload {
                    repository_id: "repo".into(),
                    generation: None,
                },
            })
        };
        let git = |path: &str| {
            Signal::Git(GitSignal::Committed {
                space_path: path.into(),
                repo_path: path.into(),
            })
        };
        subscriptions.publish(&git(canonical));
        assert!(pop().is_none());
        interests
            .set(watched.clone(), &resolved, Capability::Git, true)
            .unwrap();
        for path in [
            r"C:\Root\AB",
            r"C:\Root\a",
            r"D:\Root\A",
            r"C:Root\A",
            r"C:\Root\A\child",
        ] {
            subscriptions.publish(&actors(path));
            subscriptions.publish(&git(path));
            assert!(pop().is_none());
        }
        let plain = r"C:\Root\A";
        subscriptions.publish(&Signal::Git(GitSignal::SpaceDirty {
            space: plain.into(),
            affects_tree: false,
        }));
        assert!(pop().is_none());
        for path in [canonical, plain] {
            subscriptions.publish(&actors(path));
            subscriptions.publish(&git(path));
            if path == canonical || cfg!(windows) {
                assert!(
                    matches!(pop(), Some(SignalNotification::Changed { address, name, evidence })
                    if address == issued && name == "actors:invalidated" && evidence["projectPath"] == path)
                );
                assert!(
                    matches!(pop(), Some(SignalNotification::Changed { address, name, .. })
                    if address == watched && name == "git:committed")
                );
            }
            assert!(pop().is_none());
        }
        drop(interests);
        subscriptions.publish(&actors(plain));
        subscriptions.publish(&git(plain));
        assert!(pop().is_none());
    }
}

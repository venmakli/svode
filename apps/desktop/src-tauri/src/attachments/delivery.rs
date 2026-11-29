use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use svode_core::system_path;
use svode_runtime::signals::{
    AttachmentChange, AttachmentInvalidationKind, AttachmentsInvalidation,
    AttachmentsInvalidationPayload, Signal,
};
use tauri::{AppHandle, Emitter, Manager};

use super::import::ManagedImportDelivery;
use crate::runtime::RuntimeSignals;

static MANAGED_IMPORT_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn emit_managed_import_invalidations(app: &AppHandle, delivery: &ManagedImportDelivery) {
    let generation = MANAGED_IMPORT_GENERATION.fetch_add(1, Ordering::Relaxed);
    for owner_path in &delivery.owner_paths {
        let mut changes = vec![AttachmentChange {
            path: delivery.attachment_path.clone(),
            kind: AttachmentInvalidationKind::Binary,
        }];
        if delivery.converted_page {
            changes.push(AttachmentChange {
                path: delivery.canonical_content_path.clone(),
                kind: AttachmentInvalidationKind::Page,
            });
        }
        publish_invalidation(
            app,
            &delivery.project_path,
            AttachmentsInvalidationPayload {
                space_path: system_path::user_facing_path(&delivery.space_path),
                owner_path: owner_path.clone(),
                generation,
                changes,
            },
        );
    }
}

pub(crate) fn publish_invalidation<R: tauri::Runtime>(
    app: &AppHandle<R>,
    project_path: &Path,
    payload: AttachmentsInvalidationPayload,
) {
    let signal = Signal::attachments(AttachmentsInvalidation {
        project_path: system_path::user_facing_path(project_path),
        evidence: payload.clone(),
    });
    app.state::<RuntimeSignals>().publish(&signal);

    emit_source_invalidation(app, &payload);
}

pub(crate) fn emit_source_invalidation<R: tauri::Runtime>(
    app: &AppHandle<R>,
    payload: &AttachmentsInvalidationPayload,
) {
    // Document and media byte sources still use this event until 3.9a–3.9b.
    if let Err(error) = app.emit("attachments:invalidated", payload) {
        tracing::warn!("attachment source invalidation failed: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use serde_json::{Value, json};
    use svode_runtime::signals::SignalScope;
    use tauri::{Listener, ipc::InvokeResponseBody};

    use super::*;

    #[test]
    fn attachment_invalidation_reaches_the_matching_runtime_scope_and_byte_sources() {
        let app = tauri::test::mock_app();
        let signals = RuntimeSignals::default();
        let (runtime_sender, runtime_receiver) = mpsc::channel();
        let (legacy_sender, legacy_receiver) = mpsc::channel();
        for (label, project, space) in [
            ("matching", "/project", "/project/space"),
            ("other-project", "/other", "/project/space"),
            ("other-space", "/project", "/project/other"),
        ] {
            let sender = runtime_sender.clone();
            signals.subscribe_for_test(
                label,
                SignalScope::Space {
                    project: project.into(),
                    space: space.into(),
                },
                move |response| {
                    let InvokeResponseBody::Json(frame) = response else {
                        panic!("expected a JSON runtime signal");
                    };
                    sender
                        .send((label, serde_json::from_str::<Value>(&frame).unwrap()))
                        .unwrap();
                    Ok(())
                },
            );
        }
        assert!(app.manage(signals));
        app.listen("attachments:invalidated", move |event| {
            legacy_sender
                .send(serde_json::from_str::<Value>(event.payload()).unwrap())
                .unwrap();
        });

        publish_invalidation(
            app.handle(),
            Path::new("/project"),
            AttachmentsInvalidationPayload {
                space_path: "/project/space".into(),
                owner_path: "Notes".into(),
                generation: 1,
                changes: vec![AttachmentChange {
                    path: "Notes/photo.png".into(),
                    kind: AttachmentInvalidationKind::Binary,
                }],
            },
        );

        let mut payload = json!({
            "spacePath": "/project/space",
            "ownerPath": "Notes",
            "generation": 1,
            "changes": [{"path": "Notes/photo.png", "kind": "binary"}],
        });
        assert_eq!(
            legacy_receiver.try_iter().collect::<Vec<_>>(),
            [payload.clone()]
        );
        payload["projectPath"] = json!("/project");
        assert_eq!(
            runtime_receiver.try_iter().collect::<Vec<_>>(),
            [(
                "matching",
                json!({"name": "attachments:invalidated", "payload": payload}),
            )]
        );
    }
}

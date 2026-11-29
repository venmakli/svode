//! Keyed mutations are retained for the lifetime of their runtime instance.

use std::collections::{HashMap, hash_map::Entry};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use uuid::Uuid;

use crate::channel::RequestAddress;
use crate::registry::OperationFuture;
use crate::{Connection, Projection, RuntimeError};

/// A caller can keep the key across reconnects to the same runtime instance.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OperationKey {
    pub instance_id: Uuid,
    pub key: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperationOutcome {
    Unknown,
    Running,
    Completed { value: Value },
    Failed { error: RuntimeError },
}

#[derive(Eq, Hash, PartialEq)]
struct ScopedKey {
    participant: Uuid,
    projection: Projection,
    key: Uuid,
}

impl ScopedKey {
    fn new(caller: &Connection, key: OperationKey) -> Self {
        Self {
            participant: caller.identity().participant_id,
            projection: caller.projection(),
            key: key.key,
        }
    }
}

struct Record {
    target: RequestAddress,
    operation: String,
    digest: [u8; 32],
    result: OutcomeReceiver,
}

type OutcomeReceiver = watch::Receiver<Option<Arc<Result<String, RuntimeError>>>>;

#[derive(Default)]
pub(crate) struct OperationOutcomes(Mutex<HashMap<ScopedKey, Record>>);

impl OperationOutcomes {
    pub(crate) fn accept(
        &self,
        caller: &Connection,
        key: OperationKey,
        target: RequestAddress,
        operation: String,
        digest: [u8; 32],
        admit: impl FnOnce() -> Result<OperationFuture<'static>, RuntimeError>,
    ) -> Result<OutcomeReceiver, RuntimeError> {
        match self.0.lock().unwrap().entry(ScopedKey::new(caller, key)) {
            Entry::Occupied(entry) => {
                let previous = entry.get();
                if previous.target != target
                    || previous.operation != operation
                    || previous.digest != digest
                {
                    return Err(RuntimeError::OperationKeyMismatch);
                }
                Ok(previous.result.clone())
            }
            Entry::Vacant(entry) => {
                let invoke = admit()?;
                let (complete, result) = watch::channel(None);
                entry.insert(Record {
                    target,
                    operation,
                    digest,
                    result: result.clone(),
                });
                // The host and completion sender are owned by the job. A
                // disconnected waiter cannot cancel an accepted mutation.
                tokio::spawn(async move {
                    complete.send_replace(Some(Arc::new(invoke.await)));
                });
                Ok(result)
            }
        }
    }

    pub(crate) fn find(
        &self,
        caller: &Connection,
        key: OperationKey,
        target: &RequestAddress,
        operation: &str,
    ) -> Option<OutcomeReceiver> {
        self.0
            .lock()
            .unwrap()
            .get(&ScopedKey::new(caller, key))
            .filter(|record| record.target == *target && record.operation == operation)
            .map(|record| record.result.clone())
    }
}

pub(crate) async fn wait(mut result: OutcomeReceiver) -> Result<String, RuntimeError> {
    let complete = result
        .wait_for(Option::is_some)
        .await
        .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
    complete.as_ref().unwrap().as_ref().clone()
}

pub(crate) async fn snapshot(
    result: Option<OutcomeReceiver>,
) -> Result<OperationOutcome, RuntimeError> {
    let Some(result) = result else {
        return Ok(OperationOutcome::Unknown);
    };
    let complete = {
        let state = result.borrow();
        match state.as_ref() {
            Some(complete) => complete.clone(),
            None if result.has_changed().is_err() => return Ok(OperationOutcome::Unknown),
            None => return Ok(OperationOutcome::Running),
        }
    };
    tokio::task::spawn_blocking(move || match complete.as_ref() {
        Ok(encoded) => serde_json::from_str(encoded)
            .map(|value| OperationOutcome::Completed { value })
            .map_err(|error| RuntimeError::ResponseEncoding {
                message: error.to_string(),
            }),
        Err(error) => Ok(OperationOutcome::Failed {
            error: error.clone(),
        }),
    })
    .await
    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?
}

struct DigestWriter(Sha256);

impl Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Hash the original arguments without keeping a second copy beyond admission.
pub(crate) async fn fingerprint(
    params: Map<String, Value>,
) -> Result<(Map<String, Value>, [u8; 32]), RuntimeError> {
    tokio::task::spawn_blocking(move || {
        let mut digest = DigestWriter(Sha256::new());
        serde_json::to_writer(&mut digest, &params).map_err(|error| {
            RuntimeError::InvalidParameters {
                message: error.to_string(),
            }
        })?;
        Ok((params, digest.0.finalize().into()))
    })
    .await
    .map_err(|_| RuntimeError::TransportBusy)?
}

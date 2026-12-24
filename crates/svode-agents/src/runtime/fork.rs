//! Interactive, position-bound ACP session forks.
use super::*;

#[derive(Clone)]
pub(super) struct PendingFork {
    pub(super) expected: [u8; 32],
    pub(super) cwd: PathBuf,
    pub(super) created: SystemTime,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ForkResult {
    /// The branch exists. Its first open must load and verify the replay.
    Created(SessionKey),
    Refused,
    Unknown,
}

impl AgentRuntime {
    /// No prompt and no writer transfer. A response lost in transit is never
    /// retried, even if the agent later advertises a likely session.
    pub async fn fork_session(
        &self,
        key: &SessionKey,
        cwd: &Path,
        item_id: &str,
        seq: u64,
        epoch: &str,
    ) -> ForkResult {
        let Ok(session) = self.session(key) else {
            return ForkResult::Refused;
        };
        let connection = &session.connection;
        if !connection.interactive
            || session.cwd != cwd
            || self.inner.pending_forks.lock().unwrap().len() >= self.inner.config.list.sessions
        {
            return ForkResult::Refused;
        }
        let Ok(_attempt) = session.fork_or_release.try_lock() else {
            return ForkResult::Refused;
        };
        let Some(id) = self
            .inner
            .connections
            .lock()
            .unwrap()
            .iter()
            .find_map(|(id, current)| Arc::ptr_eq(current, connection).then_some(*id))
        else {
            return ForkResult::Refused;
        };
        let (request, expected, cursor) = {
            let mut projection = session.projection.lock().unwrap();
            let Some((cursor, expected)) = projection.fork_point(item_id, seq, epoch) else {
                return ForkResult::Refused;
            };
            let Some(request) = self.with_session_writer(id, key, |current, connection, claim| {
                if !Arc::ptr_eq(current, &session)
                    || (connection.is_exclusive()
                        && !connection.is_exclusive_accepted(ExclusiveSessionKind::First)
                        && !connection.is_exclusive_accepted(ExclusiveSessionKind::Continued))
                {
                    return None;
                }
                self.session_writer_witness(id, key, current, connection, claim)?;
                connection.rpc.begin_request(
                    acp::SESSION_FORK,
                    acp::fork_request(&session.acp_id, cwd, &cursor),
                )
            }) else {
                return ForkResult::Refused;
            };
            // Consume this exact snapshot even if the request future is cancelled.
            projection.refresh_fork_item(item_id, None);
            (request, expected, cursor)
        };
        let reply = connection.rpc.finish_request(request, self.timeout()).await;
        let invalid =
            reply.definitive && matches!(reply.result, Err(RpcError::Remote { code: -32602, .. }));
        if invalid {
            session
                .projection
                .lock()
                .unwrap()
                .refresh_fork_item(item_id, Some(&cursor));
        }
        if !reply.definitive {
            return ForkResult::Unknown;
        }
        let Ok(response) = reply.result else {
            return ForkResult::Refused;
        };
        let Some(id) = response.get("sessionId").and_then(Value::as_str) else {
            return ForkResult::Refused;
        };
        if id.is_empty()
            || id.trim() != id
            || id.chars().any(char::is_control)
            || id.len() > catalog::SESSION_ID_BYTES
            || id == session.acp_id
        {
            return ForkResult::Refused;
        }
        let branch = SessionKey::from_acp(&connection.agent, id, connection.acp_id_is_native);
        if self.session(&branch).is_ok() || self.inner.writers.writer(&branch).is_some() {
            return ForkResult::Refused;
        }
        {
            let mut pending = self.inner.pending_forks.lock().unwrap();
            if pending.contains_key(&branch) {
                return ForkResult::Refused;
            }
            pending.insert(
                branch.clone(),
                PendingFork {
                    expected,
                    cwd: cwd.to_owned(),
                    created: SystemTime::now(),
                },
            );
        }
        // The fork may leave the new session attached. Only release the
        // new handle; its history will be loaded by the normal open path.
        if connection.declares_close() {
            let _ = connection
                .call(acp::SESSION_CLOSE, acp::close_request(id), self.timeout())
                .await;
        }
        self.inner.catalog.changed(&connection.agent);
        ForkResult::Created(branch)
    }
}

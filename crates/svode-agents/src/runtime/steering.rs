//! Inject into one live interactive turn without creating a turn or Work.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerOutcome {
    Injected,
    PromptRequired,
    Unavailable,
    Refused,
    /// Delivery could not be established. Never repeat automatically.
    Unknown,
}

impl AgentRuntime {
    /// Always consult the actual writer connection, never cached declarations.
    pub fn supports_steering(&self, witness: &SessionTurnWitness) -> bool {
        witness
            .writer
            .connection
            .upgrade()
            .is_some_and(|connection| {
                connection.steering_supported.load(Ordering::Acquire)
                    && self.is_current_session_turn(witness)
            })
    }

    /// The caller retains the original parts until acceptance and owns
    /// access checks and custody of any staged files for the existing Work.
    pub async fn steer(
        &self,
        witness: &SessionTurnWitness,
        parts: &[PromptPart],
    ) -> Result<SteerOutcome, AgentRuntimeError> {
        let Some(session) = witness.writer.session.upgrade() else {
            return Ok(SteerOutcome::Unavailable);
        };
        let connection = &session.connection;
        if !self.supports_steering(witness) || parts.is_empty() {
            return Ok(SteerOutcome::Unavailable);
        }
        let images = connection
            .info
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|info| info.capabilities.image_prompt);
        let blocks = prompt::blocks(parts, images)?;
        let params = acp::steering_request(&session.acp_id, &blocks);
        let (text, segments) = prompt::message(parts);
        let Ok(active) = session.steering.clone().try_lock_owned() else {
            return Ok(SteerOutcome::Unavailable);
        };
        let writer = &witness.writer;
        let request = {
            let projection = session.projection.lock().unwrap();
            if !*active
                || !projection.is_active_turn(witness.turn_id())
                || projection.cancel_requested()
                || projection.pending().is_some()
            {
                return Ok(SteerOutcome::Unavailable);
            }
            self.with_session_writer(
                writer.connection_id,
                witness.session(),
                |current, peer, claim| {
                    if !self.matches_session_writer(writer, current, peer, claim)
                        || !peer.steering_supported.load(Ordering::Acquire)
                    {
                        return None;
                    }
                    peer.rpc.begin_request(acp::SESSION_STEERING, params)
                },
            )
        };
        let Some(request) = request else {
            return Ok(SteerOutcome::Unavailable);
        };

        // A dropped request (or host timeout) must not release the admission
        // fence while the peer can still inject into a subsequent turn.
        let witness = witness.clone();
        let runtime = self.clone();
        let task = tokio::spawn(async move {
            let _guard = active;
            let peer = &session.connection;
            let reply = peer.rpc.finish_request(request, None).await;
            if !reply.definitive {
                peer.steering_supported.store(false, Ordering::Release);
                return SteerOutcome::Unknown;
            }
            let response = match reply.result {
                Ok(value) => value,
                Err(error) => {
                    if matches!(
                        error,
                        RpcError::Remote {
                            code: -32601 | -32602,
                            ..
                        }
                    ) {
                        peer.steering_supported.store(false, Ordering::Release);
                    }
                    return SteerOutcome::Refused;
                }
            };
            match response["outcome"].as_str() {
                Some("promptRequired") => return SteerOutcome::PromptRequired,
                Some("failed") => return SteerOutcome::Refused,
                Some("injected") => {}
                _ => {
                    peer.steering_supported.store(false, Ordering::Release);
                    return SteerOutcome::Unknown;
                }
            }
            peer.rpc.barrier().await;
            {
                let mut projection = session.projection.lock().unwrap();
                if !projection.is_active_turn(witness.turn_id())
                    || runtime
                        .with_current_prompt_writer(&witness.writer, &session, false, || ())
                        .is_none()
                {
                    return SteerOutcome::Unknown;
                }
                let id = response["messageId"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty() && id.len() <= catalog::SESSION_ID_BYTES);
                projection.injected(witness.turn_id(), id, text, segments);
            }
            runtime.inner.enforce_detail_bound();
            SteerOutcome::Injected
        });
        Ok(
            tokio::time::timeout(self.inner.config.request_timeout, task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(SteerOutcome::Unknown),
        )
    }
}

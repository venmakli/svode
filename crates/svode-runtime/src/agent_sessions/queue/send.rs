//! A selected row and a composer draft share one explicit send path.
//! The queue gate spans preflight, cancellation, settlement and admission.
use super::*;
use svode_agents::SteerOutcome;

pub(super) async fn explicit(
    host: &impl AgentHost,
    project: String,
    id: String,
    key: SessionKey,
    queue: Arc<Queue>,
    operation: Uuid,
    expected: Option<String>,
    source: Source,
    mode: Mode,
) -> Result<Reply, RuntimeError> {
    let path = Path::new(&project);
    let generation = queue.state.lock().unwrap().generation;
    host.authorize_session(&key, Some(&project))
        .await
        .inspect_err(|_| queue.pause(Pause::AccessLost))?;
    let refused = |reason| {
        Ok(Reply {
            applied: false,
            snapshot: queue.snapshot(),
            reason: Some(reason),
            turn_id: None,
        })
    };
    let Ok(_guard) = queue.gate.try_lock() else {
        return refused(Pause::Stale);
    };
    let runtime = host.sessions().runtime();
    let Some(mut current) = runtime.interactive_session(&key) else {
        queue.writer_lost();
        return refused(Pause::WriterLost);
    };
    if current.pending
        || current.cancelling
        || current.active.as_ref().map(|t| t.turn_id()) != expected.as_deref()
        || (mode == Mode::Prompt) != expected.is_none()
    {
        return refused(Pause::Stale);
    }
    let caller = host.queue_caller();
    let selected = match &source {
        Source::Row { row, .. } => Some(*row),
        Source::Draft { .. } => None,
    };
    let (message, files, uncertain) = {
        let mut s = queue.state.lock().unwrap();
        if s.retired || generation != s.generation {
            drop(s);
            return refused(Pause::Stale);
        }
        let data = match source {
            Source::Draft { message } => (message, None, false),
            Source::Row {
                row,
                version,
                confirm_duplicate,
            } => {
                let Some(row) = s
                    .row(row, version)
                    .filter(|r| r.editor.is_none() && (!r.uncertain || confirm_duplicate))
                else {
                    drop(s);
                    return refused(Pause::Stale);
                };
                row.sending = true;
                (row.message.clone(), row.files.clone(), row.uncertain)
            }
        };
        s.reservation = Some((operation, expected.clone()));
        queue.publish(&mut s);
        data
    };
    let mut dispatch = Dispatch {
        queue: queue.clone(),
        generation,
        files,
        writer: current.writer.clone(),
        runtime: runtime.clone(),
        explicit: true,
        retry: uncertain,
    };
    let hold = host.queue_hold(path);
    let worker = host.queue_worker(caller);
    let result = async {
        let authorized = worker
            .as_ref()
            .filter(|w| hold.is_some() && caller.author(w.identity_host()).is_some())
            .ok_or(Pause::AccessLost)?;
        authorized
            .authorize_session(&key, Some(&project))
            .await
            .map_err(|_| Pause::AccessLost)?;
        if selected.is_none() {
            dispatch.files = message
                .retain(host, path, &id, &key, None)
                .map_err(|_| Pause::SendFailed)?;
        }
        if let Some(files) = &dispatch.files {
            files.validate().map_err(|_| Pause::SendFailed)?;
        }
        let prompt = message
            .resolve(authorized, path, dispatch.files.as_deref())
            .map_err(|_| Pause::SendFailed)?;
        if queue.state.lock().unwrap().generation != generation {
            return Err(Pause::Stopped);
        }
        if let Some(turn) = &current.active {
            if mode == Mode::Steer {
                if !runtime.supports_steering(turn) {
                    return Err(Pause::Unsupported);
                }
                dispatch
                    .claim(&key, turn.turn_id())
                    .map_err(|_| Pause::SendFailed)?;
                let outcome = runtime.steer(turn, &prompt).await;
                let failure = match outcome {
                    Ok(SteerOutcome::Injected) => return Ok(turn.turn_id().to_owned()),
                    Ok(SteerOutcome::Unknown) => return Err(Pause::Unconfirmed),
                    Ok(SteerOutcome::PromptRequired) => Pause::PromptRequired,
                    Ok(SteerOutcome::Refused) => Pause::Refused,
                    Ok(SteerOutcome::Unavailable) => Pause::Unsupported,
                    Err(_) => Pause::SendFailed,
                };
                if !uncertain && let Some(files) = &dispatch.files {
                    files
                        .release_injection(&key, turn.turn_id())
                        .map_err(|_| Pause::Unconfirmed)?;
                }
                return Err(failure);
            }
            if !runtime.cancel_for_replacement(turn) && runtime.is_current_session_turn(turn) {
                return Err(Pause::SendFailed);
            }
        }
        if let Some(receipt) = current.latest.as_mut() {
            let mut changes = queue.changes.subscribe();
            let wait = async {
                loop {
                    if queue.state.lock().unwrap().generation != generation {
                        return Err(Pause::Stopped);
                    }
                    tokio::select! {
                        reason=settled(receipt)=>return Ok(reason),
                        _=changes.changed()=>continue,
                    }
                }
            };
            let reason = tokio::time::timeout(std::time::Duration::from_secs(60), wait)
                .await
                .map_err(|_| Pause::CancelTimeout)??;
            if mode == Mode::Replace
                && !matches!(reason, StopReason::Cancelled | StopReason::EndTurn)
            {
                return Err(Pause::Turn { reason });
            }
        }
        dispatch
            .send(host, caller, &project, &id, &key, &current, message)
            .await
    }
    .await;
    let next = runtime.interactive_session(&key);
    let mut s = queue.state.lock().unwrap();
    s.reservation = None;
    let mut restart = None;
    match &result {
        Ok(turn) => {
            if let Some(files) = &dispatch.files {
                files.complete(&key, turn);
            }
            if let Some(row) = selected {
                s.rows.retain(|r| r.id != row);
            }
            if s.rows.is_empty() {
                s.pause(Pause::Stopped);
            } else if mode != Mode::Steer && s.generation == generation && s.running() {
                if let Some(next) = next
                    && next.latest.as_ref().is_some_and(|r| r.id == *turn)
                {
                    s.generation += 1;
                    s.predecessor = expected;
                    s.waiting = Some(turn.clone());
                    restart = Some((s.generation, next));
                } else {
                    s.pause(Pause::WriterLost);
                }
            }
        }
        Err(reason) => {
            if let Some(row) = s.rows.iter_mut().find(|r| Some(r.id) == selected) {
                row.sending = false;
                row.version += 1;
                row.uncertain |= *reason == Pause::Unconfirmed;
            }
            if s.generation == generation {
                s.pause(*reason);
            }
        }
    }
    queue.publish(&mut s);
    let snapshot = s.snapshot();
    drop(s);
    if let Some((generation, current)) = restart {
        let queue = queue.clone();
        let worker = worker.expect("admitted with queue worker");
        tokio::spawn(async move {
            let _hold = hold;
            drive(worker, queue, project, id, key, generation, current).await;
        });
    }
    Ok(Reply {
        applied: result.is_ok(),
        snapshot,
        reason: result.as_ref().err().copied(),
        turn_id: result.ok(),
    })
}

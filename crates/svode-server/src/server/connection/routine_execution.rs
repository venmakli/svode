//! Existing Interface Routine execution operation owner for the protected
//! server placement. Activation stays with the complete phase-7 composition.
use super::super::project_host::CurrentRoutineTaskStart;
use super::ClientPlacement;
use std::path::Path;
use svode_agents::identity::{IdentityNamespace, SessionKey};
use svode_core::{
    agent_adapters::AgentId,
    git::path::{RootMode, normalize_repo_relative},
    index::IndexKey,
    routines::{
        authority,
        model::{
            ResolvedRoutineOwner, RoutineAutomaticConsent, RoutineDispatchBlockedCode,
            RoutineExecutionAgent, RoutineHistoryCursor, RoutineHistoryPage, RoutineLaunchLink,
            RoutineManualDispatchResult, RoutineOwnerDescriptor, RoutineOwnerInputKind,
            RoutineOwnerKind, RoutineRunLaunch, RoutineRunReasonCode, RoutineRunRecord,
            RoutineRunTerminalStatus,
        },
        operational::RoutineRunAdmitResult,
        service,
    },
};
use svode_runtime::{
    ChannelCallContext, RuntimeError,
    agent_sessions::{RoutineCatalogTarget, catalog_session_id},
    channel::{OperationOutcome, RequestAddress},
    error::AppError,
    project_runtime::{
        CurrentManualAdmissionRefusal, CurrentManualDispatchError, CurrentRoutineDispatch,
        CurrentRoutinePreflightError, PreparedCurrentManualDispatch, RoutineCatalogReadSource,
    },
    routine_execution::RoutineExecutionOperations,
    routines::host::RoutineOwnerInput,
    signals::Signal,
};

fn manual_result_error(error: CurrentManualDispatchError) -> RuntimeError {
    match error {
        CurrentManualDispatchError::CallerUnavailable => RuntimeError::ProjectionDenied,
        CurrentManualDispatchError::InvalidOperationKey => RuntimeError::OperationInstanceChanged,
        CurrentManualDispatchError::Work(error)
        | CurrentManualDispatchError::Preflight(CurrentRoutinePreflightError::Admission(error)) => {
            error
        }
        CurrentManualDispatchError::Preflight(CurrentRoutinePreflightError::SourceUnavailable) => {
            RuntimeError::AddressDenied
        }
        _ => RuntimeError::OperationOutcomeUnknown,
    }
}

// A durable record identifies the original launch, but not until an actual
// correlated first-prompt observation or a definite before-prompt refusal.
fn durable_result(
    record: &RoutineRunRecord,
    lifecycle: &svode_runtime::lifecycle::Lifecycle,
) -> Option<RoutineManualDispatchResult> {
    // Connection loss is an observation of the original accepted turn,
    // even if the provider never acknowledged receipt of its prompt.
    if (record.first_prompt_at.is_some()
        || (record.terminal_status == Some(RoutineRunTerminalStatus::Interrupted)
            && record.reason_code == Some(RoutineRunReasonCode::ConnectionLost))
        || record.has_live_writer(&lifecycle.routine_live_evidence()))
        && record.source_session_id.is_some()
        && !record.agent_session_id.is_empty()
    {
        return Some(RoutineManualDispatchResult::Started {
            routine_id: record.routine_id.clone(),
            routine_run_id: record.routine_run_id.clone(),
            launch_id: record.launch_id.clone(),
            agent_session_id: record.agent_session_id.clone(),
            source_session_id: record.source_session_id.clone(),
        });
    }
    if record.first_prompt_at.is_none()
        && record.terminal_status == Some(RoutineRunTerminalStatus::Failed)
        && matches!(
            record.reason_code,
            Some(RoutineRunReasonCode::LaunchRefused { .. } | RoutineRunReasonCode::DispatchFailed)
        )
        && !record.agent_session_id.is_empty()
    {
        return Some(RoutineManualDispatchResult::Failed {
            routine_id: record.routine_id.clone(),
            routine_run_id: record.routine_run_id.clone(),
            launch_id: record.launch_id.clone(),
            agent_session_id: record.agent_session_id.clone(),
            message: record.terminal_reason.clone().unwrap_or_default(),
            refusal: record.launch_refusal.clone(),
        });
    }
    None
}

// The original typed Space address fixes the immutable history/admission
// descriptor. A vanished definition or collection is not authority to
// choose another Space or owner.
fn routine_descriptor(
    project_path: &str,
    space_path: &str,
    space_id: String,
    owner_path: String,
    owner_kind: RoutineOwnerInputKind,
) -> Result<RoutineOwnerDescriptor, RuntimeError> {
    Ok(match owner_kind {
        RoutineOwnerInputKind::RegisteredSpace
            if owner_path == "." && (space_id == "root") == (project_path == space_path) =>
        {
            RoutineOwnerDescriptor {
                kind: if project_path == space_path {
                    RoutineOwnerKind::Project
                } else {
                    RoutineOwnerKind::Space
                },
                space_id,
                owner_path,
            }
        }
        RoutineOwnerInputKind::CollectionDirectory => RoutineOwnerDescriptor {
            kind: RoutineOwnerKind::Collection,
            space_id,
            owner_path: normalize_repo_relative(&owner_path, RootMode::Reject)
                .map_err(|_| RuntimeError::AddressDenied)?,
        },
        _ => return Err(RuntimeError::AddressDenied),
    })
}

impl ClientPlacement {
    fn routine_local(&self) -> Result<(), AppError> {
        if self.authority.is_local() {
            Ok(())
        } else {
            Err(AppError::RuntimeCapabilityUnavailable)
        }
    }

    fn routine_context<'a>(
        &self,
        context: Option<&'a ChannelCallContext>,
    ) -> Result<&'a ChannelCallContext, RuntimeError> {
        self.routine_local()?;
        context
            .filter(|context| context.caller().identity() == self.source_caller)
            .ok_or(RuntimeError::ProjectionDenied)
    }

    pub(super) async fn verify_routine_catalog_target(
        &self,
        root: &Path,
        target: &RoutineCatalogTarget,
        context: Option<&ChannelCallContext>,
    ) -> Result<(SessionKey, RoutineCatalogReadSource), AppError> {
        let denied = || AppError::RuntimeCapabilityUnavailable;
        let context = self.routine_context(context).map_err(|_| denied())?;
        let RequestAddress::Project { project } = context.target() else {
            return Err(denied());
        };
        let projects = self.placement.projects();
        // The wire carries issued Space ids. The operational store's "root"
        // sentinel is not a wire alias and cannot reinterpret a child id.
        if target.space_id == "root" {
            return Err(denied());
        }
        let project_root = target.space_id == project.project_id;
        let key = if project_root {
            IndexKey::Root(root.to_owned())
        } else {
            IndexKey::Space {
                project: root.to_owned(),
                space_id: target.space_id.clone(),
            }
        };
        let space = projects
            .index()
            .dir_for_key(&key)
            .await
            .map_err(|_| denied())?;
        let descriptor = routine_descriptor(
            root.to_str().ok_or_else(denied)?,
            space.to_str().ok_or_else(denied)?,
            if project_root {
                "root".into()
            } else {
                target.space_id.clone()
            },
            target.owner_path.clone(),
            target.owner_kind,
        )
        .map_err(|_| denied())?;
        let (record, source) = projects
            .read_current_routine_catalog_run(
                &self.lifecycle,
                context.caller(),
                project,
                &descriptor,
                &target.routine_run_id,
            )
            .await
            .map_err(|_| denied())?
            .ok_or_else(denied)?;
        let admission = record
            .admission
            .filter(|admission| {
                admission.project_id == project.project_id
                    && admission.owner == descriptor
                    && admission.runtime.machine_id == project.machine_id
                    && admission.initiator.participant_id() == self.source_caller.participant_id
            })
            .ok_or_else(denied)?;
        if record.launch != RoutineRunLaunch::Acp
            || record.launch_id != target.launch_id
            || record.agent_session_id != target.session_id
        {
            return Err(denied());
        }
        let RoutineExecutionAgent::Agent {
            agent: Some(agent), ..
        } = admission.executor
        else {
            return Err(denied());
        };
        let agent = AgentId::parse(&agent).map_err(|_| denied())?;
        let source_id = record.source_session_id.ok_or_else(denied)?;
        [IdentityNamespace::Native, IdentityNamespace::Acp]
            .into_iter()
            .map(|namespace| SessionKey {
                agent: agent.as_str().to_owned(),
                namespace,
                session_id: source_id.clone(),
            })
            .find(|key| catalog_session_id(&agent, key) == target.session_id)
            .map(|key| (key, source))
            .ok_or_else(denied)
    }

    fn routine_fenced(&self) -> RuntimeError {
        RuntimeError::Operation {
            code: "routine_execution_fenced".into(),
            evidence: serde_json::to_value(self.lifecycle.status()).unwrap_or_default(),
        }
    }

    async fn routine_consent(
        &self,
        owner: &ResolvedRoutineOwner,
        update: Option<bool>,
    ) -> Result<RoutineAutomaticConsent, AppError> {
        // Same already-held source/store owner as actual protected
        // dispatch; do not create a missing operational store here.
        let store = self
            .placement
            .projects()
            .routines()
            .hold_verified_discovery_store(&owner.index_key, &owner.space_path)
            .await?;
        store.recheck_incarnation()?;
        let current = service::resolve_owner(
            &owner.project_path,
            &owner.space_path,
            &owner.descriptor.space_id,
            &owner.descriptor.owner_path,
            match owner.descriptor.kind {
                RoutineOwnerKind::Collection => RoutineOwnerInputKind::CollectionDirectory,
                RoutineOwnerKind::Project | RoutineOwnerKind::Space => {
                    RoutineOwnerInputKind::RegisteredSpace
                }
            },
        )?;
        if current.descriptor != owner.descriptor || current.owner_root != owner.owner_root {
            return Err(AppError::PathNotAccessible(
                owner.descriptor.owner_path.clone(),
            ));
        }
        let enabled = match update {
            Some(enabled) => authority::set_key(&owner.space_path, &owner.identity(), enabled)?,
            None => authority::read_key(&owner.space_path, &owner.identity())?,
        };
        let storage_reset_pending = authority::recovery_required(&owner.space_path)?;
        store.recheck_incarnation()?;
        if update.is_some() {
            self.placement.signals().publish(&Signal::routine(
                svode_core::routines::model::RoutineInvalidationPayload::from_owner(owner),
            ));
        }
        Ok(RoutineAutomaticConsent {
            enabled,
            storage_reset_pending,
        })
    }
}

impl RoutineExecutionOperations for ClientPlacement {
    async fn routines_resolve_launches(
        &self,
        project_path: String,
        launch_ids: Vec<String>,
        session_ids: Vec<String>,
    ) -> Result<Vec<RoutineLaunchLink>, AppError> {
        self.routine_local()?;
        Ok(service::resolve_launches(
            self.placement.projects().routines(),
            self.placement.projects().index(),
            Path::new(&project_path),
            &launch_ids,
            &session_ids,
        )
        .await?)
    }

    async fn routines_read_history(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        cursor: Option<RoutineHistoryCursor>,
        limit: u32,
        context: Option<&ChannelCallContext>,
    ) -> Result<RoutineHistoryPage, RuntimeError> {
        let context = self.routine_context(context)?;
        let RequestAddress::Space {
            project,
            space_id: target_space,
        } = context.target()
        else {
            return Err(RuntimeError::AddressDenied);
        };
        if space_id != target_space.as_deref().unwrap_or("root") {
            return Err(RuntimeError::AddressDenied);
        }
        let descriptor =
            routine_descriptor(&project_path, &space_path, space_id, owner_path, owner_kind)?;
        self.placement
            .projects()
            .read_current_routine_history(
                &self.lifecycle,
                context.caller(),
                project,
                &descriptor,
                &routine_id,
                cursor.as_ref(),
                limit,
            )
            .await
            .map_err(|error| match error {
                CurrentRoutinePreflightError::Store(error) => {
                    RuntimeError::from(AppError::from(error))
                }
                _ => RuntimeError::AddressDenied,
            })
    }

    async fn routines_stop_run(
        &self,
        _project_path: String,
        routine_run_id: String,
        context: Option<&ChannelCallContext>,
    ) -> Result<(), RuntimeError> {
        let context = self.routine_context(context)?;
        let RequestAddress::Project { project } = context.target() else {
            return Err(RuntimeError::AddressDenied);
        };
        self.placement
            .projects()
            .stop_current_routine_run(&self.lifecycle, context.caller(), project, &routine_run_id)
            .await
    }

    async fn routines_get_automatic_consent(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
    ) -> Result<RoutineAutomaticConsent, AppError> {
        self.routine_local()?;
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        self.routine_consent(&owner, None).await
    }

    async fn routines_set_automatic_consent(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        enabled: bool,
    ) -> Result<RoutineAutomaticConsent, AppError> {
        self.routine_local()?;
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        self.routine_consent(&owner, Some(enabled)).await
    }

    async fn routines_acknowledge_storage_recovery(
        &self,
        space_path: String,
    ) -> Result<(), AppError> {
        self.routine_local()?;
        let space = Path::new(&space_path);
        let key = self
            .placement
            .projects()
            .index()
            .key_for_space_dir(space)
            .await
            .ok_or_else(|| AppError::PathNotAccessible(space_path.clone()))?;
        let store = self
            .placement
            .projects()
            .routines()
            .hold_verified_discovery_store(&key, space)
            .await?;
        store.recheck_incarnation()?;
        authority::acknowledge_recovery(space)?;
        store.recheck_incarnation()?;
        Ok(())
    }

    async fn routines_dispatch_manual(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        expected_fingerprint: Option<String>,
        supports_confirmation: Option<bool>,
        confirmed_previous_run_id: Option<String>,
        context: Option<&ChannelCallContext>,
    ) -> Result<RoutineManualDispatchResult, RuntimeError> {
        let context = self.routine_context(context)?;
        let RequestAddress::Space {
            project,
            space_id: target_space,
        } = context.target()
        else {
            return Err(RuntimeError::AddressDenied);
        };
        if space_id != target_space.as_deref().unwrap_or("root") {
            return Err(RuntimeError::AddressDenied);
        }
        let operation = context.key().ok_or(RuntimeError::OperationKeyRequired)?;
        // The descriptor is immutable original request scope. In particular
        // do not resolve a possibly deleted Collection before keyed replay.
        let descriptor =
            routine_descriptor(&project_path, &space_path, space_id, owner_path, owner_kind)?;

        if confirmed_previous_run_id.is_some() && supports_confirmation != Some(true) {
            return Err(RuntimeError::ProjectionDenied);
        }
        match Box::pin(self.placement.prepare_current_manual_dispatch(
            context.caller(),
            operation,
            project,
            &descriptor,
            &routine_id,
            expected_fingerprint.as_deref(),
            confirmed_previous_run_id.as_deref(),
        ))
        .await
        .map_err(manual_result_error)?
        {
            PreparedCurrentManualDispatch::Existing(record) => {
                durable_result(&record, &self.lifecycle)
                    .ok_or(RuntimeError::OperationOutcomeUnknown)
            }
            PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::Blocked {
                code,
                message,
                refusal,
                ..
            }) => Ok(RoutineManualDispatchResult::Blocked {
                previous_run_id: None,
                routine_id,
                code,
                message,
                refusal,
            }),
            PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::AlreadyRunning(
                record,
            )) => {
                // Work by itself is not proof of a sent first prompt. Only
                // the genuine publication for this exact original run or a
                // correlated durable observation can support the Focused DTO.
                let publication =
                    self.lifecycle
                        .accepted_routine_prompts()
                        .into_iter()
                        .any(|producer| {
                            producer.scope().routine_run_id == record.routine_run_id
                                && producer.scope().launch_id == record.launch_id
                                && producer.scope().routine_id == record.routine_id
                                && producer.scope().project_id == project.project_id
                                && producer.scope().owner == descriptor
                        });
                if !(publication || record.first_prompt_at.is_some())
                    || record.source_session_id.is_none()
                {
                    return Err(RuntimeError::OperationOutcomeUnknown);
                }
                Ok(RoutineManualDispatchResult::Focused {
                    routine_id: record.routine_id,
                    routine_run_id: record.routine_run_id,
                    launch_id: record.launch_id,
                    agent_session_id: record.agent_session_id,
                    source_session_id: record.source_session_id,
                })
            }
            PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::Fenced(_)) => {
                Err(self.routine_fenced())
            }
            PreparedCurrentManualDispatch::Refused {
                refusal,
                never_started_cleared,
            } => {
                if !never_started_cleared {
                    return Err(RuntimeError::OperationOutcomeUnknown);
                }
                match refusal {
                    CurrentManualAdmissionRefusal::Ordinary(result) => match *result {
                        RoutineRunAdmitResult::ConfirmationRequired(id) => {
                            let supported = supports_confirmation == Some(true);
                            Ok(RoutineManualDispatchResult::Blocked {
                                routine_id,
                                previous_run_id: supported.then_some(id),
                                code: if supported {
                                    RoutineDispatchBlockedCode::ConfirmationRequired
                                } else {
                                    RoutineDispatchBlockedCode::InvalidRoutine
                                },
                                message: "The previous agent may still be running. Confirm the restart in Svode.".into(),
                                refusal: None,
                            })
                        }
                        RoutineRunAdmitResult::StaleConfirmation => {
                            Ok(RoutineManualDispatchResult::Blocked {
                                routine_id,
                                previous_run_id: None,
                                code: RoutineDispatchBlockedCode::FingerprintConflict,
                                message: "The previous attempt changed. Refresh the Routine before starting again.".into(),
                                refusal: None,
                            })
                        }
                        RoutineRunAdmitResult::KeyMismatch => {
                            Err(RuntimeError::OperationKeyMismatch)
                        }
                        RoutineRunAdmitResult::Fenced(_) | RoutineRunAdmitResult::Unsettled(_) => {
                            Err(self.routine_fenced())
                        }
                        _ => Err(RuntimeError::OperationOutcomeUnknown),
                    },
                    CurrentManualAdmissionRefusal::ClearancePending(_) => {
                        Err(self.routine_fenced())
                    }
                }
            }
            PreparedCurrentManualDispatch::ScopePrepared(handoff) => {
                let run = handoff.record().clone();
                let started = Box::pin(self.placement.start_current_routine_task(handoff))
                    .await
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                match started {
                    CurrentRoutineTaskStart::Accepted { publication, .. } => {
                        let session = publication.session();
                        let agent = AgentId::parse(&session.agent)
                            .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                        Ok(RoutineManualDispatchResult::Started {
                            routine_id: run.routine_id,
                            routine_run_id: run.routine_run_id,
                            launch_id: run.launch_id,
                            agent_session_id: svode_runtime::agent_sessions::catalog_session_id(
                                &agent, session,
                            ),
                            source_session_id: Some(session.session_id.clone()),
                        })
                    }
                    CurrentRoutineTaskStart::Refused(_) => {
                        let record = self
                            .placement
                            .projects()
                            .read_scoped_manual_outcome_by_key(
                                &self.lifecycle,
                                context.caller(),
                                operation,
                                context.target(),
                            )
                            .await
                            .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                        record
                            .as_ref()
                            .and_then(|row| durable_result(row, &self.lifecycle))
                            .ok_or(RuntimeError::OperationOutcomeUnknown)
                    }
                }
            }
            PreparedCurrentManualDispatch::StartUnconfirmed { record, .. } => {
                durable_result(&record, &self.lifecycle)
                    .ok_or(RuntimeError::OperationOutcomeUnknown)
            }
            // Neutral Ready is not an admitted launch.
            _ => Err(RuntimeError::OperationOutcomeUnknown),
        }
    }

    async fn routines_manual_outcome_by_key(
        &self,
        context: ChannelCallContext,
    ) -> Result<OperationOutcome, RuntimeError> {
        let context = self.routine_context(Some(&context))?;
        let key = context.key().ok_or(RuntimeError::OperationKeyRequired)?;
        let record = match self
            .placement
            .projects()
            .read_scoped_manual_outcome_by_key(
                &self.lifecycle,
                context.caller(),
                key,
                context.target(),
            )
            .await
        {
            Ok(record) => record,
            Err(error) => match manual_result_error(error) {
                RuntimeError::OperationOutcomeUnknown => return Ok(OperationOutcome::Unknown),
                error => return Err(error),
            },
        };
        match record
            .as_ref()
            .and_then(|row| durable_result(row, &self.lifecycle))
        {
            Some(result) => Ok(OperationOutcome::Completed {
                value: serde_json::to_value(result).map_err(|error| {
                    RuntimeError::ResponseEncoding {
                        message: error.to_string(),
                    }
                })?,
            }),
            None => Ok(OperationOutcome::Unknown),
        }
    }
}

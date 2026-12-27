//! A linked session has a separate recipient and channel. Only a live
//! membership and the original selection can authorize its commands.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};
use svode_protocol::{
    Capability, ProjectAddress, RuntimeError,
    routing::{Target, operations},
};
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Association {
    pub group_id: Uuid,
    pub origin: ProjectAddress,
    pub target: ProjectAddress,
    #[serde(default)]
    pub origin_admission: Uuid,
    #[serde(default)]
    pub target_admission: Uuid,
}

impl Association {
    pub fn admit(
        &self,
        origin: Option<&ProjectAddress>,
        bound: bool,
        current_epoch: bool,
    ) -> Result<(), RuntimeError> {
        if self.origin == self.target {
            return Err(RuntimeError::AddressDenied);
        }
        if !current_epoch || !bound || origin.is_some_and(|address| address != &self.origin) {
            return Err(RuntimeError::RuntimeRestarted);
        }
        origin.ok_or(RuntimeError::RemoteConnectionUnavailable)?;
        Ok(())
    }

    pub fn verify_owner(
        &self,
        machine: Uuid,
        participant: Uuid,
        local_machine: Uuid,
        local_participant: Uuid,
    ) -> Result<(), RuntimeError> {
        if self.target.machine_id != machine
            || (machine == local_machine && participant != local_participant)
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
}

pub struct Binding {
    pub id: Uuid,
    pub association: Association,
    pub recipient: String,
    pub epoch: u64,
    participant: OnceLock<Uuid>,
}

impl Binding {
    pub fn new(id: Uuid, association: Association, recipient: String, epoch: u64) -> Self {
        Self {
            id,
            association,
            recipient,
            epoch,
            participant: OnceLock::new(),
        }
    }

    pub fn participant(&self) -> Option<Uuid> {
        self.participant.get().copied()
    }

    pub fn confirm(&self, participant: Uuid) -> Result<(), RuntimeError> {
        if self.participant.get_or_init(|| participant) != &participant {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    pub fn current(
        &self,
        epoch: u64,
        origin_bound: bool,
        same_origin: bool,
        target: &ProjectAddress,
    ) -> bool {
        self.epoch == epoch && origin_bound && same_origin && self.association.target == *target
    }

    pub fn superseded(&self, recipient: &str, epoch: u64, same_origin: bool) -> bool {
        self.recipient == recipient && (self.epoch < epoch || (self.epoch == epoch && !same_origin))
    }

    pub fn verify_list(
        &self,
        participant: Uuid,
        list: &Value,
        hello: &svode_protocol::ServerHello,
    ) -> Result<(), RuntimeError> {
        if self.association.target.machine_id != hello.machine.id
            || participant != hello.caller.participant_id
            || (list["terminalInstanceId"].is_string()
                && list["terminalInstanceId"] != json!(hello.instance_id))
        {
            return Err(RuntimeError::RuntimeRestarted);
        }
        Ok(())
    }

    pub fn acquire_again(&self, activate: bool, local: bool, disconnected: bool) -> bool {
        activate && local && disconnected
    }

    pub fn prepare(
        &self,
        target: &ProjectAddress,
        root: &str,
        operation: &str,
        params: &mut Value,
    ) -> Result<(), RuntimeError> {
        if &self.association.target != target {
            return Err(RuntimeError::AddressDenied);
        }
        let route = operations::lookup(operation)
            .filter(|route| allowed(route.name))
            .ok_or(RuntimeError::CapabilityUnavailable)?;
        if matches!(route.target, Target::OptionalProject | Target::AgentWorkdir) {
            let params = params.as_object_mut().ok_or(RuntimeError::AddressDenied)?;
            if params.get("projectPath").is_none_or(Value::is_null) {
                params.insert("projectPath".into(), json!(root));
            }
        }
        Ok(())
    }
}

/// The adapter keeps the physical reader and channel with each binding.
/// Removed entries cease to be addressable before cancellation starts.
pub struct Sources<T>(HashMap<Uuid, Arc<T>>);

impl<T> Default for Sources<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T: AsRef<Binding>> Sources<T> {
    pub fn get(&self, recipient: &str, id: Uuid) -> Result<Arc<T>, RuntimeError> {
        self.0
            .get(&id)
            .filter(|entry| entry.as_ref().as_ref().recipient == recipient)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)
    }

    pub fn current(&self, expected: &T) -> bool {
        self.0
            .get(&expected.as_ref().id)
            .is_some_and(|entry| std::ptr::eq(entry.as_ref(), expected))
    }

    pub fn routes(&self) -> impl Iterator<Item = &Arc<T>> {
        self.0.values()
    }

    pub fn matching<'a>(
        &'a self,
        recipient: &'a str,
        association: &'a Association,
    ) -> impl Iterator<Item = &'a Arc<T>> {
        self.routes().filter(move |entry| {
            let binding = entry.as_ref().as_ref();
            binding.recipient == recipient && &binding.association == association
        })
    }

    pub fn existing(
        &self,
        recipient: &str,
        epoch: u64,
        association: &Association,
    ) -> Option<Arc<T>> {
        self.matching(recipient, association)
            .find(|entry| entry.as_ref().as_ref().epoch == epoch)
            .cloned()
    }

    pub fn install(&mut self, entry: Arc<T>) -> Result<Arc<T>, RuntimeError> {
        let binding = entry.as_ref().as_ref();
        if let Some(other) = self.existing(&binding.recipient, binding.epoch, &binding.association)
        {
            return Ok(other);
        }
        if self.0.contains_key(&binding.id) {
            return Err(RuntimeError::AddressDenied);
        }
        self.0.insert(binding.id, entry.clone());
        Ok(entry)
    }

    pub fn release(&mut self, recipient: &str, id: Option<Uuid>) -> Vec<Arc<T>> {
        self.retire(|entry| {
            let binding = entry.as_ref();
            binding.recipient == recipient && id.is_none_or(|id| binding.id == id)
        })
    }

    pub fn retire(&mut self, mut remove: impl FnMut(&T) -> bool) -> Vec<Arc<T>> {
        let mut removed = Vec::new();
        self.0.retain(|_, entry| {
            if remove(entry) {
                removed.push(entry.clone());
                false
            } else {
                true
            }
        });
        removed
    }
}

#[derive(Clone, Copy)]
pub enum Read {
    Saved,
    Observe,
    Refresh,
}

impl Read {
    pub fn new(passive: bool, force: bool) -> Self {
        if passive {
            Self::Saved
        } else if force {
            Self::Refresh
        } else {
            Self::Observe
        }
    }
    pub fn passive(self) -> bool {
        matches!(self, Self::Saved)
    }
    pub fn operation(self) -> &'static str {
        match self {
            Self::Saved => operations::agent_sessions_list_saved.name,
            Self::Refresh => operations::agent_sessions_refresh.name,
            Self::Observe => operations::agent_sessions_list.name,
        }
    }

    pub fn offline_local(self, error: &RuntimeError, local: bool) -> bool {
        !self.passive() && local && !matches!(error, RuntimeError::AddressDenied)
    }

    pub fn available(
        self,
        binding: &Binding,
        root: String,
        list: Value,
        spaces: Value,
        previous: Option<&Value>,
        capabilities: &[Capability],
        local: bool,
        generation: u64,
        instance: Uuid,
    ) -> Value {
        let list = if self.passive() {
            read_only_session_snapshot(list)
        } else {
            list
        };
        let confirmed = confirmed_sources(&list);
        json!({
            "hostNativeOpen": !self.passive() && capabilities.contains(&Capability::ContentSource) && local,
            "lease": (!self.passive()).then_some(binding.id),
            "projectPath": root,
            "list": list,
            "spaces": spaces,
            "snapshot": previous,
            "capabilities": capabilities,
            "generation": generation,
            "instanceId": instance,
            "confirmedSources": confirmed,
            "available": true
        })
    }

    pub fn unavailable(
        self,
        error: RuntimeError,
        lease: Option<Uuid>,
        root: Option<String>,
        snapshot: Option<Value>,
    ) -> Value {
        let reason = match error {
            RuntimeError::CapabilityUnavailable => "capabilityUnavailable",
            RuntimeError::AddressDenied => "addressDenied",
            _ => "unavailable",
        };
        json!({
            "available":false,
            "lease":lease.filter(|_|!self.passive()),
            "projectPath":root,
            "snapshot":snapshot.filter(|_|!matches!(error,RuntimeError::AddressDenied)),
            "error":reason,
        })
    }
}

pub fn requires_active_artifacts(operation: &str) -> bool {
    !matches!(
        operation,
        "agent_sessions_list"
            | "agent_sessions_list_saved"
            | "agent_sessions_refresh"
            | "agent_sessions_hot_status"
            | "list_spaces"
            | "agent_runtime_unsubscribe"
            | "terminal_unsubscribe"
            | "agent_runtime_release_session"
            | "agent_runtime_release_draft"
            | "agent_sessions_release_catalog"
    )
}

fn allowed(operation: &str) -> bool {
    matches!(
        operation,
        "list_spaces"
            | "search_project_files"
            | "search_project_pages_by_title"
            | "project_path_kind"
            | "agent_sessions_list"
            | "agent_sessions_list_saved"
            | "agent_sessions_refresh"
            | "agent_sessions_hot_status"
            | "agent_sessions_hold_catalog"
            | "agent_sessions_release_catalog"
            | "agent_sessions_raise_catalog"
            | "agent_sessions_reenter"
            | "agent_runtime_subscribe"
            | "agent_runtime_unsubscribe"
            | "agent_runtime_detail"
            | "agent_runtime_child_detail"
            | "agent_runtime_child_media"
            | "agent_runtime_child_cancel"
            | "agent_runtime_media"
            | "agent_runtime_prompt"
            | "agent_runtime_queue"
            | "agent_runtime_queue_snapshot"
            | "agent_runtime_fork_session"
            | "agent_runtime_set_setting"
            | "agent_runtime_cancel"
            | "agent_runtime_answer"
            | "agent_runtime_check"
            | "agent_runtime_hold_draft"
            | "agent_runtime_release_draft"
            | "agent_runtime_last_declarations"
            | "agent_runtime_start_session"
            | "agent_runtime_open_session"
            | "agent_runtime_release_session"
            | "agent_setup_chat_agents"
            | "agent_default_get"
            | "agent_default_set"
            | "terminal_spawn_session"
            | "terminal_register_agent_session"
            | "terminal_subscribe"
            | "terminal_unsubscribe"
            | "terminal_write"
            | "terminal_resize"
            | "terminal_kill"
            | "terminal_takeover"
            | "terminal_prepare_paths"
            | "terminal_prepare_resource_paths"
    )
}

fn confirmed_sources(list: &Value) -> Vec<&str> {
    if !complete(list) {
        return Vec::new();
    }
    list["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["source"].as_str())
        .collect()
}

/// Storage is local to the device. Only a complete list can replace a
/// saved snapshot. A partial read can still serve as inert metadata when
/// there is no prior snapshot for this participant.
pub struct SnapshotUpdate {
    pub retire: bool,
    pub save: bool,
    pub show_read: bool,
}

impl SnapshotUpdate {
    pub fn plan(list: &Value, same_owner: Option<bool>, offline: bool) -> Self {
        let save = complete(list);
        Self {
            retire: same_owner == Some(false),
            save,
            show_read: offline && (same_owner != Some(true) || save),
        }
    }
}

pub fn complete(result: &Value) -> bool {
    result["status"] == "ok"
        && result["cache"]["mode"] == "current"
        && result["sources"].as_array().is_some_and(|sources| {
            !sources.is_empty() && sources.iter().all(|source| source["status"] == "ok")
        })
}

pub fn read_only_session_snapshot(mut result: Value) -> Value {
    if let Some(sources) = result["sources"].as_array_mut() {
        for source in sources {
            if let Some(source) = source.as_object_mut() {
                source.insert("diagnostics".into(), json!([]));
            }
        }
    }
    for key in [
        "pendingTerminals",
        "terminalInstanceId",
        "agentTerminalsWithoutSession",
    ] {
        if let Some(row) = result.as_object_mut() {
            row.remove(key);
        }
    }
    if let Some(rows) = result["sessions"].as_array_mut() {
        for row in rows {
            if let Some(row) = row.as_object_mut() {
                row.remove("resumeCommand");
                if row
                    .get("runtime")
                    .is_some_and(|runtime| runtime["ptyId"].is_string() && runtime["live"] == true)
                {
                    row.insert("sourceHadTerminal".into(), json!(true));
                }
                if let Some(runtime) = row.get_mut("runtime").and_then(Value::as_object_mut) {
                    for key in ["ptyId", "pid", "acpSession"] {
                        runtime.remove(key);
                    }
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lease(Binding);
    impl AsRef<Binding> for Lease {
        fn as_ref(&self) -> &Binding {
            &self.0
        }
    }
    fn source(id: u128, recipient: &str) -> Arc<Lease> {
        let address = |machine_id| ProjectAddress {
            machine_id: Uuid::from_u128(machine_id),
            project_id: "same".into(),
        };
        let association = Association {
            group_id: Uuid::from_u128(10),
            origin: address(1),
            target: address(2),
            origin_admission: Uuid::from_u128(11),
            target_admission: Uuid::from_u128(12),
        };
        Arc::new(Lease(Binding::new(
            Uuid::from_u128(id),
            association,
            recipient.into(),
            3,
        )))
    }

    #[test]
    fn release_is_exact_and_late_deliveries_cannot_follow_a_reopened_source() {
        let mut sources = Sources::default();
        let a = sources.install(source(20, "a")).unwrap();
        let b = sources.install(source(21, "b")).unwrap();
        let concurrent = sources.install(source(22, "a")).unwrap();
        assert!(Arc::ptr_eq(&a, &concurrent));
        assert!(sources.get("b", a.0.id).is_err());
        assert!(sources.release("b", Some(a.0.id)).is_empty());
        assert!(sources.current(&a));
        assert_eq!(sources.release("a", Some(a.0.id)).len(), 1);
        let reopened = sources.install(source(23, "a")).unwrap();
        assert!(!sources.current(&a));
        assert!(sources.current(&reopened));
        assert!(!reopened.0.superseded("a", 2, false));
        assert!(!a.0.current(4, true, true, &a.0.association.target));
        assert!(!a.0.current(3, true, false, &a.0.association.target));
        assert_eq!(sources.release("a", None).len(), 1);
        assert!(sources.current(&b));
    }

    #[test]
    fn commands_pin_target_and_participant_without_exposing_artifact_operations() {
        let a = source(20, "a");
        let binding = &a.0;
        let association = &binding.association;
        assert!(
            association
                .admit(Some(&association.origin), true, true)
                .is_ok()
        );
        assert!(
            association
                .admit(Some(&association.target), true, true)
                .is_err()
        );
        binding.confirm(Uuid::from_u128(9)).unwrap();
        assert!(binding.confirm(Uuid::from_u128(8)).is_err());
        let mut params = json!({});
        binding
            .prepare(
                &association.target,
                "B",
                "agent_runtime_answer",
                &mut params,
            )
            .unwrap();
        assert_eq!(params["projectPath"], "B");
        assert!(
            binding
                .prepare(
                    &association.origin,
                    "A",
                    "agent_runtime_answer",
                    &mut params
                )
                .is_err()
        );
        for operation in ["git_sync", "write_page_body", "unknown"] {
            assert!(
                binding
                    .prepare(&association.target, "B", operation, &mut params)
                    .is_err()
            );
        }
        assert!(requires_active_artifacts("agent_runtime_answer"));
        assert!(!requires_active_artifacts("agent_runtime_unsubscribe"));
    }

    #[test]
    fn passive_and_incomplete_reads_never_grant_a_lease_or_prove_false_absence() {
        let a = source(20, "a");
        let read = Read::new(true, true);
        assert_eq!(read.operation(), "agent_sessions_list_saved");
        let mut list = json!({"status":"ok","cache":{"mode":"current"},"sources":[{"source":"fixture","status":"ok"}],"sessions":[{"runtime":{"ptyId":"pty","live":true}}]});
        let view = read.available(
            &a.0,
            "root".into(),
            list.clone(),
            Value::Null,
            None,
            &[Capability::ContentSource],
            true,
            1,
            Uuid::nil(),
        );
        assert!(view["lease"].is_null());
        assert_eq!(view["hostNativeOpen"], false);
        assert_eq!(view["confirmedSources"], json!(["fixture"]));
        assert!(view["list"]["sessions"][0]["runtime"]["ptyId"].is_null());
        list["status"] = json!("partial");
        assert!(confirmed_sources(&list).is_empty());
        let update = SnapshotUpdate::plan(&list, Some(true), true);
        assert!(!update.retire && !update.save && !update.show_read);
        let update = SnapshotUpdate::plan(&list, Some(false), true);
        assert!(update.retire && !update.save && update.show_read);
        let denied = read.unavailable(RuntimeError::AddressDenied, Some(a.0.id), None, Some(list));
        assert!(denied["snapshot"].is_null() && denied["lease"].is_null());
    }
}

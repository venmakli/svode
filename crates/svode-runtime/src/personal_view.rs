//! The saved query overlay belongs to the authenticated participant of the
//! separately served project, not to its Git schema or to a client window.
use crate::{
    error::AppError,
    identity::RuntimeHost,
    registry::{operations, space_address},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};
use svode_core::git::path::{RootMode, normalize_repo_relative};

operations! {
    capability PersonalViewQuery;
    trait PersonalViewOperations {
        Read => personal_view_read(space: String, collection_path: String, view_name: String, project_path: Option<String>)
            -> PersonalViewState, AppError; Space, Read; |p| space_address!(p, project);
            @contained ["collectionPath"];
            @channel ["space" => space_path, "projectPath" => project_path];
        Write => personal_view_write(space: String, collection_path: String, view_name: String, state: Option<Value>, project_path: Option<String>)
            -> PersonalViewState, AppError; Space, Change; |p| space_address!(p, project);
            @contained ["collectionPath"];
            @channel ["space" => space_path, "projectPath" => project_path];
    }
}

/// Embedded Desktop preserves the existing client-side storage. Only an
/// explicit Client response permits using that store (never a channel error).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "owner", rename_all = "camelCase")]
pub enum PersonalViewState {
    Client,
    Participant { state: Option<Value> },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ViewKey {
    project_id: String,
    space_id: Option<String>,
    collection_path: String,
    view_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    key: ViewKey,
    state: Value,
}

// The personal standalone runtime is bound to its one authenticated owner.
// A project is identified by the registry's issued id, never a host path
// supplied as a state filename. This remains separate from portable data.
fn target(
    host: &RuntimeHost,
    project: &Path,
    space: &Path,
    collection_path: &str,
    view_name: String,
) -> Result<(PathBuf, ViewKey), AppError> {
    let registered = svode_core::project::registry::find_by_path(host.config_dir(), project)?;
    let project = project.canonicalize()?;
    let space = space.canonicalize()?;
    let space_id = if project == space {
        None
    } else {
        let spaces = svode_core::page::registered_spaces(&project)
            .map_err(|e| AppError::General(e.to_string()))?;
        Some(
            spaces
                .into_iter()
                .find_map(|candidate| {
                    let resolved =
                        svode_core::page::resolve_space_target(&project, Some(&candidate.id))
                            .ok()?;
                    (resolved.space_path == space).then_some(candidate.id)
                })
                .ok_or_else(|| AppError::PathNotAccessible("Unknown view Space".into()))?,
        )
    };
    let collection_path = normalize_repo_relative(collection_path, RootMode::Allow)
        .map_err(|e| AppError::General(e.to_string()))?;
    if view_name.is_empty() || view_name.len() > 1024 {
        return Err(AppError::General("Invalid view name".into()));
    }
    Ok((
        host.config_dir()
            .join("personal-view-queries")
            .join(format!("{}.json", host.identity().owner().participant_id)),
        ViewKey {
            project_id: registered.id,
            space_id,
            collection_path,
            view_name,
        },
    ))
}

static LOCK: Mutex<()> = Mutex::new(());

fn read_entries(path: &Path) -> Result<Vec<Entry>, AppError> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn write_entries(path: &Path, entries: &[Entry]) -> Result<(), AppError> {
    let directory = path.parent().expect("participant query directory");
    fs::create_dir_all(directory)?;
    let bytes = serde_json::to_vec(entries)?;
    let mut temp = tempfile::Builder::new()
        .prefix("query-")
        .tempfile_in(directory)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| AppError::Io(e.error))?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

/// The overlay may contain stale/invalid field rules that the query editor
/// must render as warnings. Preserve them rather than executing them here.
/// Reject values outside the agreed overlay envelope.
fn validate(state: Option<Value>) -> Result<Option<Value>, AppError> {
    let Some(state) = state else { return Ok(None) };
    let invalid = || AppError::General("Invalid personal view query".into());
    let map = state.as_object().ok_or_else(invalid)?;
    if serde_json::to_vec(&state)?.len() > 1024 * 1024
        || map.keys().any(|key| {
            !matches!(
                key.as_str(),
                "filter" | "sort" | "groupBy" | "baseViewHash" | "updatedAt"
            )
        })
        || !map
            .get("baseViewHash")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        || !map
            .get("updatedAt")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        || map.get("filter").is_some_and(|rules| {
            !rules.as_array().is_some_and(|rules| {
                rules.iter().all(|rule| {
                    rule.as_object().is_some_and(|fields| {
                        fields.get("field").is_some_and(Value::is_string)
                            && fields.get("op").is_some_and(Value::is_string)
                            && fields.get("values").is_none_or(Value::is_array)
                    })
                })
            })
        })
        || map.get("sort").is_some_and(|rules| {
            !rules.as_array().is_some_and(|rules| {
                rules.iter().all(|rule| {
                    rule.as_object().is_some_and(|fields| {
                        fields.get("field").is_some_and(Value::is_string)
                            && fields.get("desc").is_none_or(Value::is_boolean)
                    })
                })
            })
        })
        || map
            .get("groupBy")
            .is_some_and(|v| !v.is_null() && !v.is_string())
    {
        return Err(invalid());
    }
    Ok(["filter", "sort", "groupBy"]
        .iter()
        .any(|key| map.contains_key(*key))
        .then_some(state))
}

pub fn read(
    host: &RuntimeHost,
    project: &Path,
    space: &Path,
    collection: &str,
    view: String,
) -> Result<PersonalViewState, AppError> {
    let (file, key) = target(host, project, space, collection, view)?;
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    Ok(PersonalViewState::Participant {
        state: validate(
            read_entries(&file)?
                .into_iter()
                .find(|entry| entry.key == key)
                .map(|entry| entry.state),
        )?,
    })
}

pub fn write(
    host: &RuntimeHost,
    project: &Path,
    space: &Path,
    collection: &str,
    view: String,
    state: Option<Value>,
) -> Result<(PersonalViewState, bool), AppError> {
    let (file, key) = target(host, project, space, collection, view)?;
    let state = validate(state)?;
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut entries = read_entries(&file)?;
    let current = entries
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| &entry.state);
    let changed = current != state.as_ref();
    if changed {
        entries.retain(|entry| entry.key != key);
        if let Some(state) = &state {
            entries.push(Entry {
                key,
                state: state.clone(),
            });
        }
        write_entries(&file, &entries)?;
    }
    Ok((PersonalViewState::Participant { state }, changed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_overlay_preserves_stale_rules_but_rejects_invalid_envelopes() {
        let saved = json!({"baseViewHash":"old","updatedAt":"now","filter":[{"field":"removed","op":"future_operator","value":"x"}],"sort":[],"groupBy":null});
        assert_eq!(validate(Some(saved.clone())).unwrap(), Some(saved));
        for value in [
            json!({"baseViewHash":"old","updatedAt":"now","filter":[null]}),
            json!({"baseViewHash":"old","updatedAt":"now","filter":[{"field":"name","op":3}]}),
            json!({"baseViewHash":"old","updatedAt":"now","sort":[{"field":"name","desc":"yes"}]}),
            json!({"baseViewHash":"old","updatedAt":"now","layout":"not a personal query"}),
        ] {
            assert!(validate(Some(value)).is_err());
        }
        assert_eq!(
            validate(Some(json!({"baseViewHash":"old","updatedAt":"now"}))).unwrap(),
            None
        );
    }
}

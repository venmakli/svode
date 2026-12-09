use super::*;
use crate::index::IndexError;
use crate::index::backlinks::BacklinkIndex;
use crate::index::state::IndexRuntimeState;
use crate::index::update::{self, IndexUpdateState};
use crate::page::dates::GitDateExecutor;
use crate::page::nonce::{WriteNonceRegistry, WriteOriginMetadata};
use crate::page::{disk_spelling, ensure_path_in_space};
use crate::routines::model::CollectionEventOrigin;

/// Shared runtime state a Page mutation publishes into: the Project index,
/// Routine observation, watcher echo nonces and the Git date provider.
pub struct PageRuntime<'a, E> {
    pub index: &'a IndexRuntimeState,
    pub updates: &'a IndexUpdateState<'a>,
    pub nonces: &'a WriteNonceRegistry,
    pub git_dates: Option<&'a E>,
}

impl<E> Clone for PageRuntime<'_, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for PageRuntime<'_, E> {}

async fn space_path_of(
    state: &IndexRuntimeState,
    project: &Path,
    space_id: Option<&str>,
) -> Result<PathBuf, IndexError> {
    let key = state.key_for_project_space_id(project, space_id).await?;
    state.dir_for_key(&key).await
}

/// Validate, plan, authorize and apply one Page write, then publish its
/// derived projection. Authorization receives the full planned touched-set;
/// a projection failure after the source write is an applied warning.
///
/// The title and metadata need only the Page repository, the filename needs
/// every repository of the rename. When only rename repositories refuse,
/// the write keeps the current filename and reports them in a deferred
/// warning; a refusal of the Page repository writes nothing.
pub async fn write<E, F, Fut, Err>(
    request: PageWrite<'_>,
    runtime: PageRuntime<'_, E>,
    authorize: F,
) -> Result<PageWriteOutcome, Err>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    Err: From<PageError> + RepositoryAccessRefusal,
{
    write_with_origin(
        request,
        runtime,
        CollectionEventOrigin::managed(),
        authorize,
        || std::future::ready(Ok(())),
    )
    .await
}

/// The same Page mutation owner, with the admitted managed action's
/// origin carried through source publication and the derived observation.
pub(crate) async fn write_with_origin<E, F, Fut, C, Check, Err>(
    request: PageWrite<'_>,
    runtime: PageRuntime<'_, E>,
    origin: CollectionEventOrigin,
    authorize: F,
    check_permitted_source: C,
) -> Result<PageWriteOutcome, Err>
where
    E: GitDateExecutor,
    F: Fn(Vec<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<PathBuf>, Err>>,
    C: Fn() -> Check,
    Check: std::future::Future<Output = Result<(), Err>>,
    Err: From<PageError> + RepositoryAccessRefusal,
{
    ensure_path_in_space(request.space, request.path).map_err(Err::from)?;
    let path = disk_spelling(request.space, request.path);
    let request = PageWrite {
        path: &path,
        ..request
    };
    let state = runtime.index;
    let nonces = runtime.nonces;
    let backlink_index = state
        .backlinks_for_space_dir(Path::new(request.space))
        .await;
    let mut plan = prepare(&request, state, runtime.updates, &backlink_index, None).await?;
    let authorized = match authorize(plan.authorization_paths()).await {
        Ok(authorized) => authorized,
        Err(refusal) => {
            let Some(blockers) = plan
                .rename
                .as_ref()
                .and(refusal.access_blockers())
                .map(<[_]>::to_vec)
            else {
                return Err(refusal);
            };
            let deferred = PageWarning::filename_rename_access_deferred(request.path, &blockers);
            plan = prepare(
                &request,
                state,
                runtime.updates,
                &backlink_index,
                Some(deferred),
            )
            .await?;
            match authorize(plan.authorization_paths()).await {
                Ok(authorized) => authorized,
                Err(own) if own.access_blockers().is_some() => return Err(refusal),
                Err(own) => return Err(own),
            }
        }
    };
    let space = request.space.to_string();
    let path = request.path.to_string();
    let project = request.project.map(str::to_string);
    let scope = Path::new(request.space);
    let (mut outcome, publication) = crate::git::access::scope_authorized_mutation_paths(
        authorized,
        async {
            let publication = nonces.lock_source_publication().await;
            // The Routine action's existing exact live owner is checked
            // after both write/publication waits, not merely after the
            // earlier repository authorization. Ordinary Page writes
            // supply a ready no-op. No await occurs between this check
            // and the same synchronous applying/rollback owner.
            check_permitted_source().await?;
            runtime
                .updates
                .recheck_current_short_sources()
                .await
                .map_err(PageError::from)
                .map_err(Err::from)?;
            let (outcome, inverse_writes) =
                apply_sources(request, plan, origin.routine_run_id.is_some()).map_err(Err::from)?;
            let current = outcome
                .result
                .new_path
                .as_deref()
                .unwrap_or(&outcome.source_path);
            if let Some(version) = outcome.published_version.as_deref() {
                nonces.register_with_origin(
                    scope,
                    current,
                    version,
                    WriteOriginMetadata {
                        nonce: outcome.result.write_nonce.clone(),
                        routine_run_id: origin.routine_run_id.clone(),
                        origin: origin.origin.clone().unwrap_or_else(|| "managed".into()),
                    },
                );
            }
            // A Routine field batch cannot rename its source. Each
            // inverse carries bytes from its actual serialization,
            // not a readback that could misidentify a replacement.
            // Later writes to the same inverse replace earlier proof.
            let current_absolute = scope.join(current).canonicalize().ok();
            for written in inverse_writes {
                let target_space = Path::new(&written.space);
                let Ok(target) = crate::page::resolve_page_target(target_space, &written.path)
                else {
                    continue;
                };
                if current_absolute.as_ref() == Some(&target.absolute)
                    || !outcome
                        .changed_paths
                        .iter()
                        .any(|path| path.canonicalize().ok().as_ref() == Some(&target.absolute))
                {
                    continue;
                }
                if let Some(version) = crate::page::source::published_source_version(
                    target_space,
                    &target.path,
                    written.bytes.as_bytes(),
                ) {
                    nonces.register_with_origin(
                        target_space,
                        &target.path,
                        &version,
                        WriteOriginMetadata {
                            nonce: ulid::Ulid::new().to_string().to_lowercase(),
                            routine_run_id: origin.routine_run_id.clone(),
                            origin: origin.origin.clone().unwrap_or_else(|| "managed".into()),
                        },
                    );
                }
            }
            Ok((
                outcome,
                origin.routine_run_id.is_some().then_some(publication),
            ))
        },
        |error| {
            Err::from(match error {
                crate::git::GitError::SourceBusy { .. } => {
                    PageError::SourceBusy { path: path.clone() }
                }
                error => PageError::from(error),
            })
        },
    )
    .await?;
    if outcome.changed_paths.is_empty() {
        return Ok(outcome);
    }

    let current = outcome.result.new_path.as_deref().unwrap_or(&path);
    if let Some(project) = project.as_deref() {
        for changed in &outcome.changed_paths {
            if !changed.is_file()
                || changed == &Path::new(&space).join(current)
                || changed
                    .extension()
                    .is_none_or(|extension| extension != "md")
            {
                continue;
            }
            if let Ok((key, relative)) = state.resolve(Path::new(project), changed).await {
                let source = ModifiedLinkSource {
                    space_id: IndexRuntimeState::space_id_for_key(&key),
                    path: relative,
                };
                if !outcome.result.modified_sources.contains(&source) {
                    outcome.result.modified_sources.push(source);
                }
            }
        }
        outcome.result.modified_files = outcome
            .result
            .modified_sources
            .iter()
            .map(|source| source.path.clone())
            .collect();
    }
    let projection = publish_with_origin(
        runtime,
        &backlink_index,
        &space,
        project.as_deref(),
        &outcome.changed_paths,
        &path,
        current,
        origin.clone(),
    )
    .await;
    // Git's source write guard was released before derived publication.
    // A Routine retains only the watcher publication guard through direct
    // observation of the entire changed set. The exact per-path origin
    // also survives a bounded watcher echo if a direct projection fails.
    // The ordinary write path released the guard in the source phase.
    drop(publication);
    if let Err(error) = projection {
        outcome.result.warnings.push(PageWarning {
            kind: "projection_update_failed".into(),
            message: format!("Page was saved, but derived projection needs refresh: {error}"),
            path: Some(current.to_string()),
            ..PageWarning::default()
        });
    }
    Ok(outcome)
}

/// Plans the write. A `deferred` warning plans the title without the
/// rename, as a schema that cannot prove the relation plan does.
async fn prepare(
    request: &PageWrite<'_>,
    state: &IndexRuntimeState,
    updates: &crate::index::update::IndexUpdateState<'_>,
    backlinks: &BacklinkIndex,
    deferred: Option<PageWarning>,
) -> Result<WritePlan, PageError> {
    let mut rename = match deferred {
        Some(_) => None,
        None => store::planned_write_rename(
            request.space,
            request.path,
            requested_title(request),
            request.skip_rename,
        )?,
    };
    let mut relation_paths = Vec::new();
    let mut warning = deferred;
    if let Some(planned) = &rename {
        let (old, new) = rename_roots(request, planned);
        let old = old.strip_prefix(request.space).unwrap().to_string_lossy();
        let new = new.strip_prefix(request.space).unwrap().to_string_lossy();
        match collections::relation_move_mutation_paths_with_project(
            request.space,
            request.project,
            &old,
            &new,
        ) {
            Ok(paths) => relation_paths = paths,
            Err(crate::collections::CollectionError::Schema(message)) => {
                warning = Some(PageWarning::filename_rename_deferred(
                    request.path,
                    &format!("schema error: {message}"),
                ));
                rename = None;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let mut paths = vec![Path::new(request.space).join(request.path)];
    if let Some(batch) = request.field_batch.as_ref() {
        paths.extend_from_slice(batch.mutation_paths());
    }
    let mut links = Vec::new();
    let mut moved_sources = Vec::new();
    let mut link_targets = Vec::new();
    let mut parent_gitlink = None;
    if let Some(planned) = &rename {
        parent_gitlink = crate::git::ops::submodule_parent(request.project, request.space).await?;
        let (old_root, new_root) = rename_roots(request, planned);
        paths.extend(
            relation_paths
                .iter()
                .map(|path| mapped_path(path, Some(&(new_root.clone(), old_root.clone())))),
        );
        paths.push(Path::new(request.space).join(".svode/order.json"));
        paths.extend(crate::storage::routes::managed_attachment_policy_paths(
            request.space,
            request.project,
        ));
        if let Some(folder) = &planned.folder_rename_old {
            let root = Path::new(request.space);
            moved_sources = crate::content_tree::collect_markdown_paths(
                root,
                &root.join(folder),
                &crate::content_tree::policy::TreeIgnorePolicy::from_space_root(root),
            )?;
            paths.extend(moved_sources.clone());
        }
        let mut targets = vec![request.path.to_string()];
        if let Some(folder) = &planned.folder_rename_old {
            targets.extend(backlinks.target_paths_under(folder));
        }
        let target_id = state.space_id_for_dir(Path::new(request.space)).await;
        if let Some(project) = request.project {
            state
                .ensure_backlinks_for_request(Path::new(project), Some(updates))
                .await?;
            if let Some(folder) = &planned.folder_rename_old {
                targets.extend(backlinks.target_paths_under(folder));
            }
        } else if !backlinks.is_built() {
            backlinks.build(Path::new(request.space))?;
            if let Some(folder) = &planned.folder_rename_old {
                targets.extend(backlinks.target_paths_under(folder));
            }
        }
        targets.sort();
        targets.dedup();
        link_targets = targets
            .iter()
            .map(|target| Path::new(request.space).join(target))
            .collect();
        for target in targets {
            for (source, _) in backlinks.sources_for_target(&target) {
                if request.project.is_some_and(|project| {
                    !updates.backlink_source_in_scope(
                        Path::new(project),
                        source.source_space_id.as_deref(),
                    )
                }) {
                    continue;
                }
                let dir = if let Some(project) = request.project {
                    space_path_of(state, Path::new(project), source.source_space_id.as_deref())
                        .await?
                } else {
                    PathBuf::from(request.space)
                };
                let absolute = dir.join(&source.source_path);
                if !absolute.is_file()
                    || links
                        .iter()
                        .any(|source: &LinkSource| source.absolute == absolute)
                {
                    continue;
                }
                paths.push(absolute.clone());
                links.push(LinkSource {
                    absolute,
                    identity: ModifiedLinkSource {
                        space_id: source.source_space_id,
                        path: source.source_path,
                    },
                });
            }
        }
        for absolute in &moved_sources {
            if !links.iter().any(|source| source.absolute == *absolute) {
                links.push(LinkSource {
                    absolute: absolute.clone(),
                    identity: ModifiedLinkSource {
                        space_id: target_id.clone(),
                        path: absolute
                            .strip_prefix(request.space)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                    },
                });
            }
        }
    }
    paths.sort();
    paths.dedup();
    Ok(WritePlan {
        rename,
        links,
        moved_sources,
        link_targets,
        warning,
        paths,
        parent_gitlink,
    })
}

pub(super) async fn publish<E: GitDateExecutor>(
    runtime: PageRuntime<'_, E>,
    backlinks: &BacklinkIndex,
    space: &str,
    project: Option<&str>,
    paths: &[PathBuf],
    original: &str,
    current: &str,
) -> Result<(), PageError> {
    publish_with_origin(
        runtime,
        backlinks,
        space,
        project,
        paths,
        original,
        current,
        CollectionEventOrigin::managed(),
    )
    .await
}

async fn publish_with_origin<E: GitDateExecutor>(
    runtime: PageRuntime<'_, E>,
    backlinks: &BacklinkIndex,
    space: &str,
    project: Option<&str>,
    paths: &[PathBuf],
    original: &str,
    current: &str,
    origin: CollectionEventOrigin,
) -> Result<(), PageError> {
    checkpoint("projection")?;
    let (state, updates) = (runtime.index, runtime.updates);
    let mut errors = Vec::new();
    // All source writes are complete. Routine observation inside targeted updates
    // still precedes the corresponding index publication.
    let mut ordered = paths.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|path| path.exists());
    for path in ordered {
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("md"))
        {
            continue;
        }
        if let Some(project) = project {
            let project = Path::new(project);
            if let Err(error) = update::publish_path_with_origin(
                state,
                updates,
                runtime.git_dates,
                project,
                path,
                origin.clone(),
            )
            .await
            {
                errors.push(error.to_string());
            }
        } else if let Ok(relative) = path.strip_prefix(space) {
            let relative = relative.to_string_lossy();
            if path.exists() {
                if let Err(error) = backlinks.update_file(Path::new(space), &relative) {
                    errors.push(error.to_string());
                }
            } else {
                backlinks.remove_file(&relative);
            }
        }
    }
    if project.is_some()
        && original != current
        && Path::new(original)
            .file_name()
            .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("README.md"))
    {
        if let (Some(old), Some(new)) = (Path::new(original).parent(), Path::new(current).parent())
        {
            if let Err(error) = update::rebase_space_collection_schema_manifest(
                state,
                updates,
                Path::new(space),
                &old.to_string_lossy(),
                &new.to_string_lossy(),
            )
            .await
            {
                errors.push(error.to_string());
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(PageError::Index(errors.join("; ")))
    }
}

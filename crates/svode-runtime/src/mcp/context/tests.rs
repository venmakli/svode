use super::*;
use std::fs;

fn write_project(project: &Path, children: &[(&str, &str, Option<&str>)]) {
    fs::create_dir_all(project.join(".svode")).unwrap();
    let spaces = children
        .iter()
        .map(|(id, path, repo)| serde_json::json!({ "id": id, "path": path, "repo": repo }))
        .collect::<Vec<_>>();
    fs::write(
        project.join(".svode/config.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "Project",
            "spaces": spaces,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// The Space model is flat: a Project knows only its direct children, each
/// registered as a single folder segment. A caller working deep inside a
/// registered Space still resolves to that Space, and unready references are
/// skipped.
#[test]
fn project_boundary_keeps_most_specific_ready_child_from_caller_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let child = project.join("child");
    let caller = child.join("nested").join("docs");
    fs::create_dir_all(&caller).unwrap();
    fs::create_dir_all(project.join("sibling")).unwrap();
    write_project(
        &project,
        &[
            ("child-id", "child", None),
            ("sibling-id", "sibling", None),
            (
                "missing-id",
                "missing",
                Some("https://example.invalid/missing.git"),
            ),
        ],
    );

    let caller = caller.canonicalize().unwrap();
    let context = context_for_project_cwd(&project, Some(&caller)).unwrap();

    assert_eq!(context.active_space_id.as_deref(), Some("child-id"));
    assert_eq!(
        context.active_space_path,
        system_path::user_facing_path(&child.canonicalize().unwrap())
    );
}

fn caller<'a>(cwd: Option<&'a Path>, project: Option<&'a Path>) -> CallerPaths<'a> {
    CallerPaths {
        project_path: project,
        caller_cwd: cwd,
    }
}

/// Stage 11 05 «Сессия MCP после создания проекта» п. 3: after the
/// shared `create_project` capability registers a Project in the list
/// Desktop reads, the next requests of a caller address it only when the
/// directory of the calling process now resolves to it.
#[tokio::test]
async fn the_next_requests_address_a_created_project_only_from_inside_it() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let config_dir = base.join("config");
    let created = base.join("acme");
    let host = svode_tools::standalone::StandaloneHost::new("test")
        .with_project_list_dir(config_dir.clone());
    let result = svode_tools::dispatch::call_tool(
        &host,
        None,
        "create_project",
        serde_json::json!({ "path": created }),
    )
    .await;
    assert!(!result.is_error, "{:?}", result.structured_content);
    let other = base.join("other");
    write_project(&other, &[]);
    let docs = created.join("docs");
    let outside = base.join("outside");
    fs::create_dir_all(&docs).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let addresses =
        |paths: CallerPaths<'_>| caller_addresses_project(Some(&config_dir), paths, &created);
    assert!(addresses(caller(Some(&created), None)));
    assert!(addresses(caller(Some(&docs), None)));
    assert!(!addresses(caller(Some(&outside), None)));
    assert!(!addresses(caller(Some(&other), None)));
    // An explicit Project of the caller wins over its directory.
    assert!(!addresses(caller(Some(&docs), Some(&other))));
    // Without a caller context a request addresses the active window.
    assert!(!addresses(CallerPaths::default()));
}

#[test]
fn missing_or_broken_child_falls_back_to_root() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let unrelated = project.join("unregistered");
    fs::create_dir_all(&unrelated).unwrap();
    write_project(
        &project,
        &[
            (
                "missing-id",
                "missing",
                Some("https://example.invalid/missing.git"),
            ),
            ("broken-id", "broken", None),
        ],
    );

    let config = space_config::read(&project).unwrap();
    let spaces = config.spaces.unwrap();
    let status = |index: usize| {
        svode_core::page::space_reference_status(
            &project,
            &spaces[index].path,
            spaces[index].repo.as_deref(),
        )
    };
    assert_eq!(status(0), svode_core::page::SpaceReadiness::Missing);
    assert_eq!(status(1), svode_core::page::SpaceReadiness::Broken);

    let unrelated = unrelated.canonicalize().unwrap();
    let context = context_for_project_cwd(&project, Some(&unrelated)).unwrap();

    assert_eq!(context.active_space_id, None);
    assert_eq!(
        context.active_space_path,
        system_path::user_facing_path(&project.canonicalize().unwrap())
    );
}

fn write_project_config(project: &Path, space_path: &str) {
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::write(
        project.join(".svode").join("config.json"),
        format!(
            r#"{{
  "name": "Test",
  "spaces": [{{ "id": "child", "path": "{space_path}", "repo": null }}]
}}"#
        ),
    )
    .unwrap();
}

#[test]
fn resolves_child_space_to_canonical_path() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let child = project.join("child");
    fs::create_dir_all(&child).unwrap();
    write_project_config(&project, "child");

    let context = build_context(
        project.to_string_lossy().to_string(),
        Some("child".to_string()),
        None,
    )
    .unwrap();

    assert_eq!(
        context.project_path,
        system_path::user_facing_path(&project.canonicalize().unwrap())
    );
    assert_eq!(
        context.active_space_path,
        system_path::user_facing_path(&child.canonicalize().unwrap())
    );
    // Addressing a ready inline child does not bootstrap its config.
    assert!(!child.join(".svode").exists());
}

#[test]
fn rejects_active_space_outside_project_after_canonicalization() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let outside = dir.path().join("outside");
    write_project(&project, &[]);
    fs::create_dir_all(&outside).unwrap();

    let result = build_context(
        project.to_string_lossy().to_string(),
        None,
        Some(outside.to_string_lossy().to_string()),
    );

    assert!(matches!(result, Err(AppError::PathNotAccessible(_))));
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_child_space_outside_project() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let outside = dir.path().join("outside");
    let link = project.join("escape");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, &link).unwrap();
    write_project_config(&project, "escape");

    let result = build_context(
        project.to_string_lossy().to_string(),
        Some("child".to_string()),
        None,
    );

    assert!(matches!(result, Err(AppError::PathNotAccessible(_))));
}

#[test]
fn rejects_active_space_path_that_does_not_match_registered_id() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let child = project.join("child");
    let other = project.join("other");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(&other).unwrap();
    write_project_config(&project, "child");

    let result = build_context(
        project.to_string_lossy().to_string(),
        Some("child".to_string()),
        Some(other.to_string_lossy().to_string()),
    );

    assert!(matches!(result, Err(AppError::PathNotAccessible(_))));
}

fn scaffold_test_space(path: &Path, name: &str) {
    svode_core::project::scaffold::scaffold(
        path,
        name,
        "",
        "",
        svode_core::project::scaffold::Storage::Inherited,
    )
    .expect("scaffold space");
}

#[test]
fn registry_context_resolution_uses_registered_root_for_child_space_cwd() {
    let temp = tempfile::tempdir().expect("temp dir");
    let config_dir = temp.path().join("app-data");
    let project = temp.path().join("project");
    let child = project.join("child");
    let nested = child.join("nested");
    std::fs::create_dir_all(&nested).expect("nested dir");
    scaffold_test_space(&project, "Project");
    scaffold_test_space(&child, "Child");
    svode_core::project::registry::add(&config_dir, "project", &project.to_string_lossy())
        .expect("register project");

    let root = resolve_project_root_for_cwd(Some(&config_dir), &nested.canonicalize().unwrap())
        .expect("resolve project root")
        .expect("project");

    assert_eq!(
        root.canonicalize().expect("root canonical"),
        project.canonicalize().expect("project canonical")
    );
}

#[test]
fn ancestor_context_resolution_uses_highest_svode_space_without_registry() {
    let temp = tempfile::tempdir().expect("temp dir");
    let project = temp.path().join("project");
    let child = project.join("child");
    let nested = child.join("nested");
    std::fs::create_dir_all(&nested).expect("nested dir");
    scaffold_test_space(&project, "Project");
    scaffold_test_space(&child, "Child");

    let root = resolve_project_root_for_cwd(None, &nested.canonicalize().unwrap())
        .expect("resolve project root")
        .expect("project");

    assert_eq!(root, project.canonicalize().unwrap());
}

fn assert_root_context(context: &ActiveProjectContext, root: &Path) {
    let root = system_path::user_facing_path(&root.canonicalize().unwrap());
    assert_eq!(context.project_path, root);
    assert_eq!(context.active_space_id, None);
    assert_eq!(context.active_space_path, root);
}

#[test]
fn registered_deepest_valid_root_precedes_highest_unregistered_ancestor() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let outer = temp.path().join("outer");
    let middle = outer.join("middle");
    let inner = middle.join("inner");
    let invalid = inner.join("invalid");
    let cwd = invalid.join("docs");
    for project in [&outer, &middle, &inner] {
        write_project(project, &[]);
    }
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(invalid.join(".svode")).unwrap();
    fs::write(invalid.join(".svode/config.json"), b"{").unwrap();

    // The highest valid unregistered ancestor wins when there is no
    // matching registry entry, even over another valid nearer config.
    let resolve = || {
        resolve_context(Some(&config), caller(Some(&cwd), None), || {
            panic!("must not fall back")
        })
        .unwrap()
        .unwrap()
    };
    assert_root_context(&resolve(), &outer);
    assert!(!svode_core::project::registry::file(&config).exists());

    // The deepest valid registered ancestor wins regardless of registration
    // order or a broken, deeper entry.
    for (id, root) in [("inner", &inner), ("outer", &outer), ("invalid", &invalid)] {
        svode_core::project::registry::add(&config, id, &system_path::user_facing_path(root))
            .unwrap();
    }
    let registry = svode_core::project::registry::file(&config);
    let before = fs::read(&registry).unwrap();
    assert_root_context(&resolve(), &inner);
    // An explicit valid root remains that exact path, even when another
    // registered ancestor contains it or the cwd lies in a deeper one.
    let explicit = resolve_context(Some(&config), caller(Some(&cwd), Some(&middle)), || {
        panic!("must not fall back")
    })
    .unwrap()
    .unwrap();
    assert_root_context(&explicit, &middle);
    assert_eq!(fs::read(registry).unwrap(), before);
}

#[test]
fn explicit_unregistered_project_wins_over_registered_cwd_and_ignores_unreadable_registry() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let explicit = temp.path().join("explicit");
    let child = explicit.join("child");
    let registered = temp.path().join("registered");
    write_project(&explicit, &[("child", "child", None)]);
    write_project(&registered, &[]);
    fs::create_dir_all(&child).unwrap();
    svode_core::project::registry::add(
        &config,
        "registered",
        &system_path::user_facing_path(&registered),
    )
    .unwrap();
    let explicit_text = format!("  {}  ", explicit.display());
    let cwd_text = format!("  {}  ", registered.display());
    let resolve = || {
        resolve_context(
            Some(&config),
            CallerPaths::from_text(Some(&explicit_text), Some(&cwd_text)),
            || panic!("must not fall back"),
        )
        .unwrap()
        .unwrap()
    };
    assert_root_context(&resolve(), &explicit);
    let registry_file = svode_core::project::registry::file(&config);
    fs::write(&registry_file, b"{").unwrap();
    assert_root_context(&resolve(), &explicit);

    let context = resolve_context(Some(&config), caller(Some(&child), Some(&explicit)), || {
        panic!("must not fall back")
    })
    .unwrap()
    .unwrap();
    assert_eq!(context.active_space_id.as_deref(), Some("child"));
    assert_eq!(
        context.active_space_path,
        system_path::user_facing_path(&child.canonicalize().unwrap())
    );
    assert_eq!(fs::read(&registry_file).unwrap(), b"{");
}

#[test]
fn context_errors_keep_stable_codes_and_do_not_consult_active_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    let broken = temp.path().join("broken");
    let registered = temp.path().join("registered");
    let missing = temp.path().join("missing");
    let no_config = temp.path().join("no-config");
    write_project(&registered, &[]);
    fs::create_dir_all(&no_config).unwrap();
    fs::create_dir_all(broken.join(".svode")).unwrap();
    fs::write(broken.join(".svode/config.json"), b"{").unwrap();
    svode_core::project::registry::add(
        &config,
        "registered",
        &system_path::user_facing_path(&registered),
    )
    .unwrap();

    let reject = |paths: CallerPaths<'_>| {
        resolve_context(Some(&config), paths, || {
            panic!("invalid context must never fall back")
        })
        .unwrap_err()
    };
    let error = reject(caller(Some(&missing), Some(&registered)));
    assert!(
        matches!(&error, ContextError::CallerCwdNotAccessible { path, .. } if path == &missing)
    );
    let error = ToolError::from(error);
    assert_eq!(error.code, "CALLER_CWD_NOT_ACCESSIBLE");
    assert!(error.message.starts_with(&format!(
        "caller cwd '{}' is not accessible: ",
        missing.display()
    )));

    let error = reject(caller(Some(&registered), Some(&missing)));
    assert!(
        matches!(&error, ContextError::ProjectPathNotAccessible { path, .. } if path == &missing)
    );
    let error = ToolError::from(error);
    assert_eq!(error.code, "PROJECT_PATH_NOT_ACCESSIBLE");
    assert!(error.message.starts_with(&format!(
        "project path '{}' is not accessible: ",
        missing.display()
    )));

    let error = reject(caller(Some(&registered), Some(&no_config)));
    assert!(matches!(
        &error,
        ContextError::Source(AppError::FileNotFound(_))
    ));
    assert_eq!(ToolError::from(error).code, "FILE_NOT_FOUND");
    let error = reject(caller(Some(&registered), Some(&broken)));
    assert!(matches!(&error, ContextError::Source(AppError::Serde(_))));
    assert_eq!(ToolError::from(error).code, "SVODE_ERROR");

    fs::write(svode_core::project::registry::file(&config), b"{").unwrap();
    let error = reject(caller(Some(&registered), None));
    assert!(matches!(&error, ContextError::Source(AppError::Serde(_))));
    assert_eq!(ToolError::from(error).code, "SVODE_ERROR");
}

#[test]
fn build_context_preserves_space_errors_and_user_facing_path_projection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("Пример");
    write_project(&root, &[("missing", "missing", None)]);
    let project_path = system_path::user_facing_path(&root.canonicalize().unwrap());
    let context = build_context(project_path.clone(), None, Some("  ".into())).unwrap();
    assert_root_context(&context, &root);
    for id in ["missing", "unknown"] {
        let error = build_context(project_path.clone(), Some(id.into()), None).unwrap_err();
        assert!(matches!(&error, AppError::SpaceNotFound(found) if found == id));
        assert_eq!(ToolError::from(error).code, "SPACE_NOT_FOUND");
    }
    let error = build_context(
        project_path,
        None,
        Some(system_path::user_facing_path(&root.join("missing"))),
    )
    .unwrap_err();
    assert!(matches!(&error, AppError::PathNotAccessible(_)));
    assert_eq!(ToolError::from(error).code, "PATH_NOT_ACCESSIBLE");
}

#[test]
fn unknown_cwd_or_absent_path_freezes_the_current_fallback_without_rebuilding() {
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    let active_root = temp.path().join("active");
    fs::create_dir_all(&outside).unwrap();
    write_project(&active_root, &[("one", "one", None), ("two", "two", None)]);
    fs::create_dir_all(active_root.join("one")).unwrap();
    fs::create_dir_all(active_root.join("two")).unwrap();
    let project_path = system_path::user_facing_path(&active_root.canonicalize().unwrap());
    let mut active = build_context(project_path.clone(), Some("one".into()), None).unwrap();
    let frozen = resolve_context(None, caller(Some(&outside), None), || Some(active.clone()))
        .unwrap()
        .unwrap();
    active = build_context(project_path, Some("two".into()), None).unwrap();
    assert_eq!(frozen.active_space_id.as_deref(), Some("one"));
    let frozen = resolve_context(None, CallerPaths::from_text(Some("  "), Some("\n")), || {
        Some(active.clone())
    })
    .unwrap()
    .unwrap();
    assert_eq!(frozen.active_space_id.as_deref(), Some("two"));
    assert!(
        resolve_context(None, CallerPaths::default(), || None)
            .unwrap()
            .is_none()
    );

    // Active selection was validated by the host when it was set, not on
    // every fallback. Physical admission must check the source separately.
    fs::remove_dir_all(&active_root).unwrap();
    let frozen = resolve_context(None, CallerPaths::default(), || Some(active.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(frozen.active_space_id, active.active_space_id);
    assert_eq!(frozen.active_space_path, active.active_space_path);
}

//! Prepared client -> actual native Host source capabilities, with no
//! embedded runtime and two physical copies sharing one portable layout.
use super::*;
use local::LocalHostIntent::JoinOnly;
use svode_protocol::range::RANGE_RESPONSE_LIMIT;
use svode_runtime::content_source::web::Theme;

async fn issue(route: &Arc<RemoteProject>, space: &str, kind: &str, target: &str) -> Value {
    route
        .call(
            "content_source_issue",
            json!({
                "projectPath":route.root_key(), "spaceId":space, "kind":kind, "targetPath":target,
            }),
            None,
        )
        .await
        .unwrap()
}

fn token(value: &Value) -> &str {
    value["capabilityToken"].as_str().unwrap()
}

async fn web_bytes(route: &RemoteProject, token: &str, relative: &str) -> Vec<u8> {
    let (descriptor, body) = route
        .web_resource(token, relative, Theme::Dark, false)
        .await
        .unwrap();
    let (mut stream, _permit, _cancel) = body.unwrap();
    let mut bytes = Vec::new();
    while let Some(block) = stream.read().await.unwrap() {
        bytes.extend(block);
    }
    assert_eq!(bytes.len() as u64, descriptor.length);
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prepared_local_content_uses_issued_source_copy_space_and_generation() {
    let Some(binary) = binary() else { return };
    tokio::time::timeout(Duration::from_secs(90), exercise(binary))
        .await
        .expect("bounded prepared content fixture");
}

async fn exercise(binary: PathBuf) {
    let fixture = tempfile::Builder::new()
        .prefix("sv-content-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let home = root.join("home");
    let config = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/svode-test")
    } else {
        home.join("config/svode-test")
    };
    let data = if cfg!(target_os = "macos") {
        config.clone()
    } else {
        home.join("data/svode-test")
    };
    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(&data).unwrap();
    let first = root.join("first");
    let alias = root.join("alias");
    let other = root.join("other");
    let mut image = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    image.extend_from_slice(&64u32.to_be_bytes());
    image.extend_from_slice(&32u32.to_be_bytes());
    image.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut track = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x40\x1f\x00\x00\x80\x3e\x00\x00\x02\x00\x10\x00data\x04\x00\x00\x00abcd".to_vec();
    track.resize(10 * 1024 * 1024, 42);
    let make = |path: &Path, tag: &str| {
        scaffold::scaffold(path, "Same name", "", "", scaffold::Storage::Own).unwrap();
        let child = path.join("notes");
        scaffold::scaffold(&child, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        let id = scaffold::connect_child(path, "notes", "Notes", "", None)
            .unwrap()
            .id;
        fs::write(child.join("document.pdf"), format!("%PDF {tag}")).unwrap();
        fs::write(child.join("photo.png"), &image).unwrap();
        fs::write(child.join("track.wav"), &track).unwrap();
        fs::write(child.join("Page.md"), "Page").unwrap();
        fs::create_dir_all(path.join(".assets")).unwrap();
        fs::write(path.join(".assets/cover.png"), &image).unwrap();
        let skill = path.join(".agents/skills/demo");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: demo\ndescription: Content fixture\n---\nGuide\n",
        )
        .unwrap();
        fs::write(skill.join("guide.pdf"), format!("%PDF skill {tag}")).unwrap();
        fs::write(skill.join("guide.png"), &image).unwrap();
        fs::create_dir_all(child.join("reports")).unwrap();
        fs::write(child.join("reports/view.html"), format!("<html><head><link rel='stylesheet' href='style.css'></head><body>{tag}</body></html>")).unwrap();
        fs::write(child.join("reports/style.css"), format!("/* {tag} */")).unwrap();
        fs::write(child.join("secret.css"), "private sibling").unwrap();
        fs::create_dir_all(child.join("app/public/nested")).unwrap();
        fs::write(
            child.join("app/app.yaml"),
            "runtime:\n  type: static\n  publicRoot: public\n  entry: nested/index.html\n",
        )
        .unwrap();
        fs::write(
            child.join("app/public/nested/index.html"),
            format!("<p>App {tag}</p>"),
        )
        .unwrap();
        fs::write(child.join("app/public/main.js"), format!("// {tag}")).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Content fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
            vec!["add", "."],
            vec!["commit", "-qm", "Fixture"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(path)
                    .args(args)
                    .env("HOME", &home)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .status()
                    .unwrap()
                    .success()
            );
        }
        id
    };
    let child = make(&first, "first physical copy");
    make(&other, "other physical copy");
    fs::copy(
        first.join(".svode/config.json"),
        other.join(".svode/config.json"),
    )
    .unwrap();
    symlink(&first, &alias).unwrap();
    registry::add(&config, "first", alias.to_str().unwrap()).unwrap();
    registry::add(&config, "other", other.to_str().unwrap()).unwrap();
    let mut process = InstalledProcess {
        binary,
        home,
        config: config.clone(),
        data,
        project: first.clone(),
    }
    .spawn();
    let routes = RemoteRoutes::client_only(config);
    let host = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(host) = routes.local_host(JoinOnly).await {
                break host;
            }
            assert!(process.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let a = routes
        .open_local_project("first", host, alias.clone())
        .await
        .unwrap();
    let b = routes
        .open_local_project(
            "other",
            routes.local_host(JoinOnly).await.unwrap(),
            other.clone(),
        )
        .await
        .unwrap();
    let reader = routes
        .open_local_project(
            "reader",
            routes.local_host(JoinOnly).await.unwrap(),
            first.clone(),
        )
        .await
        .unwrap();
    assert_eq!(a.address, reader.address);
    assert_ne!(a.address, b.address);
    let found = a
        .call(
            "project_path_kind",
            json!({"projectPath":alias,"path":alias.join("notes/document.pdf")}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(found["kind"], "file");
    assert!(
        a.call(
            "project_path_kind",
            json!({"projectPath":alias,"path":other.join("notes/document.pdf")}),
            None
        )
        .await
        .is_err()
    );
    let ar = issue(&a, &child, "document", "document.pdf").await;
    let br = issue(&b, &child, "document", "document.pdf").await;
    assert_eq!(ar["sourceSpacePath"], json!(alias.join("notes")));
    assert_eq!(br["sourceSpacePath"], json!(other.join("notes")));
    assert_eq!(
        a.read_content(token(&ar), false, None).await.unwrap().2,
        b"%PDF first physical copy"
    );
    assert_eq!(
        b.read_content(token(&br), false, None).await.unwrap().2,
        b"%PDF other physical copy"
    );
    assert!(b.read_content(token(&ar), false, None).await.is_err());
    assert!(reader.read_content(token(&ar), false, None).await.is_err());
    let selected = issue(&reader, &child, "document", "document.pdf").await;
    assert_eq!(selected["sourceSpacePath"], json!(first.join("notes")));
    assert_eq!(
        reader
            .read_content(token(&selected), false, None)
            .await
            .unwrap()
            .2,
        b"%PDF first physical copy"
    );
    let photo = issue(&a, &child, "image", "photo.png").await;
    assert_eq!(
        a.read_content(token(&photo), false, None).await.unwrap().2,
        image
    );
    let asset = a.call("content_source_issue",json!({"projectPath":alias,"spaceId":child,"kind":"asset","documentPath":"Page.md","targetPath":"../.assets/cover.png"}),None).await.unwrap();
    assert_eq!(asset["sourceSpacePath"], json!(alias));
    assert_eq!(asset["sourcePath"], ".assets/cover.png");
    assert_eq!(
        a.read_content(token(&asset), false, None).await.unwrap().2,
        image
    );
    let playback = issue(&a, &child, "playback", "track.wav").await;
    let (mime, window, head) = a.read_content(token(&playback), true, None).await.unwrap();
    assert_eq!(mime, "audio/wav");
    assert!(head.is_empty());
    assert_eq!(window.length, track.len() as u64);
    let (_, window, body) = a
        .read_content(token(&playback), false, Some("bytes=40-47"))
        .await
        .unwrap();
    assert!(window.partial);
    assert_eq!(window.offset, 40);
    assert_eq!(body, track[40..48]);
    let (_, window, body) = a
        .read_content(token(&playback), false, Some("bytes=0-"))
        .await
        .unwrap();
    assert_eq!(window.length, RANGE_RESPONSE_LIMIT);
    assert_eq!(body, track[..RANGE_RESPONSE_LIMIT as usize]);
    assert!(
        a.read_content(token(&playback), false, Some("bytes=999999999-"))
            .await
            .is_err()
    );
    let catalogue = a
        .call(
            "agent_context_get_items",
            json!({"projectPath":alias,"spacePath":alias.join("notes")}),
            None,
        )
        .await
        .unwrap();
    let skill = catalogue["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "skill" && item["name"] == "demo")
        .unwrap()["id"]
        .clone();
    for (kind, target, expected) in [
        (
            "skill_document",
            "guide.pdf",
            b"%PDF skill first physical copy".as_slice(),
        ),
        ("skill_image", "guide.png", image.as_slice()),
    ] {
        let params = json!({"projectPath":alias,"spaceId":child,"kind":kind,"itemId":skill,"targetPath":target});
        let source = a
            .call("content_source_issue", params.clone(), None)
            .await
            .unwrap();
        assert_eq!(
            a.read_content(token(&source), false, None).await.unwrap().2,
            expected
        );
        assert!(reader.call("content_source_issue",json!({"projectPath":first,"spaceId":child,"kind":kind,"itemId":skill,"targetPath":target}),None).await.is_err());
    }
    let web = |route: &RemoteProject, kind: &str, target: &str| json!({"projectPath":route.root_key(),"spaceId":child,"kind":kind,"targetPath":target});
    let html = a
        .call(
            "content_source_web_issue",
            web(&a, "html", "reports/view.html"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(html["entry"], "view.html");
    assert!(html.get("viewportUrl").is_none());
    let body = web_bytes(&a, token(&html), "").await;
    assert!(String::from_utf8_lossy(&body).contains("first physical copy"));
    assert!(String::from_utf8_lossy(&body).contains("data-theme=\"dark\""));
    assert_eq!(
        web_bytes(&a, token(&html), "style.css").await,
        b"/* first physical copy */"
    );
    assert!(
        b.web_resource(token(&html), "", Theme::Dark, true)
            .await
            .is_err()
    );
    assert!(
        a.web_resource(token(&html), "../secret.css", Theme::Dark, false)
            .await
            .is_err()
    );
    assert!(a.read_content(token(&html), false, None).await.is_err());
    let app = a
        .call(
            "content_source_web_issue",
            web(&a, "static_app", "app"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(app["entry"], "nested/index.html");
    assert_eq!(
        web_bytes(&a, token(&app), "main.js").await,
        b"// first physical copy"
    );
    assert_eq!(
        web_bytes(&a, token(&app), "").await,
        b"<p>App first physical copy</p>"
    );
    fs::write(
        first.join("notes/document.pdf"),
        b"%PDF updated physical copy",
    )
    .unwrap();
    assert!(a.read_content(token(&ar), false, None).await.is_err());
    assert_eq!(
        b.read_content(token(&br), false, None).await.unwrap().2,
        b"%PDF other physical copy"
    );
    let updated = issue(&a, &child, "document", "document.pdf").await;
    assert_eq!(
        a.read_content(token(&updated), false, None)
            .await
            .unwrap()
            .2,
        b"%PDF updated physical copy"
    );
    fs::rename(
        first.join("notes/document.pdf"),
        first.join("notes/moved.pdf"),
    )
    .unwrap();
    assert!(a.read_content(token(&updated), false, None).await.is_err());
    a.call(
        "content_source_revoke",
        json!({"projectPath":alias,"capabilityToken":token(&asset)}),
        None,
    )
    .await
    .unwrap();
    assert!(a.read_content(token(&asset), false, None).await.is_err());
    routes.detach_window("first");
    assert!(a.read_content(token(&photo), false, None).await.is_err());
    assert!(
        super::super::session_content::bound_session_source_route(
            &routes,
            "first",
            None,
            alias.to_str().unwrap()
        )
        .is_err()
    );
    assert!(
        super::super::session_content::bound_session_source_route(
            &routes,
            "other",
            None,
            alias.to_str().unwrap()
        )
        .is_err()
    );
    let same = super::super::session_content::bound_session_source_route(
        &routes,
        "other",
        None,
        other.to_str().unwrap(),
    )
    .unwrap();
    assert!(Arc::ptr_eq(&same, &b));
    process.kill().await.unwrap();
}

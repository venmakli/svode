use super::*;
use crate::runtime::copy_address::related_key;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use svode_protocol::{
    ClientClass, ClientHello, SUPPORTED_GENERATIONS, SignalNotification, framing::Frame,
};
use svode_runtime::framing::{read_frame, write_frame};
use tokio::io::DuplexStream;
use tokio::sync::Notify;

fn test_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!(
        "00000000-0000-0000-0000-{:012x}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct ServedCopy {
    address: ProjectAddress,
    root: PathBuf,
    instance: Mutex<String>,
    participant: Mutex<String>,
    agent_caps: AtomicBool,
    terminal_caps: AtomicBool,
    collection_caps: AtomicBool,
    import_caps: AtomicBool,
    chat_caps: AtomicBool,
    chat_prepared: Mutex<Option<Value>>,
    chat_accepted: Mutex<Option<Value>>,
    gate_chat_prepare: AtomicBool,
    uploaded: Mutex<Vec<u8>>,
    structure_caps: AtomicBool,
    storage_caps: AtomicBool,
    navigation_caps: AtomicBool,
    admitted_navigation_fixture: Mutex<Option<String>>,
    routine_caps: AtomicBool,
    created: Mutex<Option<(Value, Value)>>,
    pending_terminal_created: Mutex<Option<(Value, Value)>>,
    terminal_writes: AtomicU64,
    file: Mutex<(String, usize)>,
    parity_trace: Mutex<Option<Vec<Value>>>,
    tree: &'static str,
    reading: Notify,
    invalidate_snapshot: AtomicBool,
    gate_content_issue: AtomicBool,
    gate_content_validate: AtomicBool,
    playback_supported: AtomicBool,
    web_supported: AtomicBool,
    web_invalidated_at_issue: AtomicBool,
    web_streams: std::sync::atomic::AtomicUsize,
    session_raw_issued: AtomicU64,
    gate_playback_range: AtomicBool,
    export_playback: AtomicBool,
    playback_ranges: std::sync::atomic::AtomicUsize,
    playback_stopped: AtomicBool,
    respond: Notify,
}

impl ServedCopy {
    fn new(root: &Path, tree: &'static str, body: &str) -> Arc<Self> {
        Arc::new(Self {
            parity_trace: Mutex::default(),
            address: serde_json::from_value(json!({
                "machineId": test_id(),
                "projectId": "same/record"
            }))
            .unwrap(),
            root: root.to_owned(),
            instance: Mutex::new(test_id()),
            participant: Mutex::new(test_id()),
            agent_caps: AtomicBool::new(false),
            terminal_caps: AtomicBool::new(false),
            collection_caps: AtomicBool::new(false),
            import_caps: AtomicBool::new(false),
            chat_caps: AtomicBool::new(false),
            chat_prepared: Mutex::new(None),
            chat_accepted: Mutex::new(None),
            gate_chat_prepare: AtomicBool::new(false),
            uploaded: Mutex::new(Vec::new()),
            structure_caps: AtomicBool::new(false),
            storage_caps: AtomicBool::new(false),
            navigation_caps: AtomicBool::new(false),
            admitted_navigation_fixture: Mutex::new(None),
            routine_caps: AtomicBool::new(false),
            created: Mutex::new(None),
            pending_terminal_created: Mutex::new(None),
            terminal_writes: AtomicU64::new(0),
            file: Mutex::new((body.into(), 1)),
            tree,
            reading: Notify::new(),
            invalidate_snapshot: AtomicBool::new(false),
            gate_content_issue: AtomicBool::new(false),
            gate_content_validate: AtomicBool::new(false),
            playback_supported: AtomicBool::new(false),
            web_supported: AtomicBool::new(false),
            web_invalidated_at_issue: AtomicBool::new(false),
            web_streams: std::sync::atomic::AtomicUsize::new(0),
            session_raw_issued: AtomicU64::new(0),
            gate_playback_range: AtomicBool::new(false),
            export_playback: AtomicBool::new(false),
            playback_ranges: std::sync::atomic::AtomicUsize::new(0),
            playback_stopped: AtomicBool::new(false),
            respond: Notify::new(),
        })
    }

    fn connector(self: &Arc<Self>) -> copy::CopyConnector {
        let copy = self.clone();
        Arc::new(move || {
            let copy = copy.clone();
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(8192);
                tokio::spawn(async move { copy.serve(server).await });
                ChannelClient::connect(
                    client,
                    ClientHello {
                        client_class: ClientClass::Desktop,
                        build: "two-copies".into(),
                        generations: SUPPORTED_GENERATIONS,
                    },
                )
                .await
                .map_err(status::channel_failure)
            })
        })
    }

    async fn serve(&self, mut channel: DuplexStream) {
        let instance_id = self.instance.lock().unwrap().clone();
        let Some(Frame::Json(hello)) = read_frame(&mut channel).await.unwrap() else {
            panic!("expected hello");
        };
        assert_eq!(hello["type"], "hello");
        let mut capabilities = vec![Capability::ProjectDetails, Capability::Pages];
        if self.collection_caps.load(Ordering::Relaxed) {
            capabilities.extend([
                Capability::Collections,
                Capability::Attachments,
                Capability::ContentSource,
                Capability::AppManifest,
                Capability::AppProcess,
            ]);
        }
        if self.import_caps.load(Ordering::Relaxed) {
            capabilities.push(Capability::AttachmentImport);
        }
        if self.chat_caps.load(Ordering::Relaxed) {
            capabilities.push(Capability::SessionAttachments);
        }
        if self.structure_caps.load(Ordering::Relaxed) {
            capabilities.extend([Capability::Spaces, Capability::Index]);
        }
        if self.storage_caps.load(Ordering::Relaxed) {
            capabilities.extend([Capability::Storage, Capability::Variables]);
        }
        if self.navigation_caps.load(Ordering::Relaxed) {
            capabilities.extend([Capability::Navigation, Capability::PersonalViewQuery]);
        }
        if self.routine_caps.load(Ordering::Relaxed) {
            capabilities.push(Capability::RoutineDefinitions);
        }
        if self.agent_caps.load(Ordering::Relaxed) {
            capabilities.push(Capability::AgentSessions);
        }
        if self.terminal_caps.load(Ordering::Relaxed) {
            capabilities.push(Capability::Terminals);
        }
        let participant = self.participant.lock().unwrap().clone();
        let welcome = json!({
            "type": "welcome", "generation": 1, "build": "test",
            "machine": { "id": self.address.machine_id, "name": "Copy" },
            "instanceId": instance_id,
            "capabilities": capabilities,
            "projection": "interface",
            "caller": {"participantId": participant, "deviceId": test_id()}
        });
        assert!(send(&mut channel, welcome).await);
        let mut watched = None;
        let mut next_stream = 2u32;
        while let Ok(Some(Frame::Json(request))) = read_frame(&mut channel).await {
            if matches!(
                request["type"].as_str(),
                Some("cancel" | "stream_credit" | "stream_released")
            ) {
                continue;
            }
            if request["type"] == "open_stream" {
                assert_eq!(request["address"]["project"], json!(self.address));
                assert_eq!(request["capability"], "content_source");
                if request["query"]["kind"] == "web_resource" {
                    assert!(matches!(
                        request["query"]["object"].as_str(),
                        Some("web-token" | "session-web-token")
                    ));
                    let bytes = match request["query"]["ticket"].as_str() {
                        Some("entry") => b"HOST WEB".as_slice(),
                        Some("css") => b"body{}".as_slice(),
                        Some("stalled") => b"partial".as_slice(),
                        _ => panic!("unknown prepared ticket"),
                    };
                    let stalled = request["query"]["ticket"] == "stalled";
                    let length = if stalled { 1000 } else { bytes.len() };
                    self.web_streams.fetch_add(1, Ordering::Relaxed);
                    let stream = next_stream;
                    next_stream += 2;
                    assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"stream","stream_id":stream,"length":length}})).await);
                    let credit = read_frame(&mut channel).await.unwrap().unwrap();
                    assert!(
                        matches!(credit,Frame::Json(ref event) if event["type"]=="stream_credit"&&event["consumed"]==0)
                    );
                    write_frame(
                        &mut channel,
                        &Frame::Binary {
                            stream_id: stream,
                            offset: 0,
                            payload: bytes.to_vec(),
                        },
                    )
                    .await
                    .unwrap();
                    let reason = if stalled {
                        self.reading.notify_one();
                        self.respond.notified().await;
                        "source_failed"
                    } else {
                        "complete"
                    };
                    assert!(send(&mut channel,json!({"type":"stream_end","stream_id":stream,"offset":bytes.len(),"reason":reason})).await);
                    continue;
                }
                if request["query"]["kind"] == "bytes" {
                    assert!(
                        request["query"]["object"]
                            .as_str()
                            .is_some_and(|token| token.len() == 64
                                && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    );
                    let bytes = b"<p>Original HTML</p>";
                    let stream = next_stream;
                    next_stream += 2;
                    assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"stream","stream_id":stream,"length":bytes.len()}})).await);
                    let credit = read_frame(&mut channel).await.unwrap().unwrap();
                    assert!(
                        matches!(credit,Frame::Json(ref event) if event["type"]=="stream_credit"&&event["consumed"]==0)
                    );
                    write_frame(
                        &mut channel,
                        &Frame::Binary {
                            stream_id: stream,
                            offset: 0,
                            payload: bytes.to_vec(),
                        },
                    )
                    .await
                    .unwrap();
                    assert!(send(&mut channel,json!({"type":"stream_end","stream_id":stream,"offset":bytes.len(),"reason":"complete"})).await);
                    continue;
                }
                assert_eq!(request["query"]["kind"], "byte_range");
                assert_eq!(request["query"]["object"], "playback-token");
                let export = self.export_playback.load(Ordering::Relaxed);
                let offset = request["query"]["offset"].as_u64().unwrap();
                let length = request["query"]["length"].as_u64().unwrap();
                if export {
                    let limit = svode_protocol::range::RANGE_RESPONSE_LIMIT;
                    assert_eq!(offset % limit, 0);
                    assert_eq!(length, (67_112_960 - offset).min(limit));
                } else {
                    assert_eq!(offset, 67_108_870);
                    assert_eq!(length, 4);
                }
                self.playback_ranges.fetch_add(1, Ordering::Relaxed);
                let stream = next_stream;
                next_stream += 2;
                assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"stream","stream_id":stream,"length":length}})).await);
                let credit = read_frame(&mut channel).await.unwrap().unwrap();
                assert!(
                    matches!(credit,Frame::Json(ref credit) if credit["type"]=="stream_credit" && credit["stream_id"]==stream && credit["consumed"]==0)
                );
                if self.gate_playback_range.load(Ordering::Relaxed) {
                    self.reading.notify_one();
                    loop {
                        let Frame::Json(message) = read_frame(&mut channel).await.unwrap().unwrap()
                        else {
                            panic!("Unexpected playback control")
                        };
                        match message["type"].as_str() {
                            Some("stream_stop") => {
                                assert_eq!(message["stream_id"], stream);
                                self.playback_stopped.store(true, Ordering::Relaxed);
                                assert!(send(&mut channel,json!({"type":"stream_end","stream_id":stream,"offset":0,"reason":"cancelled"})).await);
                                break;
                            }
                            Some("request") if message["operation"] == "content_source_revoke" => {
                                assert_eq!(message["params"]["capabilityToken"], "playback-token");
                                assert!(send(&mut channel,json!({"type":"reply","id":message["id"],"instance_id":instance_id,"outcome":{"status":"ok","value":null}})).await);
                            }
                            _ => panic!("unexpected playback control {message:?}"),
                        }
                    }
                } else if export {
                    let mut sent = 0;
                    let value = (offset / svode_protocol::range::RANGE_RESPONSE_LIMIT) as u8;
                    while sent < length {
                        let count = (length - sent).min(16 * 1024);
                        write_frame(
                            &mut channel,
                            &Frame::Binary {
                                stream_id: stream,
                                offset: sent,
                                payload: vec![value; count as usize],
                            },
                        )
                        .await
                        .unwrap();
                        sent += count;
                        let Frame::Json(credit) = read_frame(&mut channel).await.unwrap().unwrap()
                        else {
                            panic!("expected export credit")
                        };
                        assert_eq!(credit["type"], "stream_credit");
                        assert_eq!(credit["stream_id"], stream);
                        assert_eq!(credit["consumed"], sent);
                    }
                    assert!(send(&mut channel,json!({"type":"stream_end","stream_id":stream,"offset":length,"reason":"complete"})).await);
                } else {
                    write_frame(
                        &mut channel,
                        &Frame::Binary {
                            stream_id: stream,
                            offset: 0,
                            payload: b"tail".to_vec(),
                        },
                    )
                    .await
                    .unwrap();
                    assert!(send(&mut channel,json!({"type":"stream_end","stream_id":stream,"offset":4,"reason":"complete"})).await);
                }
                continue;
            }
            let address = &request["address"];
            if address["scope"] != "host" {
                assert_eq!(address["project"], json!(self.address));
            }
            if request["type"] == "upload" {
                match request["capability"].as_str() {
                    Some("attachment_import") => {
                        assert_eq!(request["object"], "fixture-import-token")
                    }
                    Some("session_attachments") => {
                        assert_eq!(request["object"], "fixture-chat-token")
                    }
                    _ => panic!("unexpected upload capability"),
                }
                assert_eq!(address["scope"], "project");
                let stream = request["transfer"]["streamId"].as_u64().unwrap();
                let length = request["transfer"]["length"].as_u64().unwrap();
                assert!(
                    send(
                        &mut channel,
                        json!({"type":"stream_credit","stream_id":stream,"consumed":0})
                    )
                    .await
                );
                let mut payload = Vec::new();
                loop {
                    match read_frame(&mut channel).await.unwrap().unwrap() {
                        Frame::Binary {
                            stream_id,
                            offset,
                            payload: part,
                        } => {
                            assert_eq!(stream_id as u64, stream);
                            assert_eq!(offset, payload.len() as u64);
                            payload.extend(part);
                        }
                        Frame::Json(end) => {
                            assert_eq!(end["type"], "stream_end");
                            assert_eq!(end["stream_id"], stream);
                            assert_eq!(end["offset"], length);
                            assert_eq!(end["reason"], "complete");
                            break;
                        }
                    }
                }
                assert_eq!(payload.len() as u64, length);
                *self.uploaded.lock().unwrap() = payload;
                assert!(
                    send(
                        &mut channel,
                        json!({"type":"stream_released","stream_id":stream})
                    )
                    .await
                );
                assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"ok","value":null}})).await);
                continue;
            }
            if let Some(trace) = self.parity_trace.lock().unwrap().as_mut() {
                let mut observed = request.clone();
                assert!(observed.remove("id").unwrap().as_u64().unwrap() > 0);
                let mut address = observed.remove("address").unwrap();
                assert_eq!(
                    address.as_object_mut().unwrap().remove("project").unwrap(),
                    json!(self.address)
                );
                observed.insert("address".into(), address);
                trace.push(Value::Object(observed));
            }
            let operation = request.get("operation").unwrap_or(&request["type"]);
            let params = request.get("params").unwrap_or(&Value::Null);
            if operation == "watch_space" {
                watched = Some(request["address"].clone());
            }
            if operation == "list_spaces" && self.invalidate_snapshot.swap(false, Ordering::SeqCst)
            {
                let address = watched.as_ref().expect("restore watch before snapshot");
                let signal = json!({
                    "type":"signal", "event": {
                        "kind":"changed", "address":address, "name":"file:changed",
                        "evidence":{"path":"During.md"}
                    }
                });
                assert!(send(&mut channel, signal).await);
            }
            if operation == "agent_runtime_queue"
                && request["type"] == "request"
                && !params["request"]["action"]["message"]["attempt"].is_null()
            {
                let message = &params["request"]["action"]["message"];
                assert_eq!(request["key"]["key"], message["attempt"]);
                assert_eq!(params["session"]["sessionId"], "same");
                assert_eq!(
                    message["parts"][1],
                    json!({"type":"device","slot":0,"name":"Device.txt"})
                );
                assert_eq!(self.uploaded.lock().unwrap().as_slice(), b"device bytes");
                let mut created = self.created.lock().unwrap();
                assert!(created.is_none(), "queued upload repeated");
                *created = Some((
                    request["key"].clone(),
                    json!({"applied":true,"snapshot":{"rows":[{"message":message}]}}),
                ));
                return;
            }
            if operation == "session_attachments_send" && request["type"] == "request" {
                assert_eq!(params["attempt"], request["key"]["key"]);
                let value = json!({"status":"accepted","session":{"agent":"fixture","namespace":"acp","sessionId":"new-session"},
                    "sessionId":"fixture:new-session","turnId":"turn"});
                let previous = self.chat_accepted.lock().unwrap().replace(value);
                assert!(previous.is_none(), "chat send was replayed");
                // The effect exists, but the initiating renderer loses its acknowledgement.
                return;
            }
            if operation == "attachments_import_file" && request["type"] == "request" {
                assert_eq!(params["spaceId"], "same/child:space");
                assert_eq!(params["contentPath"], "Plan.md");
                assert_eq!(params["uploadToken"], "fixture-import-token");
                assert!(params.get("sourcePath").is_none());
                let mut created = self.created.lock().unwrap();
                assert!(created.is_none(), "import was replayed");
                *created = Some((
                    request["key"].clone(),
                    json!({"contentPath":"Plan/README.md","attachmentPath":"Plan/guide.pdf","markdownUrl":"guide.pdf","coverPath":"Plan/guide.pdf","fileName":"guide.pdf","mime":"application/pdf","sizeBytes":16,"changedPaths":["host-child/Plan/guide.pdf"]}),
                ));
                return;
            }
            if operation == "agent_sessions_reenter" && request["type"] == "request" {
                assert_eq!(params["sessionId"], "fixture:acp:same");
                assert!(request.get("key").is_some());
                let mut created = self.created.lock().unwrap();
                assert!(created.is_none(), "resume was replayed");
                *created = Some((
                    request["key"].clone(),
                    json!({"mode":"focused-managed-pty","sessionId":"fixture:acp:same","ptyId":"same-pty"}),
                ));
                return;
            }
            if operation == "terminal_write" {
                assert_eq!(request["type"], "request");
                assert_eq!(params["ptyId"], "same-pty");
                assert_eq!(params["data"], "once");
                assert!(request.get("key").is_none());
                self.terminal_writes.fetch_add(1, Ordering::SeqCst);
                // Accept the input, then drop the transport before the acknowledgement.
                return;
            }
            if operation == "terminal_spawn_session" && request["type"] == "request" {
                assert_eq!(address["spaceId"], "same/child:space");
                assert_eq!(params["title"], "Pending");
                assert_eq!(request["key"]["key"], params["attemptId"]);
                let mut created = self.pending_terminal_created.lock().unwrap();
                assert!(created.is_none(), "pending terminal creation was replayed");
                *created = Some((
                    request["key"].clone(),
                    json!({
                        "attemptId":params["attemptId"],"ptyId":"pending-same","cwd":self.root.join("host-child"),
                        "shell":"sh","cols":80,"rows":24,"projectAddress":self.address,"instanceId":instance_id,
                        "spaceId":"same/child:space","name":"Pending","createdAt":"2026-12-04T00:00:00Z","live":true,
                    }),
                ));
                return;
            }
            if (operation == "create_page" || operation == "create_template")
                && request["type"] == "request"
            {
                let mut created = self.created.lock().unwrap();
                assert!(created.is_none(), "creation was sent again");
                *created = Some((
                    request["key"].clone(),
                    if operation == "create_page" {
                        json!({ "path": "Created.md" })
                    } else {
                        json!("Tasks/.templates/Preset.md")
                    },
                ));
                // Accept the create and lose the response before the client reads it.
                return;
            }
            if operation == "agent_runtime_open_session" && params["intent"] == "confirmed" {
                let error = RuntimeError::from(svode_runtime::error::AppError::from(
                    svode_agents::AgentRuntimeError::QwenLegacyDriveRoot,
                ));
                assert!(
                    send(
                        &mut channel,
                        json!({
                            "type":"reply", "id":request["id"], "instance_id":instance_id,
                            "outcome":{"status":"error", "error":error}
                        })
                    )
                    .await
                );
                continue;
            }
            if operation == "content_source_issue"
                && matches!(
                    params["kind"].as_str(),
                    Some("playback" | "playback_asset" | "skill_playback")
                )
                && !self.playback_supported.load(Ordering::Relaxed)
            {
                assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"error","error":{"class":"invalid_parameters","message":"unknown source kind"}}})).await);
                continue;
            }
            if operation == "content_source_session_issue"
                && !self.playback_supported.load(Ordering::Relaxed)
            {
                assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"error","error":{"class":"capability_unavailable"}}})).await);
                continue;
            }
            if matches!(
                operation.as_str(),
                Some("content_source_web_issue" | "content_source_session_web_issue")
            ) && !self.web_supported.load(Ordering::Relaxed)
            {
                assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"error","error":{"class":"capability_unavailable"}}})).await);
                continue;
            }
            if operation == "content_source_validate"
                && params["capabilityToken"] == "web-token"
                && self.web_invalidated_at_issue.load(Ordering::Relaxed)
            {
                assert!(send(&mut channel,json!({"type":"reply","id":request["id"],"instance_id":instance_id,"outcome":{"status":"error","error":{"class":"address_denied"}}})).await);
                continue;
            }
            let value = match operation.as_str().unwrap() {
                "create_page"
                | "create_template"
                | "attachments_import_file"
                | "agent_sessions_reenter"
                | "agent_runtime_queue"
                    if request["type"] == "operation_outcome" =>
                {
                    let created = self.created.lock().unwrap();
                    let (key, value) = created.as_ref().expect("an accepted create");
                    assert_eq!(&request["key"], key);
                    json!({ "status": "completed", "value": value })
                }
                "interest" | "watch_space" | "unwatch_space" => Value::Null,
                "navigation_read" | "navigation_pin" | "navigation_keep" | "navigation_retitle"
                | "navigation_unpin" | "navigation_unkeep" | "navigation_forget" => {
                    assert!(params.get("projectPath").is_none());
                    if let Some(item) = params.get("item") {
                        match item["key"]["kind"].as_str().unwrap() {
                            "session" => {
                                let id = item["key"]["sessionId"].as_str().unwrap();
                                if id != "fixture:acp:same" {
                                    assert_eq!(
                                        self.admitted_navigation_fixture.lock().unwrap().as_deref(),
                                        Some(id)
                                    );
                                }
                            }
                            "contextItem" => assert_eq!(item["key"]["itemId"], "context-same"),
                            _ => assert_eq!(item["key"]["spaceId"], "same/child:space"),
                        }
                    }
                    if let Some(keys) = params.get("keys") {
                        if keys[0]["kind"] == "session" {
                            assert_eq!(
                                self.admitted_navigation_fixture.lock().unwrap().as_deref(),
                                keys[0]["sessionId"].as_str()
                            );
                            assert!(self.admitted_navigation_fixture.lock().unwrap().is_some());
                        } else {
                            assert_eq!(keys[0]["launchId"], "same-launch");
                        }
                    }
                    if let Some(before) = params.get("before").filter(|v| !v.is_null()) {
                        assert_eq!(before["launchId"], "same-launch");
                    }
                    let mut result = json!({"pinned":[
                        {"key":{"kind":"page","spaceId":"same/child:space","path":"Plan.md"},"title":self.tree,"available":true,"openPath":"Plan.md"},
                        {"key":{"kind":"session","sessionId":"fixture:acp:same"},"title":"Same"},
                        {"key":{"kind":"contextItem","spaceId":"same/child:space","itemId":"context-same"},"title":"Context"}
                    ],"kept":[{"key":{"kind":"sessionLaunch","launchId":"same-launch"},"title":"Launch",
                        "routine":{"spaceId":"same/child:space","ownerKind":"space","ownerPath":".","routineId":"daily"}}]});
                    if let Some(item) = params.get("item")
                        && item["key"]["sessionId"].as_str().is_some_and(|id| {
                            self.admitted_navigation_fixture.lock().unwrap().as_deref() == Some(id)
                        })
                    {
                        result["pinned"].as_array_mut().unwrap().push(item.clone());
                    }
                    result
                }
                "routines_list" | "routines_refresh" | "routines_create" | "routines_update"
                | "routines_delete" => {
                    assert_eq!(address["scope"], "space");
                    assert!(params.get("spacePath").is_none());
                    assert!(params.get("projectPath").is_none());
                    let id = address["spaceId"].as_str().unwrap_or("root");
                    assert_eq!(params["spaceId"], id);
                    let kind = match params["ownerKind"].as_str().unwrap() {
                        "registered_space" if id == "root" => "project",
                        "registered_space" => "space",
                        "collection_directory" => "collection",
                        kind => panic!("unexpected Routine owner {kind}"),
                    };
                    let snapshot = json!({
                        "owner":{"kind":kind,"spaceId":id,"ownerPath":params["ownerPath"]},
                        "catalogFingerprint":self.tree,
                        "routines":[{"routineId":"same-routine","name":self.tree}]
                    });
                    if matches!(
                        operation.as_str().unwrap(),
                        "routines_list" | "routines_refresh"
                    ) {
                        snapshot
                    } else {
                        json!({"status":"applied","snapshot":snapshot})
                    }
                }
                "navigation_describe" => {
                    assert_eq!(params["item"]["key"]["spaceId"], "same/child:space");
                    json!({"key":params["item"]["key"],"title":self.tree, "available":true,"openPath":"Plan.md"})
                }
                "personal_view_read" => {
                    assert!(params.get("projectPath").is_none());
                    assert_eq!(address["spaceId"], "same/child:space");
                    json!({"owner":"participant","state":{"baseViewHash":"origin","updatedAt":"now","sort":[{"field":self.tree}]}})
                }
                "personal_view_write" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    json!({"owner":"participant","state":params["state"]})
                }
                "get_secret_store" => {
                    assert_eq!(address["scope"], "host");
                    json!({"kind":"file","file": self.root.join("secrets.json")})
                }
                "get_app_variables" => {
                    if address["scope"] == "host" {
                        assert!(params["scope"].is_null() && params["context"].is_null());
                        json!({"entries":[],"owners":[{"owner":{"scope":"global"},"label":self.tree}],"defaultOwner":{"scope":"global"},"bindingRevision":"host-rev"})
                    } else {
                        assert_eq!(params["scope"]["spaceId"], "same/child:space");
                        assert!(params["scope"].get("projectPath").is_none());
                        json!({"entries":[{"name":"SECRET","source":{"owner":{"scope":"space","id":"same/child:space"},"name":"SECRET"},"ownerLabel":"Notes","kind":"secret","hasValue":true,"usedIn":[]}],
                            "owners":[{"owner":{"scope":"space","id":"same/child:space"},"label":"Notes","revision":"scope-rev","problem":null}],
                            "defaultOwner":{"scope":"space","id":"same/child:space"},"bindingRevision":"scope-rev"})
                    }
                }
                "get_assets_config" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert!(params.get("projectPath").is_none());
                    json!({"strategy":"lfs-s3","ownerSpaceId":"same/child:space","inheritedFromProject":false})
                }
                "get_s3_bindings" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    json!({"bindings":{"accessKey":{"owner":{"scope":"space","id":"same/child:space"},"name":"SECRET"},"secretKey":{"owner":{"scope":"global"},"name":"OTHER"}},"ready":true})
                }
                "check_s3_bindings" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert_eq!(
                        params["bindings"]["accessKey"]["owner"]["id"],
                        "same/child:space"
                    );
                    json!(true)
                }
                "upsert_app_variable" => {
                    assert_eq!(params["input"]["scope"]["spaceId"], "same/child:space");
                    assert_eq!(params["input"]["source"]["owner"]["id"], "same/child:space");
                    assert!(params["input"]["scope"].get("projectPath").is_none());
                    json!({"effects":[{"ownerPath":self.root.join("host-child"),"config":{"status":"pending","reason":"policy_off"},"rootPointer":null}]})
                }
                "agent_sessions_list"
                | "agent_sessions_list_saved"
                | "agent_sessions_refresh"
                | "agent_sessions_hot_status" => {
                    if operation == "agent_sessions_hot_status" {
                        assert_eq!(params["sessionIds"], json!(["fixture:acp:same"]));
                    }
                    let mut value = json!({"projectPath": self.root, "owner": {"machineId": self.address.machine_id, "participantId": participant},
                        "sessions": [{
                            "id": "fixture:acp:same", "aliasIds": ["fixture:acp:alias"], "launchId": "same-launch",
                            "source": "fixture", "sourceSessionId": "same",
                            "projectId": self.address.project_id, "projectPath": self.root, "spaceId": "same/child:space",
                            "spacePath": self.root.join("host-child"), "cwd": self.root.join("host-child"),
                            "runtime": {"acpSession": {"agent": "fixture", "namespace": "acp", "sessionId": "same"}, "live": true},
                            "status": {"state": "running", "source": "svode_runtime", "confidence": "exact"},
                            "capabilities": {"canResume": true, "canOpenInChat": true},
                            "resumeCommand": {"cwd": self.root, "display": "fixture resume same"}
                    }]});
                    if self.terminal_caps.load(Ordering::Relaxed) {
                        value["sessions"][0]["runtime"] = json!({"ptyId":"same-pty","live":true});
                        value["pendingTerminals"] = json!([{"ptyId":"pending-same","cwd":self.root.join("host-child"),"shell":"sh","cols":80,"rows":24,"projectAddress":self.address,"instanceId":instance_id,"spaceId":"same/child:space","name":"Pending","createdAt":"2026-12-04T00:00:00Z","live":true}]);
                    }
                    value
                }
                "terminal_spawn_session" if request["type"] == "operation_outcome" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    let created = self.pending_terminal_created.lock().unwrap();
                    let (key, value) = created.as_ref().expect("an accepted pending terminal");
                    assert_eq!(&request["key"], key);
                    json!({"status":"completed", "value":value})
                }
                "terminal_register_agent_session" => {
                    assert_eq!(params["ptyId"], "pending-same");
                    assert_eq!(params["agentSessionId"], "fixture:acp:same");
                    Value::Null
                }
                "terminal_kill" => {
                    assert_eq!(params["ptyId"], "same-pty");
                    Value::Null
                }
                "agent_runtime_hold_draft" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    json!({"hold": 12, "session": {"agent": "fixture", "namespace": "acp", "sessionId": "same"},
                        "check": {"state": "ready"}, "keepsValuesUntilSend": false})
                }
                "agent_runtime_start_session" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    assert_eq!(params["hold"], 12);
                    assert_eq!(params["prompt"][0]["path"], "host-child/Plan.md");
                    json!({"outcome": "started", "sessionId": "fixture:acp:same", "turnId": "same-turn",
                        "session": {"agent": "fixture", "namespace": "acp", "sessionId": "same"}})
                }
                "agent_runtime_fork_session" => {
                    assert_eq!(params["session"]["sessionId"], "same");
                    assert_eq!(params["itemId"], "same-item");
                    assert_eq!(params["seq"], 7);
                    assert_eq!(params["forkEpoch"], "generation");
                    json!({"outcome":"opened", "sessionId":"fixture:acp:fork",
                        "session":{"agent":"fixture","namespace":"acp","sessionId":"fork"}})
                }
                "agent_runtime_open_session" => {
                    assert!(matches!(
                        params["sessionId"].as_str(),
                        Some("fixture:acp:same" | "fixture:acp:alias")
                    ));
                    json!({"outcome": "opened", "session": {"agent": "fixture", "namespace": "acp", "sessionId": "same"}})
                }
                "agent_runtime_queue" => {
                    assert_eq!(params["session"]["sessionId"], "same");
                    assert_eq!(params["request"]["operation"], request["key"]["key"]);
                    let message = &params["request"]["action"]["message"];
                    assert_eq!(message["parts"][0]["path"], "host-child/Plan.md");
                    json!({"applied":true,"snapshot":{"rows":[{"message":message}]}})
                }
                "agent_runtime_prompt"
                | "agent_runtime_detail"
                | "agent_runtime_media"
                | "agent_runtime_answer"
                | "agent_runtime_cancel"
                | "agent_runtime_set_setting"
                | "agent_runtime_release_session" => {
                    assert_eq!(params["session"]["sessionId"], "same");
                    match operation.as_str().unwrap() {
                        "agent_runtime_prompt" => json!("turn2"),
                        "agent_runtime_detail" => json!({"outcome": "available", "blocks": [{
                            "type": "diff", "path": self.root.join("host-child/Plan.md"), "oldText": "a", "newText": "b"
                        }]}),
                        "agent_runtime_media" => {
                            json!({"outcome": "available", "mimeType": "image/png", "data": "AA=="})
                        }
                        "agent_runtime_answer" => json!({"outcome": "applied"}),
                        _ => Value::Null,
                    }
                }
                "agent_sessions_hold_catalog" => json!(3),
                "agent_sessions_raise_catalog" => Value::Null,
                "agent_sessions_release_catalog" => {
                    assert_eq!(params["hold"], 3);
                    Value::Null
                }
                "agent_runtime_release_draft" => {
                    assert_eq!(params["hold"], 12);
                    Value::Null
                }
                "agent_runtime_check" => json!({"state": "ready"}),
                "agent_runtime_last_declarations" => json!([]),
                "list_spaces" => json!([{
                    "id": "same/child:space",
                    "name": "Notes",
                    "icon": "",
                    "description": "",
                    "path": self.root,
                    "relativePath": "host-child",
                    "status": "ready",
                    "hasSpaces": false
                }]),
                "search_project_pages_by_title" => {
                    assert_eq!(params["scope"]["spaceId"], "same/child:space");
                    json!({"items":[{"id":"same-page","spaceId":"same/child:space","spacePath": self.root.join("host-child"),"path":"Plan.md","title":self.tree}],"indexedSpaces":1,"totalSpaces":1})
                }
                "search_project_files" => json!(["host-child/Brief.pdf", "Project.txt"]),
                "get_knowledge_documents" => {
                    assert_eq!(params["scope"]["spaceId"], "same/child:space");
                    json!({"nodes":[{"id":"node","source":{"spaceId":"same/child:space","path":"Plan.md"}}],
                         "edges":[{"sourceId":"node","targetId":"root","source":{"spaceId":"same/child:space"},"target":{"spaceId":null}}],
                         "searchItems":[{"nodeId":"node","source":{"spaceId":"same/child:space"}}],
                         "freshness":[{"spaceId":"same/child:space"}]})
                }
                "make_relative_link" => {
                    assert_eq!(params["sourceDocPath"], "host-child/Plan.md");
                    assert_eq!(params["targetDocPath"], "README.md");
                    json!("../README.md")
                }
                "resolve_doc_link" => {
                    assert_eq!(params["sourceSpaceId"], "same/child:space");
                    json!({"targetSpaceId":null,"targetSpacePath":self.root,"targetPath":"README.md","exists":true,"status":"ready"})
                }
                "project_path_exists" => {
                    assert_eq!(params["path"], "host-child/Plan.md");
                    json!(true)
                }
                "get_space_config" => json!({ "name": "Remote copy" }),
                "get_collection_schema" | "add_schema_column" => {
                    if operation == "add_schema_column" {
                        assert_eq!(params["column"]["relation_scope"]["id"], "same/child:space");
                    }
                    json!({"columns":[{"name":"Relation","type":"relation","relation_scope":{"type":"space","id":"same/child:space"},"relation":"Tasks"}]})
                }
                "change_schema_type" => {
                    assert_eq!(
                        params["conversionStrategy"]["relation_scope"]["id"],
                        "same/child:space"
                    );
                    json!({"schema":{"columns":[{"name":"Relation","type":"relation","relation_scope":{"type":"space","id":"same/child:space"},"relation":"Tasks"}]},"warnings":[]})
                }
                "query_collection_items" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    assert_eq!(params, &json!({"collectionPath": "Tasks"}));
                    json!([{"path": "Tasks/Entry.md", "meta": {"title": self.tree}}])
                }
                "attachments_list" => {
                    assert_eq!(address["scope"], "project");
                    assert_eq!(params["spaceId"], "same/child:space");
                    json!({
                        "generation": "fixture",
                        "owner": {"projectPath": self.root,
                            "spacePath": self.root.join("host-child"),
                            "repositoryPath": self.root.join("host-child"),
                            "spaceId": "same/child:space", "ownerPath":"."},
                        "items": [{"path":"Brief.pdf", "key":"document:Brief.pdf"}], "diagnostics":[]
                    })
                }
                "app_manifest_metadata" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    json!({"status":"metadata","runtimeType":"process","ownerDirectory":"."})
                }
                "session_attachments_prepare" => {
                    *self.chat_prepared.lock().unwrap() = Some(params.clone());
                    if self.gate_chat_prepare.load(Ordering::Relaxed) {
                        self.reading.notify_one();
                        self.respond.notified().await;
                    }
                    json!({"uploadTokens":["fixture-chat-token"]})
                }
                "session_attachments_cancel" => Value::Null,
                "session_attachments_check" => self
                    .chat_accepted
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| json!({"status":"unknown"})),
                "attachments_import_prepare" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert_eq!(params["contentPath"], "Plan.md");
                    assert_eq!(params["fileName"], "guide.pdf");
                    assert_eq!(params["sizeBytes"], 16);
                    assert!(params.get("sourcePath").is_none());
                    json!({"uploadToken":"fixture-import-token"})
                }
                "attachments_import_cancel" => Value::Null,
                "content_source_session_issue" => {
                    assert_eq!(params["session"]["sessionId"], "same");
                    assert_eq!(
                        params["expectedParticipant"],
                        json!(*self.participant.lock().unwrap())
                    );
                    assert_eq!(
                        params["reference"]["item"]["selector"]["path"],
                        "/outside/host.wav"
                    );
                    assert!(params.get("projectPath").is_none());
                    json!({"capabilityToken":"playback-token","sizeBytes":67_112_960,"mimeType":"audio/wav","family":"audio","format":"wav","generation":"g","requiresRangeRequests":true,"displayName":"host.wav"})
                }
                "content_source_issue"
                    if matches!(
                        params["kind"].as_str(),
                        Some("playback" | "playback_asset" | "skill_playback")
                    ) =>
                {
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert_eq!(params["targetPath"], "track.wav");
                    json!({"capabilityToken":"playback-token","sizeBytes":67_112_960,"mimeType":"audio/wav","family":"audio","format":"wav","generation":"g","requiresRangeRequests":true,"sourceSpaceRelative":"host-child","sourcePath":"track.wav"})
                }
                "content_source_issue" => {
                    if self.gate_content_issue.swap(false, Ordering::Relaxed) {
                        self.reading.notify_one();
                        self.respond.notified().await;
                    }
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert_eq!(params["targetPath"], "../.assets/cover.png");
                    json!({"capabilityToken":"test-content-token","sizeBytes":4,"mimeType":"image/png","sourceSpaceRelative":".","sourcePath":".assets/cover.png"})
                }
                "content_source_session_web_issue" => {
                    assert_eq!(params["session"]["sessionId"], "same");
                    assert_eq!(
                        params["expectedParticipant"],
                        json!(*self.participant.lock().unwrap())
                    );
                    assert_eq!(
                        params["reference"]["item"]["selector"]["path"],
                        "/outside/report.html"
                    );
                    json!({"capabilityToken":"session-web-token","entry":"report.html","sizeBytes":20,"modifiedAt":null})
                }
                "content_source_session_web_raw" => {
                    assert_eq!(params["capabilityToken"], "session-web-token");
                    json!({"capabilityToken":format!("{:064x}",self.session_raw_issued.fetch_add(1,Ordering::Relaxed)+1),"sizeBytes":20,"mimeType":"application/octet-stream","family":"document","format":"html","generation":"g","encoding":"utf-8","displayName":"report.html"})
                }
                "content_source_web_issue" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert_eq!(params["targetPath"], "dash");
                    assert_eq!(params["kind"], "static_app");
                    assert!(params.get("projectPath").is_none());
                    json!({"capabilityToken":"web-token","entry":"nested/index.html","sizeBytes":null,"modifiedAt":null})
                }
                "content_source_web_resource" => {
                    assert!(matches!(
                        params["capabilityToken"].as_str(),
                        Some("web-token" | "session-web-token")
                    ));
                    let (ticket, length, mime) = match params["relative"].as_str() {
                        Some("") => ("entry", 8, "text/html; charset=utf-8"),
                        Some("styles/main.css") => ("css", 6, "text/css; charset=utf-8"),
                        Some("stalled") => ("stalled", 1000, "application/octet-stream"),
                        Some("badmime") => ("css", 6, "text/html\r\nInvalid"),
                        _ => panic!("unexpected relative resource"),
                    };
                    json!({"ticket":if params["head"]==true{Value::Null}else{json!(ticket)},"length":length,"mime":mime})
                }
                "content_source_validate" | "content_source_revoke" => {
                    assert!(
                        matches!(
                            params["capabilityToken"].as_str(),
                            Some(
                                "test-content-token"
                                    | "playback-token"
                                    | "web-token"
                                    | "session-web-token"
                            )
                        ) || params["capabilityToken"]
                            .as_str()
                            .is_some_and(|token| token.len() == 64
                                && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    );
                    if operation == "content_source_validate"
                        && self.gate_content_validate.load(Ordering::Relaxed)
                    {
                        self.reading.notify_one();
                        self.respond.notified().await;
                    }
                    Value::Null
                }
                "app_process_status" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert_eq!(params["ownerPath"], "app");
                    assert!(params.get("projectPath").is_none());
                    json!({
                        "status":"process","phase":"ready","hasSetup":true,"managed":true,
                        "reason":null,"logs":{"stdout":"host app","stderr":""}
                    })
                }
                "app_process_control_host" => {
                    assert_eq!(params["spaceId"], "same/child:space");
                    assert_eq!(params["ownerPath"], "app");
                    assert_eq!(params["action"], "restart");
                    assert!(request.get("key").is_some());
                    assert!(params.get("projectPath").is_none());
                    json!({
                        "status":"blocked","reason":"unreadable_app_variables","hasSetup":true,
                        "variablesProblem":{"owner":{"scope":"space","id":"same/child:space"}}
                    })
                }
                "list_tree_children" => json!([{ "path": "Plan.md", "title": self.tree }]),
                "read_page" => {
                    assert_eq!(params, &json!({"path":params["path"]}));
                    assert_eq!(address["spaceId"], "same/child:space");
                    if params["path"] == "late.md" {
                        self.reading.notify_one();
                        self.respond.notified().await;
                    } else {
                        assert_eq!(params["path"], "Plan.md");
                    }
                    let file = self.file.lock().unwrap();
                    json!({ "body": file.0, "source_version": file.1.to_string() })
                }
                "write_page_body" => {
                    assert_eq!(address["spaceId"], "same/child:space");
                    assert_eq!(params["path"], "Plan.md");
                    let mut file = self.file.lock().unwrap();
                    assert_eq!(params["sourceVersion"], file.1.to_string());
                    file.0 = params["content"].as_str().unwrap().to_owned();
                    file.1 += 1;
                    if self.parity_trace.lock().unwrap().is_some() {
                        // Lose the accepted CAS reply at the transport, below ChannelClient.
                        return;
                    }
                    json!({
                        "source_version": file.1.to_string(),
                        "modified_sources": [{"spaceId": "same/child:space", "path": "Changed.md"}]
                    })
                }
                name => panic!("unexpected operation {name}"),
            };
            let reply = json!({
                "type": "reply", "id": request["id"], "instance_id": instance_id,
                "outcome": {"status": "ok", "value": value}
            });
            if !send(&mut channel, reply).await {
                break;
            }
            if operation == "watch_space" {
                let signal = json!({
                    "type": "signal",
                    "event": {
                        "kind": "changed",
                        "address": address,
                        "name": "file:changed",
                        "evidence": {"path": "Plan.md"}
                    }
                });
                if !send(&mut channel, signal).await {
                    break;
                }
            }
        }
    }
}

async fn send(channel: &mut DuplexStream, value: Value) -> bool {
    write_frame(channel, &Frame::Json(value.as_object().unwrap().clone()))
        .await
        .is_ok()
}

async fn choose(routes: &RemoteRoutes, key: &str) -> Arc<RemoteProject> {
    let copy = routes.project_copy(key).unwrap();
    assert_eq!(copy.config().await.unwrap().name, "Remote copy");
    routes.bind("window", copy.clone());
    copy
}

async fn project_call(routes: &RemoteRoutes, operation: &str, params: Value) -> Value {
    let route = routes
        .route_call("window", operation, &params)
        .unwrap()
        .unwrap();
    let reply = route.call(operation, params, None).await.unwrap();
    assert!(routes.current("window", &route));
    reply
}

async fn child_key(routes: &RemoteRoutes, project: &str) -> String {
    let rows = project_call(routes, "list_spaces", json!({ "spacePath": project })).await;
    let child = rows[0]["path"].as_str().unwrap();
    assert_eq!(rows[0]["id"], child);
    assert!(crate::runtime::copy_address::is_remote_key(child));
    assert_ne!(child, project);
    child.to_owned()
}

#[tokio::test]
async fn machine_disconnect_keeps_copy_identity_and_fences_passive_join_until_resume() {
    let local = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(local.path(), "A", "Source A");
    let b = ServedCopy::new(local.path(), "B", "Source B");
    let routes = test_routes();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route_a = routes.project_copy(&key_a).unwrap();
    let route_b = routes.project_copy(&key_b).unwrap();
    route_a.config().await.unwrap();
    route_b.config().await.unwrap();
    routes.bind("a", route_a.clone());
    routes.bind("b", route_b.clone());
    let old_channel = routes.machine_channel(a.address.machine_id).unwrap();
    // A terminal connection failure before local disconnect must not survive
    // an explicitly authenticated resume.
    route_a.state.lock().await.session.recovery.failed(
        svode_client::recovery::ConnectionFailure::transport(
            ConnectionPhase::NeedsLogin,
            "fixture".into(),
        ),
        status::elapsed(),
    );
    routes.suspend_machine(a.address.machine_id, ConnectionPhase::Disconnected);
    assert!(old_channel.is_closed());
    assert_eq!(
        routes.machine_phase(a.address.machine_id),
        Some(ConnectionPhase::Disconnected)
    );
    assert!(Arc::ptr_eq(&route_a, &routes.window("a").unwrap()));
    assert!(routes.project_copy(&key_a).is_err());
    assert!(route_a.config().await.is_err());
    assert!(route_b.config().await.is_ok());
    routes.resume_machine(a.address.machine_id);
    route_a.config().await.unwrap();
    assert_eq!(routes.machine_phase(a.address.machine_id), None);
    // A rapid disconnect and resume can coalesce while the route is busy.
    // The relay waiting on the old socket must still wake without a request.
    let channel = routes.machine_channel(a.address.machine_id).unwrap();
    let state = route_a.state.lock().await;
    routes.suspend_machine(a.address.machine_id, ConnectionPhase::Disconnected);
    routes.resume_machine(a.address.machine_id);
    assert!(route_a.require_client(&state, &channel).is_err());
    drop(state);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !channel.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deferred retirement must close the old socket");
    route_a.config().await.unwrap();
    routes.suspend_machine(a.address.machine_id, ConnectionPhase::MachineRemoved);
    routes.suspend_machine(a.address.machine_id, ConnectionPhase::Disconnected);
    assert!(Arc::ptr_eq(&route_a, &routes.window("a").unwrap()));
    assert!(routes.project_copy(&key_a).is_err());
    routes.resume_machine(a.address.machine_id);
    // Explicitly adding the same machine later does not resurrect the forgotten
    // binding or a retired window's draft route.
    assert!(routes.project_copy(&key_a).is_err());
    assert!(route_a.config().await.is_err());
    assert!(route_b.config().await.is_ok());
}

#[tokio::test]
async fn two_machines_with_identical_projects_never_share_addresses_or_the_client_disk() {
    tokio::time::timeout(Duration::from_secs(5), exercise_two_copies())
        .await
        .expect("controlled copies finish before the test deadline");
}

async fn exercise_two_copies() {
    let local = tempfile::tempdir().unwrap();
    let page = local.path().join("Plan.md");
    fs::write(&page, "Local source").unwrap();

    let a = ServedCopy::new(local.path(), "Plan A", "Source A");
    let b = ServedCopy::new(local.path(), "Plan B", "Source B");
    let routes = test_routes();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    assert_ne!(key_a, key_b);
    let route_a = choose(&routes, &key_a).await;
    assert!(
        routes
            .admit_copy_session("workspace", route_a.copy_session().unwrap())
            .is_err()
    );
    // A bound copy is admissible only to the window that owns this exact opening.
    assert!(
        routes
            .admit_copy_session("window", route_a.copy_session().unwrap())
            .is_ok()
    );
    let space_a = child_key(&routes, &key_a).await;
    let tree = |space: &str| json!({ "space": space, "parentPath": null });
    let read = |space: &str| json!({ "space": space, "path": "Plan.md" });

    assert_eq!(
        project_call(&routes, "list_tree_children", tree(&space_a)).await[0]["title"],
        "Plan A"
    );
    let snapshot = project_call(&routes, "read_page", read(&space_a)).await;
    assert_eq!(snapshot["body"], "Source A");
    assert_eq!(snapshot["source_version"], "1");
    // Reading another saved row between the editor snapshot and the CAS
    // must not change the active recipient or the write owner.
    b.navigation_caps.store(true, Ordering::Relaxed);
    let passive = routes.passive_project_copy(&key_b).unwrap();
    let navigation = call(&passive, "navigation_read", json!({"projectPath":key_b})).await;
    assert_eq!(
        navigation["pinned"][0]["key"]["spaceId"],
        space_key(&b.address, "same/child:space")
    );
    passive.close();
    assert!(routes.current("window", &route_a));
    let saved = project_call(
        &routes,
        "write_page_body",
        json!({
            "space": space_a, "projectPath": key_a, "path": "Plan.md", "content": "Saved A",
            "sourceVersion": snapshot["source_version"]
        }),
    )
    .await;
    assert_eq!(saved["source_version"], "2");
    assert_eq!(saved["modified_sources"][0]["spaceId"], space_a);

    project_call(
        &routes,
        "watch_space",
        json!({ "space": space_a, "watchFiles": true }),
    )
    .await;
    let client_a = route_a.connect().await.unwrap();
    let signal_a = client_a.next_signal().await.unwrap();
    let old = route_a.clone();
    let late = tokio::spawn(async move {
        old.call(
            "read_page",
            json!({ "space": space_a, "path": "late.md" }),
            None,
        )
        .await
    });
    a.reading.notified().await;
    let route_b = choose(&routes, &key_b).await;
    assert!(
        routes
            .admit_copy_session("window", route_a.copy_session().unwrap())
            .is_err()
    );
    assert!(
        routes
            .admit_copy_session("window", route_b.copy_session().unwrap())
            .is_ok()
    );
    a.respond.notify_one();
    assert!(matches!(
        late.await.unwrap(),
        Err(RuntimeError::RuntimeUnavailable)
    ));

    let space_b = child_key(&routes, &key_b).await;
    let space_a = space_key(&a.address, "same/child:space");
    assert_ne!(space_a, space_b);
    assert_eq!(
        project_call(&routes, "list_tree_children", tree(&space_b)).await[0]["title"],
        "Plan B"
    );
    assert_eq!(
        project_call(&routes, "read_page", read(&space_b)).await["body"],
        "Source B"
    );

    let queued = route_a.translate(&client_a, signal_a).await.unwrap();
    assert_eq!(queued["payload"]["space"], space_a);
    let delivered = Mutex::new(false);
    routes.with_current("window", &route_a, || *delivered.lock().unwrap() = true);
    assert!(!*delivered.lock().unwrap());
    assert!(!routes.release_project("same/record"));
    assert!(routes.current("window", &route_b));
    assert!(matches!(
        routes.route_call("window", "read_page", &read(&space_a)),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        routes.route_call("window", "read_page", &read(local.path().to_str().unwrap())),
        Err(RuntimeError::AddressDenied)
    ));

    project_call(
        &routes,
        "watch_space",
        json!({ "space": space_b, "watchFiles": true }),
    )
    .await;
    let client_b = route_b.connect().await.unwrap();
    let queued = route_b
        .translate(&client_b, client_b.next_signal().await.unwrap())
        .await
        .unwrap();
    assert_eq!(queued["payload"]["space"], space_b);

    let path_probe = json!({
        "projectPath": key_b,
        "path": page,
    });
    let routed_probe = routes
        .route_call("window", "project_path_exists", &path_probe)
        .unwrap()
        .unwrap();
    assert!(matches!(
        routed_probe
            .call("project_path_exists", path_probe, None)
            .await,
        Err(RuntimeError::CapabilityUnavailable)
    ));

    let reopened = choose(&routes, &key_a).await;
    assert_ne!(reopened.copy_session(), route_a.copy_session());
    assert_eq!(child_key(&routes, &key_a).await, space_a);
    let snapshot = project_call(&routes, "read_page", read(&space_a)).await;
    assert_eq!(snapshot["body"], "Saved A");
    assert_eq!(snapshot["source_version"], "2");
    assert_eq!(fs::read_to_string(page).unwrap(), "Local source");
}

#[tokio::test]
async fn desktop_matches_the_portable_watch_write_and_recovery_trace() {
    tokio::time::timeout(Duration::from_secs(8), exercise_portable_trace())
        .await
        .unwrap();
}

async fn exercise_portable_trace() {
    let local = tempfile::tempdir().unwrap();
    let owner = ServedCopy::new(local.path(), "Plan A", "Source A");
    let routes = test_routes();
    let key = routes.prepare_copy(owner.address.clone(), owner.connector());
    let route = choose(&routes, &key).await;
    let space = child_key(&routes, &key).await;
    let first = route.connect().await.unwrap();
    *owner.parity_trace.lock().unwrap() = Some(Vec::new());
    project_call(
        &routes,
        "watch_space",
        json!({"space":space,"watchFiles":true}),
    )
    .await;
    let snapshot = project_call(
        &routes,
        "read_page",
        json!({"space":space,"path":"Plan.md"}),
    )
    .await;
    let saved = project_call(
        &routes,
        "write_page_body",
        json!({
            "space": space, "projectPath":key,"path":"Plan.md", "content":"Saved A",
            "sourceVersion":snapshot["source_version"]
        }),
    )
    .await;
    assert_eq!(
        saved,
        json!({
            "source_version":"2","new_path":null,"modified_files":[],"modified_sources":[],"write_nonce":""
        })
    );
    assert_eq!(owner.file.lock().unwrap().1, 2);
    assert!(first.is_closed());
    let current = route.connect().await.unwrap();
    let signal = route
        .translate(&current, current.next_signal().await.unwrap())
        .await
        .unwrap();
    assert_eq!(
        signal,
        json!({"name":"file:changed","payload":{"path":"Plan.md","space":space}})
    );
    project_call(&routes, "unwatch_space", json!({"space":space})).await;
    routes.detach_window("window");
    assert!(!routes.current("window", &route));
    assert!(current.is_closed());
    let expected: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../crates/svode-client/examples/client_parity/trace.json"
    )))
    .unwrap();
    assert_eq!(
        json!(owner.parity_trace.lock().unwrap().take().unwrap()),
        expected
    );
}

#[tokio::test]
async fn external_window_checks_an_accepted_create_after_a_lost_reply() {
    tokio::time::timeout(Duration::from_secs(5), exercise_lost_creation())
        .await
        .expect("the managed channel recovers before the test deadline");
}

async fn exercise_lost_creation() {
    let local = tempfile::tempdir().unwrap();
    let copy = ServedCopy::new(local.path(), "Plan", "Source");
    let routes = test_routes();
    let key = routes.prepare_copy(copy.address.clone(), copy.connector());
    let route = choose(&routes, &key).await;
    let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
    let relay = {
        let route = route.clone();
        tokio::spawn(async move {
            route
                .relay_signals(|notice| {
                    let _ = send.send(notice);
                })
                .await
        })
    };
    let connected = recv.recv().await.unwrap();
    assert_eq!(connected["payload"]["projectPath"], key);
    assert_eq!(connected["payload"]["status"]["phase"], "connected");
    let create = json!({
        "space": key, "projectPath": key, "parentPath": null, "title": "Created"
    });
    let Err(RuntimeError::CreationOutcomeUnknown { key: operation_key }) =
        route.call("create_page", create.clone(), None).await
    else {
        panic!("the accepted create must be checked by key");
    };
    let reconnecting = recv.recv().await.unwrap();
    assert_eq!(reconnecting["payload"]["status"]["phase"], "reconnecting");
    assert_eq!(
        route
            .check_creation("create_page", create.clone(), operation_key)
            .await
            .unwrap()["value"]["path"],
        "Created.md"
    );
    assert_eq!(
        route.connection_status(&key).unwrap()["machineName"],
        "Copy"
    );
    *copy.instance.lock().unwrap() = test_id();
    route.connect().await.unwrap().disconnect();
    loop {
        let notice = recv.recv().await.unwrap();
        if notice["name"] == "runtime:connection"
            && notice["payload"]["status"]["phase"] == "restarted"
        {
            break;
        }
    }
    assert!(matches!(
        route
            .check_creation("create_page", create, operation_key)
            .await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    relay.abort();
}

#[tokio::test]
async fn the_prepared_dialog_channel_transfers_once_and_cancellation_discards_unopened_channels() {
    let fixture = tempfile::tempdir().unwrap();
    let copy = ServedCopy::new(fixture.path(), "remote", "body");
    let routes = test_routes();
    let first = (copy.connector())().await.unwrap();
    let (key, lease) =
        routes.prepare_authenticated_copy(copy.address.clone(), first, copy.connector());
    let selected = routes.project_copy(&key).unwrap();
    assert_eq!(selected.config().await.unwrap().name, "Remote copy");
    tokio::time::timeout(Duration::from_secs(1), lease.taken())
        .await
        .unwrap();
    drop(lease);
    assert_eq!(selected.config().await.unwrap().name, "Remote copy");
    selected.close();

    let second = (copy.connector())().await.unwrap();
    let (key, lease) =
        routes.prepare_authenticated_copy(copy.address.clone(), second, copy.connector());
    drop(lease);
    assert!(routes.project_copy(&key).unwrap().config().await.is_err());
}

#[tokio::test]
async fn opening_the_same_copy_after_stop_consumes_the_explicitly_prepared_channel() {
    tokio::time::timeout(Duration::from_secs(5), async {
        use svode_client::recovery::{ConnectionFailure, ConnectionPhase};

        let fixture = tempfile::tempdir().unwrap();
        let copy = ServedCopy::new(fixture.path(), "remote", "body");
        let routes = test_routes();
        let blocked: copy::CopyConnector = Arc::new(|| {
            Box::pin(std::future::ready(Err(ConnectionFailure::transport(
                ConnectionPhase::RuntimeStopped,
                "The runtime is stopped".into(),
            ))))
        });
        let first = (copy.connector())().await.unwrap();
        let first_instance = first.hello().instance_id;
        let (key, lease) = routes.prepare_authenticated_copy(copy.address.clone(), first, blocked);
        let active = choose(&routes, &key).await;
        lease.taken().await;
        drop(lease);
        let copy_session = active.copy_session();
        let space = child_key(&routes, &key).await;
        active
            .call(
                "watch_space",
                json!({"space": space, "watchFiles": true}),
                None,
            )
            .await
            .unwrap();

        let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
        let relay = {
            let route = active.clone();
            tokio::spawn(async move {
                route
                    .relay_signals(|notice| {
                        let _ = send.send(notice);
                    })
                    .await
            })
        };
        assert_eq!(
            recv.recv().await.unwrap()["payload"]["status"]["phase"],
            "connected"
        );

        // The runtime is stopped while the old project stays bound to the window.
        active.connect().await.unwrap().disconnect();
        assert!(active.connect().await.is_err());
        *copy.instance.lock().unwrap() = test_id();
        let fresh = (copy.connector())().await.unwrap();
        let fresh_instance = fresh.hello().instance_id;
        assert_ne!(first_instance, fresh_instance);
        let (same_key, fresh_lease) =
            routes.prepare_authenticated_copy(copy.address.clone(), fresh, copy.connector());
        assert_eq!(same_key, key);
        assert!(matches!(
            routes.passive_project_copy(&key),
            Err(RuntimeError::RemoteConnectionUnavailable)
        ));

        // Selecting the project again from the Machines dialog does not
        // change its window binding. It must use the authenticated handoff.
        let reopened = routes.route_for_open("window", &key, true).await.unwrap();
        assert_eq!(reopened.config().await.unwrap().name, "Remote copy");
        fresh_lease.taken().await;
        assert!(Arc::ptr_eq(&active, &reopened));
        assert_eq!(reopened.copy_session(), copy_session);
        assert_eq!(
            reopened.connect().await.unwrap().hello().instance_id,
            fresh_instance
        );
        assert!(
            reopened
                .state
                .lock()
                .await
                .session
                .interests
                .watched()
                .any(|key| key == &space)
        );
        let mut restarted = false;
        let mut refreshed = false;
        while !(restarted && refreshed) {
            let notice = recv.recv().await.unwrap();
            if notice["name"] == "runtime:connection"
                && notice["payload"]["status"]["phase"] == "restarted"
            {
                restarted = true;
            }
            if notice["name"] == "runtime:refresh" {
                assert_eq!(notice["payload"]["projectPath"], key);
                assert!(
                    notice["payload"]["spaces"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(space))
                );
                refreshed = true;
            }
        }
        // With no new handoff, returning from Home keeps the route that
        // already owns the copy; passive reads can use the strict connector.
        let passive = routes.passive_project_copy(&key).unwrap();
        assert!(passive.config().await.is_ok());
        passive.close();
        let again = routes.route_for_open("window", &key, true).await.unwrap();
        assert!(Arc::ptr_eq(&reopened, &again));
        reopened.close();
        relay.abort();
    })
    .await
    .expect("the existing copy recovers through the explicit handoff");
}

#[tokio::test]
async fn explicit_same_copy_handoff_fences_old_instance_and_foreign_participant() {
    let fixture = tempfile::tempdir().unwrap();
    let copy = ServedCopy::new(fixture.path(), "remote", "body");
    let routes = test_routes();
    let key = routes.prepare_copy(copy.address.clone(), copy.connector());
    let active = choose(&routes, &key).await;
    let old = active.connect().await.unwrap();
    let canceled = (copy.connector())().await.unwrap();
    let (_, canceled_lease) =
        routes.prepare_authenticated_copy(copy.address.clone(), canceled, copy.connector());
    drop(canceled_lease);
    let still_active = routes.route_for_open("window", &key, true).await.unwrap();
    assert!(Arc::ptr_eq(&active, &still_active));
    assert!(Arc::ptr_eq(&old, &active.connect().await.unwrap()));

    let participant = copy.participant.lock().unwrap().clone();
    *copy.instance.lock().unwrap() = test_id();
    *copy.participant.lock().unwrap() = test_id();
    let foreign = (copy.connector())().await.unwrap();
    let (_, rejected) =
        routes.prepare_authenticated_copy(copy.address.clone(), foreign, copy.connector());
    assert!(matches!(
        routes.route_for_open("window", &key, true).await,
        Err(RuntimeError::AddressDenied)
    ));
    drop(rejected);
    assert!(!old.is_closed());
    assert!(Arc::ptr_eq(&old, &active.connect().await.unwrap()));

    *copy.participant.lock().unwrap() = participant;
    let replacement = (copy.connector())().await.unwrap();
    let instance = replacement.hello().instance_id;
    let (_, accepted) =
        routes.prepare_authenticated_copy(copy.address.clone(), replacement, copy.connector());
    let restored = routes.route_for_open("window", &key, true).await.unwrap();
    accepted.taken().await;
    assert!(Arc::ptr_eq(&restored, &active));
    assert_eq!(
        restored.connect().await.unwrap().hello().instance_id,
        instance
    );
    assert!(old.is_closed());
    restored.close();
}

#[tokio::test]
async fn blocked_background_login_waits_for_an_explicit_channel_and_restores_the_same_copy() {
    tokio::time::timeout(Duration::from_secs(5), async {
        use svode_client::recovery::{ConnectionFailure, ConnectionPhase};
        let local = tempfile::tempdir().unwrap();
        let copy = ServedCopy::new(local.path(), "Plan", "Source");
        let first = (copy.connector())().await.unwrap();
        let attempts = Arc::new(AtomicU64::new(0));
        let blocked = {
            let attempts = attempts.clone();
            Arc::new(move || {
                attempts.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::ready(Err(ConnectionFailure::transport(
                    ConnectionPhase::NeedsLogin,
                    "Permission denied (publickey,password)".into(),
                )))) as _
            })
        };
        let routes = test_routes();
        let (key, lease) = routes.prepare_authenticated_copy(copy.address.clone(), first, blocked);
        let route = choose(&routes, &key).await;
        lease.taken().await;
        drop(lease);
        let session = route.copy_session();
        let space = child_key(&routes, &key).await;
        route
            .call(
                "watch_space",
                json!({"space": space, "watchFiles": true}),
                None,
            )
            .await
            .unwrap();

        let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
        let relay = {
            let route = route.clone();
            tokio::spawn(async move {
                route
                    .relay_signals(|notice| {
                        let _ = send.send(notice);
                    })
                    .await
            })
        };
        let notice = recv.recv().await.unwrap();
        assert_eq!(notice["payload"]["status"]["phase"], "connected");
        route.connect().await.unwrap().disconnect();
        loop {
            let notice = recv.recv().await.unwrap();
            if notice["name"] == "runtime:connection"
                && notice["payload"]["status"]["phase"] == "needsLogin"
            {
                assert!(
                    notice["payload"]["status"]["diagnostic"]
                        .as_str()
                        .unwrap()
                        .contains("Permission denied")
                );
                break;
            }
        }
        for _ in 0..5 {
            assert!(route.connect().await.is_err());
            assert!(route.retry_connection().await.is_err());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Another machine's reply is not allowed to replace this copy.
        let other = ServedCopy::new(local.path(), "Other", "Other");
        assert!(matches!(
            route
                .restore_channel((other.connector())().await.unwrap())
                .await,
            Err(RuntimeError::AddressDenied)
        ));
        *copy.instance.lock().unwrap() = test_id();
        copy.invalidate_snapshot.store(true, Ordering::SeqCst);
        route
            .restore_channel((copy.connector())().await.unwrap())
            .await
            .unwrap();
        assert!(routes.current("window", &route));
        assert_eq!(route.copy_session(), session);
        let mut restarted = false;
        let mut refreshed = false;
        let mut during = false;
        while !(restarted && refreshed && during) {
            let notice = recv.recv().await.unwrap();
            if notice["name"] == "file:changed" && notice["payload"]["path"] == "During.md" {
                assert!(refreshed);
                assert_eq!(notice["payload"]["space"], space);
                during = true;
            }
            if notice["name"] == "runtime:connection"
                && notice["payload"]["status"]["phase"] == "restarted"
            {
                restarted = true;
            }
            if notice["name"] == "runtime:refresh" {
                assert_eq!(notice["payload"]["projectPath"], key);
                assert!(
                    notice["payload"]["spaces"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(space))
                );
                refreshed = true;
            }
        }
        assert!(
            route
                .state
                .lock()
                .await
                .session
                .interests
                .watched()
                .any(|key| key == &space)
        );
        route.close();
        assert!(route.connect().await.is_err());
        relay.abort();
    })
    .await
    .expect("blocked login and explicit recovery finish");
}

#[tokio::test]
async fn ordinary_source_capability_is_scoped_to_issued_copy_and_channel() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(fixture.path(), "A", "A");
    let b = ServedCopy::new(fixture.path(), "B", "B");
    a.collection_caps.store(true, Ordering::Relaxed);
    b.collection_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let space = child_key(&routes, &key_a).await;
    a.gate_content_issue.store(true, Ordering::Relaxed);
    let late_issue = tokio::spawn({
        let route = route.clone();
        let params = json!({"projectPath":key_a,"spaceId":space,"kind":"asset","targetPath":"../.assets/cover.png"});
        async move { route.call("content_source_issue", params, None).await }
    });
    tokio::time::timeout(Duration::from_secs(5), a.reading.notified())
        .await
        .expect("issue admitted");
    route.release_content();
    a.respond.notify_one();
    assert!(matches!(
        late_issue.await.unwrap(),
        Err(RuntimeError::AddressDenied)
    ));
    assert!(
        route
            .read_content("test-content-token", true, None)
            .await
            .is_err()
    );
    let source=route.call("content_source_issue",json!({"projectPath":key_a,"spaceId":space,"kind":"asset","targetPath":"../.assets/cover.png"}),None).await.unwrap();
    assert_eq!(source["sourceSpacePath"], key_a);
    assert_eq!(source["sourcePath"], ".assets/cover.png");
    assert!(route.call("content_source_issue",json!({"projectPath":key_a,"spaceId":space_key(&b.address,"same/child:space"),"kind":"asset","targetPath":"../.assets/cover.png"}),None).await.is_err());
    // The unrelated copy has its own window. Closing the issuing route
    // would make HEAD fail before it reaches the gated validation.
    let other = routes.project_copy(&key_b).unwrap();
    assert_eq!(other.config().await.unwrap().name, "Remote copy");
    routes.bind("other-window", other.clone());
    assert!(
        other
            .read_content("test-content-token", true, None)
            .await
            .is_err()
    );
    a.gate_content_validate.store(true, Ordering::Relaxed);
    let late = tokio::spawn({
        let route = route.clone();
        async move { route.read_content("test-content-token", true, None).await }
    });
    tokio::time::timeout(Duration::from_secs(5), a.reading.notified())
        .await
        .expect("HEAD reached issuing channel");
    route.release_content();
    a.respond.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), late)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    a.gate_content_validate.store(false, Ordering::Relaxed);
    route.call("content_source_issue",json!({"projectPath":key_a,"spaceId":space,"kind":"asset","targetPath":"../.assets/cover.png"}),None).await.unwrap();
    a.gate_content_validate.store(true, Ordering::Relaxed);
    let validation = tokio::spawn({
        let route = route.clone();
        let key = key_a.clone();
        async move {
            route
                .call(
                    "content_source_validate",
                    json!({"projectPath":key,"capabilityToken":"test-content-token"}),
                    None,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), a.reading.notified())
        .await
        .expect("validation reached issuing channel");
    route.release_content();
    a.respond.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), validation)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    a.gate_content_validate.store(false, Ordering::Relaxed);
    route.call("content_source_issue",json!({"projectPath":key_a,"spaceId":space,"kind":"asset","targetPath":"../.assets/cover.png"}),None).await.unwrap();
    route
        .call(
            "content_source_revoke",
            json!({"projectPath":key_a,"capabilityToken":"test-content-token"}),
            None,
        )
        .await
        .unwrap();
    assert!(
        route
            .read_content("test-content-token", true, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn app_process_control_and_signal_keep_their_issued_copy_without_enabling_viewport() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(fixture.path(), "A", "Body A");
    let b = ServedCopy::new(fixture.path(), "B", "Body B");
    a.collection_caps.store(true, Ordering::Relaxed);
    b.collection_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let space_a = child_key(&routes, &key_a).await;
    let space_b = space_key(&b.address, "same/child:space");
    let args = json!({"projectPath":key_a,"spaceId":space_a,"ownerPath":"app"});
    let status = route
        .call("app_process_status", args.clone(), None)
        .await
        .unwrap();
    assert_eq!(status["phase"], "ready");
    assert_eq!(status["logs"]["stdout"], "host app");
    assert!(status.get("viewportUrl").is_none());
    let blocked = route
        .call(
            "app_process_control_host",
            json!({"projectPath":key_a,"spaceId":space_a,"ownerPath":"app","action":"restart"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(blocked["variablesProblem"]["owner"]["id"], space_a);
    assert!(matches!(
        route
            .call(
                "app_process_status",
                json!({"projectPath":key_a,"spaceId":space_b,"ownerPath":"app"}),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        route
            .call("app_process_open_host", args.clone(), None)
            .await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    assert!(matches!(
        route.call("app_manifest_inspect", args, None).await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    let client = route.connect().await.unwrap();
    let received = route
        .translate(
            &client,
            SignalNotification::Changed {
                address: RequestAddress::Project {
                    project: a.address.clone(),
                },
                name: "app-process:changed".into(),
                evidence: json!({"ownerPath":"host-child/app"}),
            },
        )
        .await
        .unwrap();
    assert_eq!(received["payload"]["projectPath"], key_a);
    assert_eq!(
        received["payload"]["ownerDirectory"],
        format!("{space_a}/app")
    );
    assert!(
        route
            .translate(
                &client,
                SignalNotification::Changed {
                    address: RequestAddress::Project {
                        project: b.address.clone()
                    },
                    name: "app-process:changed".into(),
                    evidence: json!({"ownerPath":"host-child/app"}),
                }
            )
            .await
            .is_none()
    );
    assert_ne!(key_a, key_b);
}

#[tokio::test]
async fn collection_metadata_routes_to_the_copy_and_creation_outcome_is_read_only() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(fixture.path(), "A", "Body A");
    let b = ServedCopy::new(fixture.path(), "B", "Body B");
    a.collection_caps.store(true, Ordering::Relaxed);
    b.collection_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let space_a = child_key(&routes, &key_a).await;
    let space_b = space_key(&b.address, "same/child:space");
    let rows = route
        .call(
            "query_collection_items",
            json!({"space":space_a,"projectPath":key_a,"collectionPath":"Tasks"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows[0]["meta"]["title"], "A");
    let schema = route
        .call(
            "get_collection_schema",
            json!({"space":space_a,"collectionPath":"Tasks"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(schema["columns"][0]["relation_scope"]["id"], space_a);
    let column = schema["columns"][0].clone();
    let written = route
        .call(
            "add_schema_column",
            json!({"space":space_a,"projectPath":key_a,"collectionPath":"Tasks","column":column}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(written["columns"][0]["relation_scope"]["id"], space_a);
    let converted = route
        .call("change_schema_type", json!({
            "space":space_a,"projectPath":key_a,"collectionPath":"Tasks",
            "columnName":"Relation","newType":"relation",
            "conversionStrategy":{"relation":"Tasks","relation_scope":{"type":"space","id":space_a}}
        }), None).await.unwrap();
    assert_eq!(
        converted["schema"]["columns"][0]["relation_scope"]["id"],
        space_a
    );
    assert!(matches!(
        route
            .call(
                "add_schema_column",
                json!({
                    "space":space_a,"projectPath":key_a,"collectionPath":"Tasks",
                    "column":{"name":"Foreign","type":"relation","relation":"Tasks",
                        "relation_scope":{"type":"space","id":space_b}}
                }),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let args = json!({"projectPath":key_a, "spaceId":space_a, "ownerPath":"."});
    let snapshot = route
        .call("attachments_list", args.clone(), None)
        .await
        .unwrap();
    assert_eq!(snapshot["owner"]["projectPath"], key_a);
    assert_eq!(snapshot["owner"]["spacePath"], space_a);
    assert_eq!(snapshot["owner"]["repositoryPath"], space_a);
    assert_eq!(snapshot["owner"]["spaceId"], space_a);
    assert_eq!(snapshot["items"][0]["path"], "Brief.pdf");
    let metadata = route
        .call("app_manifest_metadata", args.clone(), None)
        .await
        .unwrap();
    assert_eq!(metadata["status"], "metadata");
    assert!(matches!(
        route
            .call(
                "attachments_list",
                json!({"projectPath":key_a,"spaceId":space_b}),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let client = route.connect().await.unwrap();
    let signal = SignalNotification::Changed {
        address: RequestAddress::Space {
            project: a.address.clone(),
            space_id: Some("same/child:space".into()),
        },
        name: "attachments:invalidated".into(),
        evidence: json!({"ownerPath": ".", "generation": 1, "changes": [{"path":"Brief.pdf","kind":"binary"}]}),
    };
    let translated = route.translate(&client, signal).await.unwrap();
    assert_eq!(translated["payload"]["projectPath"], key_a);
    assert_eq!(translated["payload"]["spacePath"], space_a);
    let create = json!({"space":space_a,"projectPath":key_a,"collectionPath":"Tasks","title":"Preset","kind":"leaf"});
    let Err(RuntimeError::CreationOutcomeUnknown { key }) =
        route.call("create_template", create.clone(), None).await
    else {
        panic!("lost accepted template reply")
    };
    assert_eq!(
        route
            .check_creation("create_template", create, key)
            .await
            .unwrap()["value"],
        "Tasks/.templates/Preset.md"
    );
    let route = choose(&routes, &key_b).await;
    let rows = route
        .call(
            "query_collection_items",
            json!({"space":space_b,"projectPath":key_b,"collectionPath":"Tasks"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows[0]["meta"]["title"], "B");
}

#[tokio::test]
async fn structure_and_index_issued_keys_translate_without_using_client_disk() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(&fixture.path().join("host-a"), "A", "Body A");
    let b = ServedCopy::new(&fixture.path().join("host-b"), "B", "Body B");
    a.structure_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let space = child_key(&routes, &key_a).await;
    let foreign_space = space_key(&b.address, "same/child:space");
    let search = route
        .call(
            "search_project_pages_by_title",
            json!({
                "projectPath":key_a,"query":"Plan","scope":{"kind":"space","spaceId":space}
            }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(search["items"][0]["spacePath"], space);
    assert_eq!(search["items"][0]["spaceId"], space);
    assert_eq!(search["items"][0]["title"], "A");
    let knowledge = route
        .call(
            "get_knowledge_documents",
            json!({
                "projectPath":key_a,"scope":{"kind":"space","spaceId":space}
            }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        knowledge["edges"][0]["sourceId"],
        knowledge["nodes"][0]["id"]
    );
    assert_eq!(
        knowledge["searchItems"][0]["nodeId"],
        knowledge["nodes"][0]["id"]
    );
    assert_eq!(knowledge["nodes"][0]["source"]["spaceId"], space);
    assert_eq!(knowledge["freshness"][0]["spaceId"], space);
    let files = route
        .call(
            "search_project_files",
            json!({"projectPath":key_a,"query":"Brief","limit":10}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(files[0], format!("{space}/Brief.pdf"));
    assert_eq!(files[1], format!("{key_a}/Project.txt"));
    let link = route.call("make_relative_link", json!({
        "sourceDocPath":format!("{space}/Plan.md"),"targetDocPath":format!("{key_a}/README.md")
    }), None).await.unwrap();
    assert_eq!(link, "../README.md");
    let resolved = route
        .call(
            "resolve_doc_link",
            json!({
                "projectPath":key_a,"sourceSpaceId":space,"sourcePath":"Plan.md","url":link
            }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resolved["targetSpacePath"], key_a);
    assert!(
        route
            .call(
                "project_path_exists",
                json!({
                    "projectPath":key_a,"path":format!("{space}/Plan.md")
                }),
                None
            )
            .await
            .unwrap()
            .as_bool()
            .unwrap()
    );
    for path in [
        format!("{foreign_space}/Plan.md"),
        format!("{space}/../other"),
        fixture.path().display().to_string(),
    ] {
        assert!(matches!(
            route
                .call(
                    "project_path_exists",
                    json!({
                        "projectPath":key_a, "path":path
                    }),
                    None
                )
                .await,
            Err(RuntimeError::AddressDenied)
        ));
    }
    assert!(matches!(route.call("search_project_pages_by_title", json!({
        "projectPath":key_a,"query":"Plan","scope":{"kind":"space","spaceId":foreign_space}
    }), None).await, Err(RuntimeError::AddressDenied)));
    // Old host has Pages but no Index: never fall back to the client filesystem.
    let other = choose(&routes, &key_b).await;
    assert!(matches!(
        other
            .call(
                "search_project_files",
                json!({
                    "projectPath":key_b,"query":"Brief","limit":10
                }),
                None
            )
            .await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    assert!(!a.root.exists());
    assert!(!b.root.exists());
}

#[tokio::test]
async fn message_timestamp_survives_remote_activity_scoping() {
    let dir = tempfile::tempdir().unwrap();
    let host = ServedCopy::new(dir.path(), "tree", "body");
    host.agent_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key = routes.prepare_copy(host.address.clone(), host.connector());
    let remote = choose(&routes, &key).await;
    let client = remote.connect().await.unwrap();
    let state = remote.state.lock().await;
    let mut snapshot = json!({
        "session":{"agent":"qwen-code","namespace":"acp","sessionId":"host-session"},
        "assignments":[{"parent":"host-session","child":"kid"},{"parent":"kid","child":"nested"}],
        "items":[{"kind":"user_message","segments":[],"messageTimestampMs":1791434345207_u64,"forkAvailable":true},
                 {"kind":"agent_message","media":[]}]
    });
    let mut delta = json!({
        "change":"item",
        "value":{"kind":"agent_message","media":[],"messageTimestampMs":1791434345405_u64,"forkAvailable":true}
    });
    remote
        .agent_addresses(&client)
        .projection()
        .activity(&state.session.agents, "host-session", true, &mut snapshot)
        .unwrap();
    remote
        .agent_addresses(&client)
        .projection()
        .activity(&state.session.agents, "host-session", false, &mut delta)
        .unwrap();
    assert_ne!(snapshot["session"]["sessionId"], "host-session");
    assert_eq!(
        snapshot["assignments"][0]["parent"],
        snapshot["session"]["sessionId"]
    );
    assert_eq!(snapshot["assignments"][1]["parent"], "kid");
    let mut row = json!({"change":"assignment","value":{"parent":"host-session","child":"kid"}});
    remote
        .agent_addresses(&client)
        .projection()
        .activity(&state.session.agents, "host-session", false, &mut row)
        .unwrap();
    assert_eq!(row["value"], snapshot["assignments"][0]);
    assert!(matches!(
        remote
            .agent_addresses(&client)
            .projection()
            .request("agent_runtime_child_cancel", &mut Map::new()),
        Err(RuntimeError::CapabilityUnavailable)
    ));
    assert_eq!(
        snapshot["items"][0]["messageTimestampMs"],
        1791434345207_u64
    );
    assert!(snapshot["items"][1].get("messageTimestampMs").is_none());
    assert_eq!(delta["value"]["messageTimestampMs"], 1791434345405_u64);
    assert_eq!(snapshot["items"][0]["forkAvailable"], true);
    assert!(snapshot["items"][1].get("forkAvailable").is_none());
    assert_eq!(delta["value"]["forkAvailable"], true);
}

#[tokio::test]
async fn agent_catalogue_draft_and_actions_are_scoped_to_the_machine_owner_copy() {
    let dir = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(&dir.path().join("host-one"), "left", "left");
    let right = ServedCopy::new(&dir.path().join("host-two"), "right", "right");
    left.agent_caps.store(true, Ordering::Relaxed);
    right.agent_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    left.chat_caps.store(true, Ordering::Relaxed);
    let left_key = routes.prepare_copy(left.address.clone(), left.connector());
    let right_key = routes.prepare_copy(right.address.clone(), right.connector());
    let left_route = choose(&routes, &left_key).await;
    let left_child = child_key(&routes, &left_key).await;
    let hold = call(&left_route, "agent_sessions_hold_catalog", json!({})).await;
    call(&left_route, "agent_sessions_raise_catalog", json!({})).await;
    for op in [
        "agent_sessions_list",
        "agent_sessions_list_saved",
        "agent_sessions_refresh",
    ] {
        let listed = call(&left_route, op, json!({"projectPath": left_key})).await;
        assert_eq!(listed["projectPath"], left_key);
        let row = &listed["sessions"][0];
        assert_eq!(row["owner"], listed["owner"]);
        assert_eq!(row["spaceId"], left_child);
        assert_eq!(row["spacePath"], left_child);
        assert_eq!(row["cwd"], left_child);
        assert_eq!(row["capabilities"]["canResume"], false);
        assert_eq!(row["capabilities"]["canOpenInChat"], true);
        assert!(row["resumeCommand"].is_null());
        assert_eq!(
            row["runtime"]["acpSession"]["sessionId"],
            related_key(
                &left.address,
                &format!("runtime-session:{}", left.participant.lock().unwrap()),
                "same"
            )
        );
    }
    call(
        &left_route,
        "agent_runtime_check",
        json!({"agent":"fixture"}),
    )
    .await;
    call(
        &left_route,
        "agent_runtime_last_declarations",
        json!({"agent":"fixture"}),
    )
    .await;
    let draft = call(
        &left_route,
        "agent_runtime_hold_draft",
        json!({"agent":"fixture","cwd":left_child}),
    )
    .await;
    let started = call(&left_route, "agent_runtime_start_session", json!({"agent":"fixture","cwd":left_child,
        "hold":draft["hold"], "settings":[], "prompt":[{"type":"file","path":format!("{left_child}/Plan.md"),"name":"Plan.md"}]})).await;
    let listed = call(
        &left_route,
        "agent_sessions_list",
        json!({"projectPath":left_key}),
    )
    .await;
    let row = &listed["sessions"][0];
    assert_eq!(started["sessionId"], row["id"]);
    assert_eq!(started["session"], row["runtime"]["acpSession"]);
    let hot = call(
        &left_route,
        "agent_sessions_hot_status",
        json!({"projectPath":left_key, "sessionIds":[row["id"]]}),
    )
    .await;
    assert_eq!(hot["sessions"][0]["id"], row["id"]);
    let opened = call(&left_route, "agent_runtime_open_session", json!({"projectPath":left_key, "sessionId":row["aliasIds"][0],"intent":"read","settings":[]})).await;
    assert_eq!(opened["session"], started["session"]);
    assert!(matches!(
        left_route.call(
            "agent_runtime_open_session",
            json!({"projectPath":left_key, "sessionId":row["id"], "intent":"confirmed", "settings":[]}),
            None
        ).await,
        Err(RuntimeError::Operation { code, evidence })
            if code == "agent_runtime" && evidence["kind"] == "agent_runtime"
                && evidence["code"] == "qwen_legacy_drive_root"
    ));
    let session = &started["session"];
    let fork = call(&left_route,"agent_runtime_fork_session",json!({
        "projectPath":left_key, "session":session, "itemId":"same-item", "seq":7, "forkEpoch":"generation"
    })).await;
    assert_eq!(fork["outcome"], "opened");
    assert_ne!(fork["sessionId"], "fixture:acp:fork");
    assert_ne!(fork["session"]["sessionId"], "fork");
    call(
        &left_route,
        "agent_runtime_prompt",
        json!({"session":session,"prompt":[{"type":"text","text":"Continue"}]}),
    )
    .await;
    let device = dir.path().join("device.txt");
    std::fs::write(&device, b"device bytes").unwrap();
    let payload = serde_json::from_value(json!({
        "target":{"kind":"existing","session":session},
        "parts":[{"type":"text","text":"read"},{"type":"device","path":device,"name":"Device.txt"}],
        "settings":[],"queue":{"kind":"enqueue","expectedTurn":"same-turn"}
    }))
    .unwrap();
    let uploaded = left_route
        .send_chat_attachments(uuid::Uuid::new_v4(), payload, None, &|| false)
        .await
        .unwrap();
    assert_eq!(uploaded["applied"], true);
    let queued = call(&left_route,"agent_runtime_queue",json!({"projectPath":left_key,"session":session,"request":{"operation":test_id(),"expectedTurn":"same-turn","action":{"kind":"enqueue","message":{"parts":[{"type":"file","name":"Plan.md","path":format!("{left_child}/Plan.md")}]}}}})).await;
    assert_eq!(
        queued["snapshot"]["rows"][0]["message"]["parts"][0]["path"],
        format!("{left_child}/Plan.md")
    );
    let detail = call(
        &left_route,
        "agent_runtime_detail",
        json!({"session":session,"itemId":"same-item"}),
    )
    .await;
    assert_eq!(detail["blocks"][0]["path"], format!("{left_child}/Plan.md"));
    assert_eq!(
        call(
            &left_route,
            "agent_runtime_media",
            json!({"session":session,"itemId":"same-item","segmentId":"same-segment"})
        )
        .await["data"],
        "AA=="
    );
    call(&left_route, "agent_runtime_answer", json!({"session":session,"interaction":"one","answer":{"type":"option","optionId":"allow"}})).await;
    call(
        &left_route,
        "agent_runtime_set_setting",
        json!({"session":session,"value":{"setting":"mode","value":"default"}}),
    )
    .await;
    call(
        &left_route,
        "agent_runtime_cancel",
        json!({"session":session}),
    )
    .await;
    call(
        &left_route,
        "agent_runtime_release_session",
        json!({"session":session}),
    )
    .await;
    call(
        &left_route,
        "agent_runtime_release_draft",
        json!({"hold":draft["hold"]}),
    )
    .await;
    call(
        &left_route,
        "agent_sessions_release_catalog",
        json!({"hold":hold}),
    )
    .await;

    let stale_draft = call(
        &left_route,
        "agent_runtime_hold_draft",
        json!({"agent":"fixture","cwd":left_child}),
    )
    .await;
    left_route.connect().await.unwrap().disconnect();
    // A connection-local draft hold cannot silently turn into a fresh
    // start after reconnect; the user has to obtain a new draft.
    assert!(matches!(
        left_route
            .call(
                "agent_runtime_start_session",
                json!({
                    "agent":"fixture", "cwd":left_child, "settings":[], "hold":stale_draft["hold"],
                    "prompt":[{"type":"text","text":"must not send"}]
                }),
                None
            )
            .await,
        Err(RuntimeError::RuntimeUnavailable)
    ));

    let right_route = choose(&routes, &right_key).await;
    let other = call(
        &right_route,
        "agent_sessions_list",
        json!({"projectPath":right_key}),
    )
    .await;
    assert_ne!(other["sessions"][0]["id"], row["id"]);
    assert_ne!(
        other["sessions"][0]["runtime"]["acpSession"],
        session.clone()
    );
    assert!(matches!(right_route.call("agent_runtime_fork_session",json!({
        "projectPath":right_key, "session":session, "itemId":"same-item", "seq":7, "forkEpoch":"generation"
    }),None).await,Err(RuntimeError::AddressDenied)));
    assert!(matches!(
        right_route
            .call("agent_runtime_cancel", json!({"session":session}), None)
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        right_route
            .call(
                "agent_runtime_open_session",
                json!({"projectPath":right_key,
        "sessionId":row["id"], "intent":"read","settings":[]}),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    // Reconnect to the same machine but a different participant must not reuse
    // the previous participant's scoped IDs or stale activity.
    let before = right_route.connect().await.unwrap();
    before.disconnect();
    *right.participant.lock().unwrap() = test_id();
    assert!(right_route.connect().await.is_err());
    right_route.close();
}

#[tokio::test]
async fn storage_and_variables_are_scoped_to_the_selected_machine_and_nested_owner() {
    let dir = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(&dir.path().join("host-one"), "left", "left");
    let right = ServedCopy::new(&dir.path().join("host-two"), "right", "right");
    left.storage_caps.store(true, Ordering::Relaxed);
    right.storage_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let left_key = routes.prepare_copy(left.address.clone(), left.connector());
    let right_key = routes.prepare_copy(right.address.clone(), right.connector());
    let left_route = choose(&routes, &left_key).await;
    let left_child = child_key(&routes, &left_key).await;
    let host = left_route
        .call("get_app_variables", json!({}), None)
        .await
        .unwrap();
    assert_eq!(host["owners"][0]["label"], "left");
    let catalog = project_call(
        &routes,
        "get_app_variables",
        json!({"scope":{"projectPath":left_key,"spaceId":left_child}}),
    )
    .await;
    assert_eq!(catalog["defaultOwner"]["id"], left_child);
    assert_eq!(catalog["entries"][0]["source"]["owner"]["id"], left_child);
    let loaded = project_call(
        &routes,
        "get_assets_config",
        json!({"projectPath":left_key,"spaceId":left_child}),
    )
    .await;
    assert_eq!(loaded["ownerSpaceId"], left_child);
    let bindings = project_call(
        &routes,
        "get_s3_bindings",
        json!({"projectPath":left_key,"spaceId":left_child}),
    )
    .await;
    assert_eq!(bindings["bindings"]["accessKey"]["owner"]["id"], left_child);
    assert_eq!(project_call(&routes, "check_s3_bindings", json!({"projectPath":left_key,"spaceId":left_child,"target":{"endpoint":"http://host","bucket":"bucket","region":"region","prefix":"root"},"bindings":bindings["bindings"]})).await, true);
    let effect = project_call(&routes, "upsert_app_variable", json!({"input":{"scope":{"projectPath":left_key,"spaceId":left_child},"source":catalog["entries"][0]["source"],"kind":"secret","mode":"local","value":"synthetic","operation":"edit","revision":"scope-rev"}})).await;
    assert_eq!(
        effect["effects"][0]["ownerPath"],
        related_key(
            &left.address,
            "variable-owner",
            left.root.join("host-child").to_str().unwrap()
        )
    );
    let client = left_route.connect().await.unwrap();
    let event = left_route.translate(&client, SignalNotification::Changed {
        address: left_route.project_target(), name: "space:lfs_state_changed".into(),
        evidence: json!({"spaceId":"same/child:space","status":{"state":"ready","missing":null,"unsent":null}})
    }).await.unwrap();
    assert_eq!(event["payload"]["projectPath"], left_key);
    assert_eq!(event["payload"]["spaceId"], left_child);
    assert_eq!(event["payload"]["state"], "ready");
    for (relative, expected) in [(".", &left_key), ("host-child", &left_child)] {
        let event = left_route
            .translate(
                &client,
                SignalNotification::Changed {
                    address: left_route.project_target(),
                    name: "space:assets_changed".into(),
                    evidence: json!({"relativePath":relative}),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            event["payload"],
            json!({"projectPath":left_key, "space":expected})
        );
    }
    assert!(
        left_route
            .translate(
                &client,
                SignalNotification::Changed {
                    address: left_route.project_target(),
                    name: "space:assets_changed".into(),
                    evidence: json!({"relativePath":"unregistered"}),
                }
            )
            .await
            .is_none()
    );
    let event = left_route
        .translate(
            &client,
            SignalNotification::Changed {
                address: RequestAddress::Host,
                name: "app-settings:variables-changed".into(),
                evidence: Value::Null,
            },
        )
        .await
        .unwrap();
    assert!(event["payload"].is_null());

    let right_route = choose(&routes, &right_key).await;
    let right_child = child_key(&routes, &right_key).await;
    assert_ne!(left_child, right_child);
    let host = right_route
        .call("get_app_variables", json!({}), None)
        .await
        .unwrap();
    assert_eq!(host["owners"][0]["label"], "right");
    assert!(matches!(
        right_route
            .call(
                "get_app_variables",
                json!({"scope":{"projectPath":right_key,"spaceId":left_child}}),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(right_route.call("get_app_variables",json!({"context":{"projectPath":right_key,"spaceId":right_child,"ownerPath":"."},"scope":{"projectPath":left_key,"spaceId":left_child}}),None).await, Err(RuntimeError::AddressDenied)));
    assert!(
        !left.root.exists() && !right.root.exists(),
        "client disk was never used"
    );
}

#[tokio::test]
async fn prepared_host_variables_require_the_exact_external_copy_session() {
    let fixture = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(&fixture.path().join("host-one"), "left", "left");
    let right = ServedCopy::new(&fixture.path().join("host-two"), "right", "right");
    left.storage_caps.store(true, Ordering::Relaxed);
    right.storage_caps.store(true, Ordering::Relaxed);
    let routes = RemoteRoutes::client_only(fixture.path().join("local-installation"));
    let left_key = routes.prepare_copy(left.address.clone(), left.connector());
    let right_key = routes.prepare_copy(right.address.clone(), right.connector());
    let package = tauri::PackageInfo {
        name: "fixture".into(),
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        authors: "",
        description: "",
        crate_name: "",
    };
    let left_route = choose(&routes, &left_key).await;
    let left_session = left_route.copy_session();
    let host_call = async |session| {
        routes
            .try_host_settings("window", "get_app_variables", &json!({}), session, &package)
            .await
    };
    assert_eq!(
        host_call(left_session).await.unwrap().unwrap()["owners"][0]["label"],
        "left"
    );
    // Retargeting never permits a request captured for the previous host.
    let right_route = choose(&routes, &right_key).await;
    assert!(matches!(
        host_call(left_session).await,
        Err(RuntimeError::RuntimeRestarted)
    ));
    assert_eq!(
        host_call(right_route.copy_session())
            .await
            .unwrap()
            .unwrap()["owners"][0]["label"],
        "right"
    );
}

#[tokio::test]
async fn routine_definitions_resolve_the_issued_root_child_and_collection_owners() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(&fixture.path().join("host-a"), "A", "Body A");
    let b = ServedCopy::new(&fixture.path().join("host-b"), "B", "Body B");
    let routes = test_routes();
    for copy in [&a, &b] {
        copy.routine_caps.store(true, Ordering::Relaxed);
    }
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let child = child_key(&routes, &key_a).await;
    let params = |space: &str, id: &str, collection: bool| {
        json!({
            "spacePath":space, "projectPath":key_a, "spaceId":id,
            "ownerKind":if collection { "collection_directory" } else { "registered_space" },
            "ownerPath":if collection { "Tasks" } else { "." },
        })
    };
    // The project snapshot passes this same opaque key as its SpaceInfo.id and path.
    let listed = route
        .call("routines_list", params(&key_a, &key_a, false), None)
        .await;
    assert!(
        listed.is_ok(),
        "issued root was denied before host read: {listed:?}"
    );
    assert_eq!(listed.unwrap()["owner"]["spaceId"], key_a);
    for (space, collection) in [
        (&key_a, false),
        (&key_a, true),
        (&child, false),
        (&child, true),
    ] {
        let owner = params(space, space, collection);
        for operation in [
            "routines_list",
            "routines_refresh",
            "routines_create",
            "routines_update",
            "routines_delete",
        ] {
            let mut request = owner.clone();
            if matches!(operation, "routines_create" | "routines_update") {
                request["definition"] = json!({
                    "name":"Routine", "trigger":{"type":"manual"},
                    "action":{"type":"run_agent","executor":""}, "body":""
                });
            }
            if matches!(operation, "routines_update" | "routines_delete") {
                request["routineId"] = json!("same-routine");
                request["expectedFingerprint"] = json!("v1");
            }
            if operation == "routines_update" {
                request["materializeFilename"] = json!(false);
            }
            let result = route.call(operation, request, None).await.unwrap();
            let snapshot = if matches!(operation, "routines_list" | "routines_refresh") {
                &result
            } else {
                &result["snapshot"]
            };
            assert_eq!(snapshot["owner"]["spaceId"], *space);
            assert_eq!(snapshot["owner"]["ownerPath"], owner["ownerPath"]);
            assert_eq!(snapshot["catalogFingerprint"], "A");
        }
    }
    let foreign_child = space_key(&b.address, "same/child:space");
    for (space, id) in [
        (&key_a, &key_b),
        (&key_a, &child),
        (&child, &foreign_child),
        (&child, &key_a),
        (&child, &"root".to_owned()),
        (&key_a, &"same/child:space".to_owned()),
    ] {
        assert!(matches!(
            route
                .call("routines_list", params(space, id, false), None)
                .await,
            Err(RuntimeError::AddressDenied)
        ));
    }
    // Reconnect reloads registered Spaces and uses the same issued keys.
    route.connect().await.unwrap().disconnect();
    assert_eq!(
        route
            .call("routines_refresh", params(&key_a, &key_a, false), None)
            .await
            .unwrap()["catalogFingerprint"],
        "A"
    );
    assert_eq!(
        route
            .call("routines_refresh", params(&child, &child, true), None)
            .await
            .unwrap()["catalogFingerprint"],
        "A"
    );
    route.install_spaces(&mut json!([])).unwrap();
    assert!(matches!(
        route
            .call("routines_list", params(&key_a, &child, false), None)
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let other = choose(&routes, &key_b).await;
    let other_root = json!({"projectPath":key_b,"spacePath":key_b,"spaceId":key_b,"ownerPath":".","ownerKind":"registered_space"});
    let other_catalog = call(&other, "routines_list", other_root).await;
    assert_eq!(other_catalog["owner"]["spaceId"], key_b);
    assert_eq!(other_catalog["catalogFingerprint"], "B");
    assert!(!a.root.exists() && !b.root.exists());
}

#[tokio::test]
async fn participant_navigation_and_query_keys_follow_the_issued_copy() {
    let dir = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(&dir.path().join("host-one"), "left", "left");
    let right = ServedCopy::new(&dir.path().join("host-two"), "right", "right");
    for copy in [&left, &right] {
        copy.agent_caps.store(true, Ordering::Relaxed);
        copy.navigation_caps.store(true, Ordering::Relaxed);
    }
    let routes = test_routes();
    let left_key = routes.prepare_copy(left.address.clone(), left.connector());
    let right_key = routes.prepare_copy(right.address.clone(), right.connector());
    let left_route = choose(&routes, &left_key).await;
    let left_child = child_key(&routes, &left_key).await;
    let nav = call(
        &left_route,
        "navigation_read",
        json!({"projectPath":left_key}),
    )
    .await;
    let catalog = call(
        &left_route,
        "agent_sessions_list",
        json!({"projectPath":left_key}),
    )
    .await;
    assert_eq!(nav["pinned"][0]["key"]["spaceId"], left_child);
    assert_eq!(
        nav["pinned"][1]["key"]["sessionId"],
        catalog["sessions"][0]["id"]
    );
    assert_eq!(
        nav["kept"][0]["key"]["launchId"],
        catalog["sessions"][0]["launchId"]
    );
    assert_eq!(nav["kept"][0]["routine"]["spaceId"], left_child);
    for item in nav["pinned"].as_array().unwrap() {
        call(
            &left_route,
            "navigation_pin",
            json!({"projectPath":left_key,"item":{"key":item["key"],"title":item["title"]}}),
        )
        .await;
    }
    call(
        &left_route,
        "navigation_describe",
        json!({"projectPath":left_key,"item":{"key":nav["pinned"][0]["key"],"title":"Plan"}}),
    )
    .await;
    call(&left_route, "navigation_keep",json!({"projectPath":left_key,"item":{"key":nav["pinned"][1]["key"],"title":"Same"},"before":nav["kept"][0]["key"]})).await;
    for operation in ["navigation_unpin", "navigation_unkeep", "navigation_forget"] {
        call(
            &left_route,
            operation,
            json!({"projectPath":left_key,"keys":[nav["kept"][0]["key"]]}),
        )
        .await;
    }
    call(
        &left_route,
        "navigation_retitle",
        json!({"projectPath":left_key,"item":{"key":nav["pinned"][1]["key"],"title":"Different"}}),
    )
    .await;
    let query = call(
        &left_route,
        "personal_view_read",
        json!({"projectPath":left_key,"space":left_child,"collectionPath":"","viewName":"Cards"}),
    )
    .await;
    assert_eq!(query["state"]["sort"][0]["field"], "left");
    let written = call(&left_route,"personal_view_write",json!({"projectPath":left_key,"space":left_child,"collectionPath":"","viewName":"Cards","state":query["state"]})).await;
    assert_eq!(written, query);
    let client = left_route.connect().await.unwrap();
    for name in ["navigation:changed", "personal-view:changed"] {
        let signal = left_route
            .translate(
                &client,
                SignalNotification::Changed {
                    address: left_route.project_target(),
                    name: name.into(),
                    evidence: json!({"projectPath":left.root}),
                },
            )
            .await
            .unwrap();
        assert_eq!(signal["payload"]["projectPath"], left_key);
    }
    let right_route = choose(&routes, &right_key).await;
    let right_child = child_key(&routes, &right_key).await;
    let other = call(
        &right_route,
        "navigation_read",
        json!({"projectPath":right_key}),
    )
    .await;
    assert_ne!(other["pinned"][1]["key"], nav["pinned"][1]["key"]);
    assert_ne!(other["pinned"][0]["key"], nav["pinned"][0]["key"]);
    for item in nav["pinned"].as_array().unwrap() {
        assert!(matches!(right_route.call("navigation_pin",json!({"projectPath":right_key,"item":{"key":item["key"],"title":item["title"]}}),None).await,Err(RuntimeError::AddressDenied)));
    }
    let other_query = call(
        &right_route,
        "personal_view_read",
        json!({"projectPath":right_key,"space":right_child,"collectionPath":"","viewName":"Cards"}),
    )
    .await;
    assert_eq!(other_query["state"]["sort"][0]["field"], "right");
    assert!(right_route.call("personal_view_write",json!({"projectPath":right_key,"space":left_child,"collectionPath":"","viewName":"Cards","state":null}),None).await.is_err());
    right_route.close();
}

#[tokio::test]
async fn linked_navigation_admission_transports_only_the_exact_inert_reference() {
    use crate::runtime::remote::linked_sessions::admit_navigation_fixture;
    use crate::ssh::catalog::{MachineCatalog, copies::SessionSnapshot};
    use svode_core::runtime::identity::MachineIdentity;
    use svode_runtime::agent_sessions::CatalogOwner;
    use svode_runtime::identity::RuntimeHost;

    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(RuntimeHost::open(dir.path()).unwrap());
    let catalog = Arc::new(MachineCatalog::new(dir.path()));
    let left = ServedCopy::new(&dir.path().join("left"), "left", "left");
    let right = ServedCopy::new(&dir.path().join("right"), "right", "right");
    let info = |copy: &ServedCopy| -> SpaceInfo {
        serde_json::from_value(json!({
            "id":copy.address.project_id,"name":copy.tree,"icon":"","description":"",
            "path":copy.root,"hasSpaces":false,"lastOpened":null,"status":"ready"
        }))
        .unwrap()
    };
    for copy in [&left, &right] {
        copy.agent_caps.store(true, Ordering::Relaxed);
        copy.navigation_caps.store(true, Ordering::Relaxed);
        catalog
            .save_machine(
                MachineIdentity {
                    id: copy.address.machine_id,
                    name: copy.tree.into(),
                },
                "fixture".into(),
            )
            .unwrap();
        catalog
            .save_project(copy.address.clone(), info(copy))
            .unwrap();
    }
    let routes = test_routes();
    let left_key = routes.prepare_copy(left.address.clone(), left.connector());
    let right_key = routes.prepare_copy(right.address.clone(), right.connector());
    let left_route = choose(&routes, &left_key).await;
    let list = call(
        &left_route,
        "agent_sessions_list",
        json!({"projectPath":left_key}),
    )
    .await;
    let owner: CatalogOwner = serde_json::from_value(list["owner"].clone()).unwrap();
    let foreign = list["sessions"][0]["id"].as_str().unwrap().to_owned();
    let pin = json!({"projectPath":right_key,"item":{"key":{"kind":"session","sessionId":foreign},"title":"Other machine"}});
    let right_route = choose(&routes, &right_key).await;
    let admit = |operation, request: &Value| {
        admit_navigation_fixture(
            catalog.clone(),
            host.clone(),
            right.address.clone(),
            operation,
            request,
        )
    };
    assert!(admit("navigation_pin", &pin).is_err());
    assert!(matches!(
        right_route.call("navigation_pin", pin.clone(), None).await,
        Err(RuntimeError::AddressDenied)
    ));

    let link = || {
        catalog
            .save_linked_project(
                &host,
                right.address.clone(),
                left.address.clone(),
                info(&left),
                || Ok(()),
            )
            .unwrap()
            .groups
            .remove(0)
    };
    let store = |group: &crate::ssh::catalog::copies::CopyGroupView| {
        catalog
            .save_session_snapshot(
                &host,
                group.id,
                &right.address,
                SessionSnapshot {
                    address: left.address.clone(),
                    owner,
                    result: list.clone(),
                },
                group.admission(&right.address),
                group.admission(&left.address),
            )
            .unwrap();
    };
    let group = link();
    assert!(
        admit("navigation_pin", &pin).is_err(),
        "membership alone does not prove the source owner"
    );
    store(&group);
    let permit = admit("navigation_pin", &pin).unwrap();
    *right.admitted_navigation_fixture.lock().unwrap() = Some(foreign.clone());
    let result = right_route
        .call_navigation("navigation_pin", pin.clone(), &permit)
        .await
        .unwrap();
    assert!(
        result["pinned"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["key"]["sessionId"] == foreign)
    );
    assert!(matches!(
        right_route
            .call_navigation("navigation_keep", pin.clone(), &permit)
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        left_route
            .call_navigation("navigation_pin", pin.clone(), &permit)
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let mut changed = pin.clone();
    changed["item"]["key"]["sessionId"] = json!(related_key(
        &left.address,
        &format!("catalog-session:{}", uuid::Uuid::new_v4()),
        "fixture:acp:same"
    ));
    assert!(admit("navigation_pin", &changed).is_err());
    assert!(matches!(
        right_route
            .call_navigation("navigation_pin", changed, &permit)
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let mut different_id = pin.clone();
    different_id["item"]["key"]["sessionId"] = json!(related_key(
        &left.address,
        &format!("catalog-session:{}", owner.participant_id),
        "different"
    ));
    assert!(matches!(
        right_route
            .call_navigation("navigation_pin", different_id, &permit)
            .await,
        Err(RuntimeError::AddressDenied)
    ));

    catalog.remove_project(&left.address).unwrap();
    assert!(matches!(
        right_route
            .call_navigation("navigation_pin", pin.clone(), &permit)
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(admit("navigation_pin", &pin).is_err());
    let remove = json!({"projectPath":right_key,"keys":[pin["item"]["key"]]});
    let removal = admit("navigation_unpin", &remove).unwrap();
    right_route
        .call_navigation("navigation_unpin", remove, &removal)
        .await
        .unwrap();
    let relinked = link();
    store(&relinked);
    assert_ne!(
        group.admission(&left.address),
        relinked.admission(&left.address)
    );
    assert!(matches!(
        right_route
            .call_navigation("navigation_pin", pin.clone(), &permit)
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    let admitted = admit("navigation_pin", &pin).unwrap();
    right_route
        .call_navigation("navigation_pin", pin, &admitted)
        .await
        .unwrap();
    right_route.close();
}

#[tokio::test]
async fn git_evidence_binds_exact_registered_repository_to_current_copy() {
    let local = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(local.path(), "A", "Source A");
    let b = ServedCopy::new(local.path(), "B", "Source B");
    let routes = test_routes();
    let first = routes
        .project_copy(&routes.prepare_copy(a.address.clone(), a.connector()))
        .unwrap();
    let second = routes
        .project_copy(&routes.prepare_copy(b.address.clone(), b.connector()))
        .unwrap();
    for route in [&first, &second] {
        route.space_folders.lock().unwrap().extend([
            ("child-id".into(), "nested/child".into()),
            ("parent-id".into(), "nested".into()),
        ]);
        let mut value = json!({
            "repository": "./",
            "parent": {"repository": "./nested/child"},
            "files": [{"path":"Page.md"}],
            "repositoryId": "host-repo-id"
        });
        svode_client::project::Project(route.as_ref())
            .git_result(svode_protocol::Capability::Git, &mut value)
            .unwrap();
        let error = svode_client::project::Project(route.as_ref()).git_error(
            svode_protocol::Capability::Pages,
            RuntimeError::Operation {
                code: "repository_access_denied".into(),
                evidence: json!({"repositoryId":"host-repo-id","blockers":[{"repositoryId":"child-repo-id"}]}),
            },
        );
        let RuntimeError::Operation { evidence, .. } = error else {
            panic!("expected recorded refusal")
        };
        assert_eq!(evidence["repositoryId"], value["repositoryId"]);
        assert_eq!(
            evidence["blockers"][0]["repositoryId"],
            related_key(&route.address, "repository", "child-repo-id")
        );
        assert_eq!(value["repository"], route.root_key());
        assert_eq!(
            value["parent"]["repository"],
            space_key(&route.address, "child-id")
        );
        assert_eq!(value["files"][0]["path"], "Page.md");
        assert_eq!(
            value["repositoryId"],
            related_key(&route.address, "repository", "host-repo-id")
        );
        assert!(matches!(
            svode_client::project::Project(route.as_ref()).git_result(
                svode_protocol::Capability::Git,
                &mut json!({"repository":"/physical/host"})
            ),
            Err(RuntimeError::AddressDenied)
        ));
    }
    assert_ne!(
        space_key(&first.address, "child-id"),
        space_key(&second.address, "child-id")
    );
}

#[tokio::test]
async fn managed_import_uses_native_bytes_exact_copy_and_recovers_only_key() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(fixture.path(), "A", "A");
    let b = ServedCopy::new(fixture.path(), "B", "B");
    a.import_caps.store(true, Ordering::Relaxed);
    a.collection_caps.store(true, Ordering::Relaxed);
    b.collection_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key_a = routes.prepare_copy(a.address.clone(), a.connector());
    let key_b = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key_a).await;
    let space = child_key(&routes, &key_a).await;
    let file = fixture.path().join("guide.pdf");
    let payload = b"%PDF client data";
    assert_eq!(payload.len(), 16);
    std::fs::write(&file, payload).unwrap();
    let source = || {
        svode_runtime::attachment_import::DeviceImportSource::open(file.to_str().unwrap()).unwrap()
    };
    let foreign = space_key(&b.address, "same/child:space");
    assert!(
        route
            .import_attachment(
                Some(foreign),
                "Plan.md".into(),
                None,
                source(),
                uuid::Uuid::new_v4(),
                &|| false
            )
            .await
            .is_err()
    );
    let other = routes.project_copy(&key_b).unwrap();
    other.config().await.unwrap();
    routes.bind("other-window", other.clone());
    assert!(matches!(
        other
            .import_attachment(
                None,
                "Plan.md".into(),
                None,
                source(),
                uuid::Uuid::new_v4(),
                &|| false
            )
            .await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        route.import_attachment(
            Some(space),
            "Plan.md".into(),
            None,
            source(),
            uuid::Uuid::new_v4(),
            &|| false,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["contentPath"], "Plan/README.md");
    // A native picker may finish after A -> B -> A. Neither the replacement
    // window nor the reopened original may receive that old source.
    let captured = route.copy_session();
    let _ = choose(&routes, &key_b).await;
    let admit = || {
        crate::attachments::managed_import::admit_import_route(&routes, "window", &key_a, captured)
    };
    assert!(matches!(admit(), Err(RuntimeError::AddressDenied)));
    let reopened = choose(&routes, &key_a).await;
    assert_ne!(reopened.copy_session(), captured);
    assert!(matches!(admit(), Err(RuntimeError::AddressDenied)));
    assert_eq!(&*a.uploaded.lock().unwrap(), payload);
    assert!(b.uploaded.lock().unwrap().is_empty());
    assert!(a.created.lock().unwrap().is_some());
    assert!(b.created.lock().unwrap().is_none());
}

#[tokio::test]
async fn managed_terminal_copy_projection_and_lost_resume_outcome_are_exact() {
    let dir = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(&dir.path().join("host-one"), "left", "left");
    let right = ServedCopy::new(&dir.path().join("host-two"), "right", "right");
    for copy in [&left, &right] {
        copy.agent_caps.store(true, Ordering::Relaxed);
        copy.terminal_caps.store(true, Ordering::Relaxed);
    }
    let routes = test_routes();
    let left_key = routes.prepare_copy(left.address.clone(), left.connector());
    let right_key = routes.prepare_copy(right.address.clone(), right.connector());
    let left_route = choose(&routes, &left_key).await;
    let left_child = child_key(&routes, &left_key).await;
    let right_route = routes.project_copy(&right_key).unwrap();
    right_route.config().await.unwrap();
    routes.bind("other-window", right_route.clone());
    let l = call(
        &left_route,
        "agent_sessions_list",
        json!({"projectPath":left_key}),
    )
    .await;
    let r = call(
        &right_route,
        "agent_sessions_list",
        json!({"projectPath":right_key}),
    )
    .await;
    let l_session = &l["sessions"][0];
    let r_session = &r["sessions"][0];
    let l_pty = &l_session["runtime"]["ptyId"];
    let r_pty = &r_session["runtime"]["ptyId"];
    assert_ne!(l_pty, r_pty);
    assert_eq!(l_session["capabilities"]["canResume"], true);
    assert_eq!(l["pendingTerminals"][0]["spaceId"], left_child);
    let resume = call(
        &left_route,
        "agent_sessions_reenter",
        json!({"projectPath":left_key,"sessionId":l_session["id"]}),
    )
    .await;
    assert_eq!(resume["ptyId"], *l_pty);
    assert_eq!(resume["sessionId"], l_session["id"]);
    let attempt_id = uuid::Uuid::new_v4();
    let spawned=call(&left_route,"terminal_spawn_session",json!({"projectPath":left_key,"spacePath":left_child,"title":"Pending","attemptId":attempt_id,"cols":80,"rows":24})).await;
    assert_eq!(spawned["attemptId"], json!(attempt_id));
    assert!(right.pending_terminal_created.lock().unwrap().is_none());
    assert_eq!(spawned["ptyId"], l["pendingTerminals"][0]["ptyId"]);
    assert_eq!(spawned["cwd"], left_child);
    call(
        &left_route,
        "terminal_register_agent_session",
        json!({"projectPath":left_key,"ptyId":spawned["ptyId"],"agentSessionId":l_session["id"]}),
    )
    .await;
    assert!(matches!(
        right_route
            .call(
                "terminal_kill",
                json!({"projectPath":right_key,"ptyId":l_pty}),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        right_route
            .call(
                "agent_sessions_reenter",
                json!({"projectPath":right_key,"sessionId":l_session["id"]}),
                None
            )
            .await,
        Err(RuntimeError::AddressDenied)
    ));
    assert!(matches!(
        left_route.call(
            "terminal_write",
            json!({"projectPath":left_key,"ptyId":l_pty,"grant":uuid::Uuid::new_v4(),"data":"once"}),
            None,
        ).await,
        Err(RuntimeError::OperationOutcomeUnknown)
    ));
    call(
        &left_route,
        "terminal_kill",
        json!({"projectPath":left_key,"ptyId":l_pty}),
    )
    .await;
    assert_eq!(left.terminal_writes.load(Ordering::SeqCst), 1);
    assert_eq!(right.terminal_writes.load(Ordering::SeqCst), 0);
    left_route.close();
    right_route.close();
}

#[tokio::test]
async fn playback_bridge_seeks_on_real_channel_and_retires_stalled_copy() {
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(&fixture.path().join("host-a"), "a", "a");
    let b = ServedCopy::new(&fixture.path().join("host-b"), "b", "b");
    for copy in [&a, &b] {
        copy.collection_caps.store(true, Ordering::Relaxed);
    }
    a.playback_supported.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key = routes.prepare_copy(a.address.clone(), a.connector());
    let other_key = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key).await;
    let space = child_key(&routes, &key).await;
    let other = routes.project_copy(&other_key).unwrap();
    other.config().await.unwrap();
    routes.bind("other-window", other.clone());
    let issue =
        json!({"projectPath":key,"spaceId":space,"kind":"playback","targetPath":"track.wav"});
    route
        .call("content_source_issue", issue.clone(), None)
        .await
        .unwrap();
    let head = route
        .read_content("playback-token", true, None)
        .await
        .unwrap();
    assert_eq!(head.0, "audio/wav");
    assert_eq!(head.1.length, 67_112_960);
    assert!(head.2.is_empty());
    assert_eq!(a.playback_ranges.load(Ordering::Relaxed), 0);
    assert!(
        route
            .read_content("playback-token", false, None)
            .await
            .is_err()
    );
    assert!(
        route
            .read_content("playback-token", false, Some("bytes=90000000-"))
            .await
            .is_err()
    );
    assert!(
        other
            .read_content("playback-token", false, Some("bytes=67108870-67108873"))
            .await
            .is_err()
    );
    let reply = route
        .read_content("playback-token", false, Some("bytes=67108870-67108873"))
        .await
        .unwrap();
    assert_eq!(reply.1.offset, 67_108_870);
    assert_eq!(reply.1.length, 4);
    assert_eq!(reply.2, b"tail");
    a.gate_playback_range.store(true, Ordering::Relaxed);
    let reading = tokio::spawn({
        let route = route.clone();
        async move {
            route
                .read_content("playback-token", false, Some("bytes=67108870-67108873"))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), a.reading.notified())
        .await
        .unwrap();
    route.release_content();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), reading)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while !a.playback_stopped.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("local retirement stops byte stream, not only delayed revoke");
    // A size-bearing error is a source response too: retiring its binding
    // during remote validation must suppress the stale 416 metadata.
    route
        .call("content_source_issue", issue.clone(), None)
        .await
        .unwrap();
    a.gate_content_validate.store(true, Ordering::Relaxed);
    let refused = tokio::spawn({
        let route = route.clone();
        async move {
            route
                .read_content("playback-token", false, Some("bytes=90000000-"))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), a.reading.notified())
        .await
        .unwrap();
    route.release_content();
    a.respond.notify_one();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(3), refused)
            .await
            .unwrap()
            .unwrap(),
        Err(RuntimeError::AddressDenied | RuntimeError::RuntimeRestarted),
    ));
    a.gate_content_validate.store(false, Ordering::Relaxed);
    a.playback_supported.store(false, Ordering::Relaxed);
    assert!(matches!(
        route.call("content_source_issue", issue, None).await,
        Err(RuntimeError::InvalidParameters { .. })
    ));
    assert_eq!(a.playback_ranges.load(Ordering::Relaxed), 2);
    assert_eq!(b.playback_ranges.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn chat_send_reads_only_device_bytes_and_checks_the_original_copy() {
    use crate::runtime::remote::session_attachments::DeviceIntent;
    let fixture = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(fixture.path(), "Left", "left");
    let right = ServedCopy::new(fixture.path(), "Right", "right");
    left.chat_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key_left = routes.prepare_copy(left.address.clone(), left.connector());
    let key_right = routes.prepare_copy(right.address.clone(), right.connector());
    let route = choose(&routes, &key_left).await;
    let child = child_key(&routes, &key_left).await;
    let file = fixture.path().join("device-source.txt");
    std::fs::write(&file, b"device bytes").unwrap();
    let intent = || {
        serde_json::from_value::<DeviceIntent>(json!({
        "target":{"kind":"new","agent":"fixture","cwd":child},
        "parts":[{"type":"text","text":"Read "},{"type":"device","path":file,"name":"Device.txt"},{"type":"host","path":format!("{child}/folder/"),"name":"Folder"}],
        "settings":[],"hold":null,"mark":null,
    })).unwrap()
    };
    let other = routes.project_copy(&key_right).unwrap();
    other.config().await.unwrap();
    routes.bind("other-window", other.clone());
    assert!(matches!(
        other
            .send_chat_attachments(uuid::Uuid::new_v4(), intent(), None, &|| false)
            .await,
        Err(RuntimeError::RemoteCapabilityUnavailable { .. })
    ));
    left.gate_chat_prepare.store(true, Ordering::Relaxed);
    let changed = tokio::spawn({
        let route = route.clone();
        let intent = intent();
        async move {
            route
                .send_chat_attachments(uuid::Uuid::new_v4(), intent, None, &|| false)
                .await
        }
    });
    left.reading.notified().await;
    std::fs::write(&file, b"device bytes changed").unwrap();
    left.respond.notify_one();
    assert_eq!(changed.await.unwrap().unwrap()["status"], "not_sent");
    assert!(left.chat_accepted.lock().unwrap().is_none());
    assert!(left.uploaded.lock().unwrap().is_empty());
    left.gate_chat_prepare.store(false, Ordering::Relaxed);
    std::fs::write(&file, b"device bytes").unwrap();
    let attempt = uuid::Uuid::new_v4();
    let outcome = route
        .send_chat_attachments(attempt, intent(), None, &|| false)
        .await
        .unwrap();
    assert_eq!(outcome["status"], "unknown");
    let prepared = left.chat_prepared.lock().unwrap().clone().unwrap();
    assert_eq!(prepared["attempt"], json!(attempt));
    assert_eq!(prepared["intent"]["target"]["spaceId"], "same/child:space");
    assert_eq!(
        prepared["intent"]["parts"][1],
        json!({"type":"device","slot":0,"name":"Device.txt"})
    );
    assert_eq!(
        prepared["intent"]["files"][0],
        json!({"name":"device-source.txt","sizeBytes":12})
    );
    assert!(
        !prepared
            .to_string()
            .contains(&file.to_string_lossy().to_string())
    );
    assert_eq!(&*left.uploaded.lock().unwrap(), b"device bytes");
    assert!(right.uploaded.lock().unwrap().is_empty());
    let checked = tokio::time::timeout(Duration::from_secs(6), route.check_chat_send(attempt))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(checked["status"], "accepted");
    assert!(
        checked["sessionId"]
            .as_str()
            .unwrap()
            .starts_with("svode-remote:")
    );
    assert!(right.chat_prepared.lock().unwrap().is_none());
}

#[tokio::test]
async fn web_resource_bridge_uses_exact_route_and_stalled_terminal_failure() {
    use svode_runtime::content_source::web::Theme;
    let fixture = tempfile::tempdir().unwrap();
    let host = ServedCopy::new(&fixture.path().join("host"), "host", "host");
    let other = ServedCopy::new(&fixture.path().join("other"), "other", "other");
    host.collection_caps.store(true, Ordering::Relaxed);
    other.collection_caps.store(true, Ordering::Relaxed);
    host.web_supported.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let key = routes.prepare_copy(host.address.clone(), host.connector());
    let other_key = routes.prepare_copy(other.address.clone(), other.connector());
    let route = choose(&routes, &key).await;
    let space = child_key(&routes, &key).await;
    let foreign = routes.project_copy(&other_key).unwrap();
    foreign.config().await.unwrap();
    routes.bind("other-window", foreign.clone());
    let request = json!({"projectPath":key,"spaceId":space,"kind":"static_app","targetPath":"dash","itemId":null});
    let issued = route
        .call("content_source_web_issue", request.clone(), None)
        .await
        .unwrap();
    assert_eq!(issued["entry"], "nested/index.html");
    assert!(
        !issued
            .to_string()
            .contains(fixture.path().to_str().unwrap())
    );
    let head = route
        .web_resource("web-token", "styles/main.css", Theme::Light, true)
        .await
        .unwrap();
    assert_eq!(head.0.mime, "text/css; charset=utf-8");
    assert_eq!(head.0.length, 6);
    assert!(head.1.is_none());
    assert_eq!(host.web_streams.load(Ordering::Relaxed), 0);
    assert!(
        foreign
            .web_resource("web-token", "", Theme::Light, false)
            .await
            .is_err()
    );
    assert!(route.read_content("web-token", false, None).await.is_err());
    assert!(
        route
            .web_resource("web-token", "badmime", Theme::Light, false)
            .await
            .is_err()
    );
    let (_, body) = route
        .web_resource("web-token", "styles/main.css", Theme::Dark, false)
        .await
        .unwrap();
    let (mut reader, permit, _cancel) = body.unwrap();
    assert_eq!(reader.read().await.unwrap().unwrap(), b"body{}");
    assert!(reader.read().await.unwrap().is_none());
    drop(reader);
    drop(permit);
    let (_, body) = route
        .web_resource("web-token", "stalled", Theme::Light, false)
        .await
        .unwrap();
    let (mut reader, permit, cancelled) = body.unwrap();
    let (bytes, confirmation) = reader.read_unconfirmed().await.unwrap().unwrap();
    assert_eq!(bytes, b"partial");
    tokio::time::timeout(Duration::from_secs(2), host.reading.notified())
        .await
        .unwrap();
    // No confirmation: the output socket has not accepted its block.
    host.respond.notify_one();
    tokio::time::timeout(Duration::from_secs(2), cancelled)
        .await
        .expect("terminal failure interrupts processing an already delivered block");
    drop(confirmation);
    drop(reader);
    drop(permit);
    let stopped = route.web_lifetime("web-token").unwrap();
    route.release_content_token("web-token");
    tokio::time::timeout(Duration::from_secs(2), stopped)
        .await
        .unwrap();
    assert!(
        route
            .web_resource("web-token", "", Theme::Light, true)
            .await
            .is_err()
    );
    // An invalidation preceding the response cannot leave a listener
    // installed for an already retired host root, even without the signal.
    host.web_invalidated_at_issue.store(true, Ordering::Relaxed);
    assert!(
        route
            .call("content_source_web_issue", request.clone(), None)
            .await
            .is_err()
    );
    assert!(route.web_lifetime("web-token").is_err());
    host.web_invalidated_at_issue
        .store(false, Ordering::Relaxed);
    host.web_supported.store(false, Ordering::Relaxed);
    assert!(matches!(
        route.call("content_source_web_issue", request, None).await,
        Err(RuntimeError::CapabilityUnavailable)
    ));
    assert_eq!(host.web_streams.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn file_export_streams_whole_original_and_retires_while_waiting() {
    use svode_protocol::range::RANGE_RESPONSE_LIMIT;
    use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
    let fixture = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(&fixture.path().join("host-a"), "a", "a");
    let b = ServedCopy::new(&fixture.path().join("host-b"), "b", "b");
    for copy in [&a, &b] {
        copy.collection_caps.store(true, Ordering::Relaxed);
        copy.playback_supported.store(true, Ordering::Relaxed);
        copy.export_playback.store(true, Ordering::Relaxed);
    }
    let routes = test_routes();
    let key = routes.prepare_copy(a.address.clone(), a.connector());
    let other_key = routes.prepare_copy(b.address.clone(), b.connector());
    let route = choose(&routes, &key).await;
    let space = child_key(&routes, &key).await;
    let other = routes.project_copy(&other_key).unwrap();
    other.config().await.unwrap();
    routes.bind("other-window", other.clone());
    let issue =
        json!({"projectPath":key,"spaceId":space,"kind":"playback","targetPath":"track.wav"});
    route
        .call("content_source_issue", issue.clone(), None)
        .await
        .unwrap();
    let extent = route.export_extent("playback-token").await.unwrap();
    assert_eq!(extent.length, 67_112_960);
    assert!(other.export_extent("playback-token").await.is_err());
    assert!(
        routes
            .publish_content_export::<()>("other-window", Some(&route), || panic!(
                "foreign window publication"
            ))
            .is_err()
    );

    let path = fixture.path().join("original.wav");
    let mut output = tokio::fs::File::create(&path).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(30),
        route.write_export("playback-token", extent, &mut output),
    )
    .await
    .unwrap()
    .unwrap();
    output.flush().await.unwrap();
    drop(output);
    let mut output = tokio::fs::File::open(&path).await.unwrap();
    assert_eq!(output.metadata().await.unwrap().len(), extent.length);
    for (index, offset) in (0..extent.length)
        .step_by(RANGE_RESPONSE_LIMIT as usize)
        .enumerate()
    {
        output.seek(std::io::SeekFrom::Start(offset)).await.unwrap();
        assert_eq!(output.read_u8().await.unwrap(), index as u8);
        output
            .seek(std::io::SeekFrom::Start(
                (offset + RANGE_RESPONSE_LIMIT).min(extent.length) - 1,
            ))
            .await
            .unwrap();
        assert_eq!(output.read_u8().await.unwrap(), index as u8);
    }
    assert_eq!(a.playback_ranges.load(Ordering::Relaxed), 9);
    assert_eq!(b.playback_ranges.load(Ordering::Relaxed), 0);
    a.gate_playback_range.store(true, Ordering::Relaxed);
    let pending = tokio::spawn({
        let route = route.clone();
        async move {
            let mut discard = tokio::io::sink();
            route
                .write_export("playback-token", extent, &mut discard)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), a.reading.notified())
        .await
        .unwrap();
    route.release_content();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), pending)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while !a.playback_stopped.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        route
            .publish_export::<()>("playback-token", || panic!("retired export cannot publish"))
            .is_err()
    );
}

#[tokio::test]
async fn linked_session_join_with_empty_artifact_map_keeps_exact_copy_and_owner() {
    let temp = tempfile::tempdir().unwrap();
    let a = ServedCopy::new(&temp.path().join("a"), "a", "A body");
    let b = ServedCopy::new(&temp.path().join("b"), "b", "B body");
    a.agent_caps.store(true, Ordering::Relaxed);
    b.agent_caps.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let a_key = routes.prepare_copy(a.address.clone(), a.connector());
    let a_route = choose(&routes, &a_key).await;
    let b_key = crate::runtime::copy_address::project_key(&b.address);
    assert!(routes.passive_project_copy(&b_key).is_err());
    let b_route = routes
        .joined_session_copy(b.address.clone(), b.connector())
        .unwrap();
    let left = call(
        &a_route,
        "agent_sessions_list",
        json!({"projectPath":a_key}),
    )
    .await;
    let right = call(
        &b_route,
        "agent_sessions_list",
        json!({"projectPath":b_key}),
    )
    .await;
    assert_ne!(left["sessions"][0]["id"], right["sessions"][0]["id"]);
    assert_ne!(left["owner"], right["owner"]);
    assert!(
        routes.passive_project_copy(&b_key).is_err(),
        "session join does not register artifact route"
    );
    assert!(b_route.call("agent_runtime_answer",json!({"session":left["sessions"][0]["runtime"]["acpSession"],"interaction":"ask","answer":{"type":"option","optionId":"allow"}}),None).await.is_err());
    b_route.close();
    assert!(
        a_route
            .call("agent_sessions_list", json!({"projectPath":a_key}), None)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn session_file_binding_never_downgrades_to_active_artifact_or_another_copy() {
    let fixture = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(&fixture.path().join("left"), "left", "left");
    let right = ServedCopy::new(&fixture.path().join("right"), "right", "right");
    left.agent_caps.store(true, Ordering::Relaxed);
    right.agent_caps.store(true, Ordering::Relaxed);
    left.collection_caps.store(true, Ordering::Relaxed);
    right.collection_caps.store(true, Ordering::Relaxed);
    left.playback_supported.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let left_key = routes.prepare_copy(left.address.clone(), left.connector());
    let right_key = routes.prepare_copy(right.address.clone(), right.connector());
    let left_route = routes.project_copy(&left_key).unwrap();
    let right_route = routes.project_copy(&right_key).unwrap();
    left_route.config().await.unwrap();
    right_route.config().await.unwrap();
    routes.bind("left-window", left_route.clone());
    routes.bind("right-window", right_route.clone());
    let issue = |copy: &ServedCopy, project: &str| {
        let participant = copy.participant.lock().unwrap().clone();
        json!({"projectPath":project,"expectedParticipant":participant,
            "session":{"agent":"fixture","namespace":"acp","sessionId":related_key(&copy.address,&format!("runtime-session:{participant}"),"same")},
            "reference":{"kind":"activity","item":{"itemId":"item","selector":{"kind":"media","segmentId":"track","path":related_key(&copy.address,"session-file","/outside/host.wav")}}}})
    };
    let left_issue = issue(&left, &left_key);
    assert!(
        right_route
            .call(
                "content_source_session_issue",
                issue(&right, &right_key),
                None
            )
            .await
            .is_err(),
        "old peer refuses the new intent"
    );
    assert!(
        right_route
            .call("content_source_session_issue", left_issue.clone(), None)
            .await
            .is_err()
    );
    let facts = left_route
        .call("content_source_session_issue", left_issue.clone(), None)
        .await
        .unwrap();
    assert_eq!(facts["displayName"], "host.wav");
    assert!(facts.get("sourceSpacePath").is_none());
    let token = facts["capabilityToken"].as_str().unwrap();
    assert!(left_route.read_content(token, true, None).await.is_err());
    assert!(
        right_route
            .read_session_content(token, true, None)
            .await
            .is_err()
    );
    assert!(
        left_route
            .call(
                "content_source_validate",
                json!({"projectPath":left_key,"capabilityToken":token}),
                None
            )
            .await
            .is_err()
    );
    left_route.validate_session_content(token).await.unwrap();
    let (mime, _, bytes) = left_route
        .read_session_content(token, false, Some("bytes=67108870-67108873"))
        .await
        .unwrap();
    assert_eq!(mime, "audio/wav");
    assert_eq!(bytes, b"tail");
    assert!(left_route.export_extent(token).await.is_err());
    assert!(right_route.session_export_extent(token).await.is_err());
    left.export_playback.store(true, Ordering::Relaxed);
    let extent = left_route.session_export_extent(token).await.unwrap();
    assert_eq!(extent.length, 67_112_960);
    left_route
        .write_session_export(token, extent, &mut tokio::io::sink())
        .await
        .unwrap();
    left_route.publish_session_export(token, || Ok(())).unwrap();
    left_route.release_content_token(token);
    assert!(
        left_route
            .read_session_content(token, true, None)
            .await
            .is_err()
    );
    assert!(left_route.validate_session_content(token).await.is_err());
}

#[tokio::test]
async fn session_html_raw_export_is_bound_to_exact_web_revision_and_copy() {
    let fixture = tempfile::tempdir().unwrap();
    let left = ServedCopy::new(&fixture.path().join("left"), "left", "left");
    let right = ServedCopy::new(&fixture.path().join("right"), "right", "right");
    for copy in [&left, &right] {
        copy.agent_caps.store(true, Ordering::Relaxed);
        copy.collection_caps.store(true, Ordering::Relaxed);
    }
    left.web_supported.store(true, Ordering::Relaxed);
    let routes = test_routes();
    let a = routes.prepare_copy(left.address.clone(), left.connector());
    let b = routes.prepare_copy(right.address.clone(), right.connector());
    let ar = routes.project_copy(&a).unwrap();
    let br = routes.project_copy(&b).unwrap();
    ar.config().await.unwrap();
    br.config().await.unwrap();
    let issue = |copy: &ServedCopy, project: &str| {
        let participant = copy.participant.lock().unwrap().clone();
        json!({"projectPath":project,"expectedParticipant":participant,"session":{"agent":"fixture","namespace":"acp","sessionId":related_key(&copy.address,&format!("runtime-session:{participant}"),"same")},
             "reference":{"kind":"activity","item":{"itemId":"item","selector":{"kind":"tool_location","path":related_key(&copy.address,"session-file","/outside/report.html")}}}})
    };
    assert!(
        br.call("content_source_session_web_issue", issue(&right, &b), None)
            .await
            .is_err()
    );
    let web = ar
        .call("content_source_session_web_issue", issue(&left, &a), None)
        .await
        .unwrap();
    let parent = web["capabilityToken"].as_str().unwrap();
    assert!(br.session_web_raw(parent).await.is_err());
    let raw = ar.session_web_raw(parent).await.unwrap();
    let token = raw["capabilityToken"].as_str().unwrap();
    assert!(ar.read_content(token, true, None).await.is_err());
    assert!(br.read_session_content(token, true, None).await.is_err());
    let (_, _, bytes) = ar.read_session_content(token, false, None).await.unwrap();
    assert_eq!(bytes, b"<p>Original HTML</p>");
    let extent = ar.session_export_extent(token).await.unwrap();
    let mut output = Vec::new();
    ar.write_session_export(token, extent, &mut output)
        .await
        .unwrap();
    assert_eq!(output, bytes);
    ar.publish_session_export(token, || Ok(())).unwrap();
    let client = ar.session_web_client(parent).unwrap();
    assert!(ar.receive_web_signal(parent, &client, false));
    assert!(ar.session_export_extent(token).await.is_err());
    assert!(
        ar.publish_session_export::<()>(token, || panic!("stale revision cannot publish"))
            .is_err()
    );
    let raw2 = ar.session_web_raw(parent).await.unwrap();
    let token2 = raw2["capabilityToken"].as_str().unwrap();
    assert_ne!(token, token2);
    ar.release_content_token(parent);
    assert!(ar.session_export_extent(token2).await.is_err());
    assert!(ar.session_web_raw(parent).await.is_err());
}

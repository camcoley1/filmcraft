use super::*;

#[test]
fn render_scale_zero_means_no_limit() {
    assert_eq!(render_scale(0, 1920, 1080), 1.0);
    assert_eq!(render_scale(960, 1920, 1080), 0.5);
    assert_eq!(render_scale(960, 640, 360), 1.0);
    assert_eq!(render_scale(960, 0, 0), 1.0);
}

#[tokio::test]
async fn headless_commands_and_render() {
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    let m = FilmcraftMcp::headless(s);
    let v = m.run("sequence.addEditAllTracks", json!({"seconds": 2.0})).await.unwrap();
    assert!(v["cuts"].as_u64().unwrap() >= 2);
    let r = m.render_frame(Parameters(RenderParams { seconds: Some(1.0), max_side: Some(320) })).await.unwrap();
    assert_ne!(r.is_error, Some(true));
}

/// `render_frame` / `render_preview` are annotated read-only (#114): rendering at `seconds`
/// leaves the playhead, and the selection that follows it, where they were, and still renders
/// the frame at `seconds`.
#[tokio::test]
async fn rendering_at_a_time_does_not_move_the_playhead() {
    let m = FilmcraftMcp::headless(demo());
    m.run("sequence.selectionFollowsPlayhead", json!({"on": true})).await.unwrap();
    m.run("playhead.set", json!({"seconds": 1.0})).await.unwrap();
    let before = m.run("sequence.inspect", json!({})).await.unwrap();
    let png = |r: CallToolResult| serde_json::to_string(&r.content).unwrap();
    let at_playhead = png(m.render_frame(Parameters(RenderParams { seconds: None, max_side: Some(64) })).await.unwrap());
    for seconds in [5.0, 8.0] {
        let r = m.render_frame(Parameters(RenderParams { seconds: Some(seconds), max_side: Some(64) })).await.unwrap();
        assert_ne!(png(r), at_playhead, "renders the frame at {seconds} s");
        m.render_preview(Parameters(RenderParams { seconds: Some(seconds), max_side: Some(64) })).await.unwrap();
    }
    let after = m.run("sequence.inspect", json!({})).await.unwrap();
    assert_eq!(after["playhead"], before["playhead"]);
    assert_eq!(after["selection"], before["selection"]);
}

/// One request/response exchange over `serve_io`, as an MCP client sees it.
struct Client {
    tx: tokio::io::DuplexStream,
    rx: tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>,
}

impl Client {
    fn start(s: Session) -> Self {
        use tokio::io::AsyncBufReadExt;
        let (tx, server_in) = tokio::io::duplex(1 << 22);
        let (server_out, rx) = tokio::io::duplex(1 << 22);
        tokio::spawn(FilmcraftMcp::headless(s).serve_io(server_in, server_out));
        Self { tx, rx: tokio::io::BufReader::new(rx).lines() }
    }
    async fn send(&mut self, line: &str) {
        use tokio::io::AsyncWriteExt;
        self.tx.write_all(format!("{line}\n").as_bytes()).await.unwrap();
    }
    async fn next(&mut self) -> Value {
        serde_json::from_str(&self.rx.next_line().await.unwrap().unwrap()).unwrap()
    }
    async fn ask(&mut self, msg: Value) -> Value {
        self.send(&msg.to_string()).await;
        self.next().await
    }
    async fn init(&mut self) -> Value {
        let r = self.ask(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})).await;
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string()).await;
        r
    }
    async fn call(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.ask(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})).await
    }
}

/// #499: `media_import` takes `paths` (a required array), and forwards `bin` / `image_sequence` to `file.import`.
#[test]
fn media_import_schema_and_params() {
    let m = FilmcraftMcp::headless(Session::default());
    let def = m.tool_router.get("media_import").unwrap();
    let schema = Value::Object((*def.input_schema).clone());
    assert_eq!(schema["properties"]["paths"]["type"], "array", "{schema}");
    assert!(schema["required"].as_array().unwrap().iter().any(|r| r == "paths"), "{schema}");
    let p: MediaImportParams = serde_json::from_value(json!({"paths": ["/a.png"], "bin": 7, "image_sequence": true})).unwrap();
    assert_eq!(media_import_params(p), json!({"paths": ["/a.png"], "bin": 7, "imageSequence": true}));
    let p: MediaImportParams = serde_json::from_value(json!({"paths": ["/a.wav"]})).unwrap();
    assert_eq!(media_import_params(p), json!({"paths": ["/a.wav"]}));
    assert!(serde_json::from_value::<MediaImportParams>(json!({"text": "/a.wav"})).is_err());
}

fn demo() -> Session {
    let mut s = Session::default();
    s.execute("file.openDemoProject", json!({})).unwrap();
    s
}

/// Every listed tool has a title and the four hints, and the core tools are listed.
#[tokio::test(flavor = "multi_thread")]
async fn tools_are_titled_and_annotated() {
    let mut c = Client::start(demo());
    let init = c.init().await;
    assert_eq!(init["result"]["serverInfo"]["name"], "filmcraft");
    let tools = c.ask(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await["result"]["tools"].as_array().cloned().unwrap();
    for t in &tools {
        assert!(t["title"].is_string(), "{} has no title", t["name"]);
        for h in ["readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"] {
            assert!(t["annotations"][h].is_boolean(), "{} lacks {h}", t["name"]);
        }
    }
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for want in ["command_list", "command_run", "command_batch", "doc_inspect", "render_preview", "project_inspect", "render_frame", "ui_click"] {
        assert!(names.contains(&want), "{want} not listed");
    }
    let ro = |n: &str| tools.iter().find(|t| t["name"] == n).map(|t| t["annotations"]["readOnlyHint"].clone());
    assert_eq!((ro("command_list"), ro("command_run")), (Some(json!(true)), Some(json!(false))));
}

/// Strict arguments, malformed JSON, batch, doc_inspect and render_preview over the raw line
/// protocol.
#[tokio::test(flavor = "multi_thread")]
async fn strict_arguments_and_parse_errors() {
    let mut c = Client::start(demo());
    c.init().await;
    let r = c.call(1, "command_list", json!({"filter": "razor", "enabled_only": true})).await;
    assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("timeline.razor"), "{r}");
    // an unknown argument names itself and the accepted ones
    let r = c.call(2, "command_list", json!({"filtr": "x"})).await;
    assert_eq!(r["error"]["code"], -32602, "{r}");
    let m = r["error"]["message"].as_str().unwrap();
    assert!(m.contains("\"filtr\"") && m.contains("filter") && m.contains("enabled_only"), "{m}");
    let r = c.call(3, "doc_inspect", json!({"verbose": true})).await;
    assert_eq!(r["error"]["code"], -32602, "{r}");
    // command params stay free-form
    let r = c.call(4, "command_run", json!({"id": "playhead.set", "params": {"seconds": 0.5}})).await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    // malformed JSON: a parse error, and the server keeps serving
    c.send("{\"jsonrpc\": \"2.0\", \"id\": 5, BROKEN").await;
    let r = c.next().await;
    assert_eq!((r["error"]["code"].as_i64(), r["id"].is_null()), (Some(-32700), true), "{r}");
    let r = c.ask(json!({"jsonrpc":"2.0","id":6,"method":"ping"})).await;
    assert!(r["result"].is_object(), "{r}");
    // batch: stops at the first failure and reports both
    let r = c.call(7, "command_batch", json!({"steps": [{"id": "playhead.set", "params": {"seconds": 0.5}}, {"id": "no.such"}, {"id": "playhead.set"}]})).await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    let v: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!((v["completed"].as_u64(), v["failed"].as_u64(), v["results"].as_array().map(Vec::len)), (Some(1), Some(1), Some(2)), "{v}");
    let r = c.call(8, "doc_inspect", json!({})).await;
    let v: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(v["project"].is_object() && v["sequence"].is_object(), "{v}");
    let r = c.call(9, "render_preview", json!({"max_side": 64})).await;
    assert_eq!(r["result"]["content"][0]["type"], "image", "{r}");
}

/// `filmcraft://document` and `filmcraft://commands` are listed and readable as JSON.
#[tokio::test(flavor = "multi_thread")]
async fn resources_document_and_commands() {
    let mut c = Client::start(demo());
    let init = c.init().await;
    assert!(init["result"]["capabilities"]["resources"].is_object(), "{init}");
    assert!(init["result"]["instructions"].as_str().unwrap().contains("doc_inspect"), "{init}");
    let r = c.ask(json!({"jsonrpc":"2.0","id":1,"method":"resources/list"})).await;
    let uris: Vec<&str> = r["result"]["resources"].as_array().unwrap().iter().filter_map(|x| x["uri"].as_str()).collect();
    assert_eq!(uris, [DOCUMENT_URI, COMMANDS_URI], "{r}");
    let r = c.ask(json!({"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":DOCUMENT_URI}})).await;
    assert_eq!(r["result"]["contents"][0]["mimeType"], "application/json", "{r}");
    let v: Value = serde_json::from_str(r["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert!(v["project"].is_object() && v["sequence"].is_object(), "{v}");
    let r = c.ask(json!({"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":COMMANDS_URI}})).await;
    assert!(r["result"]["contents"][0]["text"].as_str().unwrap().contains("timeline.razor"), "{r}");
    let r = c.ask(json!({"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"filmcraft://nope"}})).await;
    assert!(r["error"]["code"].is_i64(), "{r}");
}

/// MCP 2026-07-28 clients (current Claude Code) negotiate per request and reject list and read
/// results without `resultType`, `ttlMs` and `cacheScope`; sessions that negotiated an older
/// revision through `initialize` get the old shape.
#[tokio::test(flavor = "multi_thread")]
async fn modern_clients_get_result_type_and_cache_hints() {
    let mut c = Client::start(Session::default());
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let r = c.ask(json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":meta}})).await;
    assert!(r["result"]["supportedVersions"].as_array().unwrap().contains(&json!("2026-07-28")), "{r}");
    for (id, method, params) in [
        (2, "tools/list", json!({"_meta": meta})),
        (3, "resources/list", json!({"_meta": meta})),
        (4, "resources/read", json!({"_meta": meta, "uri": DOCUMENT_URI})),
    ] {
        let r = c.ask(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
        assert_eq!(r["result"]["resultType"], "complete", "{method}: {r}");
        assert!(r["result"]["ttlMs"].is_u64(), "{method}: {r}");
        assert!(matches!(r["result"]["cacheScope"].as_str(), Some("public" | "private")), "{method}: {r}");
    }
    let mut c = Client::start(Session::default());
    c.init().await;
    for (id, method, params) in [(2, "tools/list", json!({})), (3, "resources/list", json!({})), (4, "resources/read", json!({"uri": DOCUMENT_URI}))] {
        let r = c.ask(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
        assert!(r["result"].is_object() && r["result"].get("resultType").is_none() && r["result"].get("ttlMs").is_none(), "{method}: {r}");
    }
}

/// docs/agents.md § Long exports: a blocking export reports `notifications/progress` for its
/// token (none without one), answers `ping` meanwhile, and `notifications/cancelled` stops
/// it, deletes the partial file and sends no response.
#[tokio::test(flavor = "multi_thread")]
async fn export_progress_and_cancel() {
    let dir = std::env::temp_dir().join(format!("filmcraft-mcp-progress-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut c = Client::start(demo());
    c.init().await;
    let export = |id: u64, name: &str, token: Option<Value>, seconds: f64| {
        let path = dir.join(name).to_string_lossy().to_string();
        let params = json!({"path": path, "format": "h264", "width": 640, "height": 360, "audio": false, "range": "custom", "startSeconds": 0, "endSeconds": seconds, "wait": true});
        let mut call =
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"command_run","arguments":{"id":"file.exportMedia","params":params}}});
        if let Some(t) = token {
            call["params"]["_meta"] = json!({"progressToken": t});
        }
        call.to_string()
    };
    // no token: no notifications, the same response as before
    c.send(&export(1, "quiet.mp4", None, 0.5)).await;
    let m = c.next().await;
    assert_eq!((m["id"].as_u64(), &m["result"]["isError"]), (Some(1), &json!(false)), "{m}");
    // progress, strictly increasing, with a total; ping answered while the export runs. The
    // job is polled every 100 ms, so a fast machine finishes a short export within one poll:
    // a longer one is tried until the export outlasts a few polls.
    let (mut notes, mut pong) = (0, false);
    for (attempt, seconds) in [1.0, 4.0, 16.0].into_iter().enumerate() {
        let (id, ping, name) = (20 + attempt as u64, 30 + attempt as u64, format!("a{attempt}.mp4"));
        c.send(&export(id, &name, Some(json!("tok")), seconds)).await;
        let (mut last, mut pinged) = (-1.0, false);
        (notes, pong) = (0, false);
        let done = loop {
            let m = c.next().await;
            if m["method"] == "notifications/progress" {
                assert_eq!(m["params"]["progressToken"], "tok", "{m}");
                let p = m["params"]["progress"].as_f64().unwrap();
                assert!(p > last && m["params"]["total"].as_f64().unwrap() >= p, "{m}");
                last = p;
                notes += 1;
                if !pinged {
                    pinged = true;
                    c.send(&json!({"jsonrpc": "2.0", "id": ping, "method": "ping"}).to_string()).await;
                }
            } else if m["id"] == ping {
                pong = true;
            } else if m["id"] == id {
                break m;
            }
        };
        assert_eq!(done["result"]["isError"], false, "{done}");
        assert!(notes >= 1, "a finished export reports its progress at least once");
        assert!(dir.join(&name).exists());
        if notes >= 2 && pong {
            break;
        }
        // the ping's answer is still on its way: read it so it cannot be taken for a later reply
        while pinged && !pong {
            pong = c.next().await["id"] == ping;
        }
        pong = false;
    }
    assert!(notes >= 2 && pong, "{notes} notifications, ping answered during the export: {pong}");
    // cancel after the first notification: no response, no partial file
    c.send(&export(4, "b.mp4", Some(json!(7)), 20.0)).await;
    loop {
        let m = c.next().await;
        assert_ne!(m["id"], 4, "finished before the cancel: {m}");
        if m["method"] == "notifications/progress" {
            break;
        }
    }
    c.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":4}}"#).await;
    // The export stops at its next frame, which a slow machine (software rendering in a CI
    // container) can be well into: wait until the job has finished, not for a fixed time.
    let (t0, mut id) = (std::time::Instant::now(), 100u64);
    let last = loop {
        id += 1;
        c.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"command_run","arguments":{"id":"jobs.list"}}}).to_string()).await;
        let m = loop {
            let m = c.next().await;
            assert_ne!(m["id"], 4, "no response for a cancelled request: {m}");
            if m["id"] == id {
                break m;
            }
        };
        let jobs: Value = serde_json::from_str(m["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let last = jobs.as_array().and_then(|a| a.last()).cloned().unwrap_or_default();
        if last["finished"] == true {
            break last;
        }
        assert!(t0.elapsed().as_secs() < 30, "the cancelled export is still running: {jobs}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(last["result"]["error"], "cancelled", "{last}");
    while dir.join("b.mp4").exists() {
        assert!(t0.elapsed().as_secs() < 30, "partial file still there");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // and still no response for the cancelled request
    c.send(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#).await;
    loop {
        let m = c.next().await;
        assert_ne!(m["id"], 4, "no response for a cancelled request: {m}");
        if m["id"] == 5 {
            break;
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A command that panicked used to poison the session lock, and every later call failed with
/// "session lock poisoned" until the server was restarted.
#[tokio::test(flavor = "multi_thread")]
async fn a_poisoned_session_lock_keeps_serving() {
    let m = FilmcraftMcp::headless(demo());
    let Backend::Headless(s) = &*m.backend else { panic!("headless backend") };
    let s = s.clone();
    let _ = std::thread::spawn(move || {
        let _g = s.lock().unwrap();
        panic!("a command panicked");
    })
    .join();
    let v = m.run("sequence.inspect", json!({})).await.unwrap();
    assert!(v.is_object(), "{v}");
    let r = m.render_frame(Parameters(RenderParams { seconds: Some(0.5), max_side: Some(64) })).await.unwrap();
    assert_ne!(r.is_error, Some(true));
}

/// `doc_inspect` composes `project.inspect` and `sequence.inspect` as two separate round
/// trips to the app. If the active sequence changes between them (another client, or the
/// app's own UI, switching tabs in that window), an unscoped `sequence.inspect` answers for
/// whichever sequence is active *now*, not the one `project.inspect` just reported, so the
/// pair comes back inconsistent (#1477, reproduced with a real bridge client and a flipping
/// `sequence.open` in `race_test.py`: ~300/300 calls mismatched). Pinning the second call to
/// the id the first one reported keeps `sequence`, when not null, always describing the
/// sequence `project.activeSequence` names.
#[tokio::test]
async fn doc_inspect_pins_the_sequence_to_the_reported_active_id() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut lines = tokio::io::BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Value = serde_json::from_str(&line).unwrap();
            let result = match req["params"]["command"].as_str().unwrap_or_default() {
                "project.inspect" => json!({"activeSequence": 21}),
                // The app's own active sequence has since moved on to 54; only an explicit
                // `item` still gets 21's data (an unscoped call would wrongly answer for 54).
                "sequence.inspect" => json!({"id": req["params"]["params"]["item"].as_i64().unwrap_or(54)}),
                _ => Value::Null,
            };
            let line = format!("{}\n", json!({"id": req["id"], "ok": true, "result": result}));
            w.write_all(line.as_bytes()).await.unwrap();
        }
    });
    let m = FilmcraftMcp::bridge(&addr).unwrap();
    let v = m.document().await.unwrap();
    assert_eq!(v["project"]["activeSequence"], json!(21), "{v}");
    assert_eq!(v["sequence"]["id"], json!(21), "sequence must describe the reported active id, not whatever is active now: {v}");
}

/// `activeSequence` is a `u64` (`ItemId`'s representation; `item_p` parses the `item` param
/// with `u64_p`), so an id above `i64::MAX` must still round-trip through `document()`:
/// reading it with `as_i64` would silently return `None` and make `sequence` go null instead
/// of inspecting the (valid) id project.inspect reported.
#[tokio::test]
async fn doc_inspect_handles_an_active_sequence_id_above_i64_max() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    const HUGE: u64 = i64::MAX as u64 + 1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut lines = tokio::io::BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Value = serde_json::from_str(&line).unwrap();
            let result = match req["params"]["command"].as_str().unwrap_or_default() {
                "project.inspect" => json!({"activeSequence": HUGE}),
                // Echoes back whatever `item` it was actually asked for, so the test can
                // check that `document()` asked for `HUGE` rather than nothing at all.
                "sequence.inspect" => json!({"id": req["params"]["params"]["item"]}),
                _ => Value::Null,
            };
            let line = format!("{}\n", json!({"id": req["id"], "ok": true, "result": result}));
            w.write_all(line.as_bytes()).await.unwrap();
        }
    });
    let m = FilmcraftMcp::bridge(&addr).unwrap();
    let v = m.document().await.unwrap();
    assert_eq!(v["project"]["activeSequence"].as_u64(), Some(HUGE), "{v}");
    assert_eq!(v["sequence"]["id"].as_u64(), Some(HUGE), "an id above i64::MAX must still be inspected, not dropped to a null sequence: {v}");
}

/// Bridge `render_frame` with `seconds` moves the app's single playhead, screenshots the single
/// Program monitor and moves the playhead back. Parallel calls (the tool is annotated read-only and
/// idempotent, so clients send them that way) interleaved those steps and got each other's frames
/// (#3837). Each call has to return the frame at its own time.
#[tokio::test]
async fn parallel_bridge_render_frames_each_return_their_own_frame() {
    use base64::Engine as _;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let playhead = Arc::new(std::sync::atomic::AtomicI64::new(200));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let app_playhead = playhead.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            let playhead = app_playhead.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut lines = tokio::io::BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let params = &req["params"]["params"];
                    let result = match (req["method"].as_str().unwrap_or_default(), req["params"]["command"].as_str().unwrap_or_default()) {
                        (_, "sequence.inspect") => json!({"playhead": playhead.load(std::sync::atomic::Ordering::SeqCst)}),
                        (_, "playhead.set") => {
                            let t = params["seconds"].as_f64().map(|x| x as i64).or_else(|| params["time"].as_i64()).unwrap_or(0);
                            playhead.store(t, std::sync::atomic::Ordering::SeqCst);
                            Value::Null
                        }
                        ("ui.screenshot", _) => {
                            // the monitor shows whatever the playhead is at when the screenshot is taken
                            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                            let shade = playhead.load(std::sync::atomic::Ordering::SeqCst) as u8;
                            let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([shade, 0, 0, 255]));
                            img.save(req["params"]["path"].as_str().unwrap()).unwrap();
                            Value::Null
                        }
                        _ => Value::Null,
                    };
                    let line = format!("{}\n", json!({"id": req["id"], "ok": true, "result": result}));
                    w.write_all(line.as_bytes()).await.unwrap();
                }
            });
        }
    });
    let m = FilmcraftMcp::bridge(&addr).unwrap();
    let call = |seconds: f64| m.render_frame(Parameters(RenderParams { seconds: Some(seconds), max_side: Some(640) }));
    let results = tokio::join!(call(5.0), call(20.0), call(35.0), call(50.0));
    for (res, want) in [(results.0, 5u8), (results.1, 20), (results.2, 35), (results.3, 50)] {
        let v = serde_json::to_value(res.unwrap()).unwrap();
        let png = base64::engine::general_purpose::STANDARD.decode(v["content"][0]["data"].as_str().unwrap()).unwrap();
        let px = image::load_from_memory(&png).unwrap().to_rgba8().get_pixel(0, 0).0;
        assert_eq!(px[0], want, "frame at {want} s came from another call's playhead");
    }
    assert_eq!(playhead.load(std::sync::atomic::Ordering::SeqCst), 200, "the playhead must end where it started");
}

/// A client that floods malformed lines and never reads its output stalls its own input: parse
/// errors wait for the writer instead of piling up in memory without bound.
#[tokio::test(flavor = "multi_thread")]
async fn unread_parse_errors_stall_the_input() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (mut tx, server_in) = tokio::io::duplex(4096);
    let (server_out, rx) = tokio::io::duplex(4096);
    tokio::spawn(FilmcraftMcp::headless(Session::default()).serve_io(server_in, server_out));
    // Each 2-byte line answers with a ~100-byte error: far more than the pipes, the read buffer and the queue hold.
    const LINES: usize = 1 << 16;
    let junk = "x\n".repeat(LINES);
    // The write stays in this task and is polled alongside the reads; a spawned task would drop `tx` on
    // completion and end the server while replies are still queued.
    let mut write = std::pin::pin!(tx.write_all(junk.as_bytes()));
    // With the output unread the server stops reading, so the write stays pending.
    let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut write).await;
    assert!(early.is_err(), "the server kept reading input while its output was not read: {early:?}");
    // Reading the output lets the input drain, and the pending write completes.
    let drain = async {
        let mut lines = tokio::io::BufReader::new(rx).lines();
        let first: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(first["error"]["code"], -32700, "{first}");
        for n in 1..LINES {
            let got = lines.next_line().await.unwrap();
            assert!(got.is_some(), "replies stopped after {n} of {LINES}");
        }
    };
    let both = tokio::time::timeout(std::time::Duration::from_secs(120), async { tokio::join!(write, drain) });
    let (written, ()) = both.await.expect("the drain stalled: input stopped being read");
    written.expect("the pending write completes once the output is read");
}

/// When the output fails, the reader stops: the server ends instead of waiting on an input whose replies cannot be delivered.
#[tokio::test(flavor = "multi_thread")]
async fn failed_output_stops_the_reader() {
    use tokio::io::AsyncWriteExt;
    let (mut tx, server_in) = tokio::io::duplex(4096);
    let (server_out, rx) = tokio::io::duplex(4096);
    drop(rx);
    let server = tokio::spawn(FilmcraftMcp::headless(Session::default()).serve_io(server_in, server_out));
    tx.write_all(b"x\n").await.unwrap(); // `tx` stays open: only a failed output can end the server
    let ended = tokio::time::timeout(std::time::Duration::from_secs(30), server).await;
    assert!(ended.is_ok(), "the server kept reading after its output failed");
}

// ---- live mode: the open window through the ArtCraft Launcher's switch ----

use crate::bridge::tests::{TOKEN, agent_server};
use crate::live::LiveConfig;

/// A live session over the data folder `dir`, with the launcher's switch given by `allowed` and no
/// app to start.
fn live(dir: &std::path::Path, allowed: fn(&filmcraft_engine::autosave::Integrations) -> bool) -> FilmcraftMcp {
    let mut config = LiveConfig::new(dir.to_path_buf(), Box::new(|| Ok(Session::default())));
    config.allowed = allowed;
    config.default_folder = Some(dir.join("Agents"));
    FilmcraftMcp::live(config)
}

/// Publishes a window at `addr` in `dir`, as the app's agent link does: the token file and the
/// connection file naming it.
fn publish(dir: &std::path::Path, addr: &str) {
    let token_file = dir.join("agent-token");
    std::fs::write(&token_file, TOKEN).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let port = addr.rsplit_once(':').unwrap().1.parse().unwrap();
    craft::control::agents::write_connection(dir, &craft::control::agents::Connection::new(port, token_file, "FilmCraft test")).unwrap();
}

/// Settings ▸ AI Integrations saved in `dir`, as the app saves them.
fn save_agent_settings(dir: &std::path::Path, settings: Value) {
    std::fs::write(dir.join("preferences.json"), json!({"integrations": settings}).to_string()).unwrap();
}

/// Switch on and the app open: tool calls land in its window, found through the connection file.
#[tokio::test]
async fn live_calls_go_to_the_open_window_while_the_switch_allows() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, seen) = agent_server(TOKEN).await;
    publish(dir.path(), &addr);
    let m = live(dir.path(), |_| true);
    let r = m.ui_inspect().await.unwrap();
    assert_ne!(r.is_error, Some(true), "{r:?}");
    assert!(seen.lock().await.iter().any(|line| line["method"] == "ui.inspect"));
}

/// Switch off: the app doesn't listen (`filmcraft_ui_egui::agents` tests that side), so the session
/// works without a window and says why the window tools can't run, without asking to open the app.
#[tokio::test]
async fn live_without_the_switch_works_without_a_window() {
    let dir = tempfile::tempdir().unwrap();
    save_agent_settings(dir.path(), json!({"whenAppClosed": "error"}));
    let m = live(dir.path(), |_| false);
    assert!(m.run("command.list", json!({})).await.unwrap().is_array());
    let r = m.ui_inspect().await.unwrap();
    assert_eq!(r.is_error, Some(true));
    assert!(serde_json::to_string(&r.content).unwrap().contains("open FilmCraft window"), "{r:?}");
}

/// Switch on but the app closed (a connection file a crashed launch left, nothing listening): the
/// closed-app choice saved in FilmCraft's preferences decides.
#[tokio::test]
async fn live_with_the_app_closed_follows_the_saved_choice() {
    let dir = tempfile::tempdir().unwrap();
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    publish(dir.path(), &gone);

    save_agent_settings(dir.path(), json!({"whenAppClosed": "error"}));
    let err = live(dir.path(), |_| true).run("command.list", json!({})).await.unwrap_err().to_string();
    assert!(err.contains("FilmCraft"), "{err}");

    save_agent_settings(dir.path(), json!({"whenAppClosed": "headless"}));
    assert!(live(dir.path(), |_| true).run("command.list", json!({})).await.unwrap().is_array());
}

/// `agent_folders` tells the folders the window gives agents (the person's, else the default
/// agent folder) and that FilmCraft doesn't hold agents to them.
#[tokio::test]
async fn agent_folders_names_the_saved_folders_and_that_they_are_not_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let mine = dir.path().join("mine");
    save_agent_settings(dir.path(), json!({"readRoot": mine.to_string_lossy()}));
    let m = live(dir.path(), |_| true);
    let r = m.agent_folders().await.unwrap();
    let text = r.content[0].as_text().unwrap().text.clone();
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["read_folder"], json!(mine.to_string_lossy()));
    assert_eq!(v["write_folder"], json!(dir.path().join("Agents").to_string_lossy()), "an empty setting is the default agent folder");
    assert_eq!(v["confined"], json!(false));
}

/// Headless MCP runs `ai.*` with `wait: true` as a polled job (`LONG_COMMANDS`); the headless
/// backend applies finished AI results when it next takes the session, so the call returns with
/// the result applied instead of polling forever.
#[cfg(feature = "sidecar")]
#[tokio::test(flavor = "multi_thread")]
async fn headless_ai_wait_completes_and_applies() {
    use filmcraft_sidecar::fake::{FakeHelper, Script};
    let helper = FakeHelper::start(Script { steps: 3, ..Default::default() }).unwrap();
    let mut s = demo();
    let cache = std::env::temp_dir().join(format!("filmcraft-mcp-ai-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    s.ai.cache_root = Some(cache.clone());
    s.ai.token = Some("test".into());
    s.ai.limits.poll_interval = std::time::Duration::from_millis(5);
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    s.state.selection = vec![clip];
    let markers = s.active_sequence().unwrap().markers.len();
    let mut c = Client::start(s);
    c.init().await;
    let call = async {
        let r = c.call(1, "command_run", json!({"id": "ai.echo", "params": {"wait": true}})).await;
        let m = c.call(2, "command_run", json!({"id": "sequence.inspect", "params": {}})).await;
        (r, m)
    };
    let (r, m) = tokio::time::timeout(std::time::Duration::from_secs(20), call).await.expect("ai.echo with wait never returned");
    assert_eq!(r["result"]["isError"], false, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("\"job\""), "{text}");
    assert_eq!(helper.started().len(), 1);
    let seq: Value = serde_json::from_str(m["result"]["content"][0]["text"].as_str().unwrap_or("null")).unwrap_or_default();
    let names: Vec<&str> = seq["markers"].as_array().into_iter().flatten().filter_map(|m| m["name"].as_str()).collect();
    assert_eq!(names.len(), markers + 1, "the result was applied: {names:?}");
    assert!(names.contains(&"AI Echo"), "{names:?}");
    let _ = std::fs::remove_dir_all(&cache);
}

/// Headless MCP indexes a project for visual search as a polled job (`ai.indexProject` with
/// `wait: true` is in `LONG_COMMANDS`, so the session lock is not held while the helper embeds),
/// reports what the index holds, and then finds the items by what they show.
#[cfg(feature = "sidecar")]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_indexes_in_the_background_and_finds_the_items() {
    use filmcraft_engine::project::{ItemKind, MediaRef};
    use filmcraft_sidecar::fake::{FakeHelper, ResultMode, Script};
    let dir = tempfile::tempdir().unwrap();
    let mut s = demo();
    // one media item backed by a real file (the fake helper never reads it; the index stats it)
    let file = dir.path().join("shot.mov");
    std::fs::write(&file, b"not decoded by the fake").unwrap();
    let mut p = (*s.project).clone();
    let template = p.items.values().find_map(|i| if let ItemKind::Media(m) = &i.kind { m.info.has_video().then(|| m.clone()) } else { None }).unwrap();
    let mut m = template.clone();
    m.media = MediaRef::File { path: file.to_string_lossy().into() };
    m.offline = false;
    let item = p.add_item("shot", filmcraft_engine::project::Label::Iris, ItemKind::Media(m), None);
    s.project = Arc::new(p);
    let meta = json!({"items": [{"index": 0, "id": item.0, "frames": 2}], "failed": [], "hits": [{"id": item.0, "time": 0.5, "score": 0.3}]});
    let files = vec![("idx_0.f16".to_string(), vec![0u8; 2048]), ("idx_0.json".to_string(), br#"{"times": [0.25, 0.75]}"#.to_vec())];
    let helper = FakeHelper::start(Script {
        features: vec!["searchIndex".into(), "search".into()],
        steps: 3,
        result: ResultMode::Files { files, meta },
        ..Default::default()
    })
    .unwrap();
    s.ai.cache_root = Some(dir.path().join("cache"));
    s.ai.token = Some("test".into());
    s.ai.limits.poll_interval = std::time::Duration::from_millis(5);
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    let mut c = Client::start(s);
    c.init().await;
    let call = async {
        let r = c.call(1, "command_run", json!({"id": "ai.indexProject", "params": {"items": [item.0], "wait": true}})).await;
        let st = c.call(2, "command_run", json!({"id": "ai.searchResults", "params": {}})).await;
        let found = c.call(3, "command_run", json!({"id": "ai.search", "params": {"query": "a red door", "wait": true}})).await;
        (r, st, found)
    };
    let (r, st, found) = tokio::time::timeout(std::time::Duration::from_secs(30), call).await.expect("indexing with wait never returned");
    assert_eq!(r["result"]["isError"], false, "{r}");
    let out: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap_or("null")).unwrap();
    // the polled job's report: the index folder and the frames it holds
    assert_eq!(out["result"]["frames"], 2, "{out}");
    assert!(out["result"]["path"].as_str().unwrap_or_default().contains("AI Index"), "{out}");
    let st: Value = serde_json::from_str(st["result"]["content"][0]["text"].as_str().unwrap_or("null")).unwrap();
    assert_eq!((st["indexing"].as_bool(), st["lastIndex"]["indexed"].as_u64()), (Some(false), Some(1)), "{st}");
    let found: Value = serde_json::from_str(found["result"]["content"][0]["text"].as_str().unwrap_or("null")).unwrap();
    let hits = found["hits"].as_array().cloned().unwrap_or_default();
    assert_eq!(hits.len(), 1, "{found}");
    assert_eq!((hits[0]["item"].as_u64(), hits[0]["name"].as_str()), (Some(item.0), Some("shot")));
    assert!((hits[0]["seconds"].as_f64().unwrap_or_default() - 0.5).abs() < 1e-6, "{found}");
    assert_eq!(helper.started().iter().map(|q| q.kind.as_str()).collect::<Vec<_>>(), ["searchIndex", "search"]);
}

/// Headless MCP: Generative Extend (a paid online service, here only the scripted fake) sends
/// nothing without `confirm: true` and says what it would cost; with it, `wait: true` runs as a
/// polled job and returns with the generated video placed after the clip. Skips without ffmpeg
/// (it makes the fake's video).
#[cfg(feature = "sidecar")]
#[tokio::test(flavor = "multi_thread")]
async fn headless_generative_extend_asks_first_then_runs_as_a_polled_job() {
    use filmcraft_sidecar::fake::{FakeHelper, ResultMode, Script};
    let dir = tempfile::tempdir().unwrap();
    let video = dir.path().join("generated.mp4");
    let made = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=64x36:rate=24:duration=2", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-y"])
        .arg(&video)
        .status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no ffmpeg to make the fake helper's video");
        return;
    }
    let helper = FakeHelper::start(Script {
        features: vec!["generativeExtend".into()],
        steps: 2,
        result: ResultMode::Copy { name: "extended.mp4".into(), from: video },
        ..Default::default()
    })
    .unwrap();
    let mut s = demo();
    s.ai.cache_root = Some(dir.path().join("cache"));
    s.ai.media_root = Some(dir.path().join("media"));
    s.ai.token = Some("test".into());
    s.ai.limits.poll_interval = std::time::Duration::from_millis(5);
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    filmcraft_engine::ai::extend::use_fake_service(&mut s, helper.port()).unwrap();
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    s.state.selection = vec![clip];
    let mut c = Client::start(s);
    c.init().await;
    let call = async {
        let asked = c.call(1, "command_run", json!({"id": "ai.generativeExtend", "params": {"wait": true, "seconds": 1}})).await;
        let ran = c.call(2, "command_run", json!({"id": "ai.generativeExtend", "params": {"wait": true, "seconds": 1, "confirm": true}})).await;
        let m = c.call(3, "command_run", json!({"id": "sequence.inspect", "params": {}})).await;
        (asked, ran, m)
    };
    let (asked, ran, m) = tokio::time::timeout(std::time::Duration::from_secs(60), call).await.expect("ai.generativeExtend with wait never returned");
    assert_eq!(asked["result"]["isError"], true, "{asked}");
    let why = asked["result"]["content"][0]["text"].as_str().unwrap_or_default();
    assert!(why.contains("confirm: true") && why.contains("USD"), "the refusal says how to go ahead and what it costs: {why}");
    assert_eq!(ran["result"]["isError"], false, "{ran}");
    assert_eq!(helper.started().len(), 1, "only the confirmed request was sent");
    let seq = m["result"]["content"][0]["text"].as_str().unwrap_or_default();
    assert!(seq.contains("(extended)"), "the generated video was placed: {seq}");
}

/// The headless session behind `m`, for tests that wait on a background job without running a
/// command (a command would apply the job's result).
fn headless_session(m: &FilmcraftMcp) -> Arc<Mutex<Session>> {
    match &*m.backend {
        Backend::Headless(s) => s.clone(),
        _ => panic!("not a headless server"),
    }
}

/// Wait (bounded) until `ready` holds for the session behind `m`, taking the lock only to look.
fn wait_until(m: &FilmcraftMcp, what: &str, ready: impl Fn(&Session) -> bool) {
    let s = headless_session(m);
    let t0 = std::time::Instant::now();
    while !ready(&s.lock().unwrap()) {
        assert!(t0.elapsed() < std::time::Duration::from_secs(60), "{what} never happened");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn job_finished(s: &Session, id: u64) -> bool {
    s.jobs.iter().find(|j| j.id == id).is_some_and(|j| j.progress.finished.load(std::sync::atomic::Ordering::Acquire))
}

/// A job's status line (the AI test reads why its job stopped).
#[cfg(feature = "sidecar")]
fn job_status(s: &Session, id: u64) -> String {
    s.jobs.iter().find(|j| j.id == id).map(|j| j.progress.status.lock().unwrap().clone()).unwrap_or_default()
}

/// A Cancel that reaches the MCP server while a background transcription's result is ready but not
/// yet stored wins: nothing is stored, now or by the next command (the server used to poll every
/// background job before running `jobs.cancel`).
#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancel_reaches_a_finished_transcription_before_it_is_stored() {
    use filmcraft_engine::project::{Transcript, Word};
    use filmcraft_engine::time::Tick;
    let mut s = demo();
    let a = &s.active_sequence().unwrap().audio_tracks[0].items[0];
    let (item, sin) = (a.item, a.source_in);
    let mut t = Transcript { language: "en".into(), ..Default::default() };
    t.words.push(Word::new("Hello", sin + Tick::from_seconds_f64(0.2), sin + Tick::from_seconds_f64(0.5)));
    t.normalize();
    let transcript = filmcraft_engine::transcript::to_asr(t);
    s.transcriber = Some(Arc::new(craft_asr::transcribe::FixedTranscriber { transcript, id: "fixed".into() }));
    let m = FilmcraftMcp::headless(s);
    let r = m.run("transcript.generate", json!({"items": [item.0], "wait": false})).await.unwrap();
    let id = r["job"].as_u64().unwrap();
    wait_until(&m, "the transcription finishing", |s| job_finished(s, id));
    assert!(!headless_session(&m).lock().unwrap().project.transcripts.contains_key(&item), "ready, not stored yet");
    m.run("jobs.cancel", json!({"job": id})).await.unwrap();
    let stored = |m: &FilmcraftMcp| headless_session(m).lock().unwrap().project.transcripts.contains_key(&item);
    assert!(!stored(&m), "the cancel came first");
    let jobs = m.run("jobs.list", json!({})).await.unwrap().to_string();
    assert!(!stored(&m), "and the next command stores nothing");
    assert!(jobs.contains("nothing was stored"), "{jobs}");
}

/// The same for a Warp Stabilizer analysis: a Cancel that reaches the MCP server after the
/// analysis finished but before it is saved into the effect wins.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancel_reaches_a_finished_stabilizer_analysis_before_it_is_saved() {
    let mut s = demo();
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    s.execute("effects.apply", json!({"clips": [clip.0], "effect": "warp_stabilizer"})).unwrap();
    let m = FilmcraftMcp::headless(s);
    let r = m.run("effects.stabilize", json!({"clip": clip.0, "wait": false})).await.unwrap();
    let (id, idx) = (r["job"].as_u64().unwrap(), r["effect"].as_u64().unwrap() as usize);
    let analysed =
        |s: &Session| s.active_sequence().and_then(|q| q.find_item(clip)).and_then(|(_, it)| it.effects.get(idx)).is_some_and(|e| e.analysis.is_some());
    wait_until(&m, "the analysis finishing", |s| job_finished(s, id));
    assert!(!analysed(&headless_session(&m).lock().unwrap()), "ready, not saved yet");
    m.run("jobs.cancel", json!({"job": id})).await.unwrap();
    assert!(!analysed(&headless_session(&m).lock().unwrap()), "the cancel came first");
    m.run("jobs.list", json!({})).await.unwrap();
    assert!(!analysed(&headless_session(&m).lock().unwrap()), "and the next command saves nothing");
}

/// A Cancel that reaches the MCP server while an AI job's result is ready but not yet applied
/// wins: the result is kept in its folder, the project is unchanged, and the job says so.
#[cfg(feature = "sidecar")]
#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancel_reaches_a_ready_ai_result_before_it_is_applied() {
    use filmcraft_sidecar::fake::{FakeHelper, Script};
    let helper = FakeHelper::start(Script::default()).unwrap();
    let mut s = demo();
    let cache = std::env::temp_dir().join(format!("filmcraft-mcp-ai-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    s.ai.cache_root = Some(cache.clone());
    s.ai.token = Some("test".into());
    s.ai.limits.poll_interval = std::time::Duration::from_millis(5);
    s.execute("ai.connect", json!({"port": helper.port()})).unwrap();
    let clip = s.active_sequence().unwrap().video_tracks[0].items[0].id;
    s.state.selection = vec![clip];
    let markers = s.active_sequence().unwrap().markers.len();
    let m = FilmcraftMcp::headless(s);
    let id = m.run("ai.echo", json!({"wait": false})).await.unwrap()["job"].as_u64().unwrap();
    wait_until(&m, "the AI result arriving", |s| s.ai.jobs.iter().any(|j| j.job == id && j.outcome.lock().unwrap().is_some()));
    m.run("jobs.cancel", json!({"job": id})).await.unwrap();
    let count = |m: &FilmcraftMcp| headless_session(m).lock().unwrap().active_sequence().unwrap().markers.len();
    assert_eq!(count(&m), markers, "the cancel came first");
    m.run("jobs.list", json!({})).await.unwrap();
    assert_eq!(count(&m), markers, "and the next command applies nothing");
    let status = job_status(&headless_session(&m).lock().unwrap(), id);
    assert!(status.starts_with("stopped; the result was not applied (kept in"), "{status}");
    let _ = std::fs::remove_dir_all(&cache);
}

/// A small movie with one hard cut (two colour mattes back to back), made and imported through
/// ordinary commands on the server: (folder, imported item id, saved project path). The session
/// shows the movie on its own sequence, its clip selected.
async fn cut_movie_project(m: &FilmcraftMcp, name: &str) -> (std::path::PathBuf, u64, String) {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("filmcraft-mcp-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = m.run("file.newColorMatte", json!({"color": "#d02020", "seconds": 0.75})).await.unwrap()["item"].as_u64().unwrap();
    let b = m.run("file.newColorMatte", json!({"color": "#2040e0", "seconds": 0.75})).await.unwrap()["item"].as_u64().unwrap();
    m.run("file.newSequence", json!({"name": "mattes", "width": 64, "height": 36, "fps": 24.0, "fromItems": [a, b]})).await.unwrap();
    let movie = dir.join("cut.mov");
    m.run("file.exportMedia", json!({"path": movie.to_string_lossy(), "format": "prores", "wait": true})).await.unwrap();
    let r = m.run("file.import", json!({"paths": [movie.to_string_lossy()]})).await.unwrap();
    let item = r["items"][0].as_u64().unwrap();
    m.run("file.newSequence", json!({"name": "cut", "fromItem": item})).await.unwrap();
    let clip = headless_session(m).lock().unwrap().active_sequence().unwrap().video_tracks[0].items[0].id.0;
    m.run("timeline.select", json!({"clips": [clip]})).await.unwrap();
    let path = dir.join("p.fcproj").to_string_lossy().into_owned();
    m.run("file.saveAs", json!({"path": path})).await.unwrap();
    (dir, item, path)
}

fn has_proxy(m: &FilmcraftMcp, item: u64) -> bool {
    let s = headless_session(m);
    let s = s.lock().unwrap();
    s.project.item(filmcraft_engine::project::ItemId(item)).and_then(|i| i.as_media()).is_some_and(|m| m.proxy.is_some())
}

fn cut_clips(m: &FilmcraftMcp) -> usize {
    headless_session(m).lock().unwrap().active_sequence().map_or(0, |q| q.video_tracks[0].items.len())
}

/// Proxies started with `wait: false` over MCP are attached once the worker is done: `jobs.list`
/// sees them, and a `file.save` straight after the worker finished saves them. Before, the headless
/// server never applied them (upstream had no poll for media jobs in headless hosts either).
#[tokio::test(flavor = "multi_thread")]
async fn mcp_background_proxies_land_through_jobs_list_and_file_save() {
    let m = FilmcraftMcp::headless(Session::default());
    let (dir, item, path) = cut_movie_project(&m, "proxies").await;
    let r = m.run("media.createProxies", json!({"items": [item], "preset": "prores_proxy_half", "wait": false})).await.unwrap();
    let id = r["job"].as_u64().unwrap();
    wait_until(&m, "the proxies finishing", |s| job_finished(s, id));
    assert!(!has_proxy(&m, item), "made, not attached yet");
    let jobs = m.run("jobs.list", json!({})).await.unwrap();
    assert!(has_proxy(&m, item), "jobs.list sees the proxy attached: {jobs}");

    assert!(!path.is_empty());

    // a save straight after the worker finished, with no command in between, saves the proxy
    let (dir2, item, path) = cut_movie_project(&m, "proxies-save").await;
    let id = m.run("media.createProxies", json!({"items": [item], "preset": "prores_proxy_half", "wait": false})).await.unwrap()["job"].as_u64().unwrap();
    wait_until(&m, "the second proxies finishing", |s| job_finished(s, id));
    m.run("file.save", json!({})).await.unwrap();
    m.run("file.open", json!({"path": path, "force": true})).await.unwrap();
    assert!(has_proxy(&m, item), "the saved file has the proxy");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// A Cancel that reaches the MCP server after the proxies were made but before they are attached
/// wins: nothing is attached, now, by the next command or in the saved file.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancel_wins_over_finished_proxies() {
    let m = FilmcraftMcp::headless(Session::default());
    let (dir, item, path) = cut_movie_project(&m, "proxies-cancel").await;
    let r = m.run("media.createProxies", json!({"items": [item], "preset": "prores_proxy_half", "wait": false})).await.unwrap();
    let id = r["job"].as_u64().unwrap();
    wait_until(&m, "the proxies finishing", |s| job_finished(s, id));
    m.run("jobs.cancel", json!({"job": id})).await.unwrap();
    assert!(!has_proxy(&m, item), "the cancel came first");
    let jobs = m.run("jobs.list", json!({})).await.unwrap().to_string();
    assert!(!has_proxy(&m, item), "and the next command attaches nothing");
    assert!(jobs.contains("not applied"), "the job says so: {jobs}");
    m.run("file.save", json!({})).await.unwrap();
    m.run("file.open", json!({"path": path, "force": true})).await.unwrap();
    assert!(!has_proxy(&m, item), "nor does the saved file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Scene detection started with `wait: false` over MCP: its cut is applied once the worker is
/// done (`jobs.list` sees it, `file.save` saves it), and a Cancel that arrives first wins.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_background_scene_detection_lands_and_a_cancel_wins() {
    let m = FilmcraftMcp::headless(Session::default());
    let (dir, _, path) = cut_movie_project(&m, "scenes").await;
    let id = m.run("clip.sceneEditDetection", json!({"wait": false})).await.unwrap()["job"].as_u64().unwrap();
    wait_until(&m, "the detection finishing", |s| job_finished(s, id));
    assert_eq!(cut_clips(&m), 1, "found, not applied yet");
    m.run("jobs.list", json!({})).await.unwrap();
    assert!(cut_clips(&m) > 1, "jobs.list sees the cut");
    m.run("edit.undo", json!({})).await.unwrap();
    assert_eq!(cut_clips(&m), 1);

    // a save straight after the worker finished saves the cut
    let clip = headless_session(&m).lock().unwrap().active_sequence().unwrap().video_tracks[0].items[0].id.0;
    m.run("timeline.select", json!({"clips": [clip]})).await.unwrap();
    let id = m.run("clip.sceneEditDetection", json!({"wait": false})).await.unwrap()["job"].as_u64().unwrap();
    wait_until(&m, "the second detection finishing", |s| job_finished(s, id));
    m.run("file.save", json!({})).await.unwrap();
    m.run("file.open", json!({"path": path, "force": true})).await.unwrap();
    assert!(cut_clips(&m) > 1, "the saved file has the cut");
    m.run("edit.undo", json!({})).await.ok();

    // and a cancel that arrives after the worker finished wins
    let (dir2, _, path) = cut_movie_project(&m, "scenes-cancel").await;
    let id = m.run("clip.sceneEditDetection", json!({"wait": false})).await.unwrap()["job"].as_u64().unwrap();
    wait_until(&m, "the third detection finishing", |s| job_finished(s, id));
    m.run("jobs.cancel", json!({"job": id})).await.unwrap();
    assert_eq!(cut_clips(&m), 1, "the cancel came first");
    m.run("jobs.list", json!({})).await.unwrap();
    m.run("file.save", json!({})).await.unwrap();
    m.run("file.open", json!({"path": path, "force": true})).await.unwrap();
    assert_eq!(cut_clips(&m), 1, "nothing was applied or saved");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

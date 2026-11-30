//! Discovery regressions use disposable CC Switch data, a fake CLI and loopback HTTP.
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn broken_steering_pipe_leaves_the_follow_available_for_the_next_turn() {
    use sa_engine::{Engine, FollowOutcome, Promotion, db::Who};

    struct Mailbox {
        engine: Engine,
        polled: PathBuf,
    }
    impl TurnHost for Mailbox {
        fn approve(&self, _: Value) -> BoxFuture<'static, bool> {
            Box::pin(async { false })
        }
        fn pending_notes(&self) -> Vec<Value> {
            let notes = self.engine.db().with(|q| q.notes(1, true)).unwrap();
            assert_eq!(notes.len(), 1);
            std::fs::write(&self.polled, b"").unwrap();
            notes
        }
        fn accept_notes(&self, seqs: &[i64]) {
            self.engine
                .db()
                .tx(|q| {
                    q.accept(
                        Who {
                            ticket: 1,
                            id: 1,
                            turn: 1,
                        },
                        seqs,
                    )
                })
                .unwrap();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), vec![Arc::new(crate::claude::Claude::new(crate::sys::Sys::from_process())) as Arc<dyn sa_engine::adapter::Adapter>], Default::default()).unwrap();
    engine
        .db()
        .tx(|q| {
            q.conn().execute_batch(
                "INSERT INTO tickets(id,goal,cwd,writes,lead,created) VALUES(1,'g','c',0,'claude',0);
                 INSERT INTO jobs(id,ticket,parent,agent,body,writing,depth,turn,state)
                 VALUES(1,1,NULL,'claude','b',0,0,1,'running');",
            )?;
            Ok(())
        })
        .unwrap();
    let FollowOutcome::Queued { id } = engine.follow(1, "read next turn", false).unwrap() else {
        panic!("running lead must queue")
    };
    assert_eq!(engine.promote_queued(1, id).unwrap(), Promotion::Steered);
    let host = Arc::new(Mailbox {
        engine,
        polled: dir.path().join("polled"),
    });
    let sys = Sys::from_process();
    let node = sys
        .which(if cfg!(windows) { "node.exe" } else { "node" })
        .unwrap();
    let start_peer =
        |script: &str| start(&node, &["-e".into(), script.into()], dir.path(), &sys).unwrap();
    let mut closed = start_peer("process.exit(0)");
    let pipe = closed.stdin.take().unwrap();
    assert_eq!(closed.wait().await, Some(0));
    let mut proc = start_peer(
        r#"
        console.log(JSON.stringify({type:'assistant',message:{content:[{type:'tool_use',id:'t'}]}}));
        const timer = setInterval(() => {
            if (!require('node:fs').existsSync('polled')) return;
            clearInterval(timer);
            console.log(JSON.stringify({type:'result',subtype:'success',result:'done',session_id:'test'}));
        }, 10);
    "#,
    );
    // stdout remains live during the tool call, but the stdin reader has exited.
    proc.stdin = Some(pipe);
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::time::timeout(
        Duration::from_secs(15),
        collect_turn(
            &mut proc,
            "",
            None,
            None,
            Emit(events),
            &CancellationToken::new(),
            Some(host.clone()),
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(host.polled.exists());
    host.engine
        .db()
        .with(|q| {
            assert_eq!(
                q.int(
                    "SELECT count(*) FROM events WHERE kind='note.accepted'",
                    &[]
                )?,
                0
            );
            assert_eq!(
                q.int("SELECT id FROM follow_queue WHERE state='steering'", &[])?,
                id
            );
            Ok(())
        })
        .unwrap();
    host.engine.close().await;
    let reopened = Engine::open(dir.path(), vec![Arc::new(crate::claude::Claude::new(crate::sys::Sys::from_process())) as Arc<dyn sa_engine::adapter::Adapter>], Default::default()).unwrap();
    reopened
        .db()
        .with(|q| {
            assert_eq!(
                q.int("SELECT id FROM follow_queue WHERE state='queued'", &[])?,
                id
            );
            Ok(())
        })
        .unwrap();
    reopened.close().await;
}

struct HttpFixture {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    release: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Copy)]
enum HttpReply {
    ModelFromKey,
    Model(&'static str),
    ModelWithLowEffort(&'static str),
    Empty,
    Status(&'static str),
    Timeout,
}

impl HttpFixture {
    fn new(marker: Option<PathBuf>, failed: bool) -> Self {
        let reply = if failed { HttpReply::Status("503 Service Unavailable") } else { HttpReply::ModelFromKey };
        Self::scripted(marker, vec![reply])
    }

    fn scripted(marker: Option<PathBuf>, replies: Vec<HttpReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let release = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, gate, stopped) = (requests.clone(), release.clone(), stop.clone());
        let replies = Arc::new(replies);
        let worker = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            while !stopped.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("fixture accept failed: {error}"),
                };
                let (seen, gate, stopped, marker) =
                    (seen.clone(), gate.clone(), stopped.clone(), marker.clone());
                let replies = replies.clone();
                handlers.push(std::thread::spawn(move || {
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut head = String::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        head.push_str(&line);
                    }
                    let model = head.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        match name.to_ascii_lowercase().as_str() {
                            "x-api-key" => Some(format!("key-{}", value.trim())),
                            "authorization" => Some(format!("bearer-{}", value.trim().strip_prefix("Bearer ").unwrap())),
                            _ => None,
                        }
                    }).unwrap();
                    let reply = {
                        let mut seen = seen.lock().unwrap();
                        let reply = replies[seen.len().min(replies.len() - 1)];
                        seen.push(head);
                        reply
                    };
                    if let Some(marker) = marker {
                        std::fs::write(marker, b"HTTP reached").unwrap();
                    }
                    while !gate.load(Ordering::SeqCst) && !stopped.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    let status = match reply {
                        HttpReply::Timeout => {
                            while !stopped.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            return;
                        }
                        HttpReply::Status(status) => status,
                        _ => "200 OK",
                    };
                    let body = match reply {
                        HttpReply::ModelFromKey => json!({"data":[{"id":model,"reasoningEfforts":[]}]}),
                        HttpReply::Model(id) => json!({"data":[{"id":id,"reasoningEfforts":[]}]}),
                        HttpReply::ModelWithLowEffort(id) => json!({"data":[{"id":id,"reasoningEfforts":["low"]}]}),
                        HttpReply::Empty => json!({"data":[]}),
                        _ => json!({"error":"private-fixture-response"}),
                    }.to_string();
                    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-Private: private-fixture-header\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                }));
            }
            for handler in handlers {
                handler.join().unwrap();
            }
        });
        Self {
            base,
            requests,
            release,
            stop,
            worker: Some(worker),
        }
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    async fn wait_for(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while self.count() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("independent source probes must reach the HTTP barrier");
    }

    fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.release();
        let result = self.worker.take().unwrap().join();
        if !std::thread::panicking() {
            result.unwrap();
        }
    }
}

struct Fixture {
    data: tempfile::TempDir,
    sys: Sys,
}

impl Fixture {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let mut vars = Vec::new();
        for name in ["PATH", "SystemRoot", "COMSPEC"] {
            if let Ok(value) = std::env::var(name) {
                vars.push((name.into(), value));
            }
        }
        let sys = Sys::new(vars, data.path().into(), data.path().into());
        std::fs::create_dir_all(data.path().join(".cc-switch")).unwrap();
        let db = rusqlite::Connection::open(data.path().join(".cc-switch/cc-switch.db")).unwrap();
        db.execute_batch("CREATE TABLE providers(app_type TEXT,id TEXT,name TEXT,settings_config TEXT,is_current INTEGER,meta TEXT,category TEXT)").unwrap();
        Self { data, sys }
    }

    fn row(&self, id: &str, app: &str, cfg: Value, category: &str) {
        let db =
            rusqlite::Connection::open(self.data.path().join(".cc-switch/cc-switch.db")).unwrap();
        db.execute(
            "INSERT INTO providers VALUES (?1,?2,?2,?3,0,'{}',?4)",
            rusqlite::params![app, id, cfg.to_string(), category],
        )
        .unwrap();
    }

    fn native(&self, cfg: Value) {
        std::fs::create_dir_all(self.data.path().join(".claude")).unwrap();
        std::fs::write(
            self.data.path().join(".claude/settings.json"),
            cfg.to_string(),
        )
        .unwrap();
    }

    fn cli(&mut self, status: Value, wait: Option<&Path>) -> PathBuf {
        let initialized = self.data.path().join("initialized");
        self.sys
            .set("FIXTURE_INITIALIZED", initialized.to_string_lossy());
        if let Some(wait) = wait {
            self.sys.set("FIXTURE_WAIT", wait.to_string_lossy());
        }
        let models = json!({"response":{"request_id":"catalog","subtype":"success","response":{"models":[{"value":"official-model","reasoningEfforts":["high"]}]}}});
        let result = json!({"type":"result","subtype":"success","result":"fixture launched","session_id":"fixture"});
        let status_code = i32::from(status["loggedIn"] == false);
        let script = if cfg!(windows) {
            format!(
                "@echo off\r\nif \"%~1\"==\"-p\" goto turn\r\nif \"%~4\"==\"auth\" goto status\r\nif not defined FIXTURE_BLOCK_FIRST_INIT goto init\r\nif exist \"%FIXTURE_BLOCK_FIRST_INIT%\" goto init\r\necho blocked>\"%FIXTURE_BLOCK_FIRST_INIT%\"\r\n:block\r\ngoto block\r\n:init\r\nif defined FIXTURE_BLOCK_INIT goto init\r\necho initialized>>\"%FIXTURE_INITIALIZED%\"\r\necho {models}\r\nexit /b 0\r\n:status\r\nif not defined FIXTURE_BLOCK_FIRST_AUTH goto wait\r\nif exist \"%FIXTURE_BLOCK_FIRST_AUTH%\" goto wait\r\necho blocked>\"%FIXTURE_BLOCK_FIRST_AUTH%\"\r\ngoto block\r\n:wait\r\nif \"%FIXTURE_WAIT%\"==\"\" goto ready\r\nif not exist \"%FIXTURE_WAIT%\" goto wait\r\n:ready\r\necho {status}\r\nexit /b {status_code}\r\n:turn\r\nset /p fixture_input=\r\necho {result}\r\nexit /b 0\r\n"
            )
        } else {
            format!(
                "#!/bin/sh\nif [ \"$1\" = -p ]; then\nread -r fixture_input\nprintf '%s\\n' '{result}'\nexit 0\nfi\nif [ \"$4\" = auth ]; then\nif [ -n \"$FIXTURE_BLOCK_FIRST_AUTH\" ] && [ ! -e \"$FIXTURE_BLOCK_FIRST_AUTH\" ]; then\nprintf blocked > \"$FIXTURE_BLOCK_FIRST_AUTH\"\nwhile :; do sleep 0.01; done\nfi\nwhile [ -n \"$FIXTURE_WAIT\" ] && [ ! -e \"$FIXTURE_WAIT\" ]; do sleep 0.01; done\nprintf '%s\\n' '{status}'\nexit {status_code}\nelse\nif [ -n \"$FIXTURE_BLOCK_FIRST_INIT\" ] && [ ! -e \"$FIXTURE_BLOCK_FIRST_INIT\" ]; then\nprintf blocked > \"$FIXTURE_BLOCK_FIRST_INIT\"\nwhile :; do sleep 0.01; done\nfi\nwhile [ -n \"$FIXTURE_BLOCK_INIT\" ]; do sleep 0.01; done\nprintf initialized >> \"$FIXTURE_INITIALIZED\"\nprintf '%s\\n' '{models}'\nfi\n"
            )
        };
        self.write_cli(&script)
    }

    fn write_cli(&self, script: &str) -> PathBuf {
        let path = self.data.path().join(if cfg!(windows) {
            "fake-claude.cmd"
        } else {
            "fake-claude"
        });
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }

    fn turn_cli(&self) -> PathBuf {
        let auth = json!({"loggedIn":false,"apiProvider":"firstParty"});
        let result = json!({"type":"result","subtype":"success","result":"fixture launched","session_id":"fixture"});
        let script = if cfg!(windows) {
            format!(
                "@echo off\r\nif \"%~4\"==\"auth\" goto auth\r\nset /p fixture_input=\r\necho {result}\r\nexit /b 0\r\n:auth\r\necho {auth}\r\nexit /b 1\r\n"
            )
        } else {
            format!(
                "#!/bin/sh\nif [ \"$4\" = auth ]; then printf '%s\\n' '{auth}'; exit 1; fi\nread -r fixture_input\nprintf '%s\\n' '{result}'\n"
            )
        };
        self.write_cli(&script)
    }
}

struct LaunchHost;

impl TurnHost for LaunchHost {
    fn approve(&self, _: Value) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
    fn pending_notes(&self) -> Vec<Value> {
        Vec::new()
    }
    fn accept_notes(&self, _: &[i64]) {}
}

const LAUNCH_MODEL: &str = "claude-fixture-model";
const LAUNCH_KEY: &str = "private-fixture-key";
const MODEL_MISS: &str = "已选供应商或模型在本次发现中缺失，请刷新配置";
const EFFORT_MISS: &str = "所选模型在本次发现中未声明该思考强度，请刷新模型目录";

async fn launch_probe_fixture(
    replies: Vec<HttpReply>,
    effort: bool,
    custom_provider: bool,
) -> (Result<RunOutcome, AdapterError>, Value, String, usize) {
    let mut fixture = Fixture::new();
    let http = HttpFixture::scripted(None, replies);
    http.release();
    let unrelated = HttpFixture::new(None, true);
    unrelated.release();
    fixture.row(
        "unrelated",
        "claude",
        config(&unrelated.base, "ANTHROPIC_API_KEY", "other-fixture-key"),
        "",
    );
    let mut cfg = config(&http.base, "ANTHROPIC_API_KEY", LAUNCH_KEY);
    if effort {
        cfg["env"]["ANTHROPIC_MODEL"] = json!(LAUNCH_MODEL);
    }
    let (provider, slot, customs) = if custom_provider {
        fixture.sys.set("FIXTURE_CLAUDE_KEY", LAUNCH_KEY);
        let provider: CustomProvider = serde_json::from_value(json!({
            "id": "fixture", "agent": "claude", "name": "fixture", "base_url": http.base,
            "key_env": "FIXTURE_CLAUDE_KEY", "models": [LAUNCH_MODEL], "enabled": true,
        }))
        .unwrap();
        (
            provider.route_id(),
            custom_probe_slot(&provider.route_id()),
            vec![provider],
        )
    } else {
        fixture.row("gateway", "claude", cfg.clone(), "");
        let provider = configured_record("claude", "gateway", "gateway", &cfg).id();
        let slot = probe_slot("provider", &json!(provider));
        (provider, slot, Vec::new())
    };
    let route = Route {
        provider,
        model: LAUNCH_MODEL.into(),
        mode: "cli".into(),
        reasoning_effort: effort.then(|| "high".into()),
        options: Default::default(),
    };
    let exe = fixture.turn_cli();
    let cache = ProbeCache::new(None);
    let (result, diagnostic) = run_fixture_route(&fixture, exe, customs, &route, &cache).await;
    assert_eq!(
        unrelated.count(),
        1,
        "launch retry must reuse the unrelated cached failure"
    );
    let serialized = diagnostic.to_string();
    for private in [
        LAUNCH_KEY,
        "FIXTURE_CLAUDE_KEY",
        "x-api-key",
        "authorization",
        "anthropic-version",
        "X-Private",
        "private-fixture-header",
        "private-fixture-response",
        &http.base,
    ] {
        assert!(!serialized.contains(private), "{serialized}");
    }
    (result, diagnostic, slot, http.count())
}

async fn run_fixture_route(
    fixture: &Fixture,
    exe: PathBuf,
    customs: Vec<CustomProvider>,
    route: &Route,
    cache: &ProbeCache,
) -> (Result<RunOutcome, AdapterError>, Value) {
    let key = probe_key(&fixture.sys, Some(&exe), &customs);
    let cancel = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let emit = Emit(tx);
    let selection = select_for_launch(
        &fixture.sys,
        Some(exe),
        &customs,
        route,
        &emit,
        &cancel,
        cache,
        &key,
    )
    .await;
    let result = match selection {
        Ok((discovery, selected, timing, _)) => {
            assert_eq!(&selected, route);
            let request = RunRequest {
                ticket: 1,
                job: 1,
                turn: 1,
                agent: "claude".into(),
                prompt: "fixture".into(),
                images: Vec::new(),
                cwd: fixture.data.path().into(),
                route: route.clone(),
                profile: "full".into(),
                writable: true,
                session_id: None,
                bus: None,
            };
            run_selected(
                fixture.sys.clone(),
                customs,
                request,
                Arc::new(LaunchHost),
                emit,
                cancel,
                false,
                discovery,
                selected,
                "danger-full-access",
                timing,
            )
            .await
        }
        Err(error) => Err(error),
    };
    let mut kinds = Vec::new();
    let mut misses = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let sa_engine::adapter::AdapterEvent::Journal { kind, data } = event {
            if kind == "catalog.probe_miss" {
                misses.push(data);
            }
            kinds.push(kind);
        }
    }
    assert_eq!(
        kinds.first().map(String::as_str),
        Some("catalog.probe_miss")
    );
    assert_eq!(misses.len(), 1);
    let diagnostic = misses.pop().unwrap();
    assert_eq!(diagnostic["provider"], route.provider);
    assert_eq!(diagnostic["model"], route.model);
    (result, diagnostic)
}

#[tokio::test]
async fn launch_probe_timeout_then_success_records_both_attempts_and_launches() {
    let (result, event, slot, requests) = launch_probe_fixture(
        vec![HttpReply::Timeout, HttpReply::Model(LAUNCH_MODEL)],
        false,
        false,
    )
    .await;
    assert_eq!(result.unwrap().text, "fixture launched");
    assert_eq!(requests, 2);
    assert_eq!(event["continued"], false);
    let attempts = event["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["reused"], false);
    assert_eq!(attempts[0]["slots"][&slot]["timeout"], true);
    assert!(attempts[0]["slots"][&slot]["elapsed_ms"].as_u64().unwrap() > 0);
    assert_eq!(attempts[1]["slots"][&slot]["http_status"], 200);
    assert_eq!(attempts[1]["slots"][&slot]["model_count"], 1);
}

#[tokio::test]
async fn launch_probe_retries_http_408() {
    let (result, event, slot, requests) = launch_probe_fixture(
        vec![
            HttpReply::Status("408 Request Timeout"),
            HttpReply::Model(LAUNCH_MODEL),
        ],
        false,
        false,
    )
    .await;
    assert_eq!(result.unwrap().text, "fixture launched");
    assert_eq!(requests, 2);
    assert_eq!(event["continued"], false);
    let attempts = event["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["slots"][&slot]["http_status"], 408);
    assert_eq!(attempts[1]["slots"][&slot]["http_status"], 200);
}

#[tokio::test]
async fn launch_probe_two_timeouts_continue_on_the_engine_route() {
    let (result, event, slot, requests) =
        launch_probe_fixture(vec![HttpReply::Timeout], false, false).await;
    assert_eq!(result.unwrap().text, "fixture launched");
    assert_eq!(requests, 2);
    assert_eq!(event["continued"], true);
    let attempts = event["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(
        attempts
            .iter()
            .all(|attempt| attempt["slots"][&slot]["timeout"] == true)
    );
}

#[tokio::test]
async fn launch_probe_definitive_model_misses_keep_the_original_error() {
    for (reply, status, count) in [
        (HttpReply::Model("a-different-model"), 200, json!(1)),
        (HttpReply::Empty, 200, json!(0)),
        (HttpReply::Status("401 Unauthorized"), 401, Value::Null),
        (HttpReply::Status("403 Forbidden"), 403, Value::Null),
        (HttpReply::Status("404 Not Found"), 404, Value::Null),
    ] {
        let (result, event, slot, requests) = launch_probe_fixture(vec![reply], false, false).await;
        let error = result.unwrap_err();
        assert_eq!(error.message, MODEL_MISS);
        assert_eq!(error.code.as_deref(), Some(CODE_ROUTE_PROBE_FAILED));
        assert_eq!(requests, 1);
        assert_eq!(event["continued"], false);
        assert_eq!(event["attempts"][0]["slots"][&slot]["http_status"], status);
        assert_eq!(event["attempts"][0]["slots"][&slot]["model_count"], count);
    }
}

#[tokio::test]
async fn launch_probe_retry_that_becomes_definitive_does_not_continue() {
    let (result, event, slot, requests) = launch_probe_fixture(
        vec![
            HttpReply::Status("503 Service Unavailable"),
            HttpReply::Status("403 Forbidden"),
        ],
        false,
        false,
    )
    .await;
    assert_eq!(result.unwrap_err().message, MODEL_MISS);
    assert_eq!(requests, 2);
    assert_eq!(event["continued"], false);
    assert_eq!(event["attempts"][1]["slots"][&slot]["http_status"], 403);
}

#[tokio::test]
async fn launch_probe_retries_transient_custom_effort_but_keeps_definitive_effort_error() {
    let (result, event, slot, requests) = launch_probe_fixture(
        vec![
            HttpReply::Status("429 Too Many Requests"),
            HttpReply::Status("503 Service Unavailable"),
        ],
        true,
        true,
    )
    .await;
    assert_eq!(result.unwrap().text, "fixture launched");
    assert_eq!(requests, 2);
    assert_eq!(event["continued"], true);
    assert_eq!(event["attempts"][0]["slots"][&slot]["http_status"], 429);
    assert_eq!(event["attempts"][1]["slots"][&slot]["http_status"], 503);

    let (result, event, _, requests) =
        launch_probe_fixture(vec![HttpReply::Model(LAUNCH_MODEL)], true, true).await;
    assert_eq!(result.unwrap_err().message, EFFORT_MISS);
    assert_eq!(requests, 1);
    assert_eq!(event["continued"], false);
}

#[tokio::test]
async fn launch_probe_retries_official_initialize_timeout_but_not_confirmed_logout() {
    let mut fixture = Fixture::new();
    let blocked = fixture.data.path().join("first-init-blocked");
    fixture
        .sys
        .set("FIXTURE_BLOCK_FIRST_INIT", blocked.to_string_lossy());
    let route = Route {
        provider: official_record().id(),
        model: "official-model".into(),
        mode: "cli".into(),
        reasoning_effort: Some("high".into()),
        options: Default::default(),
    };
    let exe = fixture.cli(json!({"loggedIn":true,"apiProvider":"firstParty"}), None);
    let (result, event) =
        run_fixture_route(&fixture, exe, vec![], &route, &ProbeCache::new(None)).await;
    assert!(blocked.exists());
    assert_eq!(result.unwrap().text, "fixture launched");
    assert_eq!(event["continued"], false);
    let attempts = event["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["slots"][OFFICIAL_SLOT]["source"], "fresh");
    assert_eq!(attempts[0]["slots"][OFFICIAL_SLOT]["timeout"], true);
    assert_eq!(attempts[0]["slots"][OFFICIAL_SLOT]["login_verified"], true);
    assert_eq!(attempts[1]["slots"][OFFICIAL_SLOT]["timeout"], false);
    assert_eq!(attempts[1]["slots"][OFFICIAL_SLOT]["model_count"], 1);

    let exe = fixture.cli(json!({"loggedIn":false,"apiProvider":"firstParty"}), None);
    let (result, event) =
        run_fixture_route(&fixture, exe, vec![], &route, &ProbeCache::new(None)).await;
    assert_eq!(result.unwrap_err().message, MODEL_MISS);
    assert_eq!(event["continued"], false);
    let attempts = event["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0]["slots"][OFFICIAL_SLOT]["outcome"],
        "unavailable"
    );
    assert_eq!(attempts[0]["slots"][OFFICIAL_SLOT]["timeout"], false);
    assert_eq!(attempts[0]["slots"][OFFICIAL_SLOT]["login_verified"], false);
}

#[tokio::test]
async fn launch_probe_retries_auth_status_timeout_without_continuing_past_unverified_login() {
    async fn exercise(recovers: bool) {
        let mut fixture = Fixture::new();
        let blocked = fixture.data.path().join("first-auth-blocked");
        if recovers {
            fixture.sys.set("FIXTURE_BLOCK_FIRST_AUTH", blocked.to_string_lossy());
        }
        let exe = fixture.cli(
            json!({"loggedIn":true,"apiProvider":"firstParty"}),
            (!recovers).then_some(blocked.as_path()),
        );
        let route = Route {
            provider: official_record().id(),
            model: "official-model".into(),
            mode: "cli".into(),
            reasoning_effort: Some("high".into()),
            options: Default::default(),
        };
        let (result, event) =
            run_fixture_route(&fixture, exe, vec![], &route, &ProbeCache::new(None)).await;
        assert_eq!(event["continued"], false);
        let attempts = event["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["slots"][OFFICIAL_SLOT]["timeout"], true);
        assert_eq!(attempts[0]["slots"][OFFICIAL_SLOT]["login_verified"], false);
        assert_eq!(attempts[1]["slots"][OFFICIAL_SLOT]["timeout"], !recovers);
        assert_eq!(attempts[1]["slots"][OFFICIAL_SLOT]["login_verified"], recovers);
        if recovers {
            assert!(blocked.exists());
            assert_eq!(result.unwrap().text, "fixture launched");
        } else {
            assert_eq!(result.unwrap_err().message, MODEL_MISS);
            assert!(!fixture.data.path().join("initialized").exists());
        }
    }
    tokio::join!(exercise(true), exercise(false));
}

fn config(base: &str, auth: &str, token: &str) -> Value {
    json!({"env":{"ANTHROPIC_BASE_URL":base,auth:token}})
}

#[tokio::test]
async fn explicitly_logged_out_skips_initialize_and_keeps_custom_sources() {
    let mut fixture = Fixture::new();
    let cli = fixture.cli(json!({"loggedIn":false,"apiProvider":"firstParty"}), None);
    let http = HttpFixture::new(None, false);
    http.release();
    fixture.row(
        "gateway",
        "claude",
        config(&http.base, "ANTHROPIC_API_KEY", "a"),
        "",
    );
    let discovered = discover(&fixture.sys, Some(cli), &CancellationToken::new())
        .await
        .unwrap();
    assert!(!fixture.data.path().join("initialized").exists());
    let official = discovered
        .records
        .iter()
        .find(|r| r.row == "first-party")
        .unwrap();
    assert_eq!(official.reason, "未验证官方登录或模型目录");
    assert!(official.models.is_empty());
    let gateway = discovered
        .records
        .iter()
        .find(|r| r.row == "gateway")
        .unwrap();
    assert!(gateway.reason.is_empty());
    assert_eq!(gateway.models, ["key-a"]);
    assert_eq!(http.count(), 1);
}

#[tokio::test]
async fn unconfirmed_auth_keeps_initialize_fallback_and_unavailable_reason() {
    for status in [json!({}), json!({"loggedIn":true,"apiProvider":"other"})] {
        let mut fixture = Fixture::new();
        let cli = fixture.cli(status, None);
        let official = first_party(&fixture.sys, Some(&cli), &CancellationToken::new()).await;
        assert!(fixture.data.path().join("initialized").exists());
        assert_eq!(official.models, ["official-model"]);
        assert_eq!(official.reason, "未验证官方登录或模型目录");
    }
}

#[tokio::test]
async fn first_party_timeouts_retain_good_rows_and_confirmed_logout_clears_them() {
    async fn exercise(block_status: bool) {
        let mut fixture = Fixture::new();
        // Exercise propagation through CC Switch's official-source alias too.
        fixture.row("official-alias", "claude", json!({}), "official");
        let login = json!({"loggedIn":true,"apiProvider":"firstParty"});
        let cancel = CancellationToken::new();
        let cli = fixture.cli(login.clone(), None);
        let good = discover(&fixture.sys, Some(cli), &cancel).await.unwrap().catalog;
        let source = good["default"]["provider"].clone();
        assert_eq!(good["default"]["model"], "official-model");
        let previous = sa_store::catalog_cache::Entry {value: good, fingerprint: String::new(), fetched_at: 0.0};
        let missing = fixture.data.path().join("unreleased");
        let cli = fixture.cli(login, block_status.then_some(missing.as_path()));
        if !block_status { fixture.sys.set("FIXTURE_BLOCK_INIT", "1"); }
        let mut timed_out = discover(&fixture.sys, Some(cli), &cancel).await.unwrap().catalog;
        let provider = |catalog: &Value| catalog["providers"].as_array().unwrap().iter()
            .find(|p| p["id"] == source).unwrap().clone();
        assert_eq!(provider(&timed_out)["catalogError"], true);
        previous.merge_failed_sources(&mut timed_out, true);
        assert_eq!(provider(&timed_out)["models"][0]["id"], "official-model");
        assert_eq!(timed_out["default"]["model"], "official-model");
        // The same source now explicitly reports loggedIn=false with exit 1.
        std::fs::write(&missing, b"released").unwrap();
        let cli = fixture.cli(json!({"loggedIn":false,"apiProvider":"firstParty"}), None);
        let mut logged_out = discover(&fixture.sys, Some(cli), &cancel).await.unwrap().catalog;
        previous.merge_failed_sources(&mut logged_out, true);
        assert_eq!(provider(&logged_out)["catalogError"], false);
        assert_eq!(provider(&logged_out)["available"], false);
        assert_eq!(provider(&logged_out)["models"], json!([]));
    }
    tokio::join!(exercise(true), exercise(false));
}

#[tokio::test]
async fn first_party_auth_timeout_after_credentials_change_drops_old_account_models() {
    let mut fixture = Fixture::new();
    let credentials = native_file(&fixture.sys).with_file_name(".credentials.json");
    std::fs::create_dir_all(credentials.parent().unwrap()).unwrap();
    std::fs::write(&credentials, br#"{"account":"first"}"#).unwrap();
    let login = json!({"loggedIn":true,"apiProvider":"firstParty"});
    let cli = fixture.cli(login, None);
    let cancel = CancellationToken::new();
    let good = discover(&fixture.sys, Some(cli.clone()), &cancel).await.unwrap().catalog;
    let revision = crate::catalog_revision(&fixture.sys, "claude");
    let id = good["default"]["provider"].clone();
    let source = |cat: &Value| cat["providers"].as_array().unwrap().iter()
        .find(|row| row["id"] == id).unwrap().clone();
    assert!(source(&good).get("sourceIdentity").is_none());
    assert_eq!(source(&good)["models"][0]["id"], "official-model");

    std::fs::write(credentials, br#"{"account":"second-account"}"#).unwrap();
    let current = crate::catalog_revision(&fixture.sys, "claude");
    assert_ne!(revision, current);
    fixture.sys.set("FIXTURE_WAIT", fixture.data.path().join("unreleased").to_string_lossy());
    let mut failed = discover(&fixture.sys, Some(cli), &cancel).await.unwrap().catalog;
    assert_eq!(source(&failed)["catalogError"], true);
    assert!(source(&failed).get("sourceIdentity").is_none());
    let previous = sa_store::catalog_cache::Entry { value: good, fingerprint: revision.clone(), fetched_at: 0.0 };
    previous.merge_failed_sources(&mut failed, revision == current);
    assert_eq!(source(&failed)["models"], json!([]));
    assert_eq!(source(&failed)["available"], false);
    assert_ne!(failed["default"]["model"], "official-model");
}

#[tokio::test]
async fn same_credentials_share_success_and_failure_only_within_one_discovery() {
    for failed in [false, true] {
        let fixture = Fixture::new();
        let http = HttpFixture::new(None, failed);
        let cfg = config(&http.base, "ANTHROPIC_API_KEY", "a");
        for index in 0..6 {
            fixture.row(&format!("gateway-{index}"), "claude", cfg.clone(), "");
        }
        fixture.native(cfg);
        let cancel = CancellationToken::new();
        let probe = discover(&fixture.sys, None, &cancel);
        let release = async {
            http.wait_for(1).await;
            http.release();
        };
        let (discovered, ()) = tokio::join!(probe, release);
        let discovered = discovered.unwrap();
        assert_eq!(
            http.count(),
            1,
            "all overlapping CC/native misses must share one probe"
        );
        for record in discovered.records.iter().filter(|r| !r.base.is_empty()) {
            assert_eq!(record.catalog_error.is_some(), failed);
            if !failed {
                assert_eq!(record.models, ["key-a"]);
            }
        }
        discover(&fixture.sys, None, &cancel).await.unwrap();
        assert_eq!(http.count(), 2, "a later refresh must probe again");
    }
}

#[tokio::test]
async fn endpoint_auth_and_token_keys_progress_independently_without_mixing() {
    let fixture = Fixture::new();
    let first = HttpFixture::new(None, false);
    let second = HttpFixture::new(None, false);
    for (id, base, auth, token) in [
        ("key-a", &first.base, "ANTHROPIC_API_KEY", "a"),
        ("key-b", &first.base, "ANTHROPIC_API_KEY", "b"),
        ("bearer", &first.base, "ANTHROPIC_AUTH_TOKEN", "a"),
        ("other-endpoint", &second.base, "ANTHROPIC_API_KEY", "a"),
    ] {
        fixture.row(id, "claude", config(base, auth, token), "");
    }
    let cancel = CancellationToken::new();
    let (discovered, ()) = tokio::join!(discover(&fixture.sys, None, &cancel), async {
        tokio::join!(first.wait_for(3), second.wait_for(1));
        first.release();
        second.release();
    });
    let discovered = discovered.unwrap();
    assert_eq!((first.count(), second.count()), (3, 1));
    for (id, model) in [
        ("key-a", "key-a"),
        ("key-b", "key-b"),
        ("bearer", "bearer-a"),
        ("other-endpoint", "key-a"),
    ] {
        let record = discovered.records.iter().find(|r| r.row == id).unwrap();
        assert_eq!(record.models, [model]);
        assert_eq!(record.model_info[0]["reasoningEfforts"], json!([]));
    }
}

#[tokio::test]
async fn official_and_gateway_probes_overlap_then_merge_their_own_models() {
    let mut fixture = Fixture::new();
    let marker = fixture.data.path().join("http-reached");
    let cli = fixture.cli(
        json!({"loggedIn":true,"apiProvider":"firstParty"}),
        Some(&marker),
    );
    let http = HttpFixture::new(Some(marker), false);
    http.release();
    fixture.row("official-alias", "claude", json!({}), "official");
    fixture.row(
        "gateway",
        "claude-desktop",
        config(&http.base, "ANTHROPIC_API_KEY", "a"),
        "official",
    );
    let cancel = CancellationToken::new();
    let discovered = tokio::time::timeout(
        Duration::from_secs(3),
        discover(&fixture.sys, Some(cli), &cancel),
    )
    .await
    .expect("HTTP must start while official auth is waiting for it")
    .unwrap();
    assert!(fixture.data.path().join("initialized").exists());
    let official = discovered
        .records
        .iter()
        .find(|r| r.row == "official-alias")
        .unwrap();
    assert!(official.reason.is_empty());
    assert_eq!(official.auth, "sdk-login");
    assert_eq!(official.models, ["official-model"]);
    let gateway = discovered
        .records
        .iter()
        .find(|r| r.row == "gateway")
        .unwrap();
    assert_eq!(gateway.auth, "ANTHROPIC_API_KEY");
    assert_eq!(gateway.models, ["key-a"]);
    assert_eq!(gateway.model_info[0]["reasoningEfforts"], json!([]));
    assert_eq!(http.count(), 1);
}

impl Fixture {
    fn proxy(&self, base: &str, state: Value) {
        let port: i64 = base.rsplit(':').next().unwrap().parse().unwrap();
        let db =
            rusqlite::Connection::open(self.data.path().join(".cc-switch/cc-switch.db")).unwrap();
        db.execute_batch("CREATE TABLE proxy_config(app_type TEXT,listen_address TEXT,listen_port INTEGER,enabled INTEGER)").unwrap();
        db.execute(
            "INSERT INTO proxy_config VALUES ('claude','127.0.0.1',?1,1)",
            [port],
        )
        .unwrap();
        self.proxy_state(state);
    }

    fn proxy_state(&self, state: Value) {
        std::fs::write(
            self.data.path().join(".cc-switch/live-state.json"),
            json!({"version":1,"apps":{"claude":state}}).to_string(),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn aggregation_mode_routes_default_and_prefixed_member_models() {
    let fixture = Fixture::new();
    let members = HttpFixture::new(None, false);
    let listener = HttpFixture::new(None, false);
    members.release();
    listener.release();
    fixture.row("ferry", "claude", config(&members.base, "ANTHROPIC_API_KEY", "f"), "");
    fixture.row("other", "claude", config(&members.base, "ANTHROPIC_API_KEY", "o"), "");
    fixture.native(config(&listener.base, "ANTHROPIC_AUTH_TOKEN", "PROXY_MANAGED"));
    fixture.proxy(
        &listener.base,
        json!({"mode":"proxy","proxy_route":"ferry","stack":{"enabled":true,
            "members":["ferry","other"],"keys":{"api":"other","ferryman":"ferry","gone":"deleted"}}}),
    );
    let discovered = discover(&fixture.sys, None, &CancellationToken::new())
        .await
        .unwrap();
    let gateway = discovered
        .records
        .iter()
        .find(|r| r.app == "native")
        .unwrap();
    assert!(gateway.reason.is_empty());
    assert_eq!(gateway.name, "CC Switch 聚合");
    assert_eq!(
        gateway.models,
        ["bearer-PROXY_MANAGED", "key-f", "ccs-claude-api--key-o"]
    );
    assert_eq!(gateway.preferred, "key-f");
    let labels: Vec<&str> = gateway.model_info.iter().filter_map(|m| m["label"].as_str()).collect();
    assert!(labels.contains(&"key-f（默认路由 · ferry）"));
    assert!(labels.contains(&"key-o（other）"));
    let provider = discovered.catalog["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == json!(gateway.id()))
        .unwrap();
    assert_eq!(provider["available"], true);
}

#[tokio::test]
async fn failed_stack_member_is_only_retried_when_the_gateway_route_needs_it() {
    let fixture = Fixture::new();
    let default = HttpFixture::new(None, false);
    let failed = HttpFixture::new(None, true);
    let listener = HttpFixture::new(None, false);
    for endpoint in [&default, &failed, &listener] {
        endpoint.release();
    }
    fixture.row("default", "claude", config(&default.base, "ANTHROPIC_API_KEY", "default"), "");
    fixture.row("other", "claude", config(&failed.base, "ANTHROPIC_API_KEY", "other"), "");
    fixture.proxy(
        &listener.base,
        json!({"mode":"proxy","proxy_route":"default","stack":{
            "enabled":true,"members":["default","other"],"keys":{"other":"other"}
        }}),
    );
    let provider = configured_record(
        "cc-switch",
        "claude-proxy",
        "CC Switch 路由",
        &config(&listener.base, "ANTHROPIC_AUTH_TOKEN", "PROXY_MANAGED"),
    ).id();
    let cancel = CancellationToken::new();
    let cache = ProbeCache::new(None);
    let key = probe_key(&fixture.sys, None, &[]);
    for (model, expected) in [("key-default", 1), ("key-default", 1), ("ccs-claude-other--key-other", 2)] {
        let route = Route {
            provider: provider.clone(),
            model: model.into(),
            mode: "cli".into(),
            options: Default::default(),
            reasoning_effort: None,
        };
        let probes = Probes::new(&cache, &key, true);
        discover_with(&fixture.sys, None, &cancel, true, Some(&probes), Some(&route), None)
            .await
            .unwrap();
        assert_eq!(failed.count(), expected);
        assert_eq!(default.count(), 1);
        assert_eq!(listener.count(), 1);
    }
}

fn stack_launch_route(
    fixture: &Fixture,
    listener: &HttpFixture,
    member: &HttpFixture,
    default_member: bool,
) -> (Route, String) {
    listener.release();
    member.release();
    let cfg = config(&member.base, "ANTHROPIC_API_KEY", LAUNCH_KEY);
    fixture.row("member", "claude", cfg.clone(), "");
    let default = if default_member { "member" } else { "default" };
    fixture.proxy(
        &listener.base,
        json!({
            "mode":"proxy","proxy_route":default,"stack":{
                "enabled":true,"members":["default","member"],"keys":{"selected":"member"}
            }
        }),
    );
    let provider = configured_record(
        "cc-switch",
        "claude-proxy",
        "CC Switch 路由",
        &config(&listener.base, "ANTHROPIC_AUTH_TOKEN", "PROXY_MANAGED"),
    )
    .id();
    let member_id = configured_record("claude", "member", "member", &cfg).id();
    (
        Route {
            provider,
            model: if default_member { LAUNCH_MODEL.into() } else { stack_id("selected", LAUNCH_MODEL) },
            mode: "cli".into(),
            reasoning_effort: None,
            options: Default::default(),
        },
        probe_slot("provider", &json!(member_id)),
    )
}

#[tokio::test]
async fn launch_probe_keeps_the_stack_members_definitive_answer_when_the_listener_fails() {
    for (replies, expected) in [
        (
            vec![HttpReply::ModelWithLowEffort(LAUNCH_MODEL)],
            EFFORT_MISS,
        ),
        (vec![HttpReply::Model("another-member-model")], MODEL_MISS),
        (
            vec![
                HttpReply::Empty,
                HttpReply::Status("503 Service Unavailable"),
            ],
            MODEL_MISS,
        ),
    ] {
        let fixture = Fixture::new();
        let listener = HttpFixture::new(None, true);
        let member = HttpFixture::scripted(None, replies);
        let (mut route, member_slot) = stack_launch_route(&fixture, &listener, &member, false);
        route.reasoning_effort = Some("high".into());
        let listener_slot = probe_slot("provider", &json!(route.provider));
        let (result, event) = run_fixture_route(
            &fixture,
            fixture.turn_cli(),
            vec![],
            &route,
            &ProbeCache::new(None),
        )
        .await;
        assert_eq!(result.unwrap_err().message, expected);
        assert_eq!(listener.count(), 2);
        assert_eq!(event["continued"], false);
        let attempts = event["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["slots"][&member_slot]["http_status"], 200);
        assert!(
            attempts
                .iter()
                .all(|attempt| attempt["slots"][&listener_slot]["http_status"] == 503)
        );
    }
}

#[tokio::test]
async fn launch_probe_refreshes_the_stale_selected_stack_member() {
    let fixture = Fixture::new();
    let listener = HttpFixture::new(None, false);
    let member = HttpFixture::scripted(
        None,
        vec![
            HttpReply::Model("old-member-model"),
            HttpReply::Model(LAUNCH_MODEL),
        ],
    );
    let (route, member_slot) = stack_launch_route(&fixture, &listener, &member, false);
    let exe = fixture.turn_cli();
    let cache = ProbeCache::new(None);
    let key = probe_key(&fixture.sys, Some(&exe), &[]);
    let probes = Probes::new(&cache, &key, false);
    let initial = discover_with(
        &fixture.sys,
        Some(exe.clone()),
        &CancellationToken::new(),
        true,
        Some(&probes),
        Some(&route),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        select(&initial.catalog, &route).unwrap_err().message,
        MODEL_MISS
    );
    assert_eq!(member.count(), 1);
    // Only the member should be stale. A cached listener would independently
    // trigger the existing full refresh and mask a missing member dependency.
    let listener_slot = probe_slot("provider", &json!(route.provider));
    cache
        .evict_used(&key, &probes.observed(&[&listener_slot]))
        .await;

    let (result, event) = run_fixture_route(&fixture, exe, vec![], &route, &cache).await;
    assert_eq!(result.unwrap().text, "fixture launched");
    assert_eq!(member.count(), 2);
    assert_eq!(event["continued"], false);
    let attempts = event["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["slots"][&listener_slot]["source"], "fresh");
    assert_eq!(attempts[0]["slots"][&member_slot]["source"], "reused");
    assert_eq!(attempts[1]["slots"][&member_slot]["source"], "fresh");
    assert_eq!(attempts[1]["slots"][&member_slot]["http_status"], 200);
}

#[tokio::test]
async fn launch_probe_checks_the_default_stack_member_for_unprefixed_models() {
    for (reply, expected) in [
        (HttpReply::Model("another-member-model"), MODEL_MISS),
        (HttpReply::ModelWithLowEffort(LAUNCH_MODEL), EFFORT_MISS),
    ] {
        let fixture = Fixture::new();
        let listener = HttpFixture::new(None, true);
        let member = HttpFixture::scripted(None, vec![reply]);
        let (mut route, member_slot) = stack_launch_route(&fixture, &listener, &member, true);
        route.reasoning_effort = Some("high".into());
        let (result, event) = run_fixture_route(
            &fixture, fixture.turn_cli(), vec![], &route, &ProbeCache::new(None),
        ).await;
        assert_eq!(result.unwrap_err().message, expected);
        assert_eq!(listener.count(), 2);
        assert_eq!(event["continued"], false);
        let attempts = event["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["slots"][&member_slot]["http_status"], 200);
    }
}

#[tokio::test]
async fn launch_probe_refuses_a_deleted_or_disabled_stack_mapping() {
    for stack in [
        json!({"enabled":true,"members":["default","member"],"keys":{}}),
        json!({"enabled":false,"members":["default","member"],"keys":{"selected":"member"}}),
    ] {
        let fixture = Fixture::new();
        let listener = HttpFixture::scripted(None, vec![
            HttpReply::Model("listener-model"),
            HttpReply::Status("503 Service Unavailable"),
        ]);
        let member = HttpFixture::scripted(None, vec![HttpReply::Model(LAUNCH_MODEL)]);
        let (route, _) = stack_launch_route(&fixture, &listener, &member, false);
        let exe = fixture.turn_cli();
        let admitted = discover(&fixture.sys, Some(exe.clone()), &CancellationToken::new()).await.unwrap();
        assert_eq!(select(&admitted.catalog, &route).unwrap(), route);
        fixture.proxy_state(json!({"mode":"proxy","proxy_route":"default","stack":stack}));

        let (result, event) =
            run_fixture_route(&fixture, exe, vec![], &route, &ProbeCache::new(None)).await;
        assert_eq!(result.unwrap_err().message, MODEL_MISS);
        assert_eq!(listener.count(), 2, "one admission probe and one launch probe");
        assert_eq!(event["continued"], false);
        let attempts = event["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 1);
        let listener_slot = probe_slot("provider", &json!(route.provider));
        assert_eq!(attempts[0]["slots"][&listener_slot]["http_status"], 503);
    }
}

#[tokio::test]
async fn launch_probe_can_continue_for_a_mapped_member_after_transient_failures() {
    for default_member in [false, true] {
        let fixture = Fixture::new();
        let listener = HttpFixture::new(None, true);
        let member = HttpFixture::new(None, true);
        let (route, member_slot) = stack_launch_route(&fixture, &listener, &member, default_member);
        let (result, event) = run_fixture_route(
            &fixture, fixture.turn_cli(), vec![], &route, &ProbeCache::new(None),
        ).await;
        assert_eq!(result.unwrap().text, "fixture launched");
        assert_eq!((listener.count(), member.count()), (2, 2));
        assert_eq!(event["continued"], true);
        let attempts = event["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[1]["slots"][&member_slot]["http_status"], 503);
    }
}

#[tokio::test]
async fn routing_mode_without_native_pointer_adds_listener_source() {
    let fixture = Fixture::new();
    let members = HttpFixture::new(None, false);
    let listener = HttpFixture::new(None, false);
    members.release();
    listener.release();
    fixture.row("ferry", "claude", config(&members.base, "ANTHROPIC_API_KEY", "f"), "");
    fixture.proxy(&listener.base, json!({"mode":"proxy","proxy_route":"ferry"}));
    let discovered = discover(&fixture.sys, None, &CancellationToken::new())
        .await
        .unwrap();
    let gateway = discovered
        .records
        .iter()
        .find(|r| r.app == "cc-switch")
        .unwrap();
    assert!(gateway.reason.is_empty());
    assert_eq!(gateway.name, "CC Switch 路由");
    assert_eq!(gateway.token.as_deref(), Some("PROXY_MANAGED"));
    assert_eq!(gateway.models, ["bearer-PROXY_MANAGED", "key-f"]);
}

#[tokio::test]
async fn direct_mode_ignores_listener() {
    let fixture = Fixture::new();
    let listener = HttpFixture::new(None, false);
    listener.release();
    fixture.proxy(&listener.base, json!({"mode":"direct","proxy_route":"ferry"}));
    let discovered = discover(&fixture.sys, None, &CancellationToken::new())
        .await
        .unwrap();
    assert!(discovered.records.iter().all(|r| r.app != "cc-switch"));
    assert_eq!(listener.count(), 0);
}

#[test]
fn stack_ids_keep_the_one_million_marker_last() {
    assert_eq!(stack_id("api", "m[1M]"), "ccs-claude-api--m[1M]");
    assert_eq!(stack_id("api", "m[1m]"), "ccs-claude-api--m[1M]");
    assert_eq!(stack_id("api", "m"), "ccs-claude-api--m");
}

#[test]
fn routed_models_skip_one_million_twins() {
    let mut rec = Record {
        models: vec!["ccs-claude-api--m[1M]".into()],
        ..Default::default()
    };
    let source = Record {
        name: "api".into(),
        ..Default::default()
    };
    add_routed(&mut rec, stack_id("api", "m"), &source, "m", "api");
    add_routed(&mut rec, stack_id("api", "n"), &source, "n", "api");
    assert_eq!(rec.models, ["ccs-claude-api--m[1M]", "ccs-claude-api--n"]);
    assert_eq!(rec.model_info[0]["label"], "n（api）");
}

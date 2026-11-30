//! Fake harness adapters and helpers for engine tests (the `fixture`,
//! `until` and `gate` helpers of `tests-node/engine*.test.cjs`).

#![allow(dead_code)]

use futures::FutureExt;
use futures::future::BoxFuture;
use sa_engine::adapter::{
    AGENTS, Adapter, AdapterError, AdapterEvent, BusGrant, Catalog, EventSink, RunOutcome,
    RunRequest, TurnHost,
};
use sa_engine::engine::Turn;
use sa_engine::services::Bus;
use sa_engine::{CreateParams, Engine, EngineOptions};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Everything one native turn sees.
#[derive(Clone)]
pub struct Ctx {
    pub name: String,
    pub packet: Value,
    pub req: RunRequest,
    pub host: Arc<dyn TurnHost>,
    pub events: EventSink,
    pub cancel: CancellationToken,
}

impl Ctx {
    /// Historical assertions may inspect the lossless recovery view. Keep
    /// `packet` itself as the real wire view so delivery tests cannot hide bugs.
    pub fn full_packet(&self) -> Value {
        if self.packet["context_delivery"]["mode"] != "delta" {
            return self.packet.clone();
        }
        let reference = &self.packet["full_context"];
        let bytes = std::fs::read(reference["object_path"].as_str().unwrap()).unwrap();
        assert_eq!(bytes.len() as u64, reference["bytes"].as_u64().unwrap());
        assert_eq!(sha(&bytes), reference["sha256"].as_str().unwrap());
        serde_json::from_slice(&bytes).unwrap()
    }

    pub fn emit(&self, kind: &str, data: Value) {
        let _ = self.events.send(AdapterEvent::Journal {
            kind: kind.into(),
            data,
        });
    }
    pub fn depth(&self) -> i64 {
        self.packet["depth"].as_i64().unwrap_or_default()
    }
    pub fn turn(&self) -> i64 {
        self.packet["turn"].as_i64().unwrap_or_default()
    }
    pub fn job(&self) -> i64 {
        self.packet["job"].as_i64().unwrap_or_default()
    }
    pub fn phase(&self) -> Option<&str> {
        self.packet["autonomy"]["phase"].as_str()
    }
    /// The tool-evidence frame of `engine-autonomy.test.cjs`.
    pub fn prove(&self) {
        self.emit(
            "native",
            json!({"type": "tool_result", "callId": "inspect", "status": "completed", "result": "checked fixture"}),
        );
    }
}

/// Records grants and lets tests call the active turn without a transport.
#[derive(Default)]
pub struct FakeBus {
    pub log: Mutex<Vec<String>>,
    active: Mutex<HashMap<String, Weak<Turn>>>,
}

impl Bus for FakeBus {
    fn grant(&self, ticket: i64, job: i64, turn: i64, agent: &str) -> Option<BusGrant> {
        self.log
            .lock()
            .unwrap()
            .push(format!("grant {ticket}/{job}/{turn}/{agent}"));
        Some(BusGrant {
            url: "http://127.0.0.1:1/mcp".into(),
            token: format!("t{job}"),
        })
    }

    fn bind_turn(&self, token: &str, turn: Weak<Turn>) {
        self.active.lock().unwrap().insert(token.to_string(), turn);
    }

    fn revoke(&self, token: &str) {
        self.active.lock().unwrap().remove(token);
        self.log.lock().unwrap().push(format!("revoke {token}"));
    }
}

impl FakeBus {
    pub async fn try_invoke(
        &self,
        ctx: &Ctx,
        tool: &str,
        args: Value,
        key: &str,
    ) -> anyhow::Result<Value> {
        let token = &ctx.req.bus.as_ref().unwrap().token;
        let turn = self
            .active
            .lock()
            .unwrap()
            .get(token)
            .unwrap()
            .upgrade()
            .unwrap();
        turn.orchestrate(tool, &args, key, &ctx.cancel).await
    }

    pub async fn invoke(&self, ctx: &Ctx, tool: &str, args: Value, key: &str) -> Value {
        self.try_invoke(ctx, tool, args, key).await.unwrap()
    }
}

pub type Script =
    Arc<dyn Fn(Ctx) -> BoxFuture<'static, Result<String, AdapterError>> + Send + Sync>;
pub type CatalogFn = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync>;

pub fn script<F, Fut>(f: F) -> Script
where
    F: Fn(Ctx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<String, AdapterError>> + Send + 'static,
{
    Arc::new(move |c| f(c).boxed())
}

pub fn catalog_of(value: Value) -> CatalogFn {
    Arc::new(move || {
        let v = value.clone();
        async move { Ok(v) }.boxed()
    })
}

/// `catalog()` of `engine.test.cjs`.
pub fn t1_catalog() -> Value {
    let route = json!({"provider": "test-local", "model": "default", "mode": "cli"});
    json!({
        "default": route,
        "legacy_defaults": {"user": route},
        "modes": [{"id": "cli", "available": true}],
        "providers": [
            {"id": "test-local", "models": [{"id": "default"}, {"id": "review"}, {"id": "disabled", "available": false}]},
            {"id": "other", "models": [{"id": "foreign"}]}
        ]
    })
}

/// `catalog()` of `engine-autonomy.test.cjs`.
pub fn t2_catalog() -> Value {
    json!({
        "default": {"provider": "source", "mode": "cli", "model": "base"},
        "modes": [{"id": "cli", "available": true}],
        "providers": [
            {"id": "source", "models": [{"id": "base"}, {"id": "second"}, {"id": "removed", "available": false}]},
            {"id": "foreign", "models": [{"id": "elsewhere"}]}
        ]
    })
}

pub struct Call {
    pub name: String,
    pub received_at: f64,
    pub packet: Value,
    pub req: RunRequest,
}

pub struct Shared {
    pub script: Mutex<Script>,
    pub catalog: Mutex<CatalogFn>,
    pub calls: Mutex<Vec<Call>>,
    pub panics: Mutex<Vec<String>>,
}

impl Shared {
    pub fn calls<T>(&self, f: impl Fn(&Call) -> Option<T>) -> Vec<T> {
        self.calls.lock().unwrap().iter().filter_map(f).collect()
    }
    pub fn count(&self, f: impl Fn(&Call) -> bool) -> usize {
        self.calls.lock().unwrap().iter().filter(|c| f(c)).count()
    }
    pub fn set_catalog(&self, c: CatalogFn) {
        *self.catalog.lock().unwrap() = c;
    }
}

struct Fake {
    local: Value,
    probed_options: Arc<Mutex<Value>>,
    original: CatalogFn,
    name: &'static str,
    shared: Arc<Shared>,
}

impl Adapter for Fake {
    fn capabilities(&self, route: Option<&sa_engine::adapter::Route>) -> sa_engine::adapter::AdapterCapabilities {
        let probed = self.probed_options.lock().unwrap();
        let options = route.and_then(|route| probed.get(route.model.as_str()))
            .or_else(|| self.local.get("fixture_options"));
        sa_engine::adapter::AdapterCapabilities {
            mid_turn_input: self.local.get("fixture_mid_turn_input").and_then(Value::as_bool)
                .unwrap_or(matches!(self.name, "codex" | "claude")),
            native_images: matches!(self.name, "codex" | "claude" | "antigravity"),
            options: options.map(|v| serde_json::from_value(v.clone()).unwrap()).unwrap_or_default(),
            ..Default::default()
        }
    }

    fn agent(&self) -> &'static str {
        self.name
    }
    fn catalog_options(&self, route: &sa_engine::adapter::Route, model: &Value) -> Vec<sa_engine::adapter::OptionDescriptor> {
        model.get("fixture_options").map(|v| serde_json::from_value(v.clone()).unwrap())
            .unwrap_or_else(|| self.capabilities(Some(route)).options)
    }
    fn local_catalog(&self) -> Value {
        if Arc::ptr_eq(&self.original, &self.shared.catalog.lock().unwrap()) {
            self.local.clone()
        } else {
            Value::Null
        }
    }
    fn catalog(&self) -> BoxFuture<'static, anyhow::Result<Catalog>> {
        let f = self.shared.catalog.lock().unwrap().clone();
        let probed = self.probed_options.clone();
        async move {
            let value = f().await?;
            *probed.lock().unwrap() = value["fixture_options_by_model"].clone();
            Ok(Catalog { value })
        }.boxed()
    }
    fn run(
        &self,
        req: RunRequest,
        host: Arc<dyn TurnHost>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<RunOutcome, AdapterError>> {
        let received_at = sa_engine::db::now();
        // Scheduled turns end with the JSON envelope; advisor turns are plain text.
        let packet: Value = if req.prompt.starts_with(sa_engine::advice::GUIDE) {
            Value::Null
        } else {
            serde_json::from_str(req.prompt.rsplit('\n').next().unwrap_or("null"))
                .expect("packet JSON")
        };
        let job = packet["job"].clone();
        self.shared.calls.lock().unwrap().push(Call {
            name: self.name.into(),
            received_at,
            packet: packet.clone(),
            req: req.clone(),
        });
        let script = self.shared.script.lock().unwrap().clone();
        let shared = self.shared.clone();
        let ctx = Ctx {
            name: self.name.into(),
            packet,
            req,
            host,
            events,
            cancel,
        };
        async move {
            match AssertUnwindSafe(script(ctx)).catch_unwind().await {
                Ok(Ok(text)) => Ok(RunOutcome {
                    text,
                    session_id: Some(format!("session-{job}")),
                }),
                Ok(Err(e)) => Err(e),
                Err(p) => {
                    let msg = p
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "panic".into());
                    shared.panics.lock().unwrap().push(msg.clone());
                    Err(AdapterError::new(
                        sa_engine::adapter::ErrorClass::Protocol,
                        msg,
                    ))
                }
            }
        }
        .boxed()
    }
}

pub fn adapters(shared: &Arc<Shared>) -> Vec<Arc<dyn Adapter>> {
    adapters_with_local(shared, &t1_catalog())
}

fn adapters_with_local(shared: &Arc<Shared>, local: &Value) -> Vec<Arc<dyn Adapter>> {
    let original = shared.catalog.lock().unwrap().clone();
    AGENTS
        .iter()
        .map(|name| {
            Arc::new(Fake {
                local: local.clone(),
                probed_options: Default::default(),
                original: original.clone(),
                name,
                shared: shared.clone(),
            }) as Arc<dyn Adapter>
        })
        .collect()
}

/// Tests drive admission with `step()`; a long tick keeps the background
/// timer from racing synchronous assertions.
pub fn quiet() -> EngineOptions {
    EngineOptions {
        tick: Duration::from_secs(3600),
        ..Default::default()
    }
}

pub struct Fx {
    local: Value,
    bus_enabled: bool,
    pub engine: Engine,
    pub dir: TempDir,
    pub project: PathBuf,
    pub data: PathBuf,
    pub shared: Arc<Shared>,
    git_slot: tokio::sync::OnceCell<tokio::sync::SemaphorePermit<'static>>,
}

impl Fx {
    pub fn new(s: Script, catalog: Value) -> Self {
        Self::with(s, catalog, quiet())
    }

    pub fn with(s: Script, catalog: Value, opts: EngineOptions) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("superagent-rust-test-")
            .tempdir()
            .unwrap();
        let project = dir.path().join("project");
        let data = dir.path().join("state");
        std::fs::create_dir_all(&project).unwrap();
        let shared = Arc::new(Shared {
            script: Mutex::new(s),
            catalog: Mutex::new(catalog_of(catalog.clone())),
            calls: Mutex::new(vec![]),
            panics: Mutex::new(vec![]),
        });
        let bus_enabled = opts.bus.is_some();
        let engine = Engine::open(&data, adapters_with_local(&shared, &catalog), opts).unwrap();
        Self {
            local: catalog,
            bus_enabled,
            engine,
            dir,
            project,
            data,
            shared,
            git_slot: Default::default(),
        }
    }

    /// Bound competing repositories before their timed admissions. All turns,
    /// clients and restarts of this journal share the same permit.
    pub async fn reserve_git_fixture(&self) {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        self.git_slot
            .get_or_init(|| async { SLOTS.acquire().await.unwrap() })
            .await;
    }

    /// Close and reopen the same journal (a restart).
    pub async fn restart(&mut self, opts: EngineOptions) {
        self.engine.close().await;
        // A real bus needs the fixture's data directory before it can bind.
        self.bus_enabled = opts.bus.is_some();
        if self.bus_enabled {
            self.reserve_git_fixture().await;
        }
        self.engine = Engine::open(&self.data, adapters_with_local(&self.shared, &self.local), opts).unwrap();
    }

    pub async fn create(&self, params: CreateParams) -> i64 {
        if self.bus_enabled {
            self.reserve_git_fixture().await;
        }
        self.engine.create(params).await.unwrap()
    }

    /// `begin(f, fields)`: lead codex by default, then `start()`.
    pub async fn begin(&self, params: CreateParams) -> i64 {
        let id = self.create(params).await;
        self.engine.start().unwrap();
        id
    }

    pub fn params(&self) -> CreateParams {
        CreateParams::new("fixture", &self.project).lead("codex")
    }

    pub async fn until(&self, cond: impl Fn() -> bool) {
        until(&self.engine, &self.shared, Duration::from_secs(60), cond).await
    }

    pub async fn finish(&self, ticket: i64, state: &str) {
        self.until(|| root_state(&self.engine, ticket) == state)
            .await
    }

    pub fn all(&self, sql: &str) -> Vec<Map<String, Value>> {
        all(&self.engine, sql)
    }

    pub fn int(&self, sql: &str) -> i64 {
        self.engine.db().with(|q| q.int(sql, &[])).unwrap()
    }
}

pub async fn until(engine: &Engine, shared: &Shared, limit: Duration, cond: impl Fn() -> bool) {
    let end = tokio::time::Instant::now() + limit;
    loop {
        if cond() {
            return;
        }
        if let Some(p) = shared.panics.lock().unwrap().first() {
            panic!("adapter assertion failed: {p}");
        }
        if let Some(f) = engine.fault() {
            panic!("engine fault: {f}");
        }
        if tokio::time::Instant::now() >= end {
            break;
        }
        engine.step();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "timed out {:?}",
        all(engine, "SELECT id,turn,state,result FROM jobs")
    );
}

pub fn all(engine: &Engine, sql: &str) -> Vec<Map<String, Value>> {
    engine.db().with(|q| q.all(sql, &[])).unwrap()
}

pub fn root_state(engine: &Engine, ticket: i64) -> String {
    engine
        .root(ticket)
        .map(|r| r["state"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

pub fn wire(tag: &str, v: Value) -> String {
    format!("{tag} {}", serde_json::to_string(&v).unwrap())
}

/// `send(x)` of `engine.test.cjs`.
pub fn send(extra: Value) -> String {
    let mut base =
        json!({"id": "peer", "to": "deepseek", "body": "核对  \r\n\t🧭", "write": false});
    if let (Value::Object(b), Value::Object(e)) = (&mut base, extra) {
        for (k, v) in e {
            b.insert(k, v);
        }
    }
    wire("SA_SEND", base)
}

pub fn sha(text: impl AsRef<[u8]>) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_ref()))
}

/// A one-shot latch that many tasks can await.
#[derive(Clone)]
pub struct Gate(watch::Sender<bool>, watch::Receiver<bool>);

impl Gate {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self(tx, rx)
    }
    pub fn open(&self) {
        let _ = self.0.send(true);
    }
    pub fn is_open(&self) -> bool {
        *self.1.borrow()
    }
    pub async fn wait(&self) {
        let mut rx = self.1.clone();
        let _ = rx.wait_for(|v| *v).await;
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

pub fn payloads(fx: &Fx, sql: &str) -> Vec<Value> {
    fx.all(sql)
        .iter()
        .map(|r| serde_json::from_str(r["payload"].as_str().unwrap()).unwrap())
        .collect()
}

pub fn project_file(project: &Path, name: &str, bytes: &[u8]) {
    std::fs::write(project.join(name), bytes).unwrap();
}

pub fn git(path: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@localhost",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=",
        ])
        .args(arguments)
        .current_dir(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

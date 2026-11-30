//! Claude Code adapter (port of `runtime/adapters/claude.cjs`, spec §7.3).

use crate::catalog::ModelListProbe;
use crate::common::{
    EFFORT_PROBE_MISS, MODEL_PROBE_MISS,
    Emit, cc_rows, endpoint, fingerprint, local_host, modes, probe_failed, read_json, read_json_or,
    route_gone, scope, select, session_mismatch,
};
use crate::custom::{self, CustomProvider, Registry};
use crate::probe_cache::{
    CACHED_FAILURE, DiscoveryTiming, ModelProbeResult, ProbeCache, ProbeKey, ProbeUse, Probes, Stamp,
    TurnTiming, config_digest, custom_probe_slot, file_stamp, probe_slot, refresh_custom,
    safe_models, supplement_efforts,
};
use crate::proc::{Proc, cancelled, capture, start, stream};
use crate::sys::Sys;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared, join_all};
use regex::Regex;
use sa_engine::adapter::{
    Adapter, AdapterCapabilities, AdapterError, OptionDescriptor, OptionKind, Catalog, ErrorClass, EventSink, Route, RunOutcome, RunRequest, TurnHost,
};
use sa_engine::resilience::CODE_ROUTE_PROBE_FAILED;
use sa_engine::resilience::classify::{
    MAX_QUOTA_RESET, classified, classify_text, claude_api_retry, from_http_status, quota,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

static DEFAULT_MODEL_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ANTHROPIC_DEFAULT_\w+_MODEL$").expect("valid regex"));

pub struct Claude {
    sys: Sys,
    registry: Registry,
    efficiency: sa_store::efficiency::Shared,
    probes: ProbeCache,
}

impl Claude {
    pub fn new(sys: Sys) -> Self {
        Self::with_registry(sys, custom::registry(vec![]))
    }

    pub fn with_registry(sys: Sys, registry: Registry) -> Self {
        Self::with_efficiency(
            sys,
            registry,
            sa_store::efficiency::shared(Default::default()),
        )
    }

    pub fn with_efficiency(
        sys: Sys,
        registry: Registry,
        efficiency: sa_store::efficiency::Shared,
    ) -> Self {
        let probes = ProbeCache::new(sys.data_dir.as_deref());
        Self { sys, registry, efficiency, probes }
    }

    fn cached_xhigh(&self, route: &Route) -> Option<bool> {
        let customs = custom::snapshot(&self.registry, "claude");
        let exe = executable(&self.sys);
        let key = probe_key(&self.sys, exe.as_deref(), &customs);
        let probes = Probes::new(&self.probes, &key, true);
        // Resolve aliases and gateway members exactly as in the published catalog.
        // Offline discovery only reads local configuration and completed probes.
        let cached = async {
            let mut d = discover_with(
                &self.sys, exe, &CancellationToken::new(), false, Some(&probes), Some(route), None,
            ).await.ok()?;
            if customs.iter().any(|provider| provider.route_id() == route.provider) {
                let _ = custom::refresh_with(&mut d.catalog, &customs, &self.sys, Some(route), |provider| {
                    std::future::ready(probes.read(&custom_probe_slot(&provider.route_id()))
                        .map(|models| (models, None)).ok_or_else(|| anyhow::anyhow!(CACHED_FAILURE)))
                }).await;
            }
            let provider = d.catalog["providers"].as_array()?.iter().find(|p| p["id"] == route.provider)?;
            let model = provider["models"].as_array()?.iter().find(|m| m["id"] == route.model)?;
            model_xhigh(model)
        };
        cached.now_or_never().flatten()
    }

    fn ultracode_options(&self, xhigh: impl FnOnce() -> Option<bool>) -> Vec<OptionDescriptor> {
        let disabled = self.sys.get("CLAUDE_CODE_DISABLE_WORKFLOWS").is_some_and(|value| {
            ["1", "true", "yes", "on"].iter().any(|flag| value.trim().eq_ignore_ascii_case(flag))
        });
        vec![OptionDescriptor {
            key: "ultracode".into(),
            label: "Ultracode".into(),
            kind: OptionKind::Bool {
                default: false,
                can_enable: if disabled { Some(false) } else { xhigh() },
            },
        }]
    }
}

fn model_xhigh(model: &Value) -> Option<bool> {
    Some(model["reasoningEfforts"].as_array()?.iter().any(|level| level == "xhigh"))
}

pub(crate) fn native_file(sys: &Sys) -> PathBuf {
    sys.var("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| sys.home.join(".claude"))
        .join("settings.json")
}

/// `executable()` (CL:24-31).
pub fn executable(sys: &Sys) -> Option<PathBuf> {
    if let Some(cli) = sys.which(if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    }) {
        return Some(cli);
    }
    let shim = sys.which("claude.cmd")?;
    let npm = shim
        .parent()?
        .join("node_modules/@anthropic-ai/claude-code/bin/claude.exe");
    npm.is_file().then_some(npm)
}

fn probe_key(sys: &Sys, exe: Option<&Path>, customs: &[CustomProvider]) -> ProbeKey {
    let native = native_file(sys);
    let cc = sys.home.join(".cc-switch");
    let config = [
        native.clone(),
        cc.join("settings.json"),
        cc.join("live-state.json"),
        sys.platform_dir().join("claude-route.json"),
    ].map(|path| config_digest(&path));
    let mut env = sys.clone();
    // This preference is consumed by the turn launcher after model discovery.
    env.remove("SUPERAGENT_CLAUDE_CACHE_TTL");
    ProbeKey::new("claude", &env, exe, json!([
        crate::revision::fingerprint(&crate::revision::watch_paths(sys, "claude")),
        config, customs,
        file_stamp(&native.with_file_name(".credentials.json")),
    ]))
}

fn api_base(base: &str) -> String {
    custom::anthropic_root(base)
}

/// `officialEnv()` (CL:33-51): first-party login without gateway overrides.
fn official_env(sys: &Sys) -> Sys {
    let mut env = sys.clone();
    if env.var("ANTHROPIC_BASE_URL").is_some() {
        env.remove("ANTHROPIC_API_KEY");
        env.remove("ANTHROPIC_AUTH_TOKEN");
    }
    for k in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_CUSTOM_HEADERS",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        env.remove(k);
    }
    let native = read_json_or(&native_file(sys));
    let native = &native["env"];
    if native["ANTHROPIC_BASE_URL"]
        .as_str()
        .is_none_or(str::is_empty)
    {
        for k in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
            if let Some(v) = native[k].as_str().filter(|v| !v.is_empty()) {
                env.set(k, v);
            }
        }
    }
    env
}

/// One provider record (CL:102-160). `token` never leaves the adapter.
#[derive(Clone, Debug, Default)]
struct Record {
    app: String,
    row: String,
    name: String,
    base: String,
    auth: String,
    token: Option<String>,
    models: Vec<String>,
    model_info: Vec<Value>,
    catalog_error: Option<String>,
    catalog_timeout: bool,
    official_login_verified: bool,
    catalog_fallback: bool,
    preferred: String,
    reason: String,
    cache_settings: Value,
    probe_slot: Option<String>,
    routed_slots: HashMap<String, String>,
    inferred_efforts: HashSet<String>,
}

impl Record {
    fn id(&self) -> String {
        fingerprint(
            "ccs-",
            &[
                json!(self.app),
                json!(self.row),
                json!(self.base),
                json!(self.auth),
            ],
        )
    }
    fn route(&self) -> Value {
        let model = if self.models.contains(&self.preferred) {
            self.preferred.clone()
        } else {
            self.models.first().cloned().unwrap_or_default()
        };
        json!({"provider": self.id(), "model": model, "mode": "cli"})
    }
    fn same(&self, other: &Record) -> bool {
        self.app == other.app
            && self.row == other.row
            && self.base == other.base
            && self.auth == other.auth
    }
}

const OFFICIAL_SLOT: &str = "native:official";

fn official_record() -> Record {
    Record {
        app: "native".into(),
        row: "first-party".into(),
        name: "官方账号".into(),
        auth: "sdk-login".into(),
        probe_slot: Some(OFFICIAL_SLOT.into()),
        reason: "未验证官方登录或模型目录".into(),
        ..Default::default()
    }
}

/// `firstParty(exe)` (CL:52-101).
async fn first_party(sys: &Sys, exe: Option<&PathBuf>, cancel: &CancellationToken) -> Record {
    let mut rec = official_record();
    let Some(exe) = exe else { return rec };
    let env = official_env(sys);
    let flags = ["--safe-mode", "--setting-sources", ""].map(String::from);
    let mut status_args = flags.to_vec();
    status_args.extend(["auth", "status"].map(String::from));
    rec.catalog_error = Some("官方登录状态探测失败".into());
    let (out, status_code) = match crate::proc::capture_status::<true>(
        exe,
        &status_args,
        &sys.temp,
        &env,
        "",
        Duration::from_secs(8),
        cancel,
    )
    .await
    {
        Ok(status) => status,
        Err(error) => {
            rec.catalog_timeout = error.code.as_deref() == Some("probe:timeout");
            return rec;
        }
    };
    let Ok(status) = serde_json::from_str::<Value>(&out) else {
        return rec;
    };
    let logged_in = status["loggedIn"] == true && status["apiProvider"] == "firstParty";
    if status["loggedIn"] == false {
        rec.catalog_error = None;
        return rec;
    }
    if status_code != 0 {
        return rec;
    }
    rec.official_login_verified = logged_in;
    rec.catalog_error = Some("官方模型目录初始化失败".into());
    let msg = format!(
        "{}\n",
        json!({"type": "control_request", "request_id": "catalog", "request": {"subtype": "initialize"}})
    );
    let mut args = flags.to_vec();
    args.extend(
        [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--strict-mcp-config",
            "--tools",
            "",
            "--no-session-persistence",
        ]
        .map(String::from),
    );
    let buf = match capture(
        exe,
        &args,
        &sys.temp,
        &env,
        &msg,
        Duration::from_secs(8),
        cancel,
    )
    .await
    {
        Ok(buf) => buf,
        Err(error) => {
            rec.catalog_timeout = error.code.as_deref() == Some("probe:timeout");
            return rec;
        }
    };
    for line in buf.trim().lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let r = &v["response"];
        if r["request_id"] == json!("catalog")
            && r["subtype"] == json!("success")
            && r["response"]["models"].is_array()
        {
            rec.catalog_error = None;
            rec.models = r["response"]["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    m["value"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .collect();
            rec.model_info = r["response"]["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(crate::catalog::model)
                .collect();
        }
    }
    if logged_in && !rec.models.is_empty() {
        rec.reason.clear();
    }
    rec
}

#[derive(Serialize, Deserialize)]
struct OfficialModels {
    available: bool,
    models: Vec<String>,
    model_info: Vec<Value>,
}

async fn discover_official(
    sys: &Sys,
    exe: Option<&PathBuf>,
    cancel: &CancellationToken,
    probes: Option<&Probes<'_>>,
    optional: bool,
    launch: Option<&LaunchProbes>,
) -> Record {
    let Some(probes) = probes else {
        return first_party(sys, exe, cancel).await;
    };
    if let Some(models) = probes.read::<OfficialModels>(OFFICIAL_SLOT) {
        if let Some(launch) = launch {
            let outcome = if models.available {
                "ok"
            } else {
                "unavailable"
            };
            launch.record_cached(OFFICIAL_SLOT, outcome, Some(models.models.len()));
        }
        let mut record = official_record();
        if models.available {
            record.reason.clear();
        }
        record.models = models.models;
        record.model_info = models.model_info;
        return record;
    }
    if exe.is_none() {
        return official_record();
    }
    if probes.failure_is_fresh(OFFICIAL_SLOT, optional) {
        if let Some(launch) = launch {
            launch.record_cached(OFFICIAL_SLOT, "skipped_failure", None);
        }
        let mut record = official_record();
        record.catalog_error = Some(CACHED_FAILURE.into());
        return record;
    }
    let started = probes.start();
    let clock = Instant::now();
    let record = first_party(sys, exe, cancel).await;
    if let Some(launch) = launch {
        let outcome = if record.catalog_error.is_some() {
            "failed"
        } else if record.reason.is_empty() {
            "ok"
        } else {
            "unavailable"
        };
        launch.observe(
            OFFICIAL_SLOT,
            SlotObservation {
                source: "fresh",
                outcome,
                login_verified: Some(record.official_login_verified),
                probe: ModelListProbe {
                    timeout: record.catalog_timeout,
                    elapsed_ms: clock.elapsed().as_millis(),
                    model_count: record
                        .catalog_error
                        .is_none()
                        .then_some(record.models.len()),
                    ..Default::default()
                },
            },
        );
    }
    if !cancel.is_cancelled() {
        let models = record.catalog_error.is_none().then(|| OfficialModels {
            available: record.reason.is_empty(),
            models: record.models.clone(),
            model_info: safe_models(&json!(record.model_info)),
        });
        probes.record(OFFICIAL_SLOT, started, models.as_ref());
    }
    record
}

#[derive(Clone)]
struct ModelProbeOutput {
    started: Stamp,
    result: Result<ModelProbeResult, String>,
    observation: ModelListProbe,
}

type ModelProbe = Shared<BoxFuture<'static, ModelProbeOutput>>;
type ModelCache = AsyncMutex<HashMap<(String, String, String), ModelProbe>>;

#[derive(Clone, Serialize)]
struct SlotObservation {
    source: &'static str,
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    login_verified: Option<bool>,
    #[serde(flatten)]
    probe: ModelListProbe,
}

#[derive(Default)]
struct LaunchProbes(Mutex<HashMap<String, SlotObservation>>);

impl LaunchProbes {
    fn observe(&self, slot: &str, observation: SlotObservation) {
        self.0.lock().unwrap().insert(slot.into(), observation);
    }

    fn record(
        &self,
        slot: &str,
        source: &'static str,
        outcome: &'static str,
        probe: ModelListProbe,
    ) {
        self.observe(
            slot,
            SlotObservation {
                source,
                outcome,
                login_verified: None,
                probe,
            },
        );
    }

    fn model_list<E>(
        &self,
        slot: &str,
        result: &Result<ModelProbeResult, E>,
        probe: ModelListProbe,
    ) {
        let ok = result.as_ref().is_ok_and(|(_, error)| error.is_none());
        self.record(slot, "fresh", if ok { "ok" } else { "failed" }, probe);
    }

    fn record_cached(&self, slot: &str, outcome: &'static str, model_count: Option<usize>) {
        self.record(
            slot,
            "reused",
            outcome,
            ModelListProbe {
                model_count,
                ..Default::default()
            },
        );
    }

    fn relevant(&self, slots: &[&str]) -> std::collections::BTreeMap<String, SlotObservation> {
        let observed = self.0.lock().unwrap();
        slots
            .iter()
            .filter_map(|&slot| Some((slot.into(), observed.get(slot)?.clone())))
            .collect()
    }
}

struct DiscoveryProbes<'a> {
    http: ModelCache,
    online: bool,
    reusable: Option<&'a Probes<'a>>,
    selected: Option<&'a Route>,
    routed_member: Option<&'a str>,
    launch: Option<&'a LaunchProbes>,
}

impl DiscoveryProbes<'_> {
    async fn models(
        &self,
        url: String,
        auth: &str,
        token: String,
        slot: &str,
        optional: bool,
        cancel: &CancellationToken,
    ) -> Result<ModelProbeResult, String> {
        if let Some(models) = self
            .reusable
            .and_then(|cache| cache.read::<Vec<Value>>(slot))
        {
            if let Some(launch) = self.launch {
                launch.record_cached(slot, "ok", Some(models.len()));
            }
            return Ok((models, None));
        }
        if !self.online
            || self
                .reusable
                .is_some_and(|cache| cache.failure_is_fresh(slot, optional))
        {
            if let Some(launch) = self.launch {
                launch.record_cached(slot, "skipped_failure", None);
            }
            return Err(CACHED_FAILURE.into());
        }
        let auth = auth.to_string();
        let key = (url.clone(), auth.clone(), token.clone());
        let probe = {
            let mut pending = self.http.lock().await;
            pending
                .entry(key)
                .or_insert_with(|| {
                    let cancel = cancel.clone();
                    let started = self.reusable.map_or_else(Stamp::now, Probes::start);
                    async move {
                        let mut headers = if auth == "ANTHROPIC_API_KEY" {
                            vec![("x-api-key".to_string(), token)]
                        } else {
                            vec![("Authorization".to_string(), format!("Bearer {token}"))]
                        };
                        headers.push(("anthropic-version".into(), "2023-06-01".into()));
                        let mut observation = ModelListProbe::default();
                        let result = crate::catalog::fetch_observed(
                            &url,
                            &headers,
                            &cancel,
                            &mut observation,
                        )
                        .await
                        .map_err(|error| error.to_string());
                        ModelProbeOutput {
                            started,
                            result,
                            observation,
                        }
                    }
                    .boxed()
                    .shared()
                })
                .clone()
        };
        let ModelProbeOutput {
            started,
            result,
            observation,
        } = probe.await;
        if let Some(launch) = self.launch {
            launch.model_list(slot, &result, observation);
        }
        if let Some(probes) = self.reusable
            && !cancel.is_cancelled()
        {
            let models = result
                .as_ref()
                .ok()
                .filter(|(_, error)| error.is_none())
                .map(|(models, _)| safe_models(&json!(models)));
            probes.record(slot, started, models.as_ref());
        }
        result
    }
}

fn configured_record(app: &str, id: &str, name: &str, cfg: &Value) -> Record {
    let env = &cfg["env"];
    let base = env["ANTHROPIC_BASE_URL"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string();
    let auth = if env["ANTHROPIC_AUTH_TOKEN"]
        .as_str()
        .is_some_and(|t| !t.is_empty())
    {
        "ANTHROPIC_AUTH_TOKEN"
    } else {
        "ANTHROPIC_API_KEY"
    };
    let preferred = cfg["model"]
        .as_str()
        .filter(|m| !m.is_empty())
        .or_else(|| env["ANTHROPIC_MODEL"].as_str())
        .unwrap_or_default()
        .to_string();
    Record {
        app: app.into(),
        row: id.into(),
        name: name.into(),
        base,
        auth: auth.into(),
        token: env[auth].as_str().map(str::to_string),
        preferred,
        cache_settings: crate::cache_policy::selected_settings(cfg),
        ..Default::default()
    }
}

/// `makeRecord(app, id, name, cfg, meta, cache)` (CL:102-160).
async fn make_record(
    mut rec: Record,
    cfg: &Value,
    meta: &Value,
    cache: Option<&DiscoveryProbes<'_>>,
    cancel: &CancellationToken,
) -> Record {
    let env = &cfg["env"];
    let attempt: anyhow::Result<()> = async {
        endpoint(&rec.base)?;
        let token = rec
            .token
            .clone()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow::anyhow!("缺少配对凭据"))?;
        if meta["apiFormat"]
            .as_str()
            .is_some_and(|f| !f.is_empty() && f != "anthropic")
        {
            anyhow::bail!("不兼容的供应商协议");
        }
        let mut entries: Vec<String> = vec![rec.preferred.clone()];
        for (k, v) in env.as_object().into_iter().flatten() {
            if (k == "ANTHROPIC_MODEL" || DEFAULT_MODEL_KEY.is_match(k))
                && let Some(s) = v.as_str()
            {
                entries.push(s.to_string());
            }
        }
        for r in meta["claudeDesktopModelRoutes"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, r)| r)
        {
            if let Some(m) = r["model"].as_str() {
                entries.push(m.to_string());
            }
        }
        let mut seen = HashSet::new();
        rec.models = entries
            .into_iter()
            .filter(|v| !v.is_empty() && v.encode_utf16().count() < 200 && seen.insert(v.clone()))
            .collect();
        if let Some(cache) = cache {
            let url = format!("{}/v1/models?limit=1000", api_base(&rec.base));
            let provider = rec.id();
            let slot = probe_slot("provider", &json!(provider));
            let optional = cache.selected.is_some_and(|route| {
                route.provider != provider
                    && !(rec.app == "claude" && cache.routed_member == Some(rec.row.as_str()))
            });
            let result = cache.models(url, &rec.auth, token, &slot, optional, cancel).await;
            rec.probe_slot = Some(slot);
            match result {
                Ok((discovered, fallback)) => {
                    rec.catalog_fallback = fallback.is_some();
                    rec.catalog_error = fallback;
                    rec.model_info = discovered.clone();
                    for m in discovered {
                        if let Some(id) = m["id"].as_str()
                            && !rec.models.iter().any(|m| m == id)
                        {
                            rec.models.push(id.to_string());
                        }
                    }
                }
                Err(error) => rec.catalog_error = Some(error),
            }
        }
        if rec.models.is_empty() {
            anyhow::bail!("没有可用模型");
        }
        Ok(())
    }
    .await;
    if attempt.is_err() {
        rec.reason = "端点、凭据、协议或模型不可用".into();
    }
    rec
}

struct Discovery {
    exe: Option<PathBuf>,
    records: Vec<Record>,
    catalog: Value,
    selected_member_slot: Option<String>,
    selected_member_check: Option<MemberCatalogCheck>,
    gateway_mapping_missing: bool,
}

impl Discovery {
    fn primary_slot(&self, provider: &str) -> Option<&str> {
        self.records
            .iter()
            .find(|record| record.id() == provider)?
            .probe_slot
            .as_deref()
    }

    fn route_slots(&self, route: &Route) -> Vec<&str> {
        let Some(record) = self.records.iter().find(|record| record.id() == route.provider)
        else { return Vec::new() };
        let mut slots: Vec<_> = record.probe_slot.as_deref().into_iter().collect();
        if let Some(slot) = record.routed_slots.get(&route.model) {
            slots.push(slot);
        }
        if route.reasoning_effort.is_some() && record.inferred_efforts.contains(&route.model)
            && !slots.contains(&OFFICIAL_SLOT)
        {
            slots.push(OFFICIAL_SLOT);
        }
        slots
    }
}

async fn refresh_launch_custom(
    catalog: &mut Value,
    customs: &[CustomProvider],
    sys: &Sys,
    cancel: &CancellationToken,
    probes: &Probes<'_>,
    route: &Route,
    launch: &LaunchProbes,
) -> Option<Route> {
    custom::refresh_with(catalog, customs, sys, Some(route), |provider| async move {
        let id = provider.route_id();
        let slot = custom_probe_slot(&id);
        let mut fresh = false;
        let mut observation = ModelListProbe::default();
        let result = probes
            .fetch_models(&slot, route.provider != id, cancel, async {
                fresh = true;
                custom::probe_catalog_observed(provider, sys, cancel, &mut observation).await
            })
            .await;
        if fresh {
            launch.model_list(&slot, &result, observation);
        } else if let Ok((models, _)) = &result {
            launch.record_cached(&slot, "ok", Some(models.len()));
        } else {
            launch.record_cached(&slot, "skipped_failure", None);
        }
        result
    })
    .await
}

/// CC Switch model id that its aggregation ("Stack") mode routes to one member.
const STACK_PREFIX: &str = "ccs-claude-";

/// CC Switch routing or aggregation mode for Claude Code. Requests go to its
/// local listener with a placeholder key; unprefixed models reach the default
/// member and `ccs-claude-<key>--<model>` reaches the member that owns `key`,
/// even when that model is not in the listener's published catalog.
/// [CC Switch `mode/stack.rs`](https://github.com/farion1231/cc-switch/blob/main/src-tauri/src/mode/stack.rs)
struct Gateway {
    base: String,
    route: String,
    /// `(key, provider row)` in membership order; empty in routing-only mode.
    members: Vec<(String, String)>,
}

impl Gateway {
    fn member_for_model<'a>(&'a self, model: &'a str) -> Option<(&'a str, &'a str)> {
        if let Some(model) = model.strip_prefix(STACK_PREFIX) {
            let (key, upstream) = model.split_once("--")?;
            let (_, row) = self.members.iter().find(|(known, _)| known == key)?;
            (!upstream.is_empty()).then_some((row.as_str(), upstream))
        } else {
            (!self.route.is_empty()).then_some((self.route.as_str(), model))
        }
    }
}

fn gateway(sys: &Sys, state: &Value) -> Option<Gateway> {
    if state["mode"].as_str() != Some("proxy") {
        return None;
    }
    let base = crate::common::cc_proxy(sys, "claude").ok().flatten()?;
    let route = state["proxy_route"].as_str().unwrap_or_default().to_string();
    let stack = &state["stack"];
    let mut members = vec![];
    if stack["enabled"] == json!(true) {
        let listed: Vec<&str> = stack["members"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for (key, row) in stack["keys"].as_object().into_iter().flatten() {
            if let Some(row) = row.as_str().filter(|r| listed.contains(r))
                && !key.is_empty()
                && !key.contains("--")
            {
                members.push((key.clone(), row.to_string()));
            }
        }
        members.sort_by_key(|(_, row)| listed.iter().position(|m| m == row));
    }
    Some(Gateway {
        base,
        route,
        members,
    })
}

fn stack_id(key: &str, model: &str) -> String {
    match model
        .strip_suffix("[1M]")
        .or_else(|| model.strip_suffix("[1m]"))
    {
        Some(bare) => format!("{STACK_PREFIX}{key}--{bare}[1M]"),
        None => format!("{STACK_PREFIX}{key}--{model}"),
    }
}

// CC Switch sends both variants to the same member model.
fn strip_context_suffix(model: &str) -> &str {
    model
        .strip_suffix("[1M]")
        .or_else(|| model.strip_suffix("[1m]"))
        .unwrap_or(model)
}

fn add_routed(rec: &mut Record, id: String, source: &Record, model: &str, tag: &str) {
    if rec
        .models
        .iter()
        .any(|m| strip_context_suffix(m) == strip_context_suffix(&id))
        || id.encode_utf16().count() >= 200
    {
        return;
    }
    let mut info = source
        .model_info
        .iter()
        .find(|m| m["id"] == model)
        .cloned()
        .unwrap_or_else(|| json!({"id": model, "label": model}));
    let label = info["label"].as_str().unwrap_or(model).to_string();
    info["id"] = json!(id);
    info["label"] = json!(format!("{label}（{tag}）"));
    if let Some(slot) = &source.probe_slot {
        rec.routed_slots.insert(id.clone(), slot.clone());
    }
    rec.models.push(id);
    rec.model_info.push(info);
}

#[derive(Clone, Copy)]
enum MemberCatalogCheck {
    Listed,
    MissingModel,
    UnsupportedEffort,
    UndeclaredEffort,
}

impl MemberCatalogCheck {
    fn miss(self, selection_confirmed: bool) -> Option<&'static str> {
        match self {
            Self::MissingModel => Some(MODEL_PROBE_MISS),
            Self::UnsupportedEffort => Some(EFFORT_PROBE_MISS),
            Self::UndeclaredEffort if !selection_confirmed => Some(EFFORT_PROBE_MISS),
            _ => None,
        }
    }
}

fn check_member_catalog(
    member: &Record,
    upstream: &str,
    effort: Option<&str>,
    launch: &LaunchProbes,
) -> Option<MemberCatalogCheck> {
    let slot = member.probe_slot.as_ref()?;
    let observed = launch.0.lock().unwrap();
    let observation = observed.get(slot)?;
    let probe = &observation.probe;
    if probe.http_refused() || (probe.complete && probe.model_count == Some(0)) {
        return Some(MemberCatalogCheck::MissingModel);
    }
    if member.catalog_error.is_some() {
        return None;
    }
    if observation.outcome == "unavailable" {
        return Some(MemberCatalogCheck::MissingModel);
    }
    // Read the member's own rows before aggregation and inferred effort metadata.
    let matches_model = |id: &str| strip_context_suffix(id) == strip_context_suffix(upstream);
    let mut models = member
        .model_info
        .iter()
        .filter(|m| m["id"].as_str().is_some_and(matches_model))
        .peekable();
    if models.peek().is_none() {
        return Some(MemberCatalogCheck::MissingModel);
    }
    if let Some(effort) = effort {
        let mut declarations = models
            .filter(|model| model.get("reasoningEfforts").is_some())
            .peekable();
        if declarations.peek().is_none() {
            return Some(MemberCatalogCheck::UndeclaredEffort);
        }
        if declarations.any(|model| {
            !crate::catalog::efforts(model)
                .iter()
                .any(|level| level == effort)
        }) {
            return Some(MemberCatalogCheck::UnsupportedEffort);
        }
    }
    Some(MemberCatalogCheck::Listed)
}

/// Adds every model the gateway can route: the default member's models as
/// plain ids, then each aggregation member's models with its reserved prefix.
fn aggregate(rec: &mut Record, gateway: &Gateway, records: &[Record]) {
    let member = |row: &str| {
        records
            .iter()
            .find(|r| r.app == "claude" && r.row == row && r.reason.is_empty())
    };
    rec.name = if gateway.members.is_empty() {
        "CC Switch 路由".into()
    } else {
        "CC Switch 聚合".into()
    };
    if let Some(route) = member(&gateway.route) {
        let tag = format!("默认路由 · {}", route.name);
        for model in route.models.iter().filter(|m| !m.starts_with(STACK_PREFIX)) {
            add_routed(rec, model.clone(), route, model, &tag);
        }
        let default = route.route()["model"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !rec.models.contains(&rec.preferred) && rec.models.contains(&default) {
            rec.preferred = default;
        }
    }
    // The default member's models are already listed without a prefix.
    for (key, row) in gateway
        .members
        .iter()
        .filter(|(_, row)| *row != gateway.route)
    {
        if let Some(source) = member(row) {
            for model in &source.models {
                add_routed(rec, stack_id(key, model), source, model, &source.name);
            }
        }
    }
}

/// `discover()` (CL:167-266).
#[cfg(test)]
async fn discover(
    sys: &Sys,
    exe: Option<PathBuf>,
    cancel: &CancellationToken,
) -> anyhow::Result<Discovery> {
    discover_with(sys, exe, cancel, true, None, None, None).await
}

async fn discover_with(
    sys: &Sys,
    exe: Option<PathBuf>,
    cancel: &CancellationToken,
    online: bool,
    reusable: Option<&Probes<'_>>,
    selected: Option<&Route>,
    launch: Option<&LaunchProbes>,
) -> anyhow::Result<Discovery> {
    let dir = sys.home.join(".cc-switch");
    let device = read_json_or(&dir.join("settings.json"));
    let state = read_json_or(&dir.join("live-state.json"))["apps"]["claude-desktop"].clone();
    let bound = read_json_or(&sys.platform_dir().join("claude-route.json"));
    let sources = cc_rows(sys, &["claude", "claude-desktop"])?
        .into_iter()
        .map(|row| {
            let app = row["app_type"].as_str().unwrap_or_default();
            let id = match &row["id"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let name = row["name"].as_str().unwrap_or_default();
            let cfg: Option<Value> = row["settings_config"]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok());
            let meta: Option<Value> = match row["meta"].as_str() {
                Some(m) => serde_json::from_str(m).ok(),
                None => Some(json!({})),
            };
            let Some((cfg, meta)) = cfg.zip(meta) else {
                let record = Record {
                    app: app.into(),
                    row: id,
                    name: name.into(),
                    reason: "无效的来源记录".into(),
                    ..Default::default()
                };
                return (record, None, false);
            };
            let mut record = configured_record(app, &id, name, &cfg);
            let uses_official = row["category"] == "official" && record.base.is_empty();
            if uses_official {
                record.auth = "sdk-login".into();
            }
            (record, Some((cfg, meta)), uses_official)
        })
        .collect::<Vec<_>>();
    let cfg = if sys.var("ANTHROPIC_BASE_URL").is_some() {
        let env: serde_json::Map<String, Value> = sys
            .vars()
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        json!({"env": env})
    } else {
        read_json_or(&native_file(sys))
    };
    let native_path = native_file(sys).to_string_lossy().into_owned();
    let native_record = configured_record("native", &native_path, "当前 Claude Code 配置", &cfg);
    let claude_state = read_json_or(&dir.join("live-state.json"))["apps"]["claude"].clone();
    let gateway = gateway(sys, &claude_state);
    let gateway_source = gateway
        .as_ref()
        .filter(|gateway| {
            native_record.base.is_empty()
                || api_base(&native_record.base) != api_base(&gateway.base)
        })
        .map(|gateway| {
            let config = json!({"env": {
                "ANTHROPIC_BASE_URL": gateway.base,
                "ANTHROPIC_AUTH_TOKEN": "PROXY_MANAGED",
            }});
            let record = configured_record("cc-switch", "claude-proxy", "CC Switch 路由", &config);
            (record, config)
        });
    let selected_record = selected.and_then(|route| {
        std::iter::once(&native_record)
            .chain(gateway_source.as_ref().map(|(record, _)| record))
            .chain(sources.iter().map(|(record, _, _)| record))
            .find(|record| record.id() == route.provider)
    });
    let selected_gateway = gateway.as_ref().filter(|gateway| {
        selected_record.is_some_and(|record| api_base(&record.base) == api_base(&gateway.base))
    });
    // A saved proxy binding can outlive the active listener or point to its old port.
    let gateway_required = selected_gateway.is_some()
        || selected_record.is_some_and(|record| {
            record.token.as_deref() == Some("PROXY_MANAGED")
                && endpoint(&record.base)
                    .is_ok_and(|url| local_host(url.host_str().unwrap_or_default()))
        });
    let member_route = selected_gateway
        .zip(selected)
        .and_then(|(gateway, route)| gateway.member_for_model(&route.model));
    let routed_member = member_route.map(|(row, _)| row);
    let optional_official = selected.is_some_and(|route| {
        route.provider != official_record().id()
            && !sources.iter().any(|(alias, _, uses_official)| {
                *uses_official
                    && (route.provider == alias.id()
                        || (alias.app == "claude" && routed_member == Some(alias.row.as_str())))
            })
    });
    let official_probe = discover_official(
        sys,
        exe.as_ref().filter(|_| online),
        cancel,
        reusable,
        optional_official,
        launch,
    )
    .shared();
    let cache = DiscoveryProbes {
        http: AsyncMutex::default(),
        online,
        reusable,
        selected,
        routed_member,
        launch,
    };
    let cache = (online || reusable.is_some()).then_some(&cache);
    let records = join_all(sources.into_iter().map(|(record, config, uses_official)| {
        let official = official_probe.clone();
        async move {
            let Some((cfg, meta)) = config else {
                return record;
            };
            let mut record = make_record(record, &cfg, &meta, cache, cancel).await;
            if uses_official {
                let official = official.await;
                record.models = official.models;
                record.model_info = official.model_info;
                record.reason = official.reason;
                record.catalog_error = official.catalog_error;
                record.probe_slot = official.probe_slot;
            }
            record
        }
    }));
    let meta = json!({});
    let native = make_record(native_record, &cfg, &meta, cache, cancel);
    let (official, mut records, mut native) =
        tokio::join!(official_probe.clone(), records, native,);
    drop(official_probe);
    let selected_member = routed_member.and_then(|row| {
        records
            .iter()
            .find(|record| record.app == "claude" && record.row == row)
    });
    let selected_member_check = selected_member
        .zip(member_route)
        .zip(selected)
        .zip(launch)
        .and_then(|(((member, (_, model)), route), launch)| {
            check_member_catalog(member, model, route.reasoning_effort.as_deref(), launch)
        });
    let selected_member_slot = selected_member.and_then(|record| record.probe_slot.clone());
    let gateway_mapping_missing = gateway_required && selected_member_slot.is_none();
    if let Some(gateway) = &gateway {
        // Routing-only mode may publish no models; a reachable listener with an
        // empty catalog still routes every member model aggregated below.
        let enrich = |rec: &mut Record| {
            if (rec.catalog_error.is_none() || rec.catalog_fallback)
                && rec.token.as_deref().is_some_and(|t| !t.is_empty())
            {
                aggregate(rec, gateway, &records);
                if !rec.models.is_empty() {
                    rec.reason.clear();
                }
            }
        };
        if let Some((record, cfg)) = gateway_source {
            let mut rec = make_record(record, &cfg, &meta, cache, cancel).await;
            enrich(&mut rec);
            records.push(rec);
        } else {
            enrich(&mut native);
        }
    }
    if !native.base.is_empty() {
        let matched = records.iter_mut().find(|r| {
            r.app == "claude"
                && r.reason.is_empty()
                && r.base == native.base
                && r.auth == native.auth
                && r.token == native.token
        });
        match matched {
            Some(m) => {
                if m.models.contains(&native.preferred) {
                    m.preferred = native.preferred.clone();
                }
                native = m.clone();
            }
            None => records.push(native.clone()),
        }
    } else {
        native = records
            .iter()
            .find(|r| r.app == "claude" && r.auth == "sdk-login")
            .cloned()
            .unwrap_or_else(|| official.clone());
        if !records.iter().any(|r| r.same(&native)) {
            records.push(native.clone());
        }
    }
    let direct = state["mode"]
        .as_str()
        .is_none_or(|m| m.is_empty() || m == "direct");
    let active_idx = if !direct {
        None
    } else if let Some(cur) = device["currentProviderClaudeDesktop"]
        .as_str()
        .filter(|c| !c.is_empty())
    {
        records
            .iter()
            .position(|r| r.app == "claude-desktop" && r.row == cur)
    } else {
        records.iter().position(|r| r.same(&native))
    };
    let mut legacy = serde_json::Map::new();
    if let Some(i) = active_idx {
        let a = &mut records[i];
        let bound_model = bound["model"].as_str().unwrap_or_default();
        if a.reason.is_empty()
            && bound["app_type"].as_str() == Some(&a.app)
            && bound["provider_id"].as_str() == Some(&a.row)
            && bound["base_url"]
                .as_str()
                .unwrap_or_default()
                .trim_end_matches('/')
                == a.base
            && a.models.iter().any(|m| m == bound_model)
        {
            if a.preferred.is_empty() {
                a.preferred = bound_model.to_string();
            }
            let mut r = a.route();
            r["model"] = json!(bound_model);
            legacy.insert("cc-switch".into(), r);
        }
        if a.same(&native) {
            native.preferred = a.preferred.clone();
        }
    }
    if native.reason.is_empty()
        && !native.preferred.is_empty()
        && native.models.contains(&native.preferred)
    {
        legacy.insert("user".into(), native.route());
    }
    for record in &mut records {
        let mut rows: Vec<Value> = record
            .models
            .iter()
            .map(|id| {
                record
                    .model_info
                    .iter()
                    .find(|m| m["id"] == *id)
                    .cloned()
                    .unwrap_or_else(|| json!({"id":id,"label":id}))
            })
            .collect();
        record.inferred_efforts = supplement_efforts(&mut rows, &official.model_info);
        crate::catalog::restrict_efforts(&mut rows, &["low", "medium", "high", "xhigh", "max"]);
        record.model_info = rows;
    }
    let providers: Vec<Value> = records
        .iter()
        .map(|r| {
            json!({
                "id": r.id(),
                "label": format!("{} · {}", r.name, r.app),
                "available": r.reason.is_empty(),
                "models": r.model_info,
                "defaultModel": r.preferred,
                "catalogError": r.catalog_error.is_some(),
                "catalog_complete": r.catalog_error.is_none() && r.reason.is_empty(),
                "detail": if let Some(error) = &r.catalog_error {
                    let fallback = if r.catalog_fallback { "已保留上次目录" } else { "以下仅为已保存型号" };
                    format!("在线目录获取失败：{error}；{fallback}")
                } else if r.reason.is_empty() { "同源认证的在线模型目录".to_string() } else { r.reason.clone() },
            })
        })
        .collect();
    let default = match active_idx.map(|i| &records[i]) {
        Some(a) if a.reason.is_empty() || a.catalog_error.is_some() => a.route(),
        _ => json!({"provider": "", "model": "", "mode": "cli"}),
    };
    let catalog = json!({
        "providers": providers,
        "default": default,
        "legacy_defaults": legacy,
        "modes": modes("Claude Code CLI", exe.is_some()),
        "detail": "CC Switch 已选直连来源、路由/聚合模式及 Claude 原生配置",
        "downloads": [
            {"label": "Claude Code 安装", "url": "https://code.claude.com/docs/en/quickstart"},
            {"label": "Claude 桌面版", "url": "https://claude.com/download"}
        ]
    });
    Ok(Discovery {
        exe,
        records,
        catalog,
        selected_member_slot,
        selected_member_check,
        gateway_mapping_missing,
    })
}

impl Adapter for Claude {
    fn capabilities(&self, route: Option<&Route>) -> AdapterCapabilities {
        let mut caps = AdapterCapabilities {
            mid_turn_input: true,
            native_fork: true, // --fork-session during keepalive
            native_images: true,
            ..Default::default()
        };
        if route.is_none_or(|r| r.mode == "cli") {
            caps.options = self.ultracode_options(|| route.and_then(|r| self.cached_xhigh(r)));
        }
        caps
    }

    fn catalog_options(&self, route: &Route, model: &Value) -> Vec<OptionDescriptor> {
        if route.mode != "cli" { return Vec::new(); }
        self.ultracode_options(|| model_xhigh(model))
    }

    fn agent(&self) -> &'static str {
        "claude"
    }

    fn catalog_revision(&self) -> String {
        crate::catalog_revision_with(&self.sys, self.agent(), &self.registry)
    }
    fn cli_info(&self) -> BoxFuture<'static, Value> {
        crate::compatibility::detect(self.agent(), self.sys.clone(), executable(&self.sys))
    }

    fn local_catalog(&self) -> Value {
        // Local mode reads saved source identities and defaults only.
        discover_with(&self.sys, executable(&self.sys), &CancellationToken::new(), false, None, None, None)
            .now_or_never().and_then(Result::ok).map(|d| d.catalog).unwrap_or_default()
    }

    fn catalog(&self) -> BoxFuture<'static, anyhow::Result<Catalog>> {
        let sys = self.sys.clone();
        let customs = custom::snapshot(&self.registry, "claude");
        let cache = self.probes.clone();
        Box::pin(async move {
            let exe = executable(&sys);
            let key = probe_key(&sys, exe.as_deref(), &customs);
            let probes = Probes::new(&cache, &key, false);
            let cancel = CancellationToken::new();
            let mut value = discover_with(&sys, exe, &cancel, true, Some(&probes), None, None)
                .await?
                .catalog;
            let _ = refresh_custom(&mut value, &customs, &sys, &cancel, &probes, None).await;
            probes.flush().await;
            Ok(Catalog { value })
        })
    }

    fn run(
        &self,
        request: RunRequest,
        host: Arc<dyn TurnHost>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<RunOutcome, AdapterError>> {
        let mut sys = self.sys.clone();
        let ttl = self
            .efficiency
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .claude_cache_ttl;
        crate::cache_policy::select_fallback(&mut sys, ttl);
        let customs = custom::snapshot(&self.registry, "claude");
        let cache = self.probes.clone();
        let images = crate::images::check(self, &request);
        Box::pin(async move {
            images?;
            run(sys, customs, request, host, Emit(events), cancel, false, cache).await
        })
    }

    /// A forked, unpersisted one-line turn on the same session. Claude Code
    /// sends the session's tools, system prompt and history unchanged, so the
    /// request reads (and refreshes) the cache the next real turn will read.
    fn keepalive(
        &self,
        request: RunRequest,
        host: Arc<dyn TurnHost>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> Option<BoxFuture<'static, Result<RunOutcome, AdapterError>>> {
        request.session_id.as_ref()?;
        let mut sys = self.sys.clone();
        let ttl = self
            .efficiency
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .claude_cache_ttl;
        crate::cache_policy::select_fallback(&mut sys, ttl);
        let customs = custom::snapshot(&self.registry, "claude");
        let cache = self.probes.clone();
        let images = crate::images::check(self, &request);
        Some(Box::pin(async move {
            images?;
            run(sys, customs, request, host, Emit(events), cancel, true, cache).await
        }))
    }
}

fn add_turn_options(args: &mut Vec<String>, route: &Route, mut settings: Value) {
    if let Some(effort) = &route.reasoning_effort {
        args.extend(["--effort".into(), effort.clone()]);
    }
    if let Some(on) = route.options.get("ultracode").and_then(Value::as_bool) {
        settings["ultracode"] = json!(on);
    }
    if settings.as_object().is_some_and(|fields| !fields.is_empty()) {
        args.extend(["--settings".into(), settings.to_string()]);
    }
}

fn strip_1m(m: &str) -> &str {
    m.strip_suffix("[1M]").unwrap_or(m)
}

const MODEL_CAPABILITIES: &str = "CLAUDE_CODE_MODEL_CAPABILITIES";
const LOCAL_GATEWAY_CAPABILITIES: &str = "*=-mid_conv_system,-per_turn_effort";

fn local_gateway_settings(
    env: &Sys,
    cwd: &Path,
    high: bool,
) -> Result<Value, AdapterError> {
    let mut capabilities = env.get(MODEL_CAPABILITIES).unwrap_or_default().to_owned();
    // Restricted calls already pass --setting-sources "" and must keep that boundary.
    if high {
        let mut paths = vec![native_file(env)];
        for directory in cwd.ancestors().collect::<Vec<_>>().into_iter().rev() {
            paths.push(directory.join(".claude/settings.json"));
            paths.push(directory.join(".claude/settings.local.json"));
        }
        for path in paths {
            let source = read_json(&path, Value::Null).map_err(|_| {
                route_gone("Claude 本地网关兼容设置无法读取现有 settings，已停止本次调用")
            })?;
            if let Some(value) = source["env"].get(MODEL_CAPABILITIES) {
                capabilities = value
                    .as_str()
                    .ok_or_else(|| route_gone("Claude 模型能力设置必须是字符串，已停止本次调用"))?
                    .to_owned();
            }
        }
    }
    // The CLI merges matching entries per capability in order, including
    // duplicate exact selectors and wildcards, so appending one override keeps
    // every other effective token. CLI 2.1.323 sends in-conversation system
    // messages unless both capabilities are off, and matches selectors against
    // a normalized id (CC Switch `ccs-claude-…` ids included). The wildcard also
    // covers helper models that this process sends to the same gateway.
    let entry = LOCAL_GATEWAY_CAPABILITIES.to_string();
    let capabilities = capabilities.trim_end_matches(';');
    let merged = if capabilities.is_empty() {
        entry
    } else {
        format!("{capabilities};{entry}")
    };
    Ok(json!({"env":{MODEL_CAPABILITIES:merged}}))
}

/// `run(o)` (CL:267-356).
#[allow(clippy::too_many_arguments)]
async fn run(
    sys: Sys,
    customs: Vec<CustomProvider>,
    req: RunRequest,
    host: Arc<dyn TurnHost>,
    emit: Emit,
    cancel: CancellationToken,
    fork: bool,
    cache: ProbeCache,
) -> Result<RunOutcome, AdapterError> {
    let boundary = scope("claude", &req, &host, &cancel, false).await?;
    let exe = executable(&sys);
    let key = probe_key(&sys, exe.as_deref(), &customs);
    let (d, s, timing, used) = select_for_launch(
        &sys, exe, &customs, &req.route, &emit, &cancel, &cache, &key,
    )
    .await?;
    let result = run_selected(
        sys, customs, req, host, emit, cancel, fork, d, s, boundary, timing,
    )
    .await;
    if result
        .as_ref()
        .is_err_and(|error| error.class != ErrorClass::Cancelled)
    {
        cache.evict_used(&key, &used).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn select_for_launch(
    sys: &Sys,
    exe: Option<PathBuf>,
    customs: &[CustomProvider],
    route: &Route,
    emit: &Emit,
    cancel: &CancellationToken,
    cache: &ProbeCache,
    key: &ProbeKey,
) -> Result<(Discovery, Route, DiscoveryTiming, Vec<ProbeUse>), AdapterError> {
    let started = Instant::now();
    let mut reuse = true;
    let mut retry_slots = HashSet::new();
    let mut positive_refresh = HashSet::new();
    let mut transient_retry = None;
    let mut attempts = Vec::new();
    let mut last_member_check = None;
    let (selection, used, continued) = loop {
        let forced_slots = transient_retry
            .as_ref()
            .unwrap_or(if positive_refresh.is_empty() {
                &retry_slots
            } else {
                &positive_refresh
            });
        let launch = LaunchProbes::default();
        let probes = Probes::new(cache, key, reuse).retrying(forced_slots);
        let mut d = match discover_with(
            sys,
            exe.clone(),
            cancel,
            true,
            Some(&probes),
            Some(route),
            Some(&launch),
        )
        .await
        {
            Ok(discovery) => discovery,
            Err(error) => {
                let error = if cancel.is_cancelled() {
                    cancelled()
                } else {
                    probe_failed(&error.to_string())
                };
                break (Err(error), Vec::new(), false);
            }
        };
        let donor = refresh_launch_custom(
            &mut d.catalog,
            customs,
            sys,
            cancel,
            &probes,
            route,
            &launch,
        )
        .await;
        probes.flush().await;
        if cancel.is_cancelled() {
            break (Err(cancelled()), Vec::new(), false);
        }
        let custom_slot = custom::lookup(&d.catalog, customs, &route.provider)
            .map(|_| custom_probe_slot(&route.provider));
        let mut slots = if let Some(slot) = &custom_slot {
            vec![slot.as_str()]
        } else {
            d.route_slots(route)
        };
        if let Some(donor) = &donor {
            slots.extend(d.route_slots(donor));
        }
        if let Some(member_slot) = &d.selected_member_slot
            && !slots.contains(&member_slot.as_str())
        {
            slots.push(member_slot);
        }
        let used = probes.observed(&slots);
        let outcomes = launch.relevant(&slots);
        // Keep this member's definitive answer if a later probe fails to list it.
        if let Some(slot) = &d.selected_member_slot
            && let Some(check) = d.selected_member_check
        {
            last_member_check = Some((slot.clone(), check));
        }
        let selection = select(&d.catalog, route);
        let member_miss = last_member_check
            .as_ref()
            .filter(|(slot, _)| d.selected_member_slot.as_ref() == Some(slot))
            // Keep the existing effort enrichment when discovery can validate
            // the full route. Missing effort data cannot justify a fallback.
            .and_then(|(_, check)| check.miss(selection.is_ok()));
        let definitive_miss = d
            .gateway_mapping_missing
            .then_some(MODEL_PROBE_MISS)
            .or(member_miss);
        let selection = match definitive_miss {
            Some(message)
                if selection
                    .as_ref()
                    .err()
                    .is_none_or(|error| error.code.as_deref() == Some(CODE_ROUTE_PROBE_FAILED)) =>
            {
                Err(probe_failed(message))
            }
            _ => selection,
        };
        if !attempts.is_empty()
            || selection
                .as_ref()
                .is_err_and(|error| error.code.as_deref() == Some(CODE_ROUTE_PROBE_FAILED))
        {
            slots.extend(forced_slots.iter().map(String::as_str));
            let attempt = launch.relevant(&slots);
            attempts.push(json!({
                "reused": attempt.values().any(|outcome| outcome.source == "reused" || outcome.probe.last_good),
                "slots": attempt,
            }));
        }
        let error = match selection {
            Ok(selected) => break (Ok((d, selected)), used, false),
            Err(error) => error,
        };
        if error.code.as_deref() == Some(CODE_ROUTE_PROBE_FAILED) && !d.gateway_mapping_missing {
            let refused = outcomes
                .values()
                .any(|outcome| outcome.probe.http_refused());
            let login_unverified = outcomes.get(OFFICIAL_SLOT).is_some_and(|outcome| {
                outcome.login_verified == Some(false) || outcome.outcome == "unavailable"
            });
            let other_failure = outcomes
                .values()
                .any(|outcome| outcome.outcome == "failed" && !outcome.probe.transient());
            // When a gateway already lists a routed model, the member supplies
            // its effort metadata. A listener failure cannot hide a definitive
            // effort result from that member.
            let effort_member = route.reasoning_effort.as_ref().and_then(|_| {
                d.records
                    .iter()
                    .find(|record| record.id() == route.provider)?
                    .routed_slots
                    .get(&route.model)
            });
            let mut transient: HashSet<_> = outcomes
                .iter()
                .filter(|(_, outcome)| outcome.probe.transient())
                .map(|(slot, _)| slot)
                .filter(|slot| effort_member.is_none_or(|member| member == *slot))
                .cloned()
                .collect();
            if let Some(retried) = &transient_retry {
                if !refused
                    && !login_unverified
                    && !other_failure
                    && member_miss.is_none()
                    && (!route.model.starts_with(STACK_PREFIX) || d.selected_member_slot.is_some())
                    && !transient.is_disjoint(retried)
                {
                    break (Ok((d, route.clone())), used, true);
                }
            } else if !refused && !transient.is_empty() {
                // A cached member response may predate the engine's route.
                // Refresh it alongside a transient listener before deciding.
                if member_miss.is_some()
                    && let Some(slot) = &d.selected_member_slot
                    && outcomes
                        .get(slot)
                        .is_some_and(|outcome| outcome.source == "reused")
                {
                    transient.insert(slot.clone());
                }
                transient_retry = Some(transient);
                reuse = true;
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                    () = cancel.cancelled() => break (Err(cancelled()), used, false),
                }
            } else if !refused && reuse && positive_refresh.is_empty() {
                if retry_slots.is_empty() {
                    retry_slots = probes.deferred_effort_slots(
                        &d.catalog,
                        route,
                        donor.as_ref(),
                        OFFICIAL_SLOT,
                        |provider| d.primary_slot(provider),
                    );
                    if !retry_slots.is_empty() {
                        continue;
                    }
                }
                positive_refresh = ProbeUse::cached_slots_except(&used, &retry_slots);
                if !positive_refresh.is_empty() {
                    // A second retry refreshes positive route inputs while
                    // keeping already retried sources warm.
                    reuse = !retry_slots.is_empty();
                    continue;
                }
            }
        }
        break (Err(error), used, false);
    };
    if !attempts.is_empty() {
        emit.journal(
            "catalog.probe_miss",
            json!({
                "provider": route.provider,
                "model": route.model,
                "attempts": attempts,
                "continued": continued,
            }),
        );
    }
    if selection
        .as_ref()
        .is_err_and(|error| error.class != ErrorClass::Cancelled)
    {
        cache.evict_used(key, &used).await;
    }
    let timing = DiscoveryTiming::new(
        started,
        ProbeUse::all_cached(&used),
        !reuse || !retry_slots.is_empty() || transient_retry.is_some(),
    );
    let (d, selected) = selection?;
    Ok((d, selected, timing, used))
}

#[allow(clippy::too_many_arguments)]
async fn run_selected(
    sys: Sys,
    customs: Vec<CustomProvider>,
    req: RunRequest,
    host: Arc<dyn TurnHost>,
    emit: Emit,
    cancel: CancellationToken,
    fork: bool,
    d: Discovery,
    s: sa_engine::adapter::Route,
    boundary: &'static str,
    discovery: DiscoveryTiming,
) -> Result<RunOutcome, AdapterError> {
    let high = boundary == "danger-full-access";
    let chosen = custom::lookup(&d.catalog, &customs, &s.provider).cloned();
    let r = match &chosen {
        Some(_) => Record::default(),
        None => d
            .records
            .iter()
            .find(|r| r.id() == s.provider)
            .cloned()
            .ok_or_else(|| probe_failed("已选供应商在本次发现中缺失，请刷新配置"))?,
    };
    let exe = d
        .exe
        .clone()
        .ok_or_else(|| route_gone("本机未安装所选原生执行端"))?;
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
    ]
    .map(String::from)
    .to_vec();
    if high {
        args.extend(["--permission-mode", "bypassPermissions"].map(String::from));
    } else {
        args.extend(
            [
                "--safe-mode",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
                "--tools",
                "Read,Glob,Grep",
                "--permission-mode",
                "dontAsk",
                "--setting-sources",
                "",
            ]
            .map(String::from),
        );
    }
    let sdk = chosen.is_none() && r.auth == "sdk-login";
    let mut env = match &chosen {
        // Endpoint, bearer token and model aliases come from the operator's
        // provider; the key travels only in the child environment.
        Some(p) => custom::claude_env(p, &s.model, &sys)
            .map_err(|_| route_gone("自定义供应商的密钥环境变量未设置"))?,
        None if sdk => official_env(&sys),
        None => sys.clone(),
    };
    if !sdk && chosen.is_none() {
        env.retain(|k| {
            let u = k.to_ascii_uppercase();
            !(u.starts_with("ANTHROPIC_")
                || u.starts_with("CLAUDE_CODE_OAUTH")
                || matches!(
                    u.as_str(),
                    "CLAUDE_CODE_USE_BEDROCK"
                        | "CLAUDE_CODE_USE_VERTEX"
                        | "CLAUDE_CODE_USE_FOUNDRY"
                        | "SUPERAGENT_CLAUDE_AUTH_TOKEN"
                ))
        });
        env.set("ANTHROPIC_BASE_URL", api_base(&r.base));
        env.set(&r.auth, r.token.clone().unwrap_or_default());
    }
    // Local gateways (Ferryman, CC Switch routing/aggregation listeners and local
    // custom providers) may forward to backends that reject per-turn system
    // messages with HTTP 400, including after the CC Switch listener picks a
    // member. Disabling that capability for the selected model is lossless.
    let gateway_base = match &chosen {
        Some(p) => p.base_url.clone(),
        None if sdk => String::new(),
        None => r.base.clone(),
    };
    let mut turn_settings = json!({});
    if endpoint(&gateway_base).is_ok_and(|u| local_host(u.host_str().unwrap_or_default())) {
        turn_settings = local_gateway_settings(&env, &req.cwd, high)?;
        let capabilities = turn_settings["env"][MODEL_CAPABILITIES]
            .as_str()
            .unwrap_or_default();
        // Claude applies settings.env after inherited shell variables. Carry
        // the same narrow gateway override into the per-session --settings.
        env.set(MODEL_CAPABILITIES, capabilities);
    }
    if high {
        env.set("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1");
        // Prototype scope: `--safe-mode` (restricted turns) disables all MCP.
        if let Some(bus) = &req.bus {
            let server = crate::common::BUS_SERVER;
            let token = crate::common::BUS_TOKEN_ENV;
            let config = json!({"mcpServers": {server: {
                "type": "http",
                "url": bus.url,
                // Claude Code defers MCP tools behind tool search by default;
                // collaboration only works if the model sees these tools.
                "alwaysLoad": true,
                "headers": {"Authorization": format!("Bearer ${{{token}}}")},
            }}});
            args.extend(["--mcp-config".into(), config.to_string()]);
            env.set(token, bus.token.clone());
            // `advise` waits for a whole advisor turn; keep a longer operator value.
            let wanted = crate::common::BUS_TOOL_TIMEOUT_SECS * 1000;
            if env.get("MCP_TOOL_TIMEOUT").and_then(|v| v.parse::<u64>().ok()).is_none_or(|v| v < wanted) {
                env.set("MCP_TOOL_TIMEOUT", wanted.to_string());
            }
        }
    }
    crate::cache_policy::configure(
        &exe,
        &req.cwd,
        &native_file(&sys),
        &r.cache_settings,
        &mut env,
        &cancel,
    )
    .await?;
    args.push("--model".into());
    args.push(s.model.clone());
    add_turn_options(&mut args, &s, turn_settings);
    if let Some(sid) = &req.session_id {
        args.push("--resume".into());
        args.push(sid.clone());
        if fork {
            // Keep-alive: same prefix, but neither the session nor its
            // history changes.
            args.extend(["--fork-session".into(), "--no-session-persistence".into()]);
        }
    }
    emit.journal(
        "adapter.permission",
        json!({"profile": req.profile, "scope": boundary}),
    );
    let input = format!(
        "{}\n",
        json!({"type": "user", "uuid":uuid::Uuid::new_v4().to_string(),
            "message": {"role": "user", "content": crate::images::claude(&req)}})
    );
    let spawning = Instant::now();
    let mut proc = start(&exe, &args, &req.cwd, &env)?;
    let timing = discovery.spawned(spawning);
    collect_turn(
        &mut proc,
        &input,
        // A fork answers under its own new session id.
        if fork { None } else { req.session_id.as_deref() },
        (!sdk).then_some(s.model.as_str()),
        emit,
        &cancel,
        (!fork).then_some(host),
        Some(timing),
    )
    .await
}

/// Longest note written into a live Claude turn (same bound as Codex steering).
const MAX_STEER_BYTES: usize = 64 * 1024;

/// Consume the native process using the same terminal contract for real and fake CLIs.
#[allow(clippy::too_many_arguments)]
async fn collect_turn(
    proc: &mut Proc,
    input: &str,
    expected_session: Option<&str>,
    expected_model: Option<&str>,
    emit: Emit,
    cancel: &CancellationToken,
    steer: Option<Arc<dyn TurnHost>>,
    timing: Option<TurnTiming>,
) -> Result<RunOutcome, AdapterError> {
    let mut terminal: Option<Value> = None;
    let mut last_retry: Option<Value> = None;
    let mut assistant_error: Option<AdapterError> = None;
    let mut last_rate_limit: Option<Value> = None;
    let mut usage_limit_reached = false;
    let mut session: Option<String> = expected_session.map(str::to_owned);
    // Shared with the steering tick: a note written while a tool runs joins
    // the same turn (Claude Code adds it to the request after the tool
    // result); a note written between turns would start another turn.
    let open_tools: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::default();
    // A result can answer several stdin messages. The SDK echoes the
    // answered UUIDs on reply frames and on the result (older peers may
    // echo only user_message_uuid). A tool_result does not acknowledge input.
    let pending_inputs = std::sync::Mutex::new(HashSet::<String>::new());
    let mut result_ids = HashSet::new();
    let mut preserve_on_stop = false;
    let mut on_event = |e: Value| {
        if cancel.is_cancelled() { return Err(cancelled()); }
        let main_loop = e["parent_tool_use_id"].is_null();
        let main_result = main_loop && e["type"] == "result";
        if main_result {
            let id = e["uuid"].as_str().filter(|id| !id.is_empty()).map(str::to_owned)
                .unwrap_or_else(|| sa_engine::protocol::digest(&e.to_string()));
            if !result_ids.insert(id) {
                emit.journal("native", e);
                return Ok(crate::proc::Feed::Continue);
            }
        }
        if main_loop
            && matches!(e["type"].as_str(), Some("assistant" | "stream_event" | "result"))
            && (e.get("user_message_uuids").is_some() || e.get("user_message_uuid").is_some())
        {
            let mut pending = pending_inputs.lock().unwrap_or_else(|p| p.into_inner());
            for id in e["user_message_uuids"].as_array().into_iter().flatten()
                .filter_map(Value::as_str).chain(e["user_message_uuid"].as_str())
            {
                pending.remove(id);
            }
        }
        let new_segment = main_loop && terminal.is_some()
            && matches!(e["type"].as_str(), Some("assistant" | "stream_event" | "result" | "user"));
        if new_segment {
            terminal = None;
            preserve_on_stop = false;
        }
        if main_result {
            preserve_on_stop = pending_inputs.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
                && successful_result(&e, expected_session)
                && sa_engine::protocol::valid_text(e.get("result"), usize::MAX);
        }
        if let Some(host) = &steer {
            if main_result && preserve_on_stop {
                host.claude_result(Some(&e))?;
            } else if main_result {
                host.claude_intermediate_result(&e)?;
            } else if new_segment {
                host.claude_result(None)?;
            }
        }
        emit.journal("native", e.clone());
        if e["rate_limit_info"].is_object() {
            last_rate_limit = Some(e["rate_limit_info"].clone());
        }
        if matches!(e["type"].as_str(), Some("assistant" | "result"))
            && e["api_error"] == "usage_limit_reached"
        {
            usage_limit_reached = true;
        }
        if e["type"] == json!("stream_event") {
            if e["event"]["delta"]["type"] == json!("text_delta") {
                emit.journal("delta", e["event"]["delta"]["text"].clone());
            }
            if e["event"]["type"] == json!("content_block_stop") {
                emit.journal("message.boundary", Value::Null);
            }
        }
        track_tools(&e, &emit, &mut open_tools.lock().unwrap_or_else(|e| e.into_inner()));
        if e["type"] == json!("system") && e["subtype"] == json!("init") {
            if let Some(id) = e["session_id"].as_str() {
                emit.session(id);
                session = Some(id.to_string());
            }
            let model = e["model"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| e["model"].to_string());
            if expected_model.is_some_and(|expected| strip_1m(&model) != strip_1m(expected)) {
                return Err(route_gone("Claude 原生模型与所选路由不符"));
            }
        }
        if e["type"] == json!("system") && e["subtype"] == json!("api_retry") {
            if e["error"] == json!("authentication_failed") {
                let mut err = claude_api_retry(&e);
                err.message = "Claude 供应商拒绝认证".into();
                return Err(err);
            }
            let after = claude_api_retry(&e).retry_after;
            emit.native_retry(after);
            last_retry = Some(e.clone());
        }
        if e["type"] == json!("assistant") {
            assistant_error = e["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|block| block["text"].as_str())
                .map(classify_claude_text)
                .find(|error| error.class != ErrorClass::Other);
        }
        if main_result {
            terminal = Some(e);
            return Ok(crate::proc::Feed::Close);
        }
        Ok(crate::proc::Feed::Continue)
    };
    if let Some(timing) = timing {
        timing.emit(&emit);
    }
    let streamed = match &steer {
        None => stream(proc, input, cancel, |e| on_event(e).map(|_| ())).await,
        Some(host) => {
            let mut steered: HashSet<i64> = HashSet::new();
            let on_tick = || {
                if open_tools.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    return None;
                }
                let note = host
                    .pending_notes()
                    .into_iter()
                    .find(|n| n["seq"].as_i64().is_some_and(|seq| !steered.contains(&seq)))?;
                let seq = note["seq"].as_i64()?;
                steered.insert(seq);
                let text = format!(
                    "Same-ticket update from the named sender:\n{}",
                    serde_json::to_string(&note).unwrap_or_default()
                );
                if text.len() > MAX_STEER_BYTES {
                    return None;
                }
                let uuid = uuid::Uuid::new_v4().to_string();
                let line = format!(
                    "{}\n",
                    json!({"type": "user", "uuid":uuid, "message": {"role": "user", "content": text}})
                );
                let pending = &pending_inputs;
                Some((line, move || {
                    pending.lock().unwrap_or_else(|p| p.into_inner()).insert(uuid);
                    host.accept_notes(&[seq]);
                }))
            };
            crate::proc::stream_live(proc, input, cancel, &mut on_event, on_tick).await
        }
    };
    let t = terminal.unwrap_or(Value::Null);
    if let Err(mut err) = streamed
        && !(err.class == ErrorClass::Cancelled && preserve_on_stop) {
        // Only a generic process crash may be refined by a completed native error.
        // A stop wins until a matching successful result has been received.
        if err.class == ErrorClass::ProcessCrashed && terminal_reports_error(&t) {
            let native_error = terminal_error(&t, assistant_error, last_retry.as_ref());
            if native_error.class != ErrorClass::Other {
                err = native_error;
            }
        }
        err = quota_failure(err, last_rate_limit.as_ref(), usage_limit_reached);
        err.session_id = err
            .session_id
            .or_else(|| t["session_id"].as_str().map(str::to_owned))
            .or(session);
        return Err(err);
    }
    let resumed_other =
        expected_session.is_some_and(|sid| t["session_id"].as_str().is_some_and(|got| got != sid));
    if resumed_other {
        return Err(session_mismatch("Claude 未返回匹配会话的成功终态"));
    }
    if !successful_result(&t, expected_session) {
        let mut err = terminal_error(&t, assistant_error, last_retry.as_ref());
        err = quota_failure(err, last_rate_limit.as_ref(), usage_limit_reached);
        if !err.quota_exhausted() && err.class != ErrorClass::OutputLimit {
            err.message = "Claude 未返回匹配会话的成功终态".into();
        }
        err.session_id = t["session_id"].as_str().map(str::to_string).or(session);
        return Err(err);
    }
    Ok(RunOutcome {
        text: t["result"].as_str().unwrap_or_default().to_string(),
        session_id: t["session_id"].as_str().map(str::to_string),
    })
}

fn successful_result(record: &Value, expected_session: Option<&str>) -> bool {
    record["is_error"] != true && record["subtype"] == "success" && record["result"].is_string()
        && record["session_id"].as_str().is_some_and(|id| !id.is_empty() && expected_session.is_none_or(|s| s == id))
}

fn quota_failure(error: AdapterError, info: Option<&Value>, usage_limit_reached: bool) -> AdapterError {
    let rejected = info.is_some_and(|v| v["status"] == "rejected" && v["isUsingOverage"] != true);
    if error.class == ErrorClass::Cancelled || !(usage_limit_reached || rejected || error.quota_exhausted()) {
        return error;
    }
    let kind = info
        .and_then(|v| v["rateLimitType"].as_str())
        .unwrap_or("window");
    let reset = info
        .and_then(|v| v["resetsAt"].as_f64())
        .zip(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok())
        .map(|(at, now)| at - now.as_secs_f64())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .map(|secs| Duration::from_secs_f64(secs.min(MAX_QUOTA_RESET.as_secs_f64())))
        .or(error.retry_after);
    let mut limited = quota(kind, reset);
    limited.session_id = error.session_id;
    limited
}

fn terminal_reports_error(terminal: &Value) -> bool {
    terminal["is_error"] == true
        || terminal["subtype"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("error"))
}

fn classify_claude_text(text: &str) -> AdapterError {
    let error = classify_text(text);
    if error.quota_exhausted() {
        return error;
    }
    // Claude's native API-error assistant frame carries an explicit HTTP status.
    // Inspect only this envelope and keep the provider body out of operator errors.
    if let Some(status) = text
        .trim_start()
        .strip_prefix("API Error: ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|word| word.parse::<u16>().ok())
        .filter(|status| (400..=599).contains(status))
    {
        return from_http_status(status, error.retry_after);
    }
    error
}

fn terminal_error(
    terminal: &Value,
    assistant_error: Option<AdapterError>,
    last_retry: Option<&Value>,
) -> AdapterError {
    if let Some(text) = terminal["result"].as_str() {
        let error = classify_claude_text(text);
        if error.class != ErrorClass::Other {
            return error;
        }
    }
    // Assistant prose is evidence only when a terminal frame declares an error.
    if terminal_reports_error(terminal)
        && let Some(error) = assistant_error
    {
        return error;
    }
    if let Some(retry) = last_retry {
        return claude_api_retry(retry);
    }
    if terminal.is_null() {
        classified(ErrorClass::ProcessCrashed, "claude:no_terminal")
    } else {
        classified(ErrorClass::Other, "claude:error_result")
    }
}

/// `tool_use` blocks open a tool; matching `tool_result` blocks close it.
fn track_tools(e: &Value, emit: &Emit, open: &mut HashSet<String>) {
    let blocks = e["message"]["content"].as_array();
    for b in blocks.into_iter().flatten() {
        match b["type"].as_str() {
            Some("tool_use") if e["type"] == json!("assistant") => {
                if let Some(id) = b["id"].as_str()
                    && open.insert(id.to_string())
                {
                    emit.tool_started(id);
                }
            }
            Some("tool_result") if e["type"] == json!("user") => {
                if let Some(id) = b["tool_use_id"].as_str()
                    && open.remove(id)
                {
                    emit.tool_finished(id);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "claude_discovery.rs"]
mod discovery_tests;

#[cfg(test)]
mod option_tests {
    use super::*;

    fn turn_args(effort: Option<&str>, ultracode: Option<bool>) -> Vec<String> {
        let mut route = Route {
            provider: "p".into(),
            model: "m".into(),
            mode: "cli".into(),
            options: Default::default(),
            reasoning_effort: effort.map(str::to_string),
        };
        if let Some(on) = ultracode {
            route.options.insert("ultracode".into(), json!(on));
        }
        let mut args = Vec::new();
        add_turn_options(&mut args, &route, json!({}));
        args
    }

    #[test]
    fn ultracode_choices_reach_the_cli_flags_and_settings() {
        assert_eq!(turn_args(None, Some(true)), ["--settings", r#"{"ultracode":true}"#]);
        assert_eq!(
            turn_args(Some("high"), Some(true)),
            ["--effort", "high", "--settings", r#"{"ultracode":true}"#]
        );
        // An explicit false must override ultracode enabled in user or project settings.
        assert_eq!(turn_args(None, Some(false)), ["--settings", r#"{"ultracode":false}"#]);
        assert_eq!(
            turn_args(Some("low"), Some(false)),
            ["--effort", "low", "--settings", r#"{"ultracode":false}"#]
        );
        assert_eq!(turn_args(Some("low"), None), ["--effort", "low"]);
        assert!(turn_args(None, None).is_empty());
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;
    use sa_engine::resilience::classify::is_retryable;
    use sa_engine::resilience::policy::RetryLimits;

    async fn fake_cli(
        records: Vec<Value>,
        exit: i32,
        stderr: &str,
    ) -> Result<RunOutcome, AdapterError> {
        let sys = Sys::from_process();
        let node = sys
            .which(if cfg!(windows) { "node.exe" } else { "node" })
            .expect("native-stream fixture requires Node.js");
        let data = tempfile::tempdir().unwrap();
        let code = format!(
            r#"
            require('node:fs').readFileSync(0);
            for (const record of {}) process.stdout.write(JSON.stringify(record) + "\n");
            process.stderr.write({});
            setTimeout(() => {{ process.exitCode = {}; }}, 30);
        "#,
            serde_json::to_string(&records).unwrap(),
            serde_json::to_string(stderr).unwrap(),
            exit
        );
        let mut proc = start(&node, &["-e".into(), code], data.path(), &sys).unwrap();
        let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
        collect_turn(
            &mut proc,
            "{}\n",
            None,
            None,
            Emit(events),
            &CancellationToken::new(),
            None,
            None,
        )
        .await
    }

    fn assistant_error() -> Value {
        json!({"type":"assistant","message":{"content":[{"type":"text","text":"API Error: 400 Per-turn system messages require upstream per-turn-control support private-provider-body"}]}})
    }

    fn result(is_error: bool) -> Value {
        json!({"type":"result","subtype":"success","is_error":is_error,"session_id":"fixture-session","result":"","usage":{"input_tokens":0,"output_tokens":0}})
    }

    #[tokio::test]
    async fn stop_after_intermediate_result_keeps_usage_without_preserving_a_reply() {
        stop_after_steered_result(false).await;
    }

    #[tokio::test]
    async fn stop_after_a_single_result_that_answers_the_note_preserves_the_final_reply() {
        stop_after_steered_result(true).await;
    }

    async fn stop_after_steered_result(merged: bool) {
        #[derive(Default)]
        struct SteerHost(std::sync::Mutex<Option<Value>>);

        impl TurnHost for SteerHost {
            fn approve(&self, _: Value) -> BoxFuture<'static, bool> { Box::pin(async { false }) }
            fn pending_notes(&self) -> Vec<Value> { vec![json!({"seq":1,"body":"second input"})] }
            fn accept_notes(&self, seqs: &[i64]) { assert_eq!(seqs, &[1]); }
            fn claude_result(&self, record: Option<&Value>) -> Result<(), AdapterError> {
                *self.0.lock().unwrap() = record.cloned();
                Ok(())
            }
        }

        let sys = Sys::from_process();
        let node = sys.which(if cfg!(windows) { "node.exe" } else { "node" }).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let code = r#"
            const lines = require('node:readline').createInterface({input: process.stdin});
            let prompt;
            lines.on('line', line => {
                const input = JSON.parse(line);
                if (!prompt) {
                    prompt = input.uuid;
                    console.log(JSON.stringify({type:'assistant',message:{content:[
                        {type:'tool_use',id:'tool-1',name:'Read',input:{}}]}}));
                } else if (input.message.content.includes('second input')) {
                    const note = input.uuid;
                    const merged = process.argv[1] === 'merged';
                    console.log(JSON.stringify({type:'user',message:{content:[
                        {type:'tool_result',tool_use_id:'tool-1',content:'done'}]}}));
                    console.log(JSON.stringify({type:'result',subtype:'success',session_id:'session',
                        user_message_uuid:prompt, user_message_uuids:merged ? [prompt, note] : [prompt],
                        result:merged ? 'answered both inputs' : 'only the first segment',usage:{output_tokens:4}}));
                }
            });
            setInterval(()=>{}, 1000);
        "#;
        let mode = if merged { "merged" } else { "separate" };
        let mut proc = start(&node, &["-e".into(), code.into(), mode.into()], dir.path(), &sys).unwrap();
        let host = Arc::new(SteerHost::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stop = async {
            while let Some(event) = rx.recv().await {
                if let sa_engine::adapter::AdapterEvent::Journal { kind, data } = event
                    && kind == "native" && data["type"] == "result" {
                    assert_eq!(data["usage"]["output_tokens"], 4);
                    assert_eq!(host.0.lock().unwrap().as_ref(), merged.then_some(&data));
                    cancel.cancel();
                    return;
                }
            }
            panic!("missing native result from the first segment");
        };
        let input = "{\"type\":\"user\",\"uuid\":\"00000000-0000-4000-8000-000000000001\",\"message\":{\"role\":\"user\",\"content\":\"start\"}}\n";
        let run = collect_turn(&mut proc, input, None, None, Emit(tx), &cancel, Some(host.clone()), None);
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, stop) }).await.unwrap();
        if merged {
            assert_eq!(outcome.unwrap().text, "answered both inputs");
        } else {
            assert_eq!(outcome.unwrap_err().class, ErrorClass::Cancelled);
        }
    }

    #[tokio::test]
    async fn stop_after_result_preserves_final_text_while_the_process_is_exiting() {
        let sys = Sys::from_process();
        let node = sys.which(if cfg!(windows) { "node.exe" } else { "node" }).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut final_record = result(false);
        final_record["result"] = json!("already finished");
        let code = format!("console.log(JSON.stringify({final_record})); setInterval(()=>{{}},1000);");
        let mut proc = start(&node, &["-e".into(), code], dir.path(), &sys).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let stop = async {
            while let Some(ev) = rx.recv().await {
                if matches!(ev, sa_engine::adapter::AdapterEvent::Journal { kind, data } if kind == "native" && data["type"] == "result") {
                    cancel.cancel();
                    break;
                }
            }
        };
        let run = collect_turn(&mut proc, "{}\n", None, None, Emit(tx), &cancel, None, None);
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, stop) }).await.unwrap();
        assert_eq!(result.unwrap().text, "already finished");
    }

    #[tokio::test]
    async fn native_400_with_nonzero_exit_is_permanent_and_redacted() {
        let error = fake_cli(vec![assistant_error(), result(true)], 1, "")
            .await
            .unwrap_err();
        assert_eq!(error.class, ErrorClass::Protocol);
        assert_eq!(error.http_status, Some(400));
        assert_eq!(error.code.as_deref(), Some("http:400"));
        assert_eq!(error.session_id.as_deref(), Some("fixture-session"));
        assert!(!is_retryable(error.class));
        assert_eq!(RetryLimits::default().for_error(&error), 0);
        assert!(!error.message.contains("private-provider-body"));
    }

    #[tokio::test]
    async fn terminal_retry_frame_reports_output_exhaustion_without_breaking_the_thread() {
        let retry = json!({"type":"system","subtype":"api_retry","error":"max_output_tokens"});
        for exit in [0, 1] {
            let error = fake_cli(vec![retry.clone(), result(true)], exit, "").await.unwrap_err();
            assert_eq!(error.class, ErrorClass::OutputLimit);
            assert_eq!(error.code.as_deref(), Some("claude:max_output_tokens"));
            assert!(!error.class.breaks_thread());
            assert_eq!(error.session_id.as_deref(), Some("fixture-session"));
        }
    }

    #[tokio::test]
    async fn error_prose_only_refines_a_terminal_declared_failure() {
        let unknown = json!({"type":"result","subtype":"success","is_error":true,"session_id":"fixture-session","result":"unknown native failure"});
        let error = fake_cli(vec![unknown], 1, "").await.unwrap_err();
        assert_eq!(error.class, ErrorClass::ProcessCrashed);
        let error = fake_cli(vec![assistant_error()], 1, "").await.unwrap_err();
        assert_eq!(error.class, ErrorClass::ProcessCrashed);
        let error = fake_cli(vec![assistant_error(), result(false)], 1, "")
            .await
            .unwrap_err();
        assert_eq!(error.class, ErrorClass::ProcessCrashed);
        let outcome = fake_cli(vec![assistant_error(), result(false)], 0, "")
            .await
            .unwrap();
        assert_eq!(outcome.text, "");
        let error = fake_cli(vec![assistant_error(), result(true)], 0, "")
            .await
            .unwrap_err();
        assert_eq!(error.class, ErrorClass::Protocol);
    }

    #[tokio::test]
    async fn transport_failure_keeps_precedence_over_native_error_text() {
        let error = fake_cli(
            vec![assistant_error(), result(true)],
            1,
            "fixture-private ECONNRESET\n",
        )
        .await
        .unwrap_err();
        assert_eq!(error.class, ErrorClass::Network);
        assert!(!error.message.contains("fixture-private"));
    }
    #[tokio::test]
    async fn rejected_subscription_window_refines_failure_and_preserves_early_session() {
        let future = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
            + 20 * 86_400;
        let info = json!({"type":"rate_limit_event","rate_limit_info":{
            "status":"rejected","rateLimitType":"seven_day","resetsAt":future,"isUsingOverage":false
        }});
        let mut terminal = result(true);
        terminal.as_object_mut().unwrap().remove("session_id");
        let error = fake_cli(vec![json!({"type":"system","subtype":"init","session_id":"early-session"}),
            info, terminal], 1, "").await.unwrap_err();
        assert!(error.quota_exhausted());
        assert_eq!(error.class, ErrorClass::Billing);
        assert_eq!(error.code.as_deref(), Some("quota:seven_day"));
        assert_eq!(error.retry_after, Some(Duration::from_secs(8 * 86_400)));
        assert_eq!(error.session_id.as_deref(), Some("early-session"));
        assert_eq!(error.message, "订阅额度窗口已用尽，等待额度重置后继续");
    }

    #[tokio::test]
    async fn usage_limit_markers_in_assistant_or_terminal_and_prose_become_quota() {
        for assistant in [false, true] {
            let mut terminal = result(true);
            let mut records = vec![];
            if assistant {
                records.push(json!({"type":"assistant","api_error":"usage_limit_reached",
                    "message":{"content":[{"type":"text","text":"private provider error"}]}}));
            } else {
                terminal["api_error"] = json!("usage_limit_reached");
            }
            records.push(terminal);
            let error = fake_cli(records, 0, "").await.unwrap_err();
            assert!(error.quota_exhausted());
            assert_eq!(error.code.as_deref(), Some("quota:window"));
            assert_eq!(error.session_id.as_deref(), Some("fixture-session"));
            assert_eq!(error.retry_after, None);
            assert!(!error.message.contains("private"));
        }
        let mut terminal = result(true);
        terminal["result"] = json!("API Error: 429 usage_limit_reached; try again in45minutes");
        let error = fake_cli(vec![terminal], 1, "").await.unwrap_err();
        assert!(error.quota_exhausted());
        assert_eq!(error.retry_after, Some(Duration::from_secs(45 * 60)));
    }

    #[tokio::test]
    async fn latest_window_overage_success_and_past_reset_keep_their_contracts() {
        let rejected = json!({"type":"rate_limit_event","rate_limit_info":{
            "status":"rejected","rateLimitType":"five_hour","resetsAt":1,"isUsingOverage":false
        }});
        let allowed = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}});
        let mut overage = rejected.clone();
        overage["rate_limit_info"]["isUsingOverage"] = json!(true);
        for records in [
            vec![rejected.clone(), allowed, assistant_error(), result(true)],
            vec![overage, assistant_error(), result(true)],
        ] {
            let error = fake_cli(records, 1, "").await.unwrap_err();
            assert_eq!(error.class, ErrorClass::Protocol);
            assert!(!error.quota_exhausted());
        }
        assert!(fake_cli(vec![rejected.clone(), result(false)], 0, "").await.is_ok());
        let error = fake_cli(vec![rejected, result(true)], 0, "").await.unwrap_err();
        assert!(error.quota_exhausted());
        assert_eq!(error.code.as_deref(), Some("quota:five_hour"));
        assert_eq!(error.retry_after, None);
    }

    #[test]
    fn quota_reset_accepts_fractional_unix_seconds_and_clamps_before_duration() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let info = json!({"status":"rejected","resetsAt":now + 3600.25});
        assert!(info["resetsAt"].as_u64().is_none());
        let error = quota_failure(classified(ErrorClass::Other, "fixture"), Some(&info), false);
        let reset = error.retry_after.expect("fractional future reset preserved").as_secs_f64();
        assert!((3590.0..=3600.25).contains(&reset));
        let huge = json!({"status":"rejected","resetsAt":1e300});
        let error = quota_failure(classified(ErrorClass::Other, "fixture"), Some(&huge), false);
        assert_eq!(error.retry_after, Some(MAX_QUOTA_RESET));
    }

    #[test]
    fn cancelled_turn_is_not_relabelled_as_quota() {
        let error = quota_failure(classified(ErrorClass::Cancelled, "cancelled"), None, true);
        assert_eq!(error.class, ErrorClass::Cancelled);
        assert!(!error.quota_exhausted());
    }

    #[test]
    fn ultracode_preserves_explicit_effort_and_gateway_settings() {
        let route: Route = serde_json::from_value(json!({"provider":"p","model":"m","mode":"cli",
            "reasoning_effort":"high","options":{"ultracode":true}})).unwrap();
        let mut args = Vec::new();
        let settings = json!({"env":{"gateway":"override"}});
        add_turn_options(&mut args, &route, settings.clone());
        assert_eq!(&args[..3], ["--effort", "high", "--settings"]);
        assert_eq!(args.len(), 4);
        assert_eq!(serde_json::from_str::<Value>(&args[3]).unwrap(),
            json!({"env":settings["env"], "ultracode":true}));
    }

    #[test]
    fn gateway_capabilities_follow_file_precedence_without_copying_other_env() {
        let data = tempfile::tempdir().unwrap();
        let home = data.path().join("home");
        let cwd = data.path().join("project/nested");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        let env = Sys::new(
            vec![(MODEL_CAPABILITIES.into(), "shell=effort".into())],
            home.clone(),
            data.path().into(),
        );
        std::fs::write(home.join(".claude/settings.json"), json!({"env":{MODEL_CAPABILITIES:"user=effort","ANTHROPIC_AUTH_TOKEN":"fixture-private"}}).to_string()).unwrap();
        let project = cwd.parent().unwrap();
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(project.join(".claude/settings.json"), json!({"env":{MODEL_CAPABILITIES:"unrelated=effort;claude-fable-*=effort,mid_conv_system;claude-fable-5-2=-effort;claude-fable-*=effort"}}).to_string()).unwrap();
        let settings = local_gateway_settings(&env, &cwd, true).unwrap();
        assert_eq!(
            settings["env"][MODEL_CAPABILITIES],
            "unrelated=effort;claude-fable-*=effort,mid_conv_system;claude-fable-5-2=-effort;claude-fable-*=effort;*=-mid_conv_system,-per_turn_effort"
        );
        assert_eq!(settings["env"].as_object().unwrap().len(), 1);
        assert!(!settings.to_string().contains("fixture-private"));
        std::fs::write(
            cwd.join(".claude/settings.local.json"),
            json!({"env":{MODEL_CAPABILITIES:"local=effort;"}}).to_string(),
        )
        .unwrap();
        assert_eq!(
            local_gateway_settings(&env, &cwd, true).unwrap()["env"]
                [MODEL_CAPABILITIES],
            "local=effort;*=-mid_conv_system,-per_turn_effort"
        );
    }

    #[test]
    fn gateway_capabilities_fail_closed_on_bad_settings_but_restricted_ignores_files() {
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data.path().join(".claude")).unwrap();
        std::fs::write(
            data.path().join(".claude/settings.json"),
            b"invalid-json-private",
        )
        .unwrap();
        let env = Sys::new(
            vec![(
                MODEL_CAPABILITIES.into(),
                "shell=effort;claude-fable-5-2=effort".into(),
            )],
            data.path().into(),
            data.path().into(),
        );
        let error =
            local_gateway_settings(&env, data.path(), true).unwrap_err();
        assert!(!error.message.contains("invalid-json-private"));
        assert_eq!(
            local_gateway_settings(&env, data.path(), false).unwrap()["env"]
                [MODEL_CAPABILITIES],
            "shell=effort;claude-fable-5-2=effort;*=-mid_conv_system,-per_turn_effort"
        );
        std::fs::write(
            data.path().join(".claude/settings.json"),
            json!({"env":{MODEL_CAPABILITIES:42}}).to_string(),
        )
        .unwrap();
        assert!(local_gateway_settings(&env, data.path(), true).is_err());
    }
}

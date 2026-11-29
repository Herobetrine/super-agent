mod common;

use common::*;
use futures::future::BoxFuture;
use sa_engine::{Engine, adapter::*};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

// Wall-clock assertions get an exclusive fixture. Other scenarios can run
// together; concurrency inside each engine and its adapters is unrestricted.
static FIXTURES: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

struct Slow {
    inner: Arc<dyn Adapter>,
    local: bool,
    delay: Duration,
    gate: Gate,
    full: AtomicUsize,
    full_polls: Arc<AtomicUsize>,
    selected: AtomicUsize,
    revision: AtomicUsize,
    fail: AtomicBool,
}

impl Slow {
    fn new(fx: &Fx, agent: &str, local: bool, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: adapters(&fx.shared)
                .into_iter()
                .find(|a| a.agent() == agent)
                .unwrap(),
            local,
            delay,
            gate: Gate::new(),
            full: 0.into(),
            full_polls: Arc::new(AtomicUsize::new(0)),
            selected: 0.into(),
            revision: 0.into(),
            fail: false.into(),
        })
    }
}

impl Adapter for Slow {
    fn agent(&self) -> &'static str {
        self.inner.agent()
    }

    fn local_catalog(&self) -> Value {
        if !self.local {
            return Value::Null;
        }
        let mut value = t1_catalog();
        let model = if self.revision.load(SeqCst) == 0 {
            "default"
        } else {
            "review"
        };
        value["default"]["model"] = json!(model);
        value["providers"][0]["models"] = json!([{"id":model}]);
        value
    }
    fn catalog_revision(&self) -> String {
        self.revision.load(SeqCst).to_string()
    }
    fn cli_info(&self) -> BoxFuture<'static, Value> {
        Box::pin(async { json!({"version":"1.2.3","compatibility":"unverified"}) })
    }
    fn catalog(&self) -> BoxFuture<'static, anyhow::Result<Catalog>> {
        self.full.fetch_add(1, SeqCst);
        let (delay, gate, fail) = (self.delay, self.gate.clone(), self.fail.load(SeqCst));
        let polls = self.full_polls.clone();
        let generation = self.revision.load(SeqCst);
        let catalog = self.inner.catalog();
        Box::pin(async move {
            let waiting = gate.wait();
            tokio::pin!(waiting);
            std::future::poll_fn(|cx| {
                polls.fetch_add(1, SeqCst);
                waiting.as_mut().poll(cx)
            }).await;
            tokio::time::sleep(delay).await;
            anyhow::ensure!(!fail, "injected catalog failure");
            let mut value = catalog.await?.value;
            value["generation"] = json!(generation);
            if generation > 0 && value["default"]["model"] == "default" {
                value["default"]["model"] = json!("review");
            }
            Ok(Catalog { value })
        })
    }
    fn catalog_for_route(&self, _: Route) -> Option<BoxFuture<'static, anyhow::Result<Catalog>>> {
        self.selected.fetch_add(1, SeqCst);
        let catalog = self.inner.catalog();
        Some(Box::pin(async move {
            let mut catalog = catalog.await?;
            catalog.value["providers"][0]["models"]
                .as_array_mut()
                .unwrap()
                .push(json!({"id":"new-model"}));
            Ok(catalog)
        }))
    }
    fn run(
        &self,
        req: RunRequest,
        host: Arc<dyn TurnHost>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<RunOutcome, AdapterError>> {
        self.inner.run(req, host, events, cancel)
    }
}

enum RevisionScenario {
    OldFailure(Gate),
    Churn { offers_review: bool },
}

struct RevisionProbe {
    inner: Arc<dyn Adapter>,
    revision: AtomicUsize,
    full: AtomicUsize,
    scenario: RevisionScenario,
}

impl Adapter for RevisionProbe {
    fn agent(&self) -> &'static str {
        "codex"
    }

    fn local_catalog(&self) -> Value {
        if matches!(self.scenario, RevisionScenario::OldFailure(_)) {
            self.revision.store(1, SeqCst);
        }
        Value::Null
    }

    fn catalog_revision(&self) -> String {
        self.revision.load(SeqCst).to_string()
    }

    fn catalog(&self) -> BoxFuture<'static, anyhow::Result<Catalog>> {
        self.full.fetch_add(1, SeqCst);
        match &self.scenario {
            RevisionScenario::OldFailure(gate) if self.revision.load(SeqCst) == 0 => {
                let gate = gate.clone();
                Box::pin(async move {
                    gate.wait().await;
                    anyhow::bail!("revision A discovery failed");
                })
            }
            RevisionScenario::OldFailure(_) => self.inner.catalog(),
            RevisionScenario::Churn { offers_review } => {
                self.revision.fetch_add(1, SeqCst);
                let mut value = t1_catalog();
                if !offers_review {
                    value["providers"][0]["models"] = json!([{"id":"default"}]);
                }
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    Ok(Catalog { value })
                })
            }
        }
    }

    fn run(
        &self,
        req: RunRequest,
        host: Arc<dyn TurnHost>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<RunOutcome, AdapterError>> {
        self.inner.run(req, host, events, cancel)
    }
}

async fn cold_review_ticket(scenario: RevisionScenario) -> (Fx, i64, Arc<RevisionProbe>) {
    let mut fx = fixture();
    let mut params = fx.params().profile("full");
    params.selections =
        Some(json!({"codex":{"provider":"test-local","model":"review","mode":"cli"}}));
    let ticket = fx.create(params).await;
    fx.engine
        .db()
        .tx(|q| q.run("DELETE FROM catalog_cache", &[]))
        .unwrap();
    fx.engine.close().await;
    let adapter = Arc::new(RevisionProbe {
        inner: adapters(&fx.shared)
            .into_iter()
            .find(|a| a.agent() == "codex")
            .unwrap(),
        revision: 0.into(),
        full: 0.into(),
        scenario,
    });
    fx.engine = Engine::open(&fx.data, vec![adapter.clone()], quiet()).unwrap();
    (fx, ticket, adapter)
}

#[tokio::test]
async fn old_catalog_failure_is_retried_with_the_revision_current_when_admission_waits() {
    let _fixture = FIXTURES.read().await;
    let release = Gate::new();
    let (fx, ticket, adapter) =
        cold_review_ticket(RevisionScenario::OldFailure(release.clone())).await;
    let (_, old) = fx.engine.catalog_updates("codex", true);
    fx.until(|| adapter.full.load(SeqCst) == 1).await;
    fx.engine.start().unwrap();
    fx.until(|| adapter.revision.load(SeqCst) == 1).await;
    assert_eq!(
        fx.int("SELECT count(*) FROM events WHERE kind='route.requested'"),
        0
    );
    release.open();
    assert_eq!(
        old.unwrap().await.unwrap_err(),
        "revision A discovery failed"
    );
    fx.until(|| {
        root_state(&fx.engine, ticket) == "done"
            || fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'") > 0
    })
    .await;
    assert_eq!(
        fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'"),
        0
    );
    assert_eq!(
        fx.shared.calls(|c| Some(c.req.route.model.clone())),
        ["review"]
    );
    assert_eq!(adapter.full.load(SeqCst), 2);
    fx.engine.close().await;
}

#[tokio::test]
async fn catalog_revision_churn_caps_rediscovery_and_releases_the_writer_slot() {
    let _fixture = FIXTURES.read().await;
    for offers_review in [true, false] {
        let (fx, ticket, adapter) =
            cold_review_ticket(RevisionScenario::Churn { offers_review }).await;
        assert_eq!(fx.int("SELECT count(*) FROM jobs WHERE writing=1"), 1);
        fx.engine.start().unwrap();
        fx.until(|| {
            root_state(&fx.engine, ticket) == "done"
                || fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'") > 0
                || adapter.full.load(SeqCst) > 3
        })
        .await;
        assert_eq!(
            adapter.full.load(SeqCst),
            3,
            "initial probe plus two rediscoveries"
        );
        fx.until(|| fx.engine.active_count() == 0).await;
        assert_eq!(
            fx.int("SELECT count(*) FROM events WHERE kind='turn.admitted'"),
            1
        );
        if offers_review {
            assert_eq!(
                fx.shared.calls(|c| Some(c.req.route.model.clone())),
                ["review"]
            );
            assert_eq!(
                fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'"),
                0
            );
        } else {
            assert_eq!(
                fx.int("SELECT count(*) FROM events WHERE kind='route.requested'"),
                0
            );
            let retries = payloads(
                &fx,
                "SELECT payload FROM events WHERE kind='turn.retry_scheduled'",
            );
            assert_eq!(retries.len(), 1);
            assert_eq!(
                retries[0]["code"],
                sa_engine::resilience::CODE_ROUTE_PROBE_FAILED
            );
        }
        fx.engine.close().await;
    }
}

fn fixture() -> Fx {
    Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog())
}

async fn reopen(fx: &mut Fx, agents: &[Arc<Slow>]) {
    fx.engine.close().await;
    let adapters = agents
        .iter()
        .map(|a| a.clone() as Arc<dyn Adapter>)
        .collect();
    fx.engine = Engine::open(&fx.data, adapters, quiet()).unwrap();
}

async fn received_packet(fx: &Fx, ticket: i64) -> (f64, Value) {
    fx.engine.start().unwrap();
    fx.until(|| fx.shared.count(|c| c.req.ticket == ticket) > 0)
        .await;
    fx.shared
        .calls(|c| (c.req.ticket == ticket).then(|| (c.received_at, c.packet.clone())))
        .into_iter()
        .next()
        .unwrap()
}

async fn packet(fx: &Fx, ticket: i64) -> Value {
    let (received, packet) = received_packet(fx, ticket).await;
    let job = packet["job"].as_i64().unwrap();
    let turn = packet["turn"].as_i64().unwrap();
    let admission = fx.engine.db().with(|q| q.one(
        "SELECT ts FROM events WHERE ticket=? AND job=? AND turn=? AND kind='turn.admitted' ORDER BY seq LIMIT 1",
        &[&ticket, &job, &turn],
    )).unwrap().unwrap();
    let elapsed = received - admission["ts"].as_f64().unwrap();
    assert!(
        (0.0..1.0).contains(&elapsed),
        "ticket {ticket} took {elapsed:.3}s from admission to packet"
    );
    packet
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_admissions_share_slow_refresh_then_restart_uses_persisted_menu() {
    let _fixture = FIXTURES.write().await;
    let mut fx = fixture();
    let lead = Slow::new(&fx, "codex", true, Duration::from_secs(5));
    reopen(&mut fx, std::slice::from_ref(&lead)).await;
    for _ in 0..3 {
        let id = fx.create(fx.params()).await;
        let menu = packet(&fx, id).await["delegate_models"]["codex"].clone();
        assert_eq!(menu["partial"], true);
        assert_eq!(menu["models"], json!(["default"]));
        fx.finish(id, "done").await;
    }
    lead.gate.open();
    fx.until(|| fx.int("SELECT count(*) FROM catalog_cache WHERE agent='codex'") == 1)
        .await;
    assert_eq!(lead.full.load(SeqCst), 1);
    for restart in [false, true] {
        if restart {
            reopen(&mut fx, std::slice::from_ref(&lead)).await;
        }
        let id = fx.create(fx.params()).await;
        let menu = packet(&fx, id).await["delegate_models"]["codex"].clone();
        assert!(menu.get("partial").is_none());
        assert_eq!(menu["models"], json!(["default", "review"]));
        fx.finish(id, "done").await;
        assert_eq!(lead.full.load(SeqCst), 1);
    }
    let row = fx
        .all("SELECT fingerprint,value FROM catalog_cache WHERE agent='codex'")
        .pop()
        .unwrap();
    let value: Value = serde_json::from_str(row["value"].as_str().unwrap()).unwrap();
    assert_eq!(value["cli"]["version"], "1.2.3");
    assert!(row["fingerprint"].as_str().unwrap().contains("1.2.3"));
    fx.engine.close().await;
}

#[tokio::test]
async fn cold_selected_leads_use_a_matching_cache_or_join_the_refresh_before_probing() {
    let _fixture = FIXTURES.read().await;
    for (agent, provider, model) in [
        ("antigravity", "google", "gemini-4-hydrogen-low"),
        ("codex", "test-local", "gpt-6.2-sol"),
    ] {
        for revision_changed in [false, true] {
            let selected = json!({
                "provider":provider, "model":model, "mode":"cli", "reasoning_effort":"low",
            });
            let mut catalog = t1_catalog();
            catalog["providers"] = json!([{"id":provider,"models":[
                {"id":model,"reasoningEfforts":["low"]},
            ]}]);
            catalog["default"] = selected.clone();
            let mut fx = Fx::new(script(|_| async { Ok("done".into()) }), catalog);
            let original = Slow::new(&fx, agent, false, Duration::ZERO);
            original.gate.open();
            reopen(&mut fx, std::slice::from_ref(&original)).await;
            let saved = fx.engine.request_catalog(agent, true).await.unwrap();
            assert!(
                sa_engine::protocol::options(Some(&saved), Some(&selected))
                    .unwrap()
                    .is_some()
            );
            let mut params = fx.params().lead(agent);
            params.selections = Some(json!({(agent): selected}));
            let ticket = fx.create(params).await;

            let slow = Slow::new(&fx, agent, false, Duration::ZERO);
            slow.revision.store(usize::from(revision_changed), SeqCst);
            reopen(&mut fx, std::slice::from_ref(&slow)).await;
            let (_, refresh) = fx.engine.catalog_updates(agent, true);
            fx.until(|| slow.full_polls.load(SeqCst) == 1).await;
            fx.engine.start().unwrap();
            if revision_changed {
                // The background refresh is parked after its first poll.
                // The admission is the only other poller until we open the gate.
                fx.until(|| slow.full_polls.load(SeqCst) > 1 || slow.selected.load(SeqCst) > 0)
                    .await;
                assert_eq!(slow.selected.load(SeqCst), 0);
                assert_eq!(
                    fx.int("SELECT count(*) FROM events WHERE kind='route.requested'"),
                    0
                );
                slow.gate.open();
            }
            fx.finish(ticket, "done").await;
            assert_eq!(
                fx.shared
                    .calls(|c| (c.req.ticket == ticket).then(|| c.req.route.clone())),
                [Route {
                    provider: provider.into(),
                    model: model.into(),
                    mode: "cli".into(),
                    reasoning_effort: Some("low".into()),
                    options: Default::default(),
                }]
            );
            assert_eq!(
                fx.int("SELECT count(*) FROM events WHERE kind='turn.admitted'"),
                1
            );
            assert_eq!(
                fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'"),
                0
            );
            assert_eq!(
                fx.int("SELECT turn FROM events WHERE kind='route.requested'"),
                1
            );
            assert_eq!(slow.full.load(SeqCst), 1);
            assert_eq!(slow.selected.load(SeqCst), 0);
            if !revision_changed {
                assert!(
                    !slow.gate.is_open(),
                    "admission must use the matching snapshot"
                );
                slow.gate.open();
            }
            refresh.unwrap().await.unwrap();
            fx.engine.close().await;
        }
    }
}

#[tokio::test]
async fn selected_admission_revalidates_a_revision_changed_during_discovery() {
    let _fixture = FIXTURES.read().await;
    for removed in [false, true] {
        let mut fx = fixture();
        let original = Slow::new(&fx, "codex", false, Duration::ZERO);
        original.gate.open();
        reopen(&mut fx, std::slice::from_ref(&original)).await;
        fx.engine.request_catalog("codex", true).await.unwrap();
        let mut params = fx.params();
        params.selections =
            Some(json!({"codex":{"provider":"test-local","model":"review","mode":"cli"}}));
        let ticket = fx.create(params).await;

        let slow = Slow::new(&fx, "codex", false, Duration::ZERO);
        slow.revision.store(1, SeqCst);
        reopen(&mut fx, std::slice::from_ref(&slow)).await;
        let (_, stale) = fx.engine.catalog_updates("codex", true);
        fx.until(|| slow.full_polls.load(SeqCst) == 1).await;
        fx.engine.start().unwrap();
        fx.until(|| slow.full_polls.load(SeqCst) > 1 || slow.selected.load(SeqCst) > 0)
            .await;
        assert_eq!(slow.selected.load(SeqCst), 0);

        let mut latest = t1_catalog();
        if removed {
            latest["default"]["model"] = json!("other-model");
            latest["providers"][0]["models"] = json!([{"id":"other-model"}]);
        }
        let started = Gate::new();
        let release = Gate::new();
        fx.shared.set_catalog(Arc::new({
            let (started, release) = (started.clone(), release.clone());
            move || {
                let (started, release, latest) = (started.clone(), release.clone(), latest.clone());
                Box::pin(async move {
                    started.open();
                    release.wait().await;
                    Ok(latest)
                })
            }
        }));
        slow.revision.store(2, SeqCst);
        slow.gate.open();
        let stale = stale.unwrap().await.unwrap();
        assert_eq!(stale["generation"], 1);
        assert!(
            stale["providers"][0]["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["id"] == "review")
        );
        fx.until(|| started.is_open() || fx.shared.count(|_| true) > 0)
            .await;
        assert!(started.is_open(), "admission must discover the new revision");
        assert_eq!(slow.full.load(SeqCst), 2);
        assert_eq!(
            fx.int("SELECT count(*) FROM events WHERE kind='route.requested'"),
            0
        );
        release.open();

        if removed {
            fx.until(|| {
                fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'") == 1
                    || fx.shared.count(|_| true) > 0
            })
            .await;
            assert_eq!(
                fx.int("SELECT count(*) FROM events WHERE kind='route.requested'"),
                0
            );
            assert_eq!(
                fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'"),
                1
            );
            assert_eq!(fx.shared.count(|_| true), 0);
        } else {
            fx.finish(ticket, "done").await;
            assert_eq!(
                fx.shared.calls(|c| Some(c.req.route.model.clone())),
                ["review"]
            );
            assert_eq!(
                fx.int("SELECT turn FROM events WHERE kind='route.requested'"),
                1
            );
            assert_eq!(
                fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'"),
                0
            );
            assert_eq!(slow.selected.load(SeqCst), 0);
        }
        assert_eq!(slow.full.load(SeqCst), 2);
        assert_eq!(
            fx.int(
                "SELECT json_extract(value,'$.generation') FROM catalog_cache WHERE agent='codex'"
            ),
            2
        );
        fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_default_waits_for_only_its_own_shared_discovery() {
    let _fixture = FIXTURES.write().await;
    let mut fx = fixture();
    let lead = Slow::new(&fx, "codex", false, Duration::ZERO);
    let peer = Slow::new(&fx, "claude", false, Duration::from_secs(5));
    reopen(&mut fx, &[lead.clone(), peer.clone()]).await;
    let id = fx.begin(fx.params()).await;
    fx.until(|| lead.full.load(SeqCst) == 1 && peer.full.load(SeqCst) == 1)
        .await;
    assert_eq!(fx.shared.count(|_| true), 0);
    let released = sa_engine::db::now();
    lead.gate.open();
    let (received, result) = received_packet(&fx, id).await;
    assert!(
        (0.0..1.0).contains(&(received - released)),
        "lead waited after its own probe was released"
    );
    assert_eq!(result["delegate_models"]["claude"]["partial"], true);
    assert_eq!(lead.full.load(SeqCst), 1);
    assert_eq!(peer.full.load(SeqCst), 1);
    fx.finish(id, "done").await;
    peer.gate.open();
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_and_three_cached_admissions_share_one_slow_refresh() {
    let _fixture = FIXTURES.write().await;
    let mut fx = fixture();
    let original = Slow::new(&fx, "codex", true, Duration::ZERO);
    original.gate.open();
    reopen(&mut fx, std::slice::from_ref(&original)).await;
    fx.engine.request_catalog("codex", true).await.unwrap();
    let slow = Slow::new(&fx, "codex", true, Duration::from_secs(5));
    slow.revision.store(1, SeqCst);
    reopen(&mut fx, std::slice::from_ref(&slow)).await;
    let initial = tokio::time::timeout(
        Duration::from_secs(1),
        fx.engine.request_catalog("codex", false),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(initial["generation"], 0);
    let engine = fx.engine.clone();
    let forced = tokio::spawn(async move { engine.request_catalog("codex", true).await });
    for _ in 0..3 {
        let id = fx.create(fx.params()).await;
        assert_eq!(
            packet(&fx, id).await["delegate_models"]["codex"]["models"],
            json!(["default", "review"])
        );
        fx.finish(id, "done").await;
    }
    assert!(!forced.is_finished());
    assert_eq!(slow.full.load(SeqCst), 1);
    slow.gate.open();
    assert_eq!(forced.await.unwrap().unwrap()["generation"], 1);
    assert_eq!(slow.full.load(SeqCst), 1);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_revision_failed_refresh_preserves_menu_and_saved_entry() {
    let _fixture = FIXTURES.write().await;
    let mut fx = fixture();
    let lead = Slow::new(&fx, "codex", true, Duration::ZERO);
    reopen(&mut fx, std::slice::from_ref(&lead)).await;
    lead.gate.open();
    fx.engine.request_catalog("codex", true).await.unwrap();
    let before = fx.all("SELECT * FROM catalog_cache");
    lead.fail.store(true, SeqCst);
    lead.revision.store(1, SeqCst);
    let id = fx.create(fx.params()).await;
    let result = packet(&fx, id).await;
    assert_eq!(
        result["delegate_models"]["codex"]["models"],
        json!(["default", "review"])
    );
    fx.until(|| lead.full.load(SeqCst) >= 2).await;
    assert!(fx.engine.request_catalog("codex", true).await.is_err());
    fx.finish(id, "done").await;
    let id = fx.create(fx.params()).await;
    assert_eq!(
        packet(&fx, id).await["delegate_models"],
        result["delegate_models"]
    );
    assert_eq!(fx.all("SELECT * FROM catalog_cache"), before);
    fx.finish(id, "done").await;
    fx.engine.close().await;
}

#[tokio::test]
async fn new_ticket_binds_changed_local_default_while_existing_ticket_keeps_binding() {
    let _fixture = FIXTURES.write().await;
    let mut fx = fixture();
    let original = Slow::new(&fx, "codex", true, Duration::ZERO);
    original.gate.open();
    reopen(&mut fx, std::slice::from_ref(&original)).await;
    fx.engine.request_catalog("codex", true).await.unwrap();
    let old = fx.begin(fx.params()).await;
    fx.finish(old, "done").await;
    let slow = Slow::new(&fx, "codex", true, Duration::ZERO);
    slow.revision.store(1, SeqCst);
    reopen(&mut fx, std::slice::from_ref(&slow)).await;
    let new = fx.create(fx.params()).await;
    packet(&fx, new).await;
    fx.finish(new, "done").await;
    fx.until(|| slow.full_polls.load(SeqCst) == 1).await;
    fx.engine.follow(old, "continue", false).unwrap();
    // The previous revision can no longer validate the binding. Keep the
    // refresh gated until the resumed turn has joined it, then check that
    // validation preserves the old model even though the default changed.
    fx.until(|| slow.full_polls.load(SeqCst) > 1 || slow.selected.load(SeqCst) > 0)
        .await;
    assert_eq!(slow.selected.load(SeqCst), 0);
    assert_eq!(
        fx.int(&format!(
            "SELECT count(*) FROM events WHERE ticket={old} AND turn=2 AND kind='route.requested'"
        )),
        0
    );
    slow.gate.open();
    fx.finish(old, "done").await;
    assert_eq!(
        fx.shared.calls(|c| Some(c.req.route.model.clone())),
        ["default", "review", "default"]
    );
    let row = fx
        .all(&format!(
            "SELECT r.route FROM native_routes r JOIN jobs j ON r.job=j.id WHERE j.ticket={new}"
        ))
        .pop()
        .unwrap();
    let binding: Value = serde_json::from_str(row["route"].as_str().unwrap()).unwrap();
    assert_eq!(binding["model"], "review");
    assert_eq!(slow.full.load(SeqCst), 1);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_unknown_default_waits_for_current_binding() {
    let _fixture = FIXTURES.read().await;
    let mut fx = fixture();
    let old = Slow::new(&fx, "codex", false, Duration::ZERO);
    old.gate.open();
    reopen(&mut fx, std::slice::from_ref(&old)).await;
    fx.engine.request_catalog("codex", true).await.unwrap();

    let current = Slow::new(&fx, "codex", false, Duration::ZERO);
    current.revision.store(1, SeqCst);
    reopen(&mut fx, std::slice::from_ref(&current)).await;
    let ticket = fx.begin(fx.params()).await;
    fx.until(|| current.full.load(SeqCst) == 1).await;
    assert_eq!(fx.int("SELECT count(*) FROM native_routes"), 0);
    current.gate.open();
    fx.finish(ticket, "done").await;
    assert_eq!(
        fx.shared.calls(|c| Some(c.req.route.model.clone())),
        ["review"]
    );
    assert_eq!(current.full.load(SeqCst), 1);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_merges_only_failed_unchanged_sources_and_persists_the_menu() {
    let _fixture = FIXTURES.write().await;
    let mut old = t1_catalog();
    old["providers"] = json!([
        {"id":"a","models":[{"id":"old-a"}]},
        {"id":"b","models":[{"id":"old-b"}]},
        {"id":"removed","models":[{"id":"gone"}]},
        {"id":"edited","sourceIdentity":"endpoint-1","models":[{"id":"private"}]}
    ]);
    let mut fx = Fx::new(script(|_| async { Ok("done".into()) }), old.clone());
    fx.engine.request_catalog("codex", true).await.unwrap();
    let mut live = old;
    live["default"] = json!({"provider":"b","model":"new-b","mode":"cli"});
    live["providers"] = json!([
        {"id":"a","catalogError":true,"available":false,"models":[]},
        {"id":"b","models":[{"id":"new-b"}]},
        {"id":"edited","sourceIdentity":"endpoint-2","catalogError":true,"models":[]}
    ]);
    fx.shared.set_catalog(catalog_of(live));
    for _ in 0..2 {
        let merged = fx.engine.request_catalog("codex", true).await.unwrap();
        let sources = merged["providers"].as_array().unwrap();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0]["models"], json!([{"id":"old-a"}]));
        assert_eq!(sources[0]["available"], true);
        let pick_a = json!({"provider":"a","mode":"cli","model":"old-a"});
        let menu_a = sa_engine::protocol::options(Some(&merged), Some(&pick_a))
            .unwrap()
            .unwrap();
        assert_eq!(menu_a["models"], json!(["old-a"]));
        assert_eq!(sources[1]["models"], json!([{"id":"new-b"}]));
        assert_eq!(sources[2]["models"], json!([]));
    }
    fx.restart(quiet()).await;
    let id = fx.create(fx.params()).await;
    assert_eq!(
        packet(&fx, id).await["delegate_models"]["codex"]["models"],
        json!(["new-b"])
    );
    fx.finish(id, "done").await;
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fresh_empty_default_recovers_on_next_ticket_without_manual_refresh() {
    let _fixture = FIXTURES.read().await;
    let mut fx = fixture();
    let lead = Slow::new(&fx, "codex", false, Duration::ZERO);
    reopen(&mut fx, std::slice::from_ref(&lead)).await;
    lead.gate.open();
    let mut incomplete = t1_catalog();
    incomplete["default"]["model"] = json!("");
    incomplete["providers"][0]["models"] = json!([]);
    fx.shared.set_catalog(catalog_of(incomplete));
    let cached = fx.engine.request_catalog("codex", true).await.unwrap();
    assert_eq!(cached["default"]["model"], "");

    fx.shared.set_catalog(catalog_of(t1_catalog()));
    let id = fx.begin(fx.params()).await;
    fx.finish(id, "done").await;
    assert_eq!(
        fx.shared.calls(|c| Some(c.req.route.model.clone())),
        ["default"]
    );
    assert_eq!(lead.full.load(SeqCst), 2);
    assert_eq!(lead.selected.load(SeqCst), 0);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creation_revalidates_removed_custom_provider_after_revision_change() {
    let _fixture = FIXTURES.read().await;
    let mut fx = fixture();
    let lead = Slow::new(&fx, "codex", true, Duration::ZERO);
    reopen(&mut fx, std::slice::from_ref(&lead)).await;
    lead.gate.open();
    let mut catalog = t1_catalog();
    catalog["providers"].as_array_mut().unwrap().push(json!({
        "id":"custom-removed","models":[{"id":"saved-model"}]
    }));
    fx.shared.set_catalog(catalog_of(catalog));
    fx.engine.request_catalog("codex", true).await.unwrap();
    let params = || {
        let mut params = fx.params();
        params.selections = Some(json!({"codex":{
            "provider":"custom-removed","model":"saved-model","mode":"cli"
        }}));
        params
    };
    fx.create(params()).await;
    assert_eq!(lead.selected.load(SeqCst), 0);

    fx.shared.set_catalog(catalog_of(t1_catalog()));
    lead.revision.store(1, SeqCst);
    let error = fx.engine.create(params()).await.unwrap_err().to_string();
    assert!(
        ["codex", "custom-removed", "saved-model"]
            .iter()
            .all(|part| error.contains(*part)),
        "{error}"
    );
    assert_eq!(lead.selected.load(SeqCst), 1);
    assert_eq!(lead.full.load(SeqCst), 1);
    assert_eq!(fx.int("SELECT count(*) FROM tickets"), 1);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creation_distinguishes_unreadable_list_from_explicitly_disabled_route() {
    let _fixture = FIXTURES.read().await;
    let fx = fixture();
    let mut partial = t1_catalog();
    partial["providers"][0]["catalogError"] = json!(true);
    fx.shared.set_catalog(catalog_of(partial));
    for (provider, model, accepted) in [
        ("test-local", "unknown", true),
        ("test-local", "disabled", false),
        ("removed", "unknown", false),
    ] {
        let mut params = fx.params();
        params.selections = Some(json!({"codex":{"provider":provider,"model":model,"mode":"cli"}}));
        assert_eq!(
            fx.engine.create(params).await.is_ok(),
            accepted,
            "{provider}/{model}"
        );
    }
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_endpoint_keeps_current_saved_models_selectable_at_creation() {
    let _fixture = FIXTURES.read().await;
    let mut fx = fixture();
    let lead = Slow::new(&fx, "codex", true, Duration::ZERO);
    reopen(&mut fx, std::slice::from_ref(&lead)).await;
    lead.gate.open();
    let mut catalog = t1_catalog();
    catalog["providers"][0]["sourceIdentity"] = json!("custom-endpoint");
    catalog["providers"][0]["models"] =
        json!([{"id":"old"},{"id":"shared","reasoningEfforts":["high"]}]);
    fx.shared.set_catalog(catalog_of(catalog.clone()));
    fx.engine.request_catalog("codex", true).await.unwrap();

    lead.revision.store(1, SeqCst);
    let models = json!([{"id":"new"},{"id":"shared","reasoningEfforts":[]}]);
    catalog["providers"][0]["models"] = models;
    catalog["providers"][0]["catalogError"] = json!(true);
    catalog["providers"][0]["defaultModel"] = json!("new");
    catalog["default"]["model"] = json!("new");
    fx.shared.set_catalog(catalog_of(catalog));
    let merged = fx.engine.request_catalog("codex", true).await.unwrap();
    assert_eq!(
        merged["providers"][0]["models"],
        json!([{"id":"new"},{"id":"shared","reasoningEfforts":[]},{"id":"old"}])
    );
    assert_eq!(merged["providers"][0]["defaultModel"], "new");
    assert_eq!(merged["default"]["model"], "new");
    let selection = json!({"provider":"test-local","model":"new","mode":"cli"});
    let menu = sa_engine::protocol::options(Some(&merged), Some(&selection))
        .unwrap()
        .unwrap();
    assert_eq!(menu["models"], json!(["new", "shared", "old"]));
    let mut params = fx.params();
    params.selections = Some(json!({"codex":selection}));
    fx.create(params).await;
    assert_eq!(lead.selected.load(SeqCst), 0);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failover_uses_completed_refresh_for_its_only_provisional_alternative() {
    let _fixture = FIXTURES.read().await;
    let release_child = Gate::new();
    let gate = release_child.clone();
    let mut fx = Fx::new(
        script(move |c| {
            let gate = gate.clone();
            async move {
                if c.depth() == 0 && c.turn() == 1 {
                    return Ok(send(json!({})));
                }
                if c.depth() > 0 && c.name == "deepseek" {
                    gate.wait().await;
                    let mut error = AdapterError::new(
                        ErrorClass::RouteUnavailable,
                        "fixture route unavailable",
                    );
                    error.code = Some(sa_engine::resilience::CODE_ROUTE_NOT_CONFIGURED.into());
                    return Err(error);
                }
                Ok("done".into())
            }
        }),
        t1_catalog(),
    );
    let lead = Slow::new(&fx, "codex", true, Duration::ZERO);
    let alternative = Slow::new(&fx, "claude", false, Duration::ZERO);
    let child = Slow::new(&fx, "deepseek", true, Duration::ZERO);
    lead.gate.open();
    child.gate.open();
    reopen(&mut fx, &[lead, alternative.clone(), child]).await;
    // Codex can run its locally configured default, but its published menu
    // confirmed it unavailable for delegation. It comes first in failover order.
    let mut unavailable = t1_catalog();
    unavailable["providers"][0]["available"] = json!(false);
    fx.shared.set_catalog(catalog_of(unavailable));
    fx.engine.request_catalog("codex", true).await.unwrap();
    fx.shared.set_catalog(catalog_of(t1_catalog()));
    let ticket = fx.begin(fx.params().failover(true)).await;
    fx.until(|| fx.shared.count(|c| c.name == "deepseek") == 1)
        .await;
    let menus = fx.shared.calls(|c| {
        (c.req.ticket == ticket && c.packet["depth"] == 0)
            .then(|| c.packet["delegate_models"].clone())
    });
    assert_eq!(menus.len(), 1);
    assert_eq!(menus[0]["codex"]["available"], false);
    assert!(menus[0]["codex"].get("partial").is_none());
    assert_eq!(menus[0]["claude"]["partial"], true);
    assert_eq!(menus[0]["claude"]["available"], false);

    let (cached, refresh) = fx.engine.catalog_updates("claude", false);
    assert!(cached.is_none());
    alternative.gate.open();
    refresh.unwrap().await.unwrap();
    release_child.open();
    fx.finish(ticket, "done").await;
    let replacements = fx.all(
        "SELECT j.agent,j.state,j.result FROM job_failovers f JOIN jobs j ON j.id=f.replacement",
    );
    assert_eq!(replacements.len(), 1);
    assert_eq!(replacements[0]["agent"], "claude");
    assert_eq!(replacements[0]["state"], "done");
    assert_eq!(replacements[0]["result"], "done");
    fx.engine.close().await;
}

#[tokio::test]
async fn expired_menu_miss_uses_one_targeted_probe_after_the_full_refresh() {
    let _fixture = FIXTURES.write().await;
    let mut fx = fixture();
    let lead = Slow::new(&fx, "codex", true, Duration::ZERO);
    reopen(&mut fx, std::slice::from_ref(&lead)).await;
    lead.gate.open();
    fx.engine.request_catalog("codex", true).await.unwrap();
    fx.engine
        .db()
        .with(|q| {
            q.run("UPDATE catalog_cache SET fetched_at=0", &[])?;
            Ok(())
        })
        .unwrap();
    let fresh = Slow::new(&fx, "codex", true, Duration::ZERO);
    reopen(&mut fx, std::slice::from_ref(&fresh)).await;
    let mut params = fx.params();
    params.selections =
        Some(json!({"codex":{"provider":"test-local","model":"new-model","mode":"cli"}}));
    let id = fx.create(params).await;
    assert_eq!(
        fresh.selected.load(SeqCst),
        1,
        "creation checks the miss once"
    );
    let (_, refresh) = fx.engine.catalog_updates("codex", true);
    fx.until(|| fresh.full_polls.load(SeqCst) == 1).await;
    fx.engine.start().unwrap();
    fx.until(|| fresh.full_polls.load(SeqCst) > 1 || fresh.selected.load(SeqCst) > 1)
        .await;
    assert_eq!(
        fresh.selected.load(SeqCst),
        1,
        "admission waits for the full refresh"
    );
    fresh.gate.open();
    refresh.unwrap().await.unwrap();
    received_packet(&fx, id).await;
    assert_eq!(
        fresh.selected.load(SeqCst),
        2,
        "admission checks the miss once"
    );
    assert_eq!(
        fx.shared.calls(|c| Some(c.req.route.model.clone())),
        ["new-model"]
    );
    assert_eq!(fresh.full.load(SeqCst), 1);
    fx.finish(id, "done").await;
    fx.engine.close().await;
}

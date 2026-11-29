//! Engine-level resilience (spec §9.2 D-F and I): classified retries for
//! every job, session resume, parent notice, give-up reports, provider
//! rotation, stall recovery, breaker waits and the legacy pass-through rule.

mod common;

use common::*;
use sa_engine::adapter::{AdapterError, AdapterEvent, ErrorClass, Route};
use sa_engine::resilience::{Resilience, ResilienceConfig, ResilienceOptions, classify};
use sa_engine::runner::{PassThroughRunner, ResilientRunner, StaticRotation};
use sa_engine::{CreateParams, EngineOptions};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn fast() -> ResilienceConfig {
    ResilienceConfig {
        first_frame: Duration::from_millis(400),
        model_idle: Duration::from_millis(400),
        tool_idle: Duration::from_secs(5),
        turn_hard_cap: Duration::from_secs(20),
        interrupt_grace: Duration::from_millis(100),
        retry_base: Duration::from_millis(20),
        retry_cap: Duration::from_millis(80),
        breaker_threshold: 3,
        breaker_window: Duration::from_secs(60),
        breaker_open: Duration::from_millis(300),
    }
}

fn resilient(config: ResilienceConfig) -> EngineOptions {
    let resilience = Resilience::with_options(
        config,
        ResilienceOptions {
            rng: Box::new(|| 1.0),
            ..Default::default()
        },
    );
    EngineOptions {
        runner: Arc::new(ResilientRunner::with_resilience(resilience)),
        ..quiet()
    }
}

fn route(provider: &str, model: &str) -> Route {
    Route {
        provider: provider.into(),
        model: model.into(),
        mode: "cli".into(),
        options: Default::default(),
        reasoning_effort: None,
    }
}

/// Root sends one child on turn 1 and otherwise reports what it saw.
fn lead(c: &Ctx) -> Option<String> {
    if c.depth() > 0 {
        return None;
    }
    Some(if c.turn() == 1 { send(json!({})) } else { "merged".into() })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transient_child_failure_retries_with_resumed_session_and_notifies_parent() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let a = attempts.clone();
    let fx = Fx::with(
        script(move |c| {
            let a = a.clone();
            async move {
                if let Some(text) = lead(&c) {
                    return Ok(text);
                }
                if a.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = c.events.send(AdapterEvent::Session("native-1".into()));
                    let mut e = classify::from_http_status(503, None);
                    e.session_id = Some("native-1".into());
                    return Err(e);
                }
                assert_eq!(c.req.session_id.as_deref(), Some("native-1"));
                assert!(!c.packet["recovery"].is_null());
                assert!(c.req.prompt.contains("previous attempt of this turn was interrupted"));
                Ok("recovered".into())
            }
        }),
        t1_catalog(),
        resilient(fast()),
    );
    let id = fx.begin(fx.params()).await;
    fx.finish(id, "done").await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let retries = payloads(&fx, "SELECT payload FROM events WHERE kind='turn.retry_scheduled'");
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0]["class"], json!("overloaded"));
    assert_eq!(retries[0]["resume_session"], json!(true));
    assert_eq!(fx.int("SELECT count(*) FROM native_sessions WHERE session='native-1'"), 1);
    let child = fx.int("SELECT id FROM jobs WHERE parent IS NOT NULL");
    assert_eq!(fx.all(&format!("SELECT result FROM jobs WHERE id={child}"))[0]["result"], json!("recovered"));
    let root = fx.engine.root(id).unwrap()["id"].as_i64().unwrap();
    let notes = fx.engine.notes(root).unwrap();
    assert!(notes.iter().any(|n| n["sender"] == json!("platform")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permanent_child_failure_gives_up_and_reports_a_non_retryable_failure() {
    let fx = Fx::with(
        script(|c| async move {
            if c.depth() > 0 {
                return Err(classify::from_http_status(401, None));
            }
            if c.turn() == 1 {
                return Ok(send(json!({})));
            }
            let report = &c.packet["reports"][0];
            if report["state"] == json!("failed") {
                assert_eq!(report["failure"]["class"], json!("auth"));
                assert_eq!(report["failure"]["retryable"], json!(false));
                assert!(c.req.prompt.contains("re-dispatch that work to a different harness"));
            }
            Ok("noted".into())
        }),
        t1_catalog(),
        resilient(fast()),
    );
    let id = fx.begin(fx.params()).await;
    fx.finish(id, "partial").await;
    let gave_up = payloads(&fx, "SELECT payload FROM events WHERE kind='turn.gave_up'");
    assert_eq!(gave_up.len(), 1);
    assert_eq!(gave_up[0]["class"], json!("auth"));
    assert_eq!(fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL AND state='failed'"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unavailable_route_rotates_to_the_next_configured_provider() {
    let mut rotation = HashMap::new();
    rotation.insert("deepseek".to_string(), vec![route("test-local", "default"), route("other", "foreign")]);
    let opts = EngineOptions {
        rotation: Arc::new(StaticRotation(rotation)),
        ..resilient(fast())
    };
    let fx = Fx::with(
        script(|c| async move {
            if let Some(text) = lead(&c) {
                return Ok(text);
            }
            if c.req.route.provider == "test-local" {
                return Err(AdapterError::new(ErrorClass::RouteUnavailable, "所选供应商或模型暂时不可用"));
            }
            assert_eq!(c.req.route.model, "foreign");
            assert_eq!(c.req.session_id, None);
            Ok("served elsewhere".into())
        }),
        t1_catalog(),
        opts,
    );
    let id = fx.begin(fx.params()).await;
    fx.finish(id, "done").await;
    let rotated = payloads(&fx, "SELECT payload FROM events WHERE kind='route.rotated'");
    assert_eq!(rotated.len(), 1);
    assert_eq!(rotated[0]["to"], json!({"provider": "other", "model": "foreign", "mode": "cli"}));
    let child = fx.int("SELECT id FROM jobs WHERE parent IS NOT NULL");
    let bound: Value = serde_json::from_str(
        fx.all(&format!("SELECT route FROM native_routes WHERE job={child}"))[0]["route"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bound["provider"], json!("other"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn silent_stream_is_stopped_by_the_watchdog_and_retried() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let a = attempts.clone();
    let fx = Fx::with(
        script(move |c| {
            let a = a.clone();
            async move {
                if let Some(text) = lead(&c) {
                    return Ok(text);
                }
                if a.fetch_add(1, Ordering::SeqCst) == 0 {
                    c.cancel.cancelled().await;
                    return Err(AdapterError::new(ErrorClass::Cancelled, "已取消"));
                }
                Ok("answered".into())
            }
        }),
        t1_catalog(),
        resilient(fast()),
    );
    let id = fx.begin(fx.params()).await;
    fx.finish(id, "done").await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(fx.all("SELECT seq FROM events WHERE kind='turn.stalled'").len(), 1);
    let retries = payloads(&fx, "SELECT payload FROM events WHERE kind='turn.retry_scheduled'");
    assert_eq!(retries[0]["class"], json!("stalled"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_breaker_waits_for_the_route_without_spending_attempts() {
    let config = ResilienceConfig {
        breaker_threshold: 1,
        ..fast()
    };
    let attempts = Arc::new(AtomicUsize::new(0));
    let a = attempts.clone();
    let fx = Fx::with(
        script(move |c| {
            let a = a.clone();
            async move {
                if let Some(text) = lead(&c) {
                    return Ok(text);
                }
                if a.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(classify::from_http_status(503, None));
                }
                Ok("after the breaker".into())
            }
        }),
        t1_catalog(),
        resilient(config),
    );
    let id = fx.begin(fx.params()).await;
    fx.finish(id, "done").await;
    assert_eq!(fx.all("SELECT seq FROM events WHERE kind='turn.route_wait'").len(), 1);
    let health = payloads(&fx, "SELECT payload FROM events WHERE kind='harness.health' ORDER BY seq");
    assert!(health.iter().any(|h| h["state"] == json!("open")));
    assert!(health.iter().any(|h| h["state"] == json!("healthy")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pass_through_runner_keeps_the_legacy_auto_root_retry() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let a = attempts.clone();
    let opts = EngineOptions {
        runner: Arc::new(PassThroughRunner::default()),
        ..quiet()
    };
    let fx = Fx::with(
        script(move |c| {
            let a = a.clone();
            async move {
                if c.phase() == Some("discover") {
                    c.prove();
                    return Ok(wire(
                        "SA_EXHAUSTED",
                        json!({"status": "done", "summary": "checked", "checks": ["files"], "alternatives": ["none"]}),
                    ));
                }
                if a.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(AdapterError::new(ErrorClass::Other, "上游返回 HTTP 503"));
                }
                Ok(wire("SA_FINISH", json!({"status": "done", "summary": "ok"})))
            }
        }),
        t1_catalog(),
        opts,
    );
    let id = fx.begin(CreateParams::new("fixture", &fx.project).profile("auto")).await;
    fx.finish(id, "done").await;
    let retries = payloads(&fx, "SELECT payload FROM events WHERE kind='auto.retry'");
    assert_eq!(retries[0]["after_seconds"], json!(2));
    assert_eq!(fx.all("SELECT seq FROM events WHERE kind='turn.retry_scheduled'").len(), 0);
}

fn native_exhausted() -> AdapterError {
    let mut error = classify::from_http_status(503, None);
    error.code = Some("native:retry_exhausted:http:503".into());
    error
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compact_quota_hint_sets_the_actual_wait() {
    let opts = resilient(fast());
    opts.efficiency.write().unwrap().quota_guard = true;
    let fx = Fx::with(script(|_| async {
        Err(classify::classify_text("weekly limit reached; resets in 2h 10m"))
    }), t1_catalog(), opts);
    let ticket = fx.begin(fx.params()).await;
    fx.until(|| fx.int("SELECT count(*) FROM events WHERE kind='turn.quota_wait'") == 1).await;
    // Compare to the timestamp stored in the same transaction, including the
    // scheduler's existing one-minute guard after the provider's reset time.
    let row = &fx.all("SELECT resets_at-observed_at AS reset FROM quota_windows")[0];
    assert!((row["reset"].as_f64().unwrap() - 7800.0).abs() < 0.01);
    let job = fx.engine.root(ticket).unwrap();
    let reset = fx.all("SELECT resets_at FROM quota_windows")[0]["resets_at"].as_f64().unwrap();
    assert!((job["ready_after"].as_f64().unwrap() - reset - 60.0).abs() < 0.01);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_input_uses_one_fresh_session_with_the_existing_handoff() {
    let fx = Fx::with(script(|c| async move {
        if c.turn() == 1 {
            assert_eq!(c.req.session_id.as_deref(), Some("old-thread"));
            c.emit("job.progress", json!({"id":"step","summary":"validated the manifest"}));
        } else {
            assert_eq!(c.req.session_id, None);
            assert_eq!(c.packet["previous_reply"], "prior work");
            assert_eq!(c.packet["recovery"]["class"], "input_too_large");
            assert_eq!(c.packet["recovery"]["last_progress"], "validated the manifest");
            assert!(c.req.prompt.len() <= sa_engine::context::MAX_PROMPT_BYTES);
        }
        let mut error = classify::from_http_status(413, None);
        error.session_id = Some("unusable-thread".into());
        Err(error)
    }), t1_catalog(), resilient(fast()));
    let ticket = fx.create(fx.params()).await;
    fx.engine.db().with(|q| q.run("UPDATE jobs SET session='old-thread',result='prior work' WHERE ticket=?", &[&ticket])).unwrap();
    fx.engine.start().unwrap();
    fx.finish(ticket, "failed").await;
    assert_eq!(fx.shared.count(|_| true), 2);
    assert!(fx.shared.panics.lock().unwrap().is_empty());
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'"), 1);
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='turn.gave_up'"), 1);
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='turn.ended' AND json_extract(payload,'$.thread_disposition')='broken'"), 2);
    let root = fx.engine.root(ticket).unwrap();
    assert!(root["session"].is_null());
    assert!(root["result"].as_str().unwrap().contains("新会话"));
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_output_limit_keeps_the_native_session_for_manual_retry() {
    let calls = AtomicUsize::new(0);
    let fx = Fx::with(script(move |c| {
        let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
        async move {
            assert_eq!(c.req.session_id.as_deref(), Some("same-thread"));
            if first {
                return Err(classify::claude_api_retry(&json!({"type":"system","subtype":"api_retry",
                    "error":"max_output_tokens","error_status":null})));
            }
            Ok("continued".into())
        }
    }), t1_catalog(), resilient(fast()));
    let ticket = fx.create(fx.params().lead("claude").profile("full")).await;
    fx.engine.db().with(|q| q.run("UPDATE jobs SET session='same-thread' WHERE ticket=?", &[&ticket])).unwrap();
    fx.engine.start().unwrap();
    fx.finish(ticket, "failed").await;
    let root = fx.engine.root(ticket).unwrap();
    assert_eq!(root["session"], "same-thread");
    assert_eq!(root["result"], classify::message_for(ErrorClass::OutputLimit));
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='turn.retry_scheduled'"), 0);
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='turn.ended' AND json_extract(payload,'$.thread_disposition')='reusable'"), 1);
    fx.engine.retry(root["id"].as_i64().unwrap()).unwrap();
    fx.finish(ticket, "done").await;
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_and_stopped_turns_close_tools_and_approvals() {
    for stop in [false, true] {
        let release = Gate::new();
        let gate = release.clone();
        let fx = Fx::with(script(move |c| {
            let gate = gate.clone();
            async move {
                for (method, id) in [("item/started","finished"),("item/completed","finished"),("item/started","open")] {
                    c.emit("native", json!({"method":method,"params":{"item":{
                        "id":id,"type":"commandExecution","status":if method == "item/completed" { "completed" } else { "inProgress" }
                    }}}));
                }
                tokio::select! {
                    _ = c.host.approve(json!({"title":"fixture"})) => {}
                    _ = gate.wait() => {}
                }
                Err(classify::classified(ErrorClass::Protocol, "fixture"))
            }
        }), t1_catalog(), resilient(fast()));
        let ticket = fx.begin(fx.params().profile("partial")).await;
        fx.until(|| fx.int("SELECT count(*) FROM approvals WHERE decision='pending'") == 1
            && fx.int("SELECT count(*) FROM events WHERE kind='native'") == 3).await;
        let mut store = sa_store::Store::open_read_only(&fx.data).unwrap();
        let active = store.snapshot(ticket, 0).unwrap();
        assert_eq!(active.approvals.len(), 1);
        assert!(active.events.iter().any(|e| e.payload["category"] == "tool" && e.payload["state"] == "running"));
        if stop { fx.engine.cancel(ticket).unwrap(); } else { release.open(); }
        fx.finish(ticket, if stop { "cancelled" } else { "failed" }).await;
        let ended = store.snapshot(ticket, 0).unwrap();
        assert!(ended.approvals.is_empty());
        assert!(fx.engine.decide(active.approvals[0].id, true).is_err());
        assert_eq!(fx.int("SELECT count(*) FROM approvals WHERE decision='expired'"), 1);
        let states: Vec<_> = ended.events.iter().filter(|e| e.kind == "activity" && e.payload["category"] == "tool")
            .map(|e| e.payload["state"].as_str().unwrap()).collect();
        assert_eq!(states, ["completed", "completed", if stop { "stopped" } else { "failed" }]);
        let ends = payloads(&fx, "SELECT payload FROM events WHERE kind='turn.ended'");
        assert_eq!(ends, [json!({"outcome":if stop { "cancelled" } else { "failed" },
            "thread_disposition":if stop { "reusable" } else { "broken" }})]);
        fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_result_and_ticket_stop_have_one_ordered_turn_outcome() {
    for result_first in [true, false] {
        let ready = Gate::new();
        let barrier = ready.clone();
        let fx = Fx::with(script(move |c| {
            let barrier = barrier.clone();
            async move {
                let record = json!({"type":"result","subtype":"success","is_error":false,
                    "result":"final text","session_id":"native-session"});
                if result_first { c.host.claude_result(Some(&record))?; }
                barrier.open();
                c.cancel.cancelled().await;
                if !result_first { c.host.claude_result(Some(&record))?; }
                Ok("final text".into())
            }
        }), t1_catalog(), resilient(fast()));
        let ticket = fx.begin(fx.params().lead("claude")).await;
        tokio::time::timeout(Duration::from_secs(10), ready.wait()).await.unwrap();
        fx.engine.cancel(ticket).unwrap();
        fx.engine.quiesce().await;
        let ends = payloads(&fx, "SELECT payload FROM events WHERE kind='turn.ended'");
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["outcome"], if result_first { "completed" } else { "cancelled" });
        assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='reply'"), i64::from(result_first));
        if result_first { assert_eq!(fx.engine.root(ticket).unwrap()["result"], "final text"); }
        fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_preserves_only_a_valid_continued_reply_and_its_own_evidence() {
    for (body, final_reply) in [("first segment", false), ("", true), (" \u{feff}\u{3000}", true), ("new reply", true)] {
        let ready = Gate::new();
        let barrier = ready.clone();
        let fx = Fx::new(script(move |c| {
            let barrier = barrier.clone();
            async move {
                if c.turn() == 1 { return Ok("verified reply".into()); }
                let record = json!({"type":"result","subtype":"success",
                    "session_id":"native-session","result":body,"usage":{"output_tokens":4}});
                if final_reply {
                    c.host.claude_result(Some(&record))?;
                } else {
                    c.host.claude_intermediate_result(&record)?;
                }
                barrier.open();
                c.cancel.cancelled().await;
                Ok(body.into())
            }
        }), t1_catalog());
        let ticket = fx.begin(fx.params().lead("claude")).await;
        fx.finish(ticket, "done").await;
        let root = fx.engine.root(ticket).unwrap()["id"].as_i64().unwrap();
        fx.engine.db().tx(|q| {
            q.run("INSERT OR REPLACE INTO job_checks(job,turn,attempt,payload) VALUES(?,1,1,'{\"passed\":true}')", &[&root])?;
            q.run("INSERT OR REPLACE INTO job_outcomes(job,turn,payload) VALUES(?,1,'{\"status\":\"done\"}')", &[&root])?;
            Ok(())
        }).unwrap();
        fx.engine.follow(ticket, "continue", false).unwrap();
        fx.until(|| ready.is_open()).await;
        fx.engine.cancel(ticket).unwrap();
        fx.engine.quiesce().await;

        let valid = body == "new reply";
        let replies = payloads(&fx, "SELECT payload FROM events WHERE kind='reply' AND turn=2");
        let ends = payloads(&fx, "SELECT payload FROM events WHERE kind='turn.ended' AND turn=2");
        let native = payloads(&fx, "SELECT payload FROM events WHERE kind='native' AND turn=2");
        assert_eq!(native.len(), 1);
        assert_eq!(native[0]["usage"]["output_tokens"], 4);
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["outcome"], if valid { "completed" } else { "cancelled" });
        assert_eq!(replies.len(), usize::from(valid));
        if valid { assert_eq!(replies[0]["text"], body); }
        assert_eq!(fx.engine.root(ticket).unwrap()["result"], if valid { body } else { "verified reply" });
        assert_eq!(fx.int("SELECT count(*) FROM job_checks WHERE turn=1"), i64::from(!valid));
        assert_eq!(fx.int("SELECT count(*) FROM job_outcomes WHERE turn=1"), i64::from(!valid));
        fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_retry_exhausted_stops_legacy_and_resilient_auto_roots() {
    for legacy in [true, false] {
        let options = if legacy {
            EngineOptions { runner: Arc::new(PassThroughRunner::default()), ..quiet() }
        } else {
            let mut rotation = HashMap::new();
            rotation.insert("claude".into(), vec![route("test-local", "default"), route("other", "foreign")]);
            EngineOptions { rotation: Arc::new(StaticRotation(rotation)), ..resilient(fast()) }
        };
        let fx = Fx::with(script(|_| async { Err(native_exhausted()) }), t1_catalog(), options);
        let ticket = fx.begin(CreateParams::new("fixture", &fx.project).profile("auto")).await;
        fx.finish(ticket, "failed").await;
        for _ in 0..4 { fx.engine.step(); }
        assert_eq!(fx.shared.count(|_| true), 1, "legacy={legacy}");
        assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind IN ('auto.retry','turn.retry_scheduled','route.rotated','turn.route_wait')"), 0);
        assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='turn.gave_up'"), i64::from(!legacy));
        assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='failed'"), 1);
        fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resilient_native_retry_exhausted_child_reports_failure_without_retry_or_rotation() {
    let mut rotation = HashMap::new();
    rotation.insert("deepseek".into(), vec![route("test-local", "default"), route("other", "foreign")]);
    let fx = Fx::with(script(|c| async move {
        if c.depth() > 0 {
            return Err(native_exhausted());
        }
        if c.turn() == 1 {
            return Ok(send(json!({})));
        }
        Ok("native exhausted receipt retained".into())
    }), t1_catalog(), EngineOptions {
        rotation: Arc::new(StaticRotation(rotation)), ..resilient(fast())
    });
    let ticket = fx.begin(fx.params()).await;
    fx.finish(ticket, "partial").await;
    assert_eq!(fx.shared.count(|c| c.packet["depth"] == 1), 1);
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind IN ('auto.retry','turn.retry_scheduled','route.rotated','turn.route_wait')"), 0);
    let failures = payloads(&fx, "SELECT payload FROM events WHERE kind='turn.gave_up'");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["code"], "native:retry_exhausted:http:503");
    assert_eq!(fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL AND state='failed'"), 1);
    fx.engine.close().await;
}

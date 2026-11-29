mod common;

use common::*;
use sa_engine::adapter::BusGrant;
use sa_engine::services::Bus;
use std::sync::{Arc, Mutex};

/// Records grants and revocations; tokens are `t<job>`.
#[derive(Default)]
struct FakeBus {
    log: Mutex<Vec<String>>,
    active: Mutex<std::collections::HashMap<String,std::sync::Weak<sa_engine::engine::Turn>>>,
}

impl Bus for FakeBus {
    fn grant(&self, ticket: i64, job: i64, turn: i64, agent: &str) -> Option<BusGrant> {
        self.log.lock().unwrap().push(format!("grant {ticket}/{job}/{turn}/{agent}"));
        Some(BusGrant { url: "http://127.0.0.1:1/mcp".into(), token: format!("t{job}") })
    }
    fn bind_turn(&self, token: &str, turn: std::sync::Weak<sa_engine::engine::Turn>) {
        self.active.lock().unwrap().insert(token.to_string(),turn);
    }
    fn revoke(&self, token: &str) {
        self.active.lock().unwrap().remove(token);
        self.log.lock().unwrap().push(format!("revoke {token}"));
    }
}

impl FakeBus {
    async fn invoke(&self, ctx: &Ctx, tool: &str, args: serde_json::Value, key: &str) -> serde_json::Value {
        let token = &ctx.req.bus.as_ref().unwrap().token;
        let turn = self.active.lock().unwrap().get(token).unwrap().upgrade().unwrap();
        turn.orchestrate(tool, &args, key, &ctx.cancel).await.unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegate_wait_delivers_a_result_once_and_timeout_leaves_work_running() {
    use serde_json::json;
    let bus = Arc::new(FakeBus::default());
    let mut opts = quiet();
    opts.bus = Some(bus.clone());
    let release = Gate::new();
    let fx = Fx::with(
        script(move |ctx| {
            let bus = bus.clone();
            let release = release.clone();
            async move {
                if ctx.depth() > 0 {
                    if ctx.packet["assignment"] == "slow" {
                        release.wait().await;
                    }
                    return Ok("child result".into());
                }
                if ctx.turn() == 1 {
                    let quick = bus
                        .invoke(
                            &ctx,
                            "delegate",
                            json!({"to":"claude","body":"fast","mode":"wait","wait_seconds":15}),
                            "quick",
                        )
                        .await;
                    assert_eq!(quick["result"], "child result");
                    assert_eq!(quick["state"], "done");
                    let slow = bus
                        .invoke(
                            &ctx,
                            "delegate",
                            json!({"to":"claude","body":"slow","mode":"wait","wait_seconds":0}),
                            "slow",
                        )
                        .await;
                    assert_eq!(slow["work_state"], "working");
                    assert!(slow["next"].is_string());
                    release.open();
                } else {
                    let fresh = ctx.packet["new_receipts"].as_array().unwrap();
                    assert_eq!(fresh.len(), 1);
                    let reports = ctx.full_packet();
                    assert!(
                        reports["reports"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|r| r["assignment"] == "slow" && r["id"] == fresh[0]["job"])
                    );
                }
                Ok("reviewed".into())
            }
        }),
        t1_catalog(),
        opts,
    );
    let ticket = fx.begin(fx.params().profile("full")).await;
    fx.finish(ticket, "done").await;
    assert_eq!(
        fx.int("SELECT count(*) FROM receipts WHERE committed=1 AND delivered_turn=1"),
        1
    );
    assert_eq!(
        fx.int("SELECT count(*) FROM receipts WHERE committed=1 AND delivered_turn=2"),
        1
    );
    assert_eq!(fx.int("SELECT count(*) FROM jobs WHERE state='cancelled'"), 0);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_returns_the_failed_receipt_with_its_reason() {
    let bus = Arc::new(FakeBus::default());
    let opts = sa_engine::EngineOptions { bus: Some(bus.clone()), ..quiet() };
    let fx = Fx::with(script(move |ctx| {
        let bus = bus.clone();
        async move {
            if ctx.depth() > 0 {
                return Err(sa_engine::adapter::AdapterError::new(sa_engine::adapter::ErrorClass::Protocol, "bad fixture input"));
            }
            let failed = bus.invoke(&ctx, "delegate",
                serde_json::json!({"to":"claude","body":"fail","mode":"wait","wait_seconds":15}), "fail").await;
            assert_eq!(failed["work_state"], "result_available");
            assert_eq!(failed["state"], "failed");
            assert_eq!(failed["reason"], "bad fixture input");
            Ok("reviewed".into())
        }
    }), t1_catalog(), opts);
    let ticket = fx.begin(fx.params().profile("full")).await;
    fx.finish(ticket, "partial").await;
    assert_eq!(fx.int("SELECT count(*) FROM receipts WHERE committed=1 AND delivered_turn=1"), 1);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn synchronous_delegate_follows_failover_and_replays_the_replacement_id() {
    use sa_engine::adapter::{AdapterError, ErrorClass};
    use serde_json::json;
    let bus = Arc::new(FakeBus::default());
    let options = sa_engine::EngineOptions {
        bus: Some(bus.clone()),
        ..quiet()
    };
    let running = Gate::new();
    let fail = Gate::new();
    let release = Gate::new();
    let fx = Fx::with(
        script(move |ctx| {
            let (bus, running, fail, release) = (bus.clone(), running.clone(), fail.clone(), release.clone());
            async move {
                if ctx.depth() > 0 {
                    if ctx.name == "deepseek" {
                        if ctx.packet["assignment"] == "held" {
                            fail.wait().await;
                        }
                        let mut e = AdapterError::new(ErrorClass::RouteUnavailable, "test route failed");
                        e.code = Some(sa_engine::resilience::CODE_ROUTE_NOT_CONFIGURED.into());
                        return Err(e);
                    }
                    if ctx.packet["assignment"] == "held" {
                        running.open();
                        release.wait().await;
                    }
                    return Ok(format!("replacement {}", ctx.job()));
                }
                if ctx.turn() == 1 {
                    let quick = bus
                        .invoke(
                            &ctx,
                            "delegate",
                            json!({"to":"deepseek","body":"fast","mode":"wait",
                    "wait_seconds":15,"client_request_id":"quick"}),
                            "q",
                        )
                        .await;
                    let replacement = quick["job"].as_i64().unwrap();
                    assert_eq!(quick["state"], "done");
                    assert_eq!(quick["result"], format!("replacement {replacement}"));
                    let mut held = json!({"to":"deepseek","body":"held","client_request_id":"held"});
                    let original = bus.invoke(&ctx, "delegate", held.clone(), "h").await;
                    fail.open();
                    running.wait().await;
                    held["mode"] = json!("wait");
                    held["wait_seconds"] = json!(0);
                    let timeout = bus.invoke(&ctx, "delegate", held.clone(), "retry").await;
                    assert_eq!(timeout["work_state"], "working");
                    assert_ne!(timeout["job"], original["job"]);
                    release.open();
                    held["wait_seconds"] = json!(15);
                    let complete = bus.invoke(&ctx, "delegate", held, "result").await;
                    assert_eq!(complete["job"], timeout["job"]);
                    assert_eq!(complete["state"], "done");
                }
                Ok("reviewed".into())
            }
        }),
        t1_catalog(),
        options,
    );
    let ticket = fx.begin(fx.params().profile("full").failover(true)).await;
    fx.finish(ticket, "done").await;
    assert_eq!(fx.int("SELECT count(*) FROM job_failovers"), 2);
    assert_eq!(fx.int("SELECT count(*) FROM bus_requests WHERE tool='delegate'"), 2);
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_for_failover_delivers_one_wake_after_the_replacement() {
    use sa_engine::adapter::{AdapterError, ErrorClass};
    use serde_json::json;
    let bus = Arc::new(FakeBus::default());
    let opts = sa_engine::EngineOptions {
        bus: Some(bus.clone()), receipt_window: std::time::Duration::ZERO, ..quiet()
    };
    let fail = Gate::new();
    let finish = Gate::new();
    let gates = (fail.clone(), finish.clone());
    let fx = Fx::with(script(move |ctx| {
        let bus = bus.clone();
        let (fail, finish) = gates.clone();
        async move {
            if ctx.depth() == 0 && ctx.turn() == 1 {
                let child = bus.invoke(&ctx, "delegate", json!({"to":"deepseek","body":"check"}), "child").await;
                bus.invoke(&ctx, "background_wait", json!({"jobs":[child["job"]],"waiting":true}), "wait").await;
            } else if ctx.depth() == 0 {
                let packet = ctx.full_packet();
                let receipts = packet["new_receipts"].as_array().unwrap();
                assert_eq!(receipts.len(), 2);
                assert_eq!(receipts[0]["state"], "cancelled");
                assert_eq!(receipts[1]["state"], "done");
                assert_eq!(packet["settled_wait"], json!([receipts[1]["job"]]));
            } else if ctx.name == "deepseek" {
                fail.wait().await;
                let mut err = AdapterError::new(ErrorClass::RouteUnavailable, "fixture route unavailable");
                err.code = Some(sa_engine::resilience::CODE_ROUTE_NOT_CONFIGURED.into());
                return Err(err);
            } else {
                finish.wait().await;
            }
            Ok("reviewed".into())
        }
    }), t1_catalog(), opts);
    let ticket = fx.begin(fx.params().profile("full").failover(true)).await;
    fx.until(|| fx.int("SELECT count(*) FROM jobs WHERE parent IS NULL AND state='waiting'") == 1).await;
    fail.open();
    fx.until(|| fx.int("SELECT count(*) FROM job_failovers f JOIN jobs j ON j.id=f.replacement WHERE j.state='running'") == 1).await;
    fx.engine.step();
    assert_eq!(fx.int("SELECT count(*) FROM bus_waits w JOIN job_failovers f ON w.job=f.replacement"), 1);
    assert_eq!(fx.int("SELECT turn FROM jobs WHERE parent IS NULL"), 1);
    finish.open();
    fx.finish(ticket, "done").await;
    assert_eq!(fx.int("SELECT turn FROM jobs WHERE parent IS NULL"), 2);
    fx.engine.close().await;
}

async fn completion_cohort(grouped: bool) {
    use serde_json::json;
    let bus = Arc::new(FakeBus::default());
    let mut opts = quiet();
    opts.bus = Some(bus.clone());
    opts.receipt_window = std::time::Duration::ZERO;
    let first = Gate::new();
    let last = Gate::new();
    let gates = (first.clone(), last.clone());
    let fx = Fx::with(
        script(move |ctx| {
            let bus = bus.clone();
            let (first, last) = gates.clone();
            async move {
                if ctx.depth() > 0 {
                    if ctx.packet["assignment"] == "a" {
                        first.wait().await;
                    } else {
                        last.wait().await;
                    }
                } else if ctx.turn() == 1 {
                    let mut ids = vec![];
                    for name in ["a", "b"] {
                        let child = bus
                            .invoke(&ctx, "delegate", json!({"to":"claude","body":name}), name)
                            .await;
                        assert!(child["next"].is_string());
                        ids.push(child["job"].clone());
                    }
                    if grouped {
                        let waiting = bus
                            .invoke(&ctx, "background_wait", json!({"jobs":ids,"waiting":true}), "wait")
                            .await;
                        assert_eq!(waiting["waiting"], json!(ids));
                    }
                } else {
                    assert_eq!(
                        ctx.packet["new_receipts"].as_array().unwrap().len(),
                        if grouped { 2 } else { 1 }
                    );
                }
                Ok("done".into())
            }
        }),
        t1_catalog(),
        opts,
    );
    let ticket = fx.begin(fx.params().profile("full")).await;
    fx.until(|| fx.int("SELECT count(*) FROM jobs WHERE parent IS NULL AND state='waiting'") == 1)
        .await;
    first.open();
    fx.until(|| fx.int("SELECT count(*) FROM receipts") == 1).await;
    if grouped {
        fx.engine.step();
        assert_eq!(fx.int("SELECT turn FROM jobs WHERE parent IS NULL"), 1);
    } else {
        fx.until(|| fx.int("SELECT count(*) FROM jobs WHERE parent IS NULL AND turn=2 AND state='waiting'") == 1)
            .await;
    }
    last.open();
    fx.finish(ticket, "done").await;
    assert_eq!(
        fx.int("SELECT turn FROM jobs WHERE parent IS NULL"),
        if grouped { 2 } else { 3 }
    );
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_child_wakes_parent_while_another_runs() {
    completion_cohort(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_set_wakes_parent_once_with_both_receipts() {
    completion_cohort(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turns_get_a_bus_grant_and_full_profiles_get_the_guide() {
    let bus = Arc::new(FakeBus::default());
    let mut opts = quiet();
    opts.bus = Some(bus.clone());
    let fx = Fx::with(script(|_| async { Ok("done".into()) }), t1_catalog(), opts);
    let full = fx.begin(fx.params().profile("full")).await;
    fx.finish(full, "done").await;
    let readonly = fx.create(fx.params().profile("readonly")).await;
    fx.finish(readonly, "done").await;
    let calls = fx.shared.calls(|c| Some((c.req.profile.clone(), c.req.bus.clone(), c.req.prompt.clone())));
    let (_, grant, prompt) = calls.iter().find(|c| c.0 == "full").unwrap();
    assert_eq!(grant.as_ref().unwrap().token, format!("t{}", fx.engine.root(full).unwrap()["id"]));
    assert!(prompt.contains("sa_bus MCP tools"), "full-access turns carry the bus guide");
    let (_, _, prompt) = calls.iter().find(|c| c.0 == "readonly").unwrap();
    assert!(!prompt.contains("sa_bus MCP tools"), "adapters do not mount the bus on read-only turns");
    // The generic ACP session does not send mcpServers, even with a full profile and a grant.
    let acp = fx.create(fx.params().profile("full").lead("acp")).await;
    fx.finish(acp, "done").await;
    let prompt = fx.shared.calls(|c| (c.name == "acp").then(|| c.req.prompt.clone())).pop().unwrap();
    assert!(prompt.contains(sa_engine::guides::CONTROL_DISPATCH));
    assert!(!prompt.contains(sa_engine::guides::BUS));
    let log = bus.log.lock().unwrap().clone();
    let grants = log.iter().filter(|l| l.starts_with("grant")).count();
    let revokes = log.iter().filter(|l| l.starts_with("revoke")).count();
    assert_eq!(grants, revokes, "every turn's token is revoked when the turn ends: {log:?}");
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn advisor_turns_run_read_only_on_the_lead_route_or_the_chosen_one() {
    use sa_engine::adapter::Route;
    use tokio_util::sync::CancellationToken;
    let fx = Fx::new(
        script(|c| async move {
            if c.req.prompt.starts_with("You are the advisor") {
                return Ok(format!("advice from {} on {}", c.name, c.req.route.model));
            }
            Ok("done".into())
        }),
        t1_catalog(),
    );
    let ticket = fx.begin(fx.params().profile("full")).await;
    fx.finish(ticket, "done").await;
    let root = fx.engine.root(ticket).unwrap()["id"].as_i64().unwrap();
    // A running worker of the ticket asks for advice.
    let worker = fx
        .engine
        .db()
        .with(|q| {
            q.run(
                "INSERT INTO jobs(ticket,parent,agent,body,writing,depth,turn,state) VALUES(?,?,'deepseek','w',0,1,1,'running')",
                &[&ticket, &root],
            )?;
            Ok(q.conn().last_insert_rowid())
        })
        .unwrap();
    let brief = "Goal: fix the importer. Tried X, Y fails. Which approach?";
    let advice = fx.engine.consult(ticket, worker, 1, brief, CancellationToken::new()).await.unwrap();
    assert_eq!(advice["advice"], "advice from codex on default");
    assert_eq!(advice["advisor"]["source"], "lead");
    let call = fx.shared.calls(|c| c.req.prompt.starts_with("You are the advisor").then(|| c.req.clone())).pop().unwrap();
    assert_eq!(call.profile, "readonly");
    assert!(!call.writable && call.bus.is_none() && call.session_id.is_none());
    assert!(call.prompt.ends_with(brief));
    // The operator's choice wins over the lead route.
    let route = Route { provider: "test-local".into(), model: "review".into(), mode: "cli".into(), options: Default::default(), reasoning_effort: None };
    fx.engine.set_advisor(None, Some(("claude", &route))).unwrap();
    let advice = fx.engine.consult(ticket, worker, 1, brief, CancellationToken::new()).await.unwrap();
    assert_eq!(advice["advice"], "advice from claude on review");
    assert_eq!(advice["advisor"]["source"], "global");
    fx.engine.set_advisor(Some(ticket), Some(("deepseek", &route))).unwrap();
    assert_eq!(fx.engine.advisor_for(ticket).unwrap().agent, "deepseek");
    fx.engine.set_advisor(Some(ticket), None).unwrap();
    assert_eq!(fx.engine.advisor_for(ticket).unwrap().source, "global");
    assert!(fx.engine.set_advisor(None, Some(("nobody", &route))).is_err());
    // Both consultations are on the caller's job; an ended turn cannot ask.
    let events = fx.engine.db().with(|q| q.int("SELECT count(*) FROM events WHERE job=? AND kind='advice.result'", &[&worker])).unwrap();
    assert_eq!(events, 2);
    assert!(fx.engine.consult(ticket, worker, 2, brief, CancellationToken::new()).await.is_err());
    assert!(fx.engine.consult(ticket, worker, 1, " ", CancellationToken::new()).await.is_err());
    fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn advisor_quota_guard_checks_selected_provider_before_start_and_reads_live_setting() {
    use sa_engine::adapter::Route;
    use sa_store::quota::Window;
    use tokio_util::sync::CancellationToken;

    let mut opts = quiet();
    let efficiency = opts.efficiency.clone();
    efficiency.write().unwrap().quota_guard = true;
    let bus = Arc::new(FakeBus::default());
    opts.bus = Some(bus.clone());
    let fx = Fx::with(
        script(|c| async move {
            if c.req.prompt.starts_with(sa_engine::advice::GUIDE) {
                return Ok(format!("advice from {} on {}", c.name, c.req.route.provider));
            }
            Ok("done".into())
        }),
        t1_catalog(),
        opts,
    );
    let ticket = fx.begin(fx.params().profile("full")).await;
    fx.finish(ticket, "done").await;
    fx.until(|| {
        let log = bus.log.lock().unwrap();
        !log.is_empty() && log.iter().filter(|v| v.starts_with("grant")).count()
            == log.iter().filter(|v| v.starts_with("revoke")).count()
    }).await;
    let root = fx.engine.root(ticket).unwrap()["id"].as_i64().unwrap();
    let advisor_route = Route {
        provider: "other".into(), model: "foreign".into(), mode: "cli".into(), options: Default::default(), reasoning_effort: None,
    };
    fx.engine.set_advisor(Some(ticket), Some(("claude", &advisor_route))).unwrap();
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    // Add the window after the scheduled root finishes, isolating consultation admission.
    let worker = fx.engine.db().with(|q| {
        q.run(
            "INSERT INTO jobs(ticket,parent,agent,body,writing,depth,turn,state) VALUES(?,?,'deepseek','w',0,1,1,'running')",
            &[&ticket, &root],
        )?;
        let worker = q.conn().last_insert_rowid();
        let caller_route = serde_json::json!({"provider":"test-local","model":"default","mode":"cli"}).to_string();
        q.run("INSERT INTO native_routes(job,route) VALUES(?,?)", &[&worker, &caller_route])?;
        sa_store::quota::upsert(q.conn(), "claude", "other", &Window {
            kind: "five_hour".into(), used: Some(1.0), resets_at: Some(at + 3600.0),
            exhausted: true, minutes: Some(300),
        }, at)?;
        Ok(worker)
    }).unwrap();
    let stored = fx.all("SELECT * FROM quota_windows");
    let bus_before = bus.log.lock().unwrap().clone();
    let brief = "Which importer recovery should the worker use?";
    let advisor_calls = || fx.shared.count(|c| c.req.prompt.starts_with(sa_engine::advice::GUIDE));
    let advice_events = |kind: &str| fx.engine.db().with(|q| q.int(
        "SELECT count(*) FROM events WHERE job=? AND kind=?", &[&worker, &kind],
    )).unwrap();

    let error = fx.engine.consult(ticket, worker, 1, brief, CancellationToken::new()).await.unwrap_err();
    assert!(error.to_string().starts_with("顾问所在供应商的订阅额度窗口已用尽"));
    assert_eq!(advisor_calls(), 0);
    assert_eq!(advice_events("advice.started"), 0);
    assert_eq!(advice_events("advice.result"), 0);
    assert_eq!(fx.all("SELECT * FROM quota_windows"), stored);

    // The same engine observes the operator's updated setting without clearing quota.
    efficiency.write().unwrap().quota_guard = false;
    let advice = fx.engine.consult(ticket, worker, 1, brief, CancellationToken::new()).await.unwrap();
    assert_eq!(advice["advice"], "advice from claude on other");
    assert_eq!(advice["advisor"]["source"], "ticket");
    assert_eq!(advice["advisor"]["agent"], "claude");
    assert_eq!(advice["advisor"]["provider"], "other");
    assert_eq!(advisor_calls(), 1);
    assert_eq!(advice_events("advice.started"), 1);
    assert_eq!(advice_events("advice.result"), 1);
    let call = fx.shared.calls(|c| c.req.prompt.starts_with(sa_engine::advice::GUIDE).then(|| c.req.clone())).pop().unwrap();
    assert_eq!(call.agent, "claude");
    assert_eq!(call.route, advisor_route);
    assert_eq!(call.profile, "readonly");
    assert!(!call.writable && call.session_id.is_none() && call.bus.is_none());
    assert!(call.prompt.ends_with(brief));
    assert_eq!(fx.all("SELECT * FROM quota_windows"), stored);
    assert_eq!(*bus.log.lock().unwrap(), bus_before);

    efficiency.write().unwrap().quota_guard = true;
    assert!(fx.engine.consult(ticket, worker, 1, brief, CancellationToken::new()).await.is_err());
    assert_eq!(advisor_calls(), 1);
    assert_eq!(advice_events("advice.started"), 1);
    fx.engine.close().await;
}

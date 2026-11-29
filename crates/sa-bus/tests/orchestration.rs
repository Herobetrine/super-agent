//! HTTP through a real per-turn grant, with scheduler passes driven by the test.
#[path = "../../sa-engine/tests/common/mod.rs"]
mod common;

use common::{Ctx, Fx, quiet, script, t1_catalog};
use rmcp::transport::{StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig};
use rmcp::{RoleClient, ServiceExt, model::CallToolRequestParams, service::RunningService};
use sa_bus::CollabBus;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

type Client = RunningService<RoleClient, ()>;
struct Admission {
    ctx: Ctx,
    finish: oneshot::Sender<String>,
}
struct Fixture {
    fx: Fx,
    rx: mpsc::UnboundedReceiver<Admission>,
}

impl Fixture {
    async fn start() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut fx = Fx::new(
            script(move |ctx| {
                let tx = tx.clone();
                async move {
                    let (finish, reply) = oneshot::channel();
                    let cancel = ctx.cancel.clone();
                    tx.send(Admission { ctx, finish }).unwrap_or_else(|_| panic!("open fixture"));
                    tokio::select! {
                        r=reply=>r.map_err(|_| sa_engine::adapter::AdapterError::new(
                            sa_engine::adapter::ErrorClass::Protocol, "fixture executor failed")),
                        _=cancel.cancelled()=>Ok("stopped".into()),
                    }
                }
            }),
            t1_catalog(),
        );
        let bus = CollabBus::start(&fx.data, None).await.unwrap();
        let mut opts = quiet();
        opts.bus = Some(bus);
        fx.restart(opts).await;
        fx.begin(fx.params().profile("full")).await;
        Self { fx, rx }
    }
    async fn next(&mut self) -> (Admission, Client) {
        let admission = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Ok(ctx) = self.rx.try_recv() {
                    return ctx;
                }
                self.fx.engine.step();
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let grant = admission.ctx.req.bus.as_ref().unwrap();
        let cfg = StreamableHttpClientTransportConfig::with_uri(grant.url.clone()).auth_header(grant.token.clone());
        let client = ().serve(StreamableHttpClientTransport::from_config(cfg)).await.unwrap();
        (admission, client)
    }
}

async fn call(client: &Client, name: &'static str, args: Value) -> Result<Value, String> {
    let mut p = CallToolRequestParams::new(name);
    p.arguments = args.as_object().cloned();
    let out = client.call_tool(p).await.unwrap();
    let text = &out.content[0].as_text().unwrap().text;
    if out.is_error == Some(true) {
        Err(text.clone())
    } else {
        let value: Value = serde_json::from_str(text).unwrap();
        assert!(value["unread"].is_number());
        Ok(value)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replay_pages_outputs_and_permissions_cross_real_turns() {
    let mut f = Fixture::start().await;
    let (root, lead) = f.next().await;
    assert!(
        call(
            &lead,
            "delegate",
            json!({"to":"claude","body":"exceeds parent","permission_profile":"auto"})
        )
        .await
        .unwrap_err()
        .starts_with("[forbidden]")
    );
    let available = call(&lead, "capabilities", json!({"search":"REVIEW"})).await.unwrap();
    assert!(
        available["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["id"] == "codex" && h["models"][0]["id"] == "review")
    );
    f.fx.engine.set_lead_routing(root.ctx.req.ticket, true).unwrap();
    for (to, profile) in [("claude", "readonly"), ("acp", "full")] {
        let reason = call(&lead, "delegate", json!({"to":to, "permission_profile":profile,
            "body":"requires submit_output", "output_schema":true})).await.unwrap_err();
        assert!(reason.starts_with("[invalid]") && reason.contains("submit_output"), "{reason}");
    }
    assert_eq!(f.fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"), 0);
    let request = json!({"to":"claude","permission_profile":"full","body":"produce result","client_request_id":"creation",
        "output_schema":{"type":"object","required":["items"],"properties":{"items":{"type":"array","items":{"type":"integer"}}}}});
    let child = call(&lead, "delegate", request.clone()).await.unwrap();
    let id = child["job"].as_i64().unwrap();
    assert!(child["next"].is_string());
    assert_eq!(call(&lead, "delegate", request.clone()).await.unwrap()["job"], id);
    let mut conflict = request.clone();
    conflict["body"] = json!("different");
    assert!(
        call(&lead, "delegate", conflict)
            .await
            .unwrap_err()
            .starts_with("[conflict]")
    );
    let (worker, peer) = f.next().await;
    assert_eq!(worker.ctx.job(), id);
    assert_eq!(worker.ctx.packet["output_schema"], request["output_schema"]);
    assert!(
        call(
            &peer,
            "delegate",
            json!({"to":"codex","body":"override","permission_profile":"full"})
        )
        .await
        .unwrap_err()
        .starts_with("[forbidden]")
    );
    assert!(
        call(&peer, "read_task", json!({"job":root.ctx.job()}))
            .await
            .unwrap_err()
            .starts_with("[forbidden]")
    );
    assert!(
        call(&lead, "submit_output", json!({"payload":null}))
            .await
            .unwrap_err()
            .starts_with("[forbidden]")
    );
    let invalid = call(&peer, "submit_output", json!({"payload":{"items":["bad"]}}))
        .await
        .unwrap_err();
    assert!(invalid.starts_with("[invalid]") && invalid.contains("integer"));
    assert_eq!(
        call(&peer, "submit_output", json!({"payload":{"items":[1,2]}}))
            .await
            .unwrap()["accepted"],
        true
    );
    assert_eq!(f.fx.int("SELECT count(*) FROM job_outcomes"), 0);
    assert_eq!(f.fx.int("SELECT count(*) FROM bus_outputs WHERE payload IS NOT NULL"), 0);
    call(&peer, "publish", json!({"id":"validated","summary":"validated items"}))
        .await
        .unwrap();
    let activity = call(&lead, "read_task", json!({"job":id,"view":"activity"}))
        .await
        .unwrap();
    assert!(
        activity["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["data"]["summary"] == "validated items")
    );

    let long = "消息🧭".repeat(350);
    for (key, body) in [("one", long.as_str()), ("two", "second message")] {
        let note = json!({"job":id,"body":body,"client_request_id":key});
        assert_eq!(
            call(&lead, "continue_task", note.clone()).await.unwrap(),
            call(&lead, "continue_task", note).await.unwrap()
        );
    }
    let one = call(&lead, "read_task", json!({"job":id,"view":"messages","max_chars":1}))
        .await
        .unwrap();
    assert_eq!(one["items"][0]["data"]["body"], long);
    assert_eq!(one["items"].as_array().unwrap().len(), 1);
    let two = call(
        &lead,
        "read_task",
        json!({"job":id,"view":"messages","cursor":one["next_cursor"],"max_chars":1}),
    )
    .await
    .unwrap();
    assert_eq!(two["items"][0]["data"]["body"], "second message");
    assert!(two.get("next_cursor").is_none());
    assert!(
        call(&lead, "read_task", json!({"job":id,"max_chars":32001}))
            .await
            .unwrap_err()
            .starts_with("[invalid]")
    );
    // A live adapter accepts both notes before finishing the child.
    let notes = worker.ctx.host.pending_notes();
    worker
        .ctx
        .host
        .accept_notes(&notes.iter().filter_map(|n| n["seq"].as_i64()).collect::<Vec<_>>());
    worker.finish.send("final answer".into()).unwrap();
    f.fx.until(|| f.fx.int("SELECT count(*) FROM receipts") == 1).await;
    let page = call(&lead, "read_task", json!({"job":id,"max_chars":1})).await.unwrap();
    assert_eq!(
        f.fx.int("SELECT count(*) FROM receipts WHERE delivered_turn IS NULL"),
        1
    );
    let result = call(&lead, "read_task", json!({"job":id,"cursor":page["next_cursor"]}))
        .await
        .unwrap();
    assert_eq!(result["items"][0]["result"], "final answer");
    assert_eq!(result["items"][0]["outcome"]["payload"], json!({"items":[1,2]}));
    root.finish.send("reviewed".into()).unwrap();
    f.fx.finish(1, "done").await;
    assert_eq!(f.fx.int("SELECT committed FROM receipts"), 1);

    f.fx.engine.follow(1, "next assignment", false).unwrap();
    let (again, lead) = f.next().await;
    assert!(again.ctx.turn() > 1);
    assert_eq!(call(&lead, "delegate", request).await.unwrap()["job"], id);
    assert_eq!(f.fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"), 1);
    let resume = json!({"job":id,"body":"continue once","client_request_id":"resume"});
    let reopened = call(&lead, "continue_task", resume.clone()).await.unwrap();
    assert_eq!(reopened, call(&lead, "continue_task", resume).await.unwrap());
    assert_eq!(f.fx.int("SELECT count(*) FROM events WHERE kind='continued'"), 1);
    let (resumed, _) = f.next().await;
    resumed.finish.send("revised".into()).unwrap();
    again.finish.send("waiting".into()).unwrap();
    // Release any final wake before shutting down the fixture.
    let (last, _) = f.next().await;
    last.finish.send("reviewed".into()).unwrap();
    f.fx.finish(1, "done").await;
    f.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_submission_cannot_overwrite_a_commit_or_leak_into_a_retry() {
    for previous_commit in [false, true] {
        let mut f = Fixture::start().await;
        let (lead_turn, lead) = f.next().await;
        let created = call(&lead, "delegate", json!({"to":"claude","body":"produce","output_schema":true})).await.unwrap();
        let job = created["job"].as_i64().unwrap();
        let (mut worker, mut peer) = f.next().await;
        if previous_commit {
            call(&peer, "submit_output", json!({"payload":"committed"})).await.unwrap();
            call(&peer, "delegate", json!({"to":"deepseek","body":"check"})).await.unwrap();
            worker.finish.send("awaiting check".into()).unwrap();
            f.fx.until(|| f.fx.int("SELECT count(*) FROM bus_outputs WHERE payload IS NOT NULL") == 1).await;
            let (checker, _) = f.next().await;
            checker.finish.send("checked".into()).unwrap();
            (worker, peer) = f.next().await;
            assert_eq!(worker.ctx.job(), job);
        }
        call(&peer, "submit_output", json!({"payload":"uncommitted"})).await.unwrap();
        assert_eq!(f.fx.int("SELECT count(*) FROM bus_output_staging"), 1);
        drop(worker.finish);
        f.fx.until(|| f.fx.int("SELECT count(*) FROM jobs WHERE state='failed'") == 1).await;
        assert_eq!(f.fx.int("SELECT count(*) FROM bus_output_staging"), 0);
        assert_eq!(f.fx.int("SELECT count(*) FROM bus_outputs WHERE json_extract(payload,'$')='committed'"),
            i64::from(previous_commit));
        let failed = call(&lead, "read_task", json!({"job":job})).await.unwrap();
        assert_eq!(failed["items"][1]["state"], "failed");
        assert_eq!(failed["items"][1]["reason"], "fixture executor failed");
        lead_turn.finish.send("reviewed failure".into()).unwrap();
        f.fx.finish(1, "partial").await;
        f.fx.engine.retry(job).unwrap();
        let (retry, _) = f.next().await;
        assert_eq!(retry.ctx.job(), job);
        retry.finish.send("finished without submitting".into()).unwrap();
        let (reviewer, _) = f.next().await;
        let report = reviewer.ctx.full_packet()["reports"].as_array().unwrap()
            .iter().find(|r| r["id"] == job).unwrap().clone();
        assert_eq!(report["outcome"]["payload"], if previous_commit { json!("committed") } else { Value::Null });
        assert_eq!(f.fx.int("SELECT count(*) FROM receipts WHERE json_extract(outcome,'$.payload')='uncommitted'"), 0);
        reviewer.finish.send("reviewed retry".into()).unwrap();
        f.fx.finish(1, "done").await;
        f.fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recursive_cancel_preserves_records_and_wait_membership_is_transactional() {
    let mut f = Fixture::start().await;
    let (root, lead) = f.next().await;
    let id = call(&lead, "delegate", json!({"to":"claude","body":"branch"}))
        .await
        .unwrap()["job"]
        .clone();
    let (_branch, branch) = f.next().await;
    let leaf = call(&branch, "delegate", json!({"to":"codex","body":"leaf"}))
        .await
        .unwrap()["job"]
        .clone();
    let sibling = call(&lead, "delegate", json!({"to":"claude","body":"sibling"}))
        .await
        .unwrap()["job"]
        .clone();
    assert!(
        call(&branch, "cancel_task", json!({"job":sibling}))
            .await
            .unwrap_err()
            .starts_with("[forbidden]")
    );
    assert!(
        call(
            &branch,
            "background_wait",
            json!({"jobs":[leaf,sibling],"waiting":true})
        )
        .await
        .unwrap_err()
        .starts_with("[forbidden]")
    );
    assert_eq!(f.fx.int("SELECT count(*) FROM bus_waits"), 0);
    let added = call(&lead, "background_wait", json!({"jobs":[leaf,id,id],"waiting":true}))
        .await
        .unwrap();
    assert_eq!(added["waiting"], json!([id, leaf]));
    let removed = call(&lead, "background_wait", json!({"jobs":[id],"waiting":false}))
        .await
        .unwrap();
    assert_eq!(removed["waiting"], json!([leaf]));
    let db = sa_engine::db::Db::open(&f.fx.data).unwrap();
    assert_eq!(
        db.with(|q| q.int("SELECT job FROM bus_waits", &[])).unwrap(),
        leaf.as_i64().unwrap()
    );
    let deep = call(&lead, "cancel_task", json!({"job":leaf,"reason":"deep stop"}))
        .await
        .unwrap();
    assert_eq!(deep["cancelled"], json!([leaf]));
    let nested = call(&branch, "delegate", json!({"to":"codex","body":"another leaf"}))
        .await
        .unwrap()["job"]
        .clone();
    let stop = json!({"job":id,"reason":"finished elsewhere","client_request_id":"stop"});
    let result = call(&lead, "cancel_task", stop.clone()).await.unwrap();
    assert_eq!(result["cancelled"], json!([id, nested]));
    assert_eq!(result, call(&lead, "cancel_task", stop).await.unwrap());
    assert_eq!(
        f.fx.int("SELECT count(*) FROM receipts WHERE disposed='cancelled_by_parent'"),
        1
    );
    let summary = call(&lead, "read_task", json!({"job":id})).await.unwrap();
    assert_eq!(summary["items"][1]["outcome"]["reason"], "finished elsewhere");
    call(&lead, "cancel_task", json!({"job":sibling})).await.unwrap();
    root.finish.send("cancelled branches".into()).unwrap();
    f.fx.finish(1, "partial").await;
    assert_eq!(f.fx.int("SELECT turn FROM jobs WHERE parent IS NULL"), 1);
    f.fx.engine.close().await;
}

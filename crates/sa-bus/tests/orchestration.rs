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
        Self::start_with_probe(None).await
    }

    async fn start_with_probe(probe: Option<common::Gate>) -> Self {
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
        if let Some(probe) = probe {
            fx.engine.request_catalog("codex", false).await.unwrap();
            fx.shared.set_catalog(std::sync::Arc::new(move || {
                let probe = probe.clone();
                Box::pin(async move {
                    probe.wait().await;
                    Ok(t1_catalog())
                })
            }));
        }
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
async fn failed_completion_check_discards_the_payload_before_an_outside_wake() {
    let mut f = Fixture::start().await;
    f.fx.engine
        .set_project_checks(
            f.fx.project.to_str().unwrap(),
            vec![vec!["git".into(), "sa-fixture-missing-command".into()]],
        )
        .unwrap();
    let (root, lead) = f.next().await;
    let writer_id = call(
        &lead,
        "delegate",
        json!({"to":"claude","body":"write","write":true,"output_schema":true}),
    )
    .await
    .unwrap()["job"]
        .clone();
    root.finish.send("waiting".into()).unwrap();
    let (writer, peer) = f.next().await;
    assert_eq!(writer.ctx.job(), writer_id.as_i64().unwrap());
    call(&peer, "submit_output", json!({"payload":"unaccepted output"}))
        .await
        .unwrap();
    std::fs::write(writer.ctx.req.cwd.join("change.txt"), "needs repair").unwrap();
    writer.finish.send("completed change".into()).unwrap();
    let (repair, _) = f.next().await;
    assert_eq!(repair.ctx.job(), writer_id.as_i64().unwrap());
    assert_eq!(f.fx.int("SELECT count(*) FROM events WHERE kind='check.bounced'"), 1);
    repair
        .finish
        .send(common::wire(
            "SA_ASK",
            json!({"id":"repair","question":"Which fix?","options":["A","B"]}),
        ))
        .unwrap();
    let (review, _) = f.next().await;
    assert_eq!(review.ctx.depth(), 0);
    let packet = review.ctx.full_packet();
    let report = packet["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == writer_id)
        .unwrap();
    assert_eq!(report["state"], "waiting");
    assert_eq!(f.fx.int("SELECT count(*) FROM questions WHERE state='pending'"), 1);
    assert!(report["outcome"]["payload"].is_null());
    assert_eq!(f.fx.int("SELECT count(*) FROM bus_output_staging"), 0);
    assert_eq!(
        f.fx.int("SELECT count(*) FROM bus_outputs WHERE payload IS NOT NULL"),
        0
    );
    f.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_after_claude_final_registration_delivers_one_committed_reply() {
    let mut f = Fixture::start().await;
    let (root, lead) = f.next().await;
    let id = call(
        &lead,
        "delegate",
        json!({"to":"claude","body":"finish","output_schema":true}),
    )
    .await
    .unwrap()["job"]
        .clone();
    let (writer, peer) = f.next().await;
    call(&peer, "submit_output", json!({"payload":{"verified":true}}))
        .await
        .unwrap();
    writer
        .ctx
        .host
        .claude_result(Some(
            &json!({"type":"result","subtype":"success","result":"registered reply",
        "session_id":"fixture-session","is_error":false}),
        ))
        .unwrap();
    call(&lead, "cancel_task", json!({"job":id,"reason":"stop"}))
        .await
        .unwrap();
    root.finish.send("stopped".into()).unwrap();
    let (review, _) = f.next().await;
    let packet = review.ctx.full_packet();
    let receipts = packet["new_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["job"], id);
    let report = &packet["reports"][0];
    assert_eq!(report["result"], "registered reply");
    assert_eq!(report["outcome"]["reply_outcome"]["payload"], json!({"verified":true}));
    review.finish.send("reviewed".into()).unwrap();
    f.fx.finish(1, "partial").await;
    assert_eq!(
        f.fx.int("SELECT count(*) FROM receipts WHERE committed=1 AND disposed IS NULL AND reply_seq IS NOT NULL"),
        1
    );
    assert_eq!(f.fx.int("SELECT turn FROM jobs WHERE parent IS NULL"), 2);
    f.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outside_completion_withholds_the_grouped_report_until_settlement() {
    let mut f = Fixture::start().await;
    let (root, lead) = f.next().await;
    let mut workers = Vec::new();
    for body in ["a", "b", "outside"] {
        call(
            &lead,
            "delegate",
            json!({"to":"claude","body":body,"output_schema":true}),
        )
        .await
        .unwrap();
        workers.push(f.next().await);
    }
    let [(a, peer_a), (b, _), (outside, _)] = workers.try_into().unwrap_or_else(|_| panic!("expected three workers"));
    let (id_a, id_b, id_out) = (a.ctx.job(), b.ctx.job(), outside.ctx.job());
    call(&lead, "background_wait", json!({"jobs":[id_a,id_b],"waiting":true}))
        .await
        .unwrap();
    root.finish.send("waiting".into()).unwrap();
    call(&peer_a, "submit_output", json!({"payload":"private until settled"}))
        .await
        .unwrap();
    a.finish.send("grouped reply".into()).unwrap();
    f.fx.until(|| f.fx.int("SELECT count(*) FROM receipts") == 1).await;
    outside.finish.send("outside reply".into()).unwrap();
    let (early, _) = f.next().await;
    let packet = early.ctx.full_packet();
    let member = packet["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id_a)
        .unwrap();
    assert_eq!(*member, json!({"id":id_a,"state":"pending"}));
    assert!(
        packet["reports"]
            .as_array()
            .unwrap()
            .contains(&json!({"id":id_b,"state":"pending"}))
    );
    assert_eq!(packet["new_receipts"].as_array().unwrap().len(), 1);
    assert_eq!(packet["new_receipts"][0]["job"], id_out);
    assert!(!packet.to_string().contains("private until settled"));
    early.finish.send("still waiting".into()).unwrap();
    b.finish.send("group complete".into()).unwrap();
    let (settled, _) = f.next().await;
    let packet = settled.ctx.full_packet();
    assert_eq!(packet["settled_wait"], json!([id_a, id_b]));
    let member = packet["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id_a)
        .unwrap();
    assert_eq!(member["result"], "grouped reply");
    assert_eq!(member["outcome"]["payload"], "private until settled");
    assert_eq!(
        packet["new_receipts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["job"] == id_a)
            .count(),
        1
    );
    settled.finish.send("reviewed".into()).unwrap();
    f.fx.finish(1, "done").await;
    assert_eq!(f.fx.int("SELECT turn FROM jobs WHERE parent IS NULL"), 3);
    f.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collaborator_can_delegate_a_subtask_but_cannot_copy_its_assignment() {
    let mut f = Fixture::start().await;
    let (_root, lead) = f.next().await;
    call(&lead, "delegate", json!({"to":"claude","body":" Review the change "}))
        .await
        .unwrap();
    let (child, peer) = f.next().await;
    let err = call(&peer, "delegate", json!({"to":"codex","body":"Review the change\t"}))
        .await
        .unwrap_err();
    assert_eq!(err, "[invalid] This is your own assignment. Carry it out yourself in this turn. Do not delegate it.");
    assert_eq!(f.fx.int("SELECT count(*) FROM jobs WHERE depth=2"), 0);
    call(&peer, "delegate", json!({"to":"codex","body":"Check the event cursor"}))
        .await
        .unwrap();
    child
        .finish
        .send(common::send(json!({"id":"copy","body":"Review the change"})))
        .unwrap();
    f.fx.until(|| f.fx.int("SELECT count(*) FROM events WHERE kind='protocol.rejected'") == 1)
        .await;
    assert_eq!(
        f.fx.int(
            "SELECT count(*) FROM events WHERE kind='protocol.rejected'
        AND json_extract(payload,'$.reason') LIKE '[invalid]%'"
        ),
        1
    );
    assert_eq!(f.fx.int("SELECT count(*) FROM jobs WHERE depth=2"), 1);
    assert_eq!(
        f.fx.int("SELECT count(*) FROM jobs WHERE depth=2 AND body='Check the event cursor'"),
        1
    );
    f.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sparse_message_pages_progress_and_all_record_views_allow_another_writer() {
    let mut f = Fixture::start().await;
    let (root, lead) = f.next().await;
    let target = call(&lead, "delegate", json!({"to":"claude","body":"target"}))
        .await
        .unwrap()["job"]
        .as_i64()
        .unwrap();
    let (worker, _) = f.next().await;
    worker.finish.send("final reply".into()).unwrap();
    f.fx.until(|| f.fx.int("SELECT count(*) FROM receipts") == 1).await;
    let final_page = call(&lead, "read_task", json!({"job":target})).await.unwrap();
    assert_eq!(final_page["items"][1]["result"], "final reply");
    let other = call(&lead, "delegate", json!({"to":"deepseek","body":"other"}))
        .await
        .unwrap()["job"]
        .as_i64()
        .unwrap();
    let (_other, _) = f.next().await;
    let db = sa_engine::db::Db::open(&f.fx.data).unwrap();
    let start = db
        .tx(|q| {
            let base = q.int("SELECT max(seq) FROM events", &[])?;
            q.run(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2050)
            INSERT INTO events(seq,ts,ticket,job,turn,kind,payload,sha256)
            SELECT ?1+i,0,?2,CASE WHEN i IN (385,386,1408) THEN ?3 WHEN i=2049 THEN ?5 ELSE ?4 END,1,
                CASE WHEN i IN (385,2049) OR i%16=0 AND i!=1408 THEN 'note'
                     WHEN i IN (386,1408) THEN 'reply' ELSE 'native' END,
                json_object('index',i),'' FROM n",
                &[&base, &root.ctx.req.ticket, &target, &other, &root.ctx.job()],
            )?;
            q.run(
                "INSERT INTO mailbox(seq,source,target) SELECT seq,
            CASE WHEN seq=?1+385 THEN ?2 ELSE ?3 END,
            CASE WHEN seq=?1+385 THEN ?3 WHEN seq=?1+2049 THEN ?2 ELSE ?4 END
            FROM events WHERE seq>?1 AND kind='note'",
                &[&base, &target, &root.ctx.job(), &other],
            )?;
            Ok(base)
        })
        .unwrap();
    db.with(|q| Ok(q.conn().execute_batch("BEGIN IMMEDIATE")?)).unwrap();
    let mut cursor = start;
    let mut found = Vec::new();
    for view in ["summary", "activity"] {
        call(&lead, "read_task", json!({"job":target,"view":view}))
            .await
            .unwrap();
    }
    loop {
        let page = call(
            &lead,
            "read_task",
            json!({"job":target,"view":"messages","cursor":cursor,"max_chars":1}),
        )
        .await
        .unwrap();
        let items = page["items"].as_array().unwrap();
        assert!(items.len() <= 1);
        found.extend(items.iter().map(|r| r["data"]["index"].as_i64().unwrap()));
        if cursor == start {
            assert!(items.is_empty());
            assert_eq!(page["next_cursor"], start + 128);
        }
        let Some(next) = page["next_cursor"].as_i64() else {
            break;
        };
        assert!(next > cursor && next - cursor <= 128);
        cursor = next;
    }
    db.with(|q| Ok(q.conn().execute_batch("ROLLBACK")?)).unwrap();
    assert_eq!(found, [385, 386, 1408, 2049]);
    f.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completed_probe_replaces_the_turns_provisional_delegation_menu() {
    let probe = common::Gate::new();
    let mut f = Fixture::start_with_probe(Some(probe.clone())).await;
    let (root, lead) = f.next().await;
    assert_eq!(root.ctx.full_packet()["delegate_models"]["claude"]["partial"], true);
    let before = call(&lead, "capabilities", json!({"search":"claude"})).await.unwrap();
    assert_eq!(before["harnesses"][0]["available"], false);
    probe.open();
    f.fx.engine.request_catalog("claude", false).await.unwrap();
    let after = call(&lead, "capabilities", json!({"search":"claude"})).await.unwrap();
    assert!(
        after["harnesses"][0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "review")
    );
    let child = call(
        &lead,
        "delegate",
        json!({"to":"claude","model":"review","body":"check model"}),
    )
    .await
    .unwrap();
    let (worker, _) = f.next().await;
    assert_eq!(child["job"], worker.ctx.job());
    assert_eq!(worker.ctx.req.route.model, "review");
    f.fx.engine.close().await;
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

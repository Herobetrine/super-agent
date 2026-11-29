//! Drive native replies and scheduler passes independently. Time windows are
//! crossed by ageing journal rows; a timeout is only a deadlock guard.
mod common;

use common::{Ctx, Fx, quiet, script, send, t1_catalog, wire};
use sa_engine::adapter::{AdapterError, ErrorClass};
use sa_engine::{CancelJobError, EngineOptions};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

struct Call {
    ctx: Ctx,
    packet: Value,
    reply: oneshot::Sender<Result<String, AdapterError>>,
}

impl Call {
    fn finish(self, text: &str) {
        self.reply.send(Ok(text.to_owned())).unwrap();
    }

    fn fresh(&self) -> Vec<i64> {
        if self.ctx.packet["context_delivery"]["mode"] == "delta" {
            let fresh: Vec<_> = self.ctx.packet["new_receipts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| r["job"].as_i64().unwrap())
                .collect();
            for r in self.ctx.packet["reports"].as_array().into_iter().flatten() {
                assert_eq!(r["new"], fresh.contains(&r["id"].as_i64().unwrap()));
            }
            return fresh;
        }
        self.ctx.packet["reports"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["new"].as_bool().unwrap())
            .map(|r| r["id"].as_i64().unwrap())
            .collect()
    }
}

struct Harness {
    fx: Fx,
    calls: mpsc::UnboundedReceiver<Call>,
}

impl Harness {
    async fn new(profile: &str) -> Self {
        let (tx, calls) = mpsc::unbounded_channel();
        let fx = Fx::with(
            script(move |ctx| {
                let tx = tx.clone();
                async move {
                    let (reply, result) = oneshot::channel();
                    let cancel = ctx.cancel.clone();
                    let packet = ctx.full_packet();
                    tx.send(Call { ctx, packet, reply })
                        .unwrap_or_else(|_| panic!("fixture closed"));
                    tokio::select! {
                        result = result => result.expect("turn dropped without reply"),
                        () = cancel.cancelled() => Err(AdapterError::new(ErrorClass::Cancelled, "cancelled")),
                    }
                }
            }),
            t1_catalog(),
            options(),
        );
        fx.begin(fx.params().profile(profile)).await;
        Self { fx, calls }
    }

    async fn next(&mut self) -> Call {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(call) = self.calls.try_recv() {
                    return call;
                }
                self.fx.engine.step();
                assert_eq!(self.fx.engine.fault(), None);
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expected another admitted adapter turn")
    }

    async fn await_count(&self, sql: &str, expected: i64) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.fx.int(sql) != expected {
                assert_eq!(self.fx.engine.fault(), None);
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expected journal transition");
    }

    fn sql(&self, stmt: &str) {
        self.fx.engine.db().tx(|q| q.run(stmt, &[])).unwrap();
    }

    async fn dispatch(&mut self, count: usize, complete: bool) -> Vec<Call> {
        let root = self.next().await;
        let lines = (0..count)
            .map(|i| {
                let mut fields = json!({"id": format!("peer-{i}")});
                if complete {
                    fields["wake"] = json!("complete");
                }
                send(fields)
            })
            .collect::<Vec<_>>()
            .join("\n");
        root.finish(&lines);
        self.await_count(
            "SELECT count(*) FROM jobs WHERE parent IS NULL AND state='waiting'",
            1,
        )
        .await;
        let mut children = Vec::new();
        for _ in 0..count {
            children.push(self.next().await);
        }
        children.sort_by_key(|c| c.ctx.job());
        children
    }

    async fn ask(&mut self) -> (i64, Call) {
        let child = self.dispatch(1, false).await.pop().unwrap();
        let child_id = child.ctx.job();
        child.finish(&wire(
            "SA_ASK",
            json!({"id":"scope","question":"Which scope?","options":["local"],"default":"local"}),
        ));
        self.await_count(
            "SELECT count(*) FROM questions WHERE holder IS NOT NULL AND state='pending'",
            1,
        )
        .await;
        assert_eq!(
            self.fx
                .int("SELECT count(*) FROM questions WHERE holder IS NULL AND state='pending'"),
            0
        );
        let lead = self.next().await;
        let note = lead.packet["notes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["sender"] == "platform")
            .unwrap();
        let id = note["question"].as_i64().unwrap();
        let body = note["body"].as_str().unwrap();
        for field in [
            format!("#{child_id}"),
            format!("Question #{id}"),
            "Which scope?".into(),
            "local".into(),
            "Answer with SA_ANSWER".into(),
            "SA_ESCALATE".into(),
        ] {
            assert!(body.contains(&field));
        }
        (id, lead)
    }
}

fn options() -> EngineOptions {
    EngineOptions {
        receipt_window: Duration::from_secs(3600),
        ..quiet()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_complete_children_finishing_together_wake_the_lead_once() {
    let mut h = Harness::new("readonly").await;
    let mut children = h.dispatch(4, true).await;
    let last = children.pop().unwrap();
    let expected = children.iter().map(|c| c.ctx.job()).collect::<Vec<_>>();
    for c in children {
        c.finish("done");
    }
    h.await_count("SELECT count(*) FROM receipts", 3).await;
    assert_eq!(h.fx.engine.step(), 0);
    h.sql("UPDATE receipts SET created=created-4000");
    let first = h.next().await;
    assert_eq!(first.fresh(), expected);
    assert_eq!(first.ctx.packet["reports"].as_array().unwrap().len(), 4);
    first.finish("three reviewed");
    h.await_count("SELECT count(*) FROM events WHERE job=(SELECT id FROM jobs WHERE parent IS NULL) AND kind='reply'",2).await;
    assert_eq!(h.fx.engine.step(), 0);
    let last_id = last.ctx.job();
    last.finish("also done");
    let second = h.next().await;
    assert_eq!(second.fresh(), vec![last_id]);
    second.finish("all reviewed");
    h.await_count("SELECT count(*) FROM jobs WHERE state='done'", 5)
        .await;
    assert_eq!(h.fx.int("SELECT count(*) FROM events WHERE kind='turn.admitted' AND job=(SELECT id FROM jobs WHERE parent IS NULL)"),3);
    h.fx.engine.close().await;
}

async fn settle(complete: bool) {
    let mut h = Harness::new("readonly").await;
    let mut children = h.dispatch(2, complete).await;
    let expected: Vec<_> = children.iter().map(|c| c.ctx.job()).collect();
    children.pop().unwrap().finish("first");
    h.await_count("SELECT count(*) FROM receipts", 1).await;
    if !complete {
        h.sql("UPDATE receipts SET created=0");
    }
    assert_eq!(h.fx.engine.step(), 0);
    children.pop().unwrap().finish("second");
    let lead = h.next().await;
    assert_eq!(lead.fresh(), expected);
    lead.finish("reviewed");
    h.await_count("SELECT count(*) FROM jobs WHERE state='done'", 3)
        .await;
    assert_eq!(h.fx.engine.step(), 0);
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settle_children_keep_a_single_wake_after_all_settle() {
    settle(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_window_holds_a_cohort_open_until_all_settle() {
    settle(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_during_delivery_neither_drops_nor_repeats_a_receipt() {
    let mut h = Harness::new("auto").await;
    let children = h.dispatch(2, false).await;
    let ids: Vec<_> = children.iter().map(|c| c.ctx.job()).collect();
    for child in children {
        child.finish("done");
    }
    let interrupted = h.next().await;
    assert_eq!(interrupted.fresh(), ids);
    // Capture the actual running admission. Graceful close updates the original
    // journal, while start() must recover the copy as it stood at the crash.
    let crash_dir = h.fx.dir.path().join("crash");
    std::fs::create_dir(&crash_dir).unwrap();
    let copy = crash_dir.join(sa_store::DB_FILE);
    h.fx.engine
        .db()
        .with(|q| {
            q.conn()
                .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])?;
            Ok(())
        })
        .unwrap();
    h.fx.engine.close().await;
    drop(interrupted);
    h.fx.data = crash_dir;
    h.fx.engine =
        sa_engine::Engine::open(&h.fx.data, common::adapters(&h.fx.shared), options()).unwrap();
    assert_eq!(
        h.fx.int(
            "SELECT count(*) FROM receipts WHERE delivered_turn IS NOT NULL AND committed IS NULL"
        ),
        2
    );
    h.fx.engine.start().unwrap();
    let retry = h.next().await;
    assert_eq!(retry.fresh(), ids);
    retry.finish(&wire(
        "SA_ASK",
        json!({"id":"review","question":"continue?"}),
    ));
    h.await_count("SELECT count(*) FROM questions WHERE parked=1", 1)
        .await;
    h.fx.engine
        .answer(h.fx.int("SELECT id FROM questions"), "continue")
        .unwrap();
    let later = h.next().await;
    assert!(later.fresh().is_empty());
    later.finish(&wire(
        "SA_ASK",
        json!({"id":"verify","question":"verify again?"}),
    ));
    h.await_count(
        "SELECT count(*) FROM questions WHERE msgkey='verify' AND parked=1",
        1,
    )
    .await;
    h.fx.restart(options()).await;
    h.fx.engine.start().unwrap();
    assert_eq!(h.fx.engine.step(), 0);
    h.fx.engine
        .answer(
            h.fx.int("SELECT id FROM questions WHERE msgkey='verify'"),
            "verify",
        )
        .unwrap();
    let lead = h.next().await;
    assert!(lead.fresh().is_empty());
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lead_answers_a_child_question() {
    let mut h = Harness::new("readonly").await;
    let (id, lead) = h.ask().await;
    let lead_id = lead.ctx.job();
    lead.finish(&wire("SA_ANSWER", json!({"question":id,"answer":"local"})));
    let child = h.next().await;
    assert!(
        child.packet["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["body"] == "Answer to your question \"scope\": local")
    );
    assert_eq!(
        h.fx.int("SELECT json_extract(payload,'$.by') FROM events WHERE kind='answer'"),
        lead_id
    );
    child.finish("done");
    h.next().await.finish("reviewed");
    h.await_count("SELECT count(*) FROM jobs WHERE state='done'", 2)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escalation_explicit_and_automatic() {
    for cause in ["explicit", "unhandled", "holder_ended", "timeout", "late"] {
        let mut h = Harness::new("readonly").await;
        let (id, lead) = h.ask().await;
        match cause {
            "explicit" => lead.finish(&wire(
                "SA_ESCALATE",
                json!({"question":id,"note":"need owner"}),
            )),
            "unhandled" => lead.finish("waiting"),
            "holder_ended" => {
                h.fx.restart(options()).await;
                drop(lead);
            }
            "timeout" => {
                h.sql("UPDATE questions SET asked=asked-601");
                h.fx.engine.step();
                lead.finish("waiting");
            }
            _ => {
                h.fx.engine.answer(id, "mine").unwrap();
                lead.finish(&wire("SA_ESCALATE", json!({"question":id})));
                h.await_count("SELECT count(*) FROM events WHERE kind='answer.rejected' AND json_extract(payload,'$.reason')='already_answered'",1).await;
                assert_eq!(
                    h.fx.int("SELECT count(*) FROM events WHERE kind='question.escalated'"),
                    0
                );
                assert_eq!(
                    h.fx.int("SELECT count(*) FROM questions WHERE state='pending'"),
                    0
                );
                h.fx.engine.close().await;
                continue;
            }
        }
        h.await_count(
            "SELECT count(*) FROM questions WHERE state='pending' AND holder IS NULL",
            1,
        )
        .await;
        let events = common::payloads(
            &h.fx,
            "SELECT payload FROM events WHERE kind='question.escalated'",
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["auto"], cause != "explicit");
        if cause == "explicit" {
            assert_eq!(events[0]["note"], "need owner");
        } else {
            assert_eq!(events[0]["cause"], cause);
        }
        h.fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_human_can_answer_a_lead_held_question() {
    let mut h = Harness::new("readonly").await;
    let (id, lead) = h.ask().await;
    h.fx.engine.answer(id, "owner answer").unwrap();
    lead.finish(&wire("SA_ANSWER", json!({"question":id,"answer":"late"})));
    h.await_count("SELECT count(*) FROM events WHERE kind='answer.rejected' AND json_extract(payload,'$.reason')='already_answered'",1).await;
    assert_eq!(h.fx.int("SELECT count(*) FROM events WHERE kind='answer' AND json_extract(payload,'$.by')='user'"),1);
    assert_eq!(
        h.fx.int("SELECT count(*) FROM questions WHERE answer='owner answer'"),
        1
    );
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lead_cannot_resolve_an_approval() {
    let mut h = Harness::new("partial").await;
    let child = h.dispatch(1, false).await.pop().unwrap();
    let approval = tokio::spawn(child.ctx.host.approve(json!({"cmd":"fixture"})));
    h.await_count("SELECT count(*) FROM approvals WHERE decision='pending'", 1)
        .await;
    let id = h.fx.int("SELECT id FROM approvals");
    let root = h.fx.int("SELECT id FROM jobs WHERE parent IS NULL");
    let ticket = h.fx.int("SELECT id FROM tickets");
    h.fx.engine.note(ticket, root, "inspect").unwrap();
    let lead = h.next().await;
    lead.finish(&wire("SA_ANSWER", json!({"question":id,"answer":"allow"})));
    h.await_count("SELECT count(*) FROM events WHERE kind='answer.rejected' AND json_extract(payload,'$.reason')='not_a_question'",1).await;
    assert_eq!(
        h.fx.int("SELECT count(*) FROM approvals WHERE decision='pending'"),
        1
    );
    h.fx.engine.decide(id, true).unwrap();
    assert!(approval.await.unwrap());
    child.finish("done");
    h.next().await.finish("reviewed");
    h.await_count("SELECT count(*) FROM jobs WHERE state='done'", 2)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_job_cancels_the_subtree_and_tells_the_parent() {
    let mut h = Harness::new("partial").await;
    let child = h.dispatch(1, false).await.pop().unwrap();
    let child_id = child.ctx.job();
    child.finish(&format!(
        "{}\n{}",
        send(json!({"id":"grandchild","body":"检查需要审批的操作"})),
        wire("SA_ASK", json!({"id":"cancel-me","question":"continue?"}))
    ));
    let a = h.next().await;
    let b = h.next().await;
    let (grand, running_lead) = if a.ctx.depth() == 2 { (a, b) } else { (b, a) };
    let grand_id = grand.ctx.job();
    assert_eq!(running_lead.ctx.depth(), 0);
    assert!(running_lead.fresh().is_empty());
    h.sql(&format!(
        "INSERT INTO follow_queue(ticket,job,position,body,manifest,resume,state)
        SELECT ticket,id,1,'queued work','[]',0,'queued' FROM jobs WHERE id={child_id}"
    ));
    let approval = tokio::spawn(grand.ctx.host.approve(json!({"cmd":"fixture"})));
    h.await_count("SELECT count(*) FROM approvals WHERE decision='pending'", 1)
        .await;
    let root = h.fx.int("SELECT id FROM jobs WHERE parent IS NULL");
    assert!(matches!(
        h.fx.engine.cancel_job(root, None),
        Err(CancelJobError::IsRoot)
    ));
    assert_eq!(
        h.fx.engine.cancel_job(child_id, Some("stop")).unwrap(),
        vec![child_id, grand_id]
    );
    assert!(grand.ctx.cancel.is_cancelled());
    assert_eq!(
        h.fx.int("SELECT count(*) FROM questions WHERE state='withdrawn'"),
        1
    );
    assert_eq!(h.fx.int("SELECT count(*) FROM follow_queue"), 0);
    assert!(running_lead.ctx.host.pending_notes().is_empty());
    running_lead.finish("waiting for cancellation receipts");
    assert!(!approval.await.unwrap());
    assert_eq!(
        h.fx.int("SELECT count(*) FROM jobs WHERE state='cancelled'"),
        2
    );
    assert_eq!(
        h.fx.int("SELECT count(*) FROM approvals WHERE decision='expired'"),
        1
    );
    assert_eq!(
        h.fx.int("SELECT count(*) FROM receipts WHERE disposed='parent_ended'"),
        1
    );
    assert!(matches!(
        h.fx.engine.cancel_job(child_id, None),
        Err(CancelJobError::AlreadyEnded)
    ));
    assert!(matches!(
        h.fx.engine.cancel_job(-1, None),
        Err(CancelJobError::NotFound)
    ));
    let lead = h.next().await;
    assert_eq!(lead.fresh(), vec![child_id]);
    assert_eq!(lead.packet["reports"][0]["state"], "cancelled");
    lead.finish("reviewed");
    h.await_count("SELECT count(*) FROM jobs WHERE state='partial'", 1)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_park_escalates_a_child_question_without_waking_the_holder() {
    let mut h = Harness::new("readonly").await;
    let child = h.dispatch(1, false).await.pop().unwrap();
    h.sql("INSERT INTO questions(id,ticket,job,turn,msgkey,question,asked,parked,origin)
        SELECT 1,ticket,id,turn,'platform','operator decision',0,1,'platform' FROM jobs WHERE parent IS NULL");
    child.finish(&wire("SA_ASK", json!({"id":"child","question":"scope?"})));
    h.await_count("SELECT count(*) FROM events WHERE kind='question.escalated' AND json_extract(payload,'$.auto')=1 AND json_extract(payload,'$.cause')='holder_parked'",1).await;
    assert_eq!(h.fx.engine.step(), 0);
    assert_eq!(
        h.fx.int("SELECT count(*) FROM questions WHERE holder IS NULL AND state='pending'"),
        2
    );
    assert_eq!(
        h.fx.int("SELECT parked FROM questions WHERE origin='platform'"),
        1
    );
    assert_eq!(
        h.fx.int("SELECT count(*) FROM mailbox WHERE consumed_turn IS NULL"),
        0
    );
    // A previously queued platform question note is not operator input either.
    h.sql(
        "INSERT INTO mailbox(seq,target) SELECT seq,json_extract(payload,'$.job') FROM events
        WHERE kind='note' AND json_extract(payload,'$.question') IS NOT NULL",
    );
    assert_eq!(
        h.fx.int("SELECT count(*) FROM mailbox WHERE consumed_turn IS NULL"),
        1
    );
    assert_eq!(h.fx.engine.step(), 0);
    assert_eq!(
        h.fx.int("SELECT parked FROM questions WHERE origin='platform'"),
        1
    );
    h.fx.engine.close().await;
}

async fn two_terminal_turns() -> (Harness, Call, i64) {
    let mut h = Harness::new("readonly").await;
    let child = h.dispatch(1, false).await.pop().unwrap();
    let id = child.ctx.job();
    let ticket = h.fx.int("SELECT id FROM tickets");
    let root = h.fx.int("SELECT id FROM jobs WHERE parent IS NULL");
    h.fx.engine.note(ticket, root, "inspect").unwrap();
    let holding = h.next().await;
    let report = |summary: &str| wire("SA_REPORT", json!({"status":"done","summary":summary}));
    child.finish(&report("first"));
    h.await_count("SELECT count(*) FROM receipts", 1).await;
    let command = wire(
        "SA_SEND",
        json!({"id":"again","continue":id,"body":"second pass"}),
    );
    holding.ctx.emit("delta", json!(format!("{command}\n")));
    let again = h.next().await;
    assert_eq!(again.ctx.job(), id);
    again.finish(&report("second"));
    h.await_count("SELECT count(*) FROM receipts", 2).await;
    holding.finish(&command);
    let reviewing = h.next().await;
    (h, reviewing, id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_terminal_turns_of_one_child_arrive_in_the_same_cohort() {
    let (h, reviewing, id) = two_terminal_turns().await;
    let report = |summary: &str| wire("SA_REPORT", json!({"status":"done","summary":summary}));
    let packet = &reviewing.ctx.packet;
    let receipts = packet["new_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["turn"], 1);
    assert_eq!(receipts[0]["result"], report("first"));
    assert_eq!(receipts[0]["outcome"]["summary"], "first");
    assert_eq!(receipts[1]["turn"], 2);
    assert_eq!(receipts[1]["report_job"], id);
    let body = packet["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap();
    assert_eq!(body["result"], report("second"));
    assert_eq!(body["outcome"]["summary"], "second");
    assert_eq!(
        h.fx.int(
            "SELECT count(*) FROM receipts WHERE delivered_turn IS NOT NULL AND committed IS NULL"
        ),
        2
    );
    reviewing.finish("received both");
    h.await_count("SELECT count(*) FROM receipts WHERE committed=1", 2)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_retry_in_the_same_turn_delivers_a_distinct_success() {
    let mut h = Harness::new("readonly").await;
    let mut children = h.dispatch(2, true).await;
    let failed = children.pop().unwrap();
    let id = failed.ctx.job();
    failed
        .reply
        .send(Err(AdapterError::new(ErrorClass::Permission, "denied")))
        .unwrap();
    h.await_count("SELECT count(*) FROM receipts WHERE state='failed'", 1)
        .await;
    h.sql("UPDATE receipts SET created=0");
    let review = h.next().await;
    assert_eq!(review.fresh(), [id]);
    let first = review.ctx.packet["new_receipts"][0].clone();
    review.finish("failure received");
    h.await_count("SELECT count(*) FROM receipts WHERE committed=1", 1)
        .await;
    h.fx.engine.retry(id).unwrap();
    h.next().await.finish("success");
    h.await_count("SELECT count(*) FROM receipts WHERE state='done'", 1)
        .await;
    h.sql("UPDATE receipts SET created=0");
    let review = h.next().await;
    assert_eq!(review.fresh(), [id]);
    let second = &review.ctx.packet["new_receipts"][0];
    assert_ne!(first["id"], second["id"]);
    assert_eq!(first["turn"], second["turn"]);
    assert_eq!(second["state"], "done");
    review.finish("success received");
    h.await_count("SELECT count(*) FROM receipts WHERE committed=1", 2)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_complete_failover_replacement_wakes_the_parent_while_a_sibling_runs() {
    let mut h = Harness::new("readonly").await;
    let ticket = h.fx.int("SELECT id FROM tickets");
    h.fx.engine.set_failover(ticket, true).unwrap();
    let mut children = h.dispatch(2, true).await;
    let original = children.pop().unwrap();
    let original_id = original.ctx.job();
    let mut err = AdapterError::new(ErrorClass::RouteUnavailable, "route unavailable");
    err.code = Some(sa_engine::resilience::CODE_ROUTE_NOT_CONFIGURED.into());
    original.reply.send(Err(err)).unwrap();
    let replacement = h.next().await;
    let replacement_id = replacement.ctx.job();
    assert_ne!(original_id, replacement_id);
    h.sql("UPDATE receipts SET created=0");
    let review = h.next().await;
    assert_eq!(review.fresh(), [original_id]);
    review.finish("waiting for replacement");
    h.await_count("SELECT count(*) FROM receipts WHERE committed=1", 1)
        .await;
    replacement.finish("replacement result");
    h.await_count("SELECT count(*) FROM receipts WHERE state='done'", 1)
        .await;
    h.sql("UPDATE receipts SET created=0");
    let review = h.next().await;
    assert_eq!(review.fresh(), [replacement_id]);
    assert_eq!(
        h.fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL AND state='running'"),
        1
    );
    review.finish("received replacement");
    h.await_count("SELECT count(*) FROM receipts WHERE committed=1", 2)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_up_delta_omits_unchanged_report_bodies() {
    let mut h = Harness::new("full").await;
    let child = h.dispatch(1, false).await.pop().unwrap();
    let id = child.ctx.job();
    child.finish("immutable report body");
    let review = h.next().await;
    assert_eq!(review.ctx.packet["new_receipts"][0]["job"], id);
    review.finish("received");
    h.await_count("SELECT count(*) FROM jobs WHERE state='done'", 2)
        .await;
    let ticket = h.fx.int("SELECT id FROM tickets");
    h.fx.engine
        .follow(ticket, "one more question", true)
        .unwrap();
    let follow = h.next().await;
    assert_eq!(follow.ctx.packet["context_delivery"]["mode"], "delta");
    assert!(follow.ctx.packet.get("reports").is_none());
    assert!(follow.ctx.packet.get("new_receipts").is_none());
    follow.finish("follow-up complete");
    h.await_count("SELECT count(*) FROM jobs WHERE state='done'", 2)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_retry_redelivers_the_failed_parents_unconfirmed_cohort() {
    let (mut h, reviewing, child) = two_terminal_turns().await;
    let root = reviewing.ctx.job();
    let cohort = reviewing.ctx.packet["new_receipts"].clone();
    assert_eq!(cohort.as_array().unwrap().len(), 2);
    assert_eq!(cohort[0]["outcome"]["summary"], "first");
    reviewing
        .reply
        .send(Err(AdapterError::new(
            ErrorClass::Permission,
            "executor failed",
        )))
        .unwrap();
    h.await_count(
        "SELECT count(*) FROM jobs WHERE parent IS NULL AND state='failed'",
        1,
    )
    .await;
    assert_eq!(h.fx.int("SELECT count(*) FROM receipts WHERE delivered_turn IS NULL AND disposed IS NULL AND committed IS NULL"),2);
    assert_eq!(h.fx.engine.step(), 0);
    h.fx.engine.retry(root).unwrap();
    let retry = h.next().await;
    assert_eq!(retry.ctx.packet["new_receipts"], cohort);
    assert_eq!(retry.fresh(), [child]);
    assert_eq!(
        h.fx.int("SELECT count(*) FROM receipts WHERE committed IS NOT NULL"),
        0
    );
    retry.finish("reviewed both child turns");
    h.await_count("SELECT count(*) FROM receipts WHERE committed=1", 2)
        .await;
    h.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_after_continue_delivers_the_reason_and_labels_the_previous_conclusion() {
    let mut h = Harness::new("readonly").await;
    let child = h.dispatch(1, false).await.pop().unwrap();
    let id = child.ctx.job();
    let previous = wire(
        "SA_REPORT",
        json!({"status":"done","summary":"first conclusion"}),
    );
    child.finish(&previous);
    let lead = h.next().await;
    assert_eq!(lead.fresh(), [id]);
    lead.finish(&wire(
        "SA_SEND",
        json!({"id":"more","continue":id,"body":"second pass"}),
    ));
    let again = h.next().await;
    assert_eq!(again.ctx.job(), id);
    h.await_count(
        "SELECT count(*) FROM jobs WHERE parent IS NULL AND state='waiting'",
        1,
    )
    .await;
    h.fx.engine
        .cancel_job(id, Some("operator changed scope"))
        .unwrap();
    assert!(again.ctx.cancel.is_cancelled());
    let lead = h.next().await;
    assert_eq!(lead.fresh(), [id]);
    let receipt = &lead.ctx.packet["new_receipts"][0];
    assert_eq!(receipt["turn"], 2);
    assert_eq!(receipt["by"], "user");
    assert_eq!(receipt["reason"], "operator changed scope");
    assert_eq!(receipt["report_job"], id);
    let report = &lead.ctx.packet["reports"][0];
    assert_eq!(report["state"], "cancelled");
    assert_eq!(report["result"], "operator changed scope");
    assert_eq!(report["outcome"]["status"], "cancelled");
    assert_eq!(report["outcome"]["by"], "user");
    assert_eq!(report["outcome"]["reason"], receipt["reason"]);
    assert!(report["outcome"].get("summary").is_none());
    assert_eq!(report["previous_outcome"]["turn"], 1);
    assert_eq!(report["previous_outcome"]["result"], previous);
    assert_eq!(
        report["previous_outcome"]["outcome"]["summary"],
        "first conclusion"
    );
    let seq = report["outcome"]["event_seq"].as_i64().unwrap();
    assert_eq!(h.fx.int(&format!("SELECT count(*) FROM events WHERE seq={seq} AND job={id} AND turn=2 AND kind='cancelled' AND json_extract(payload,'$')='operator changed scope'")),1);
    let action = report["outcome"]["action_seq"].as_i64().unwrap();
    assert_eq!(h.fx.int(&format!("SELECT count(*) FROM events WHERE seq={action} AND job={id} AND turn=2 AND kind='job.cancelled' AND json_extract(payload,'$.by')='user' AND json_extract(payload,'$.reason')='operator changed scope'")),1);
    lead.finish("cancellation acknowledged");
    h.await_count("SELECT count(*) FROM receipts WHERE committed=1", 2)
        .await;
    h.fx.engine.close().await;
}

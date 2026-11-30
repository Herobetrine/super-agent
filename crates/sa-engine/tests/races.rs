//! Pin admission and commit order with fake adapter replies and journal checks.
mod common;

use common::{Ctx, FakeBus, Fx, Gate, adapters, payloads, quiet, script, send, t1_catalog, wire};
use futures::future::BoxFuture;
use sa_engine::adapter::{Adapter, AdapterError, AdapterEvent, ErrorClass, RunRequest, TurnHost};
use sa_engine::resilience::TurnResult;
use sa_engine::runner::{PassThroughRunner, TurnRunner};
use sa_engine::{CancelJobError, Engine, EngineOptions, FollowOutcome};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const LIMIT: Duration = Duration::from_secs(5);
const FIRST: &str = "fixture follow one";
const SECOND: &str = "fixture follow two";
const QUESTION: &str = "Which fixture option?";

fn options() -> EngineOptions {
    EngineOptions {
        receipt_window: Duration::from_secs(3600),
        question_hold_limit: Duration::from_secs(3600),
        ..quiet()
    }
}

struct Call {
    ctx: Ctx,
    gate: Gate,
    reply: oneshot::Sender<Result<String, AdapterError>>,
}

impl Call {
    fn finish(self, text: &str) {
        self.respond(Ok(text.to_owned()));
    }

    fn respond(self, outcome: Result<String, AdapterError>) {
        self.reply
            .send(outcome)
            .expect("adapter awaiting reply");
        self.gate.open();
    }

    fn receipts(&self) -> &[Value] {
        items(&self.ctx.packet, "new_receipts")
    }

    fn question_notes(&self) -> Vec<&Value> {
        items(&self.ctx.packet, "notes")
            .iter()
            .filter(|note| note.get("question").is_some())
            .collect()
    }
}

fn items<'a>(packet: &'a Value, key: &str) -> &'a [Value] {
    packet
        .get(key)
        .map(|value| value.as_array().expect("packet array").as_slice())
        .unwrap_or_default()
}

struct ObserveLateReply(mpsc::UnboundedSender<(i64, i64, String)>);

impl TurnRunner for ObserveLateReply {
    fn run_turn(
        &self,
        adapter: Arc<dyn Adapter>,
        request: RunRequest,
        host: Arc<dyn TurnHost>,
        forward: mpsc::UnboundedSender<AdapterEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, TurnResult> {
        let (job, turn) = (request.job, request.turn);
        // Let the successful adapter outcome reach the engine's commit path.
        // The default watchdog maps late outcomes to cancellation itself.
        let run =
            PassThroughRunner::default().run_turn(adapter, request, host, forward, cancel.clone());
        let observed = self.0.clone();
        Box::pin(async move {
            let outcome = run.await;
            if cancel.is_cancelled()
                && let TurnResult::Done(reply) = &outcome
            {
                assert!(observed.send((job, turn, reply.text.clone())).is_ok());
            }
            outcome
        })
    }
}

struct Race {
    fx: Fx,
    calls: mpsc::UnboundedReceiver<Call>,
    ticket: i64,
}

impl Race {
    async fn new(opts: EngineOptions) -> Self {
        Self::with_gate_only_child_reply(opts, false).await
    }

    async fn with_gate_only_child_reply(opts: EngineOptions, gate_only: bool) -> Self {
        let (tx, calls) = mpsc::unbounded_channel();
        let fx = Fx::with(
            script(move |ctx| {
                let tx = tx.clone();
                async move {
                    let allow_late_reply = gate_only && ctx.depth() == 1 && ctx.turn() == 2;
                    let gate = Gate::new();
                    let cancel = ctx.cancel.clone();
                    let (reply, result) = oneshot::channel();
                    assert!(
                        tx.send(Call {
                            ctx,
                            gate: gate.clone(),
                            reply
                        })
                        .is_ok()
                    );
                    if allow_late_reply {
                        gate.wait().await;
                        return result.await.expect("reply before gate release");
                    }
                    tokio::select! {
                        () = gate.wait() => result.await.expect("reply before gate release"),
                        () = cancel.cancelled() => Err(AdapterError::new(ErrorClass::Cancelled, "fixture cancelled")),
                    }
                }
            }),
            t1_catalog(),
            opts,
        );
        fx.reserve_git_fixture().await;
        // The startup tick admits only the initial root, so the tests own all
        // subsequent passes until a restart.
        let ticket = fx.begin(fx.params().profile("full")).await;
        Self { fx, calls, ticket }
    }

    async fn reopen_running_snapshot(&mut self, opts: EngineOptions) {
        let crash_dir = self.fx.dir.path().join("crash");
        std::fs::create_dir(&crash_dir).unwrap();
        let copy = crash_dir.join(sa_store::DB_FILE);
        self.fx
            .engine
            .db()
            .with(|q| {
                q.conn()
                    .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])?;
                Ok(())
            })
            .unwrap();
        // Graceful close can clean up the original, but startup must recover
        // the snapshot taken while the turn was still running.
        self.fx.engine.close().await;
        self.fx.engine = Engine::open(&crash_dir, adapters(&self.fx.shared), opts).unwrap();
        self.fx.data = crash_dir;
    }

    async fn receive(&mut self) -> Call {
        tokio::time::timeout(LIMIT, self.calls.recv())
            .await
            .expect("expected adapter call")
            .expect("adapter channel closed")
    }

    async fn next(&mut self) -> Call {
        self.next_within(LIMIT).await
    }

    async fn next_within(&mut self, limit: Duration) -> Call {
        tokio::time::timeout(limit, async {
            loop {
                if let Ok(call) = self.calls.try_recv() {
                    return call;
                }
                self.fx.engine.step();
                assert_eq!(self.fx.engine.fault(), None);
                tokio::select! {
                    call = self.calls.recv() => return call.expect("adapter channel closed"),
                    () = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .expect("expected another admission")
    }

    async fn count(&self, sql: &str, expected: i64) {
        // Observing a commit must not itself run another admission pass.
        tokio::time::timeout(LIMIT, async {
            while self.fx.int(sql) != expected {
                assert_eq!(self.fx.engine.fault(), None);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {expected}, got {} for {sql}", self.fx.int(sql)));
    }

    async fn state(&self, job: i64, state: &str) {
        self.count(
            &format!("SELECT count(*) FROM jobs WHERE id={job} AND state='{state}'"),
            1,
        )
        .await;
    }

    fn age_receipts(&self, older: f64, newer: f64) {
        self.fx.engine.db().tx(|q| {
            q.run("UPDATE receipts SET created=CASE WHEN id=(SELECT min(id) FROM receipts) THEN ?1 ELSE ?2 END", &[&older, &newer])
        }).unwrap();
    }

    fn follow(&self, body: &str) -> FollowOutcome {
        self.fx.engine.follow(self.ticket, body, false).unwrap()
    }

    fn root_admissions(&self) -> i64 {
        self.fx.int("SELECT count(*) FROM events WHERE kind='turn.admitted' AND job=(SELECT id FROM jobs WHERE parent IS NULL)")
    }

    fn assert_running_claim(&self, call: &Call) {
        let id = call.receipts()[0]["id"].as_i64().unwrap();
        let root = call.ctx.job();
        let turn = call.ctx.turn();
        assert_eq!(
            self.fx.int(&format!(
                "SELECT count(*) FROM receipts r JOIN jobs j ON j.id=r.parent
             WHERE r.id={id} AND j.id={root} AND j.state='running' AND j.turn={turn}
             AND r.delivered_turn=j.turn AND r.committed IS NULL AND r.disposed IS NULL"
            )),
            1
        );
    }

    fn assert_released(&self, receipt: &Value) {
        let id = receipt["id"].as_i64().unwrap();
        assert_eq!(self.fx.int(&format!("SELECT count(*) FROM receipts WHERE id={id} AND delivered_turn IS NULL AND committed IS NULL AND disposed IS NULL")), 1);
    }

    fn assert_no_claims(&self) {
        assert_eq!(self.fx.int("SELECT count(*) FROM receipts WHERE delivered_turn IS NOT NULL AND committed IS NULL"), 0);
    }
}

fn complete(id: &str) -> String {
    send(json!({"id":id,"wake":"complete","body":format!("Complete the {id} task")}))
}

fn ask() -> String {
    wire(
        "SA_ASK",
        json!({"id":"fixture-option","question":QUESTION,"options":["one","two"]}),
    )
}

fn bus_options(bus: &Arc<FakeBus>) -> EngineOptions {
    EngineOptions {
        bus: Some(bus.clone()),
        ..options()
    }
}

async fn ask_held_question(race: &mut Race) -> (i64, i64, i64) {
    let root = race.receive().await;
    let root_id = root.ctx.job();
    root.finish(&complete("asker"));
    let child = race.next().await;
    let child_id = child.ctx.job();
    child.finish(&ask());
    race.state(child_id, "waiting").await;
    assert_eq!(race.fx.int("SELECT holder FROM questions"), root_id);
    (root_id, child_id, race.fx.int("SELECT id FROM questions"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collaborator_envelope_serializes_assignment_before_ticket_goal() {
    let mut race = Race::new(options()).await;
    let root = race.receive().await;
    let task_fields = |packet: &Value| -> Vec<String> {
        packet
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| {
                matches!(
                    key.as_str(),
                    "goal" | "assignment" | "objective" | "ticket_goal" | "ticket_objective"
                )
            })
            .cloned()
            .collect()
    };
    assert_eq!(
        task_fields(&root.ctx.packet),
        ["goal", "assignment", "objective"]
    );
    assert_eq!(root.ctx.packet["goal"], "fixture");
    assert_eq!(root.ctx.packet["objective"], "fixture");
    root.finish(&complete("work"));

    let child = race.next().await;
    assert_eq!(child.ctx.depth(), 1);
    assert_eq!(
        task_fields(&child.ctx.packet),
        ["assignment", "ticket_goal"]
    );
    assert_eq!(child.ctx.packet["assignment"], "Complete the work task");
    assert_eq!(child.ctx.packet["ticket_goal"], "fixture");
    race.fx
        .engine
        .db()
        .tx(|q| {
            q.run(
                "UPDATE tickets SET objective='separate fixture milestone' WHERE id=?",
                &[&race.ticket],
            )
        })
        .unwrap();
    child.finish(&complete("nested"));
    let nested = race.next().await;
    assert_eq!(nested.ctx.depth(), 2);
    assert_eq!(
        task_fields(&nested.ctx.packet),
        ["assignment", "ticket_goal", "ticket_objective"]
    );
    assert_eq!(
        nested.ctx.packet["ticket_objective"],
        "separate fixture milestone"
    );
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escalated_question_resolution_replays_after_interruption_without_waking_the_holder() {
    let mut race = Race::new(options()).await;
    let (root_id, child_id, question) = ask_held_question(&mut race).await;
    let holder = race.next().await;
    assert_eq!(holder.ctx.job(), root_id);
    assert_eq!(holder.question_notes()[0]["question"], question);
    holder.finish(&wire("SA_ESCALATE", json!({"question":question})));
    race.state(root_id, "waiting").await;

    race.fx.engine.answer(question, "one").unwrap();
    let child = race.next().await;
    assert_eq!(child.ctx.job(), child_id);
    assert_eq!(race.fx.engine.step(), 0);
    assert_eq!(race.root_admissions(), 2);
    assert_eq!(
        race.fx.int(&format!(
            "SELECT count(*) FROM mailbox WHERE target={root_id} AND consumed_turn IS NULL"
        )),
        0
    );
    child.finish("fixture used option one");

    let expected = json!({
        "question":question,"from_job":child_id,"question_text":QUESTION,
        "answer":"one","answered_by":"user","state":"answered",
    });
    let original = race.next().await;
    let turn = original.ctx.turn();
    assert_eq!(original.ctx.job(), root_id);
    assert_eq!(
        items(&original.ctx.packet, "resolved_questions"),
        std::slice::from_ref(&expected)
    );
    assert!(original.question_notes().is_empty());
    assert_eq!(
        race.fx.int(&format!(
            "SELECT count(*) FROM question_resolutions WHERE question={question}
         AND delivered_turn={turn} AND committed IS NULL"
        )),
        1
    );

    race.reopen_running_snapshot(options()).await;
    race.fx.engine.start().unwrap();
    race.state(root_id, "interrupted").await;
    assert_eq!(
        race.fx.int(&format!(
            "SELECT count(*) FROM question_resolutions WHERE question={question}
         AND delivered_turn IS NULL AND committed IS NULL"
        )),
        1
    );
    race.fx.engine.retry(root_id).unwrap();
    let retry = race.next().await;
    assert_eq!((retry.ctx.job(), retry.ctx.turn()), (root_id, turn));
    assert_eq!(
        items(&retry.ctx.packet, "resolved_questions"),
        std::slice::from_ref(&expected)
    );
    retry.finish("fixture reviewed the chosen option");
    race.state(root_id, "done").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM question_resolutions WHERE committed=1"),
        1
    );

    assert!(matches!(race.follow(FIRST), FollowOutcome::Sent { .. }));
    let later = race.next().await;
    assert_eq!(later.ctx.job(), root_id);
    assert!(later.ctx.packet.get("resolved_questions").is_none());
    later.finish("fixture followup done");
    race.state(root_id, "done").await;
    assert_eq!(race.fx.engine.step(), 0);
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn question_resolution_backlog_is_claimed_in_order_within_the_wire_budget() {
    const BUDGET: usize = 64 * 1024;
    let mut race = Race::new(options()).await;
    let root = race.receive().await;
    let root_id = root.ctx.job();
    root.finish(&complete("asker"));
    let child = race.next().await;
    let child_id = child.ctx.job();
    child.finish("fixture child done");
    let initial_review = race.next().await;
    assert_eq!(initial_review.ctx.job(), root_id);
    initial_review.finish("fixture reviewed");
    race.state(root_id, "done").await;

    // Seed closed historical questions without adding any synthetic wake source.
    let mut expected = Vec::new();
    race.fx.engine.db().tx(|q| {
        for id in 1..=6_i64 {
            let answer = format!("{id} {}", "\u{0001}界".repeat(1999));
            q.run("INSERT INTO questions(id,ticket,job,turn,msgkey,question,state,answer,asked,closed,holder)
                   VALUES(?,?,?,1,'fixture',?,'answered',?,0,0,?)",
                  &[&id, &race.ticket, &child_id, &QUESTION, &answer, &root_id])?;
            q.run("INSERT INTO question_resolutions(question,holder) VALUES(?,?)", &[&id,&root_id])?;
            expected.push(json!({"question":id,"from_job":child_id,"question_text":QUESTION,
                "answer":answer,"answered_by":"user","state":"answered"}));
        }
        Ok(())
    }).unwrap();
    assert!(serde_json::to_vec(&expected).unwrap().len() > BUDGET);
    assert_eq!(race.fx.engine.step(), 0);

    assert!(matches!(race.follow(FIRST), FollowOutcome::Sent { .. }));
    let first = race.next().await;
    let batch = items(&first.ctx.packet, "resolved_questions");
    let split = batch.len();
    assert!((1..expected.len()).contains(&split));
    assert_eq!(batch, &expected[..split]);
    assert!(serde_json::to_vec(batch).unwrap().len() <= BUDGET);
    assert!(serde_json::to_vec(&expected[..=split]).unwrap().len() > BUDGET);
    first.finish("fixture reviewed the first batch");
    race.state(root_id, "done").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM question_resolutions WHERE committed=1"),
        split as i64
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM question_resolutions WHERE delivered_turn IS NULL AND committed IS NULL"), (expected.len() - split) as i64);
    assert_eq!(race.fx.engine.step(), 0);

    assert!(matches!(race.follow(SECOND), FollowOutcome::Sent { .. }));
    let second = race.next().await;
    let batch = items(&second.ctx.packet, "resolved_questions");
    assert_eq!(batch, &expected[split..]);
    assert!(serde_json::to_vec(batch).unwrap().len() <= BUDGET);
    second.finish("fixture reviewed the remaining resolutions");
    race.state(root_id, "done").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM question_resolutions WHERE committed=1"),
        expected.len() as i64
    );

    assert!(matches!(
        race.follow("fixture verify delivery"),
        FollowOutcome::Sent { .. }
    ));
    let third = race.next().await;
    assert!(items(&third.ctx.packet, "resolved_questions").is_empty());
    third.finish("fixture verified no replay");
    race.state(root_id, "done").await;
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_prerequisites_defer_a_resolution_that_cannot_fit_the_compacted_packet() {
    const MAX: usize = sa_engine::context::MAX_PROMPT_BYTES;
    let mut race = Race::new(options()).await;
    let root = race.receive().await;
    let root_id = root.ctx.job();
    root.finish(&complete("asker"));
    let child = race.next().await;
    let child_id = child.ctx.job();
    child.finish("fixture child done");
    let review = race.next().await;
    assert_eq!(review.ctx.job(), root_id);
    review.finish("fixture reviewed");
    race.state(root_id, "done").await;

    // The escaped answer exceeds 20 KiB on the wire, within the 4000 UTF-16
    // limit. The prerequisite is mandatory; its report also forces compaction.
    let answer = "\u{0001}".repeat(4000);
    let result = "x".repeat(MAX - 20 * 1024);
    race.fx.engine.db().tx(|q| {
        q.run("INSERT INTO questions(id,ticket,job,turn,msgkey,question,state,answer,asked,closed,holder)
               VALUES(1,?,?,1,'fixture',?,'answered',?,0,0,?)",
              &[&race.ticket, &child_id, &QUESTION, &answer, &root_id])?;
        q.run("INSERT INTO question_resolutions(question,holder) VALUES(1,?)", &[&root_id])?;
        q.run("UPDATE jobs SET result=? WHERE id=?", &[&result, &child_id])?;
        q.run("INSERT INTO job_deps(job,needs) VALUES(?,?)", &[&root_id,&child_id])?;
        Ok(())
    }).unwrap();

    assert!(matches!(race.follow(FIRST), FollowOutcome::Sent { .. }));
    let roomy_enough_to_run = race.next_within(Duration::from_secs(30)).await;
    assert_eq!(roomy_enough_to_run.ctx.job(), root_id);
    assert!(roomy_enough_to_run.ctx.req.prompt.len() <= MAX);
    assert!(MAX - roomy_enough_to_run.ctx.req.prompt.len() < 64 * 1024);
    assert!(roomy_enough_to_run.ctx.packet["full_context"].is_object());
    assert_eq!(
        roomy_enough_to_run.ctx.packet["prerequisites"][0]["result"],
        result
    );
    assert!(items(&roomy_enough_to_run.ctx.packet, "resolved_questions").is_empty());
    roomy_enough_to_run.finish("fixture reviewed the prerequisite");
    race.state(root_id, "done").await;
    assert_eq!(race.fx.int("SELECT count(*) FROM question_resolutions WHERE delivered_turn IS NULL AND committed IS NULL"), 1);

    race.fx
        .engine
        .db()
        .tx(|q| {
            q.run(
                "UPDATE jobs SET result='fixture child done' WHERE id=?",
                &[&child_id],
            )?;
            q.run(
                "DELETE FROM job_deps WHERE job=? AND needs=?",
                &[&root_id, &child_id],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(matches!(race.follow(SECOND), FollowOutcome::Sent { .. }));
    let next = race.next().await;
    assert_eq!(
        items(&next.ctx.packet, "resolved_questions"),
        [json!({
            "question":1, "from_job":child_id, "question_text":QUESTION,
            "answer":answer, "answered_by":"user", "state":"answered",
        })]
    );
    next.finish("fixture reviewed the deferred answer");
    race.state(root_id, "done").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM question_resolutions WHERE committed=1"),
        1
    );

    assert!(matches!(
        race.follow("fixture verify delivery"),
        FollowOutcome::Sent { .. }
    ));
    let later = race.next().await;
    assert!(items(&later.ctx.packet, "resolved_questions").is_empty());
    later.finish("fixture verified no replay");
    race.state(root_id, "done").await;
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_while_held_reach_the_holder_with_the_correct_answerer() {
    for by_user in [false, true] {
        let mut race = Race::new(options()).await;
        let (root_id, child_id, question) = ask_held_question(&mut race).await;
        let answerer = if by_user {
            race.fx.engine.answer(question, "two").unwrap();
            json!("user")
        } else {
            let holder = race.next().await;
            assert_eq!(holder.ctx.job(), root_id);
            holder.finish(&wire(
                "SA_ANSWER",
                json!({"question":question,"answer":"two"}),
            ));
            race.state(root_id, "waiting").await;
            json!(root_id)
        };
        let child = race.next().await;
        assert_eq!(child.ctx.job(), child_id);
        assert!(child.ctx.packet.get("resolved_questions").is_none());
        child.finish("fixture used option two");

        let holder = race.next().await;
        assert_eq!(holder.ctx.job(), root_id);
        assert_eq!(
            items(&holder.ctx.packet, "resolved_questions"),
            [json!({
                "question":question,"from_job":child_id,"question_text":QUESTION,
                "answer":"two","answered_by":answerer,"state":"answered",
            })]
        );
        assert!(holder.question_notes().is_empty());
        holder.finish("fixture reviewed the answer");
        race.state(root_id, "done").await;
        race.fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdrawing_an_escalated_question_reaches_only_its_former_holder() {
    let mut race = Race::new(options()).await;
    let (root_id, child_id, question) = ask_held_question(&mut race).await;
    let holder = race.next().await;
    assert_eq!(holder.ctx.job(), root_id);
    holder.finish(&wire("SA_ESCALATE", json!({"question":question})));
    race.state(root_id, "waiting").await;
    assert_eq!(
        race.fx.engine.cancel_job(child_id, None).unwrap(),
        [child_id]
    );

    let review = race.next().await;
    assert_eq!(review.ctx.job(), root_id);
    assert_eq!(
        items(&review.ctx.packet, "resolved_questions"),
        [json!({
            "question":question,"from_job":child_id,"question_text":QUESTION,
            "answer":null,"answered_by":"user","state":"withdrawn",
        })]
    );
    assert!(review.question_notes().is_empty());
    review.finish("fixture reviewed the withdrawal");
    race.state(root_id, "partial").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM question_resolutions WHERE committed=1"),
        1
    );
    assert_eq!(race.fx.engine.step(), 0);
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegate_request_id_survives_a_running_turn_snapshot() {
    let bus = Arc::new(FakeBus::default());
    let mut race = Race::new(bus_options(&bus)).await;
    let root = race.receive().await;
    let root_id = root.ctx.job();
    let args = json!({"to":"claude","body":"Inspect the fixture","client_request_id":"inspect"});
    let original = bus
        .invoke(&root.ctx, "delegate", args.clone(), "before")
        .await;
    let child_id = original["job"].as_i64().unwrap();
    race.state(root_id, "running").await;
    assert_eq!(race.fx.int("SELECT count(*) FROM bus_requests"), 1);

    race.reopen_running_snapshot(bus_options(&bus)).await;
    race.fx.engine.start().unwrap();
    race.state(root_id, "interrupted").await;
    race.fx.engine.retry(root_id).unwrap();
    let mut retry = race.next().await;
    // The existing child can be admitted before the retried lead.
    let child = if retry.ctx.job() == child_id {
        let child = retry;
        retry = race.next().await;
        child
    } else {
        race.next().await
    };
    assert_eq!(child.ctx.job(), child_id);
    assert_eq!(
        (retry.ctx.job(), retry.ctx.turn()),
        (root_id, root.ctx.turn())
    );
    assert_eq!(
        bus.invoke(&retry.ctx, "delegate", args, "after").await,
        original
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"),
        1
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM bus_requests"), 1);
    child.finish("fixture inspected");
    retry.finish("retried dispatch");
    let review = race.next().await;
    assert_eq!(review.ctx.job(), root_id);
    review.finish("fixture reviewed");
    race.state(root_id, "done").await;
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegate_request_id_replays_in_one_turn_and_rejects_a_changed_body() {
    let bus = Arc::new(FakeBus::default());
    let mut race = Race::new(bus_options(&bus)).await;
    let root = race.receive().await;
    let mut args =
        json!({"to":"claude","body":"Inspect the fixture","client_request_id":"inspect"});
    let first = bus
        .invoke(&root.ctx, "delegate", args.clone(), "first")
        .await;
    assert_eq!(
        bus.invoke(&root.ctx, "delegate", args.clone(), "second")
            .await,
        first
    );
    args["body"] = json!("Inspect something else");
    let conflict = bus
        .try_invoke(&root.ctx, "delegate", args, "changed")
        .await
        .unwrap_err();
    assert!(conflict.to_string().starts_with("[conflict]"));
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"),
        1
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM bus_requests"), 1);
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegate_request_id_replays_the_current_failover_replacement() {
    let bus = Arc::new(FakeBus::default());
    let mut race = Race::new(bus_options(&bus)).await;
    let root = race.receive().await;
    race.fx.engine.set_failover(race.ticket, true).unwrap();
    let args = json!({"to":"deepseek","body":"Inspect the fixture","client_request_id":"inspect"});
    let first = bus
        .invoke(&root.ctx, "delegate", args.clone(), "first")
        .await;
    let original = race.next().await;
    assert_eq!(first["job"], original.ctx.job());
    let mut error = AdapterError::new(ErrorClass::RouteUnavailable, "fixture route failed");
    error.code = Some(sa_engine::resilience::CODE_ROUTE_NOT_CONFIGURED.into());
    original.respond(Err(error));

    let replacement = race.next().await;
    assert_ne!(first["job"], replacement.ctx.job());
    assert_eq!(
        bus.invoke(&root.ctx, "delegate", args, "retry").await["job"],
        replacement.ctx.job()
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM job_failovers"), 1);
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"),
        2
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM bus_requests"), 1);
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_and_cancel_request_ids_replay_without_duplicate_side_effects() {
    let bus = Arc::new(FakeBus::default());
    let mut race = Race::new(bus_options(&bus)).await;
    let root = race.receive().await;
    let original = bus
        .invoke(
            &root.ctx,
            "delegate",
            json!({"to":"claude","body":"Inspect the fixture"}),
            "dispatch",
        )
        .await;
    let child_id = original["job"].as_i64().unwrap();
    let child = race.next().await;
    assert_eq!(child.ctx.job(), child_id);
    child.finish("fixture inspected");
    race.state(child_id, "done").await;

    let args =
        json!({"job":child_id,"body":"Check the result again","client_request_id":"recheck"});
    let continued = bus
        .invoke(&root.ctx, "continue_task", args.clone(), "continue-first")
        .await;
    assert_eq!(continued["job"], child_id);
    assert_eq!(
        bus.invoke(&root.ctx, "continue_task", args, "continue-retry")
            .await,
        continued
    );
    let resumed = race.next().await;
    assert_eq!((resumed.ctx.job(), resumed.ctx.turn()), (child_id, 2));
    assert_eq!(
        items(&resumed.ctx.packet, "notes")
            .iter()
            .filter(|note| note["body"] == "Check the result again")
            .count(),
        1
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM events WHERE kind='continued'"),
        1
    );

    let args =
        json!({"job":child_id,"reason":"Fixture inspection is enough","client_request_id":"stop"});
    let cancelled = bus
        .invoke(&root.ctx, "cancel_task", args.clone(), "cancel-first")
        .await;
    assert_eq!(cancelled["cancelled"], json!([child_id]));
    assert_eq!(
        bus.invoke(&root.ctx, "cancel_task", args, "cancel-retry")
            .await,
        cancelled
    );
    race.state(child_id, "cancelled").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM events WHERE kind='child.cancelled'"),
        1
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM receipts WHERE state='cancelled' AND disposed='cancelled_by_parent'"), 1);
    assert_eq!(race.fx.int("SELECT count(*) FROM receipts"), 2);
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM bus_requests WHERE tool IN ('continue_task','cancel_task')"),
        2
    );
    race.fx.engine.close().await;
}

async fn queue_at_receipt_wake(race: &mut Race) -> (i64, i64) {
    let root = race.receive().await;
    let root_id = root.ctx.job();
    // Queue the head while the dispatch turn is running. Its commit reserves
    // the next turn, and the child barrier still controls when it can start.
    assert!(matches!(race.follow(FIRST), FollowOutcome::Queued { .. }));
    root.finish(&complete("peer"));
    race.state(root_id, "waiting").await;
    let child = race.next().await;
    assert_eq!(child.ctx.depth(), 1);
    let child_id = child.ctx.job();
    child.finish("fixture child done");
    race.count("SELECT count(*) FROM receipts", 1).await;
    assert_eq!(race.root_admissions(), 1);
    assert_eq!(race.fx.int("SELECT count(*) FROM follow_queue"), 1);
    (root_id, child_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receipt_wake_and_two_follows_share_admission_one_head_at_a_time() {
    let mut race = Race::new(options()).await;
    let (root, child) = queue_at_receipt_wake(&mut race).await;
    let FollowOutcome::Queued { id: tail } = race.follow(SECOND) else {
        panic!("second follow must queue behind the reserved head");
    };
    assert_eq!(race.fx.engine.step(), 1);
    let both = race.receive().await;
    assert_eq!((both.ctx.job(), both.ctx.turn()), (root, 2));
    assert_eq!(both.receipts().len(), 1);
    assert_eq!(both.receipts()[0]["job"], child);
    assert_eq!(items(&both.ctx.packet, "user_updates"), [json!(FIRST)]);
    assert_eq!(
        race.fx
            .int("SELECT id FROM follow_queue WHERE state='queued'"),
        tail
    );
    assert_eq!(race.fx.engine.step(), 0);
    both.finish("fixture first review");

    let next = race.next().await;
    assert_eq!((next.ctx.job(), next.ctx.turn()), (root, 3));
    assert!(next.receipts().is_empty());
    assert_eq!(items(&next.ctx.packet, "user_updates"), [json!(SECOND)]);
    next.finish("fixture second review");
    race.state(root, "done").await;
    assert_eq!(race.fx.engine.step(), 0);
    assert_eq!(race.root_admissions(), 3);
    assert_eq!(race.fx.int("SELECT count(*) FROM follow_queue"), 0);
    assert_eq!(
        payloads(
            &race.fx,
            "SELECT payload FROM events WHERE kind='user.follow' ORDER BY seq"
        ),
        [json!(FIRST), json!(SECOND)]
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM receipts WHERE committed=1"),
        1
    );
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_replays_the_uncommitted_receipt_and_follow_once() {
    let mut race = Race::new(options()).await;
    let (root, child) = queue_at_receipt_wake(&mut race).await;
    let original = race.next().await;
    assert_eq!((original.ctx.job(), original.ctx.turn()), (root, 2));
    assert_eq!(original.receipts().len(), 1);
    assert_eq!(original.receipts()[0]["job"], child);
    assert_eq!(items(&original.ctx.packet, "user_updates"), [json!(FIRST)]);
    race.reopen_running_snapshot(options()).await;
    race.assert_running_claim(&original);
    race.fx.engine.start().unwrap();
    race.state(root, "interrupted").await;
    race.assert_released(&original.receipts()[0]);
    race.fx.engine.retry(root).unwrap();
    let retry = race.next().await;
    assert_eq!((retry.ctx.job(), retry.ctx.turn()), (root, 2));
    assert_eq!(retry.receipts(), original.receipts());
    assert_eq!(items(&retry.ctx.packet, "user_updates"), [json!(FIRST)]);
    retry.finish("fixture retry committed");
    race.state(root, "done").await;

    assert!(matches!(race.follow(SECOND), FollowOutcome::Sent { .. }));
    let later = race.next().await;
    assert_eq!((later.ctx.job(), later.ctx.turn()), (root, 3));
    assert!(later.receipts().is_empty());
    assert_eq!(items(&later.ctx.packet, "user_updates"), [json!(SECOND)]);
    later.finish("fixture later turn");
    race.state(root, "done").await;
    assert_eq!(race.root_admissions(), 4);
    assert_eq!(
        payloads(
            &race.fx,
            "SELECT payload FROM events WHERE kind='user.follow' ORDER BY seq"
        ),
        [json!(FIRST), json!(SECOND)]
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM receipts WHERE committed=1"),
        1
    );
    race.assert_no_claims();
    assert_eq!(race.fx.engine.step(), 0);
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_the_nested_holder_escalates_once_without_transferring_to_root() {
    let mut race = Race::new(options()).await;
    let root = race.receive().await;
    let root_id = root.ctx.job();
    root.finish(&complete("holder"));
    let child = race.next().await;
    let child_id = child.ctx.job();
    child.finish(&complete("asker"));
    let grandchild = race.next().await;
    assert_eq!(grandchild.ctx.depth(), 2);
    let grandchild_id = grandchild.ctx.job();
    grandchild.finish(&ask());
    race.count(&format!("SELECT count(*) FROM questions WHERE job={grandchild_id} AND holder={child_id} AND state='pending'"), 1).await;
    let question = race.fx.int("SELECT id FROM questions");
    assert_eq!(race.fx.int("SELECT count(*) FROM mailbox m JOIN questions q ON q.holder_note=m.seq WHERE m.target=q.holder AND m.consumed_turn IS NULL"), 1);

    // End the holder before the next admission can deliver its note. Subtree
    // cancellation then withdraws the asker's own question.
    assert_eq!(
        race.fx
            .engine
            .cancel_job(child_id, Some("fixture holder stopped"))
            .unwrap(),
        [child_id, grandchild_id]
    );
    let review = race.next().await;
    assert_eq!(review.ctx.job(), root_id);
    assert_eq!(review.receipts().len(), 1);
    assert_eq!(review.receipts()[0]["job"], child_id);
    assert_eq!(review.receipts()[0]["state"], "cancelled");
    assert!(review.question_notes().is_empty());
    assert!(review.ctx.packet["open_question"].is_null());
    assert!(items(&review.ctx.packet, "resolved_questions").is_empty());
    review.finish("fixture root review");
    race.state(root_id, "partial").await;

    let events = payloads(
        &race.fx,
        "SELECT payload FROM events WHERE kind='question.escalated'",
    );
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["question"], question);
    assert_eq!(events[0]["by"], child_id);
    assert_eq!(events[0]["cause"], "holder_ended");
    assert_eq!(
        race.fx.int(&format!(
            "SELECT count(*) FROM questions WHERE id={question} AND state='withdrawn'"
        )),
        1
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM questions WHERE state='pending' AND holder IS NULL"),
        0
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM mailbox m JOIN jobs j ON j.id=m.target JOIN questions q ON q.holder_note=m.seq WHERE j.parent IS NULL"), 0);
    assert_eq!(
        race.fx.int(&format!(
            "SELECT count(*) FROM receipts WHERE job={child_id}"
        )),
        1
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM receipts WHERE committed=1"),
        1
    );
    assert_eq!(race.root_admissions(), 2);
    assert_eq!(race.fx.engine.step(), 0);
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_and_child_reply_commit_have_one_winner_in_either_order() {
    for cancel_first in [true, false] {
        let (observed, mut outcomes) = mpsc::unbounded_channel();
        let mut opts = options();
        if cancel_first {
            opts.runner = Arc::new(ObserveLateReply(observed));
        }
        let mut race = Race::with_gate_only_child_reply(opts, cancel_first).await;
        let root = race.receive().await;
        let root_id = root.ctx.job();
        root.finish(&complete("racing-child"));
        let child = race.next().await;
        let child_id = child.ctx.job();
        child.finish(&complete("leaf"));
        let leaf = race.next().await;
        let leaf_id = leaf.ctx.job();
        leaf.finish("fixture leaf done");
        let final_reply = race.next().await;
        assert_eq!(final_reply.ctx.job(), child_id);
        let child_turn = final_reply.ctx.turn();
        assert_eq!(child_turn, 2);
        assert_eq!(final_reply.receipts().len(), 1);
        assert_eq!(final_reply.receipts()[0]["job"], leaf_id);
        assert_eq!(race.fx.int("SELECT count(*) FROM receipts WHERE delivered_turn IS NOT NULL AND committed IS NULL"), 1);

        let state = if cancel_first {
            assert_eq!(
                race.fx
                    .engine
                    .cancel_job(child_id, Some("fixture stop"))
                    .unwrap(),
                [child_id]
            );
            assert!(final_reply.ctx.cancel.is_cancelled());
            race.state(child_id, "cancelled").await;
            final_reply.finish("fixture final");
            assert_eq!(
                tokio::time::timeout(LIMIT, outcomes.recv()).await.unwrap(),
                Some((child_id, child_turn, "fixture final".into()))
            );
            "cancelled"
        } else {
            final_reply.finish("fixture final");
            race.state(child_id, "done").await;
            assert!(matches!(
                race.fx.engine.cancel_job(child_id, Some("fixture stop")),
                Err(CancelJobError::AlreadyEnded)
            ));
            "done"
        };
        race.state(child_id, state).await;
        tokio::time::timeout(LIMIT, async {
            while race.fx.engine.active_count() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("racing adapter must exit before checking the journal");
        assert_eq!(race.fx.engine.fault(), None);
        race.assert_no_claims();
        assert_eq!(race.fx.int(&format!("SELECT count(*) FROM events WHERE job={child_id} AND turn={child_turn} AND kind='reply'")), i64::from(!cancel_first));
        let transitions = race.fx.all(&format!("SELECT kind FROM events WHERE job={child_id} AND (kind='cancelled' OR (kind='reply' AND json_extract(payload,'$.state')='done'))"));
        assert_eq!(transitions.len(), 1);
        assert_eq!(
            transitions[0]["kind"],
            if cancel_first { "cancelled" } else { "reply" }
        );
        assert_eq!(
            race.fx.int(&format!(
                "SELECT count(*) FROM receipts WHERE job={child_id}"
            )),
            1
        );
        let disposition = if cancel_first {
            "delivered_turn IS NULL AND disposed='parent_ended'"
        } else {
            "committed=1 AND disposed IS NULL"
        };
        assert_eq!(
            race.fx.int(&format!(
                "SELECT count(*) FROM receipts WHERE job={leaf_id} AND {disposition}"
            )),
            1
        );

        let parent = race.next().await;
        assert_eq!(parent.ctx.job(), root_id);
        assert_eq!(parent.receipts().len(), 1);
        assert_eq!(parent.receipts()[0]["job"], child_id);
        assert_eq!(parent.receipts()[0]["state"], state);
        let reports = items(&parent.ctx.packet, "reports");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["state"], state);
        if cancel_first {
            assert_eq!(parent.receipts()[0]["by"], "user");
            assert_eq!(parent.receipts()[0]["reason"], "fixture stop");
        } else {
            assert_eq!(reports[0]["result"], "fixture final");
        }
        parent.finish("fixture parent reviewed survivor");
        race.state(root_id, if cancel_first { "partial" } else { "done" })
            .await;
        assert_eq!(
            race.fx.int(&format!(
                "SELECT count(*) FROM receipts WHERE job={child_id} AND committed=1"
            )),
            1
        );
        race.assert_no_claims();
        assert_eq!(race.root_admissions(), 2);
        assert_eq!(race.fx.engine.step(), 0);
        race.fx.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_of_stalled_holder_returns_claim_and_escalates_note_once() {
    let mut race = Race::new(options()).await;
    let root = race.receive().await;
    let root_id = root.ctx.job();
    root.finish(&format!(
        "{}\n{}",
        complete("done-peer"),
        complete("asking-peer")
    ));
    let mut children = [race.next().await, race.next().await];
    children.sort_by_key(|call| call.ctx.job());
    let [done, asking] = children;
    let done_id = done.ctx.job();
    let asking_id = asking.ctx.job();
    done.finish("fixture done peer");
    asking.finish(&ask());
    race.count("SELECT count(*) FROM receipts", 1).await;
    race.count(
        "SELECT count(*) FROM questions WHERE holder IS NOT NULL AND state='pending'",
        1,
    )
    .await;
    let question = race.fx.int("SELECT id FROM questions");
    let note_seq = race.fx.int("SELECT holder_note FROM questions");
    let stalled = race.next().await;
    let turn = stalled.ctx.turn();
    assert_eq!(stalled.ctx.job(), root_id);
    assert_eq!(stalled.receipts().len(), 1);
    assert_eq!(stalled.receipts()[0]["job"], done_id);
    let notes = stalled.question_notes();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["question"], question);
    assert_eq!(notes[0]["seq"], note_seq);
    // Observe the release and retirement in the same recovery transaction.
    // A retired note with a still-consumed claim would skip the release check.
    race.fx
        .engine
        .db()
        .tx(|q| {
            q.conn().execute_batch(
                "CREATE TABLE fixture_note_returns(seq INTEGER);
            CREATE TRIGGER fixture_observe_note_return AFTER UPDATE OF consumed_turn ON mailbox
            WHEN OLD.consumed_turn IS NOT NULL AND NEW.consumed_turn IS NULL
            BEGIN INSERT INTO fixture_note_returns VALUES (NEW.seq); END;",
            )?;
            Ok(())
        })
        .unwrap();
    race.reopen_running_snapshot(options()).await;
    race.assert_running_claim(&stalled);
    assert_eq!(
        race.fx.int(&format!(
            "SELECT count(*) FROM mailbox m JOIN questions q ON q.holder_note=m.seq
             WHERE m.seq={note_seq} AND m.target={root_id} AND m.consumed_turn={turn}
             AND q.id={question} AND q.holder={root_id} AND q.state='pending'"
        )),
        1
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM fixture_note_returns"), 0);
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM events WHERE kind='question.escalated'"),
        0
    );
    race.fx.engine.start().unwrap();
    race.state(root_id, "interrupted").await;
    race.assert_released(&stalled.receipts()[0]);
    assert_eq!(
        race.fx.int("SELECT seq FROM fixture_note_returns"),
        note_seq
    );
    assert_eq!(race.fx.int("SELECT count(*) FROM fixture_note_returns"), 1);
    assert_eq!(
        race.fx.int(&format!(
            "SELECT count(*) FROM mailbox WHERE seq={note_seq}"
        )),
        0
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM questions WHERE holder IS NULL AND state='pending'"),
        1
    );

    race.fx.engine.retry(root_id).unwrap();
    let retry = race.next().await;
    assert_eq!((retry.ctx.job(), retry.ctx.turn()), (root_id, turn));
    assert_eq!(retry.receipts(), stalled.receipts());
    assert!(retry.question_notes().is_empty());
    retry.finish("fixture resumed review");
    race.state(root_id, "waiting").await;
    assert_eq!(race.fx.engine.step(), 0);

    // The question now has exactly one operator delivery via escalation.
    let escalations = payloads(
        &race.fx,
        "SELECT payload FROM events WHERE kind='question.escalated'",
    );
    assert_eq!(escalations.len(), 1);
    assert_eq!(escalations[0]["question"], question);
    assert_eq!(escalations[0]["cause"], "holder_ended");
    race.fx.engine.answer(question, "fixture answer").unwrap();
    let answered = race.next().await;
    assert_eq!(answered.ctx.job(), asking_id);
    answered.finish("fixture asking peer done");
    let later = race.next().await;
    assert_eq!(later.ctx.job(), root_id);
    assert_eq!(later.receipts().len(), 1);
    assert_eq!(later.receipts()[0]["job"], asking_id);
    assert!(later.question_notes().is_empty());
    later.finish("fixture final review");
    race.state(root_id, "done").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM receipts WHERE committed=1"),
        2
    );
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM events WHERE kind='question.escalated'"),
        1
    );
    race.assert_no_claims();
    assert_eq!(race.root_admissions(), 4);
    assert_eq!(race.fx.engine.step(), 0);
    race.fx.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inclusive_receipt_window_edge_wakes_once_with_the_inside_receipt() {
    // The engine reads wall time internally. At this magnitude f64 rounds
    // the cutoff to the same value across the pass, so the exact equality
    // test does not depend on making two calls within the same millisecond.
    let at = sa_engine::db::now();
    let (window, edge) = [1_u64 << 62, 1_u64 << 63]
        .into_iter()
        .find_map(|seconds| {
            let window = Duration::from_secs(seconds);
            let seconds = window.as_secs_f64();
            let edge = at - seconds;
            (at - 30.0 - seconds == edge && at + 30.0 - seconds == edge).then_some((window, edge))
        })
        .expect("stable floating-point cutoff");
    let mut race = Race::new(EngineOptions {
        receipt_window: window,
        ..options()
    })
    .await;
    let root = race.receive().await;
    let root_id = root.ctx.job();
    // The third child keeps the all-settled wake path closed.
    root.finish(&format!(
        "{}\n{}\n{}",
        complete("edge"),
        complete("inside"),
        send(json!({"id":"barrier","body":"fixture barrier"}))
    ));
    let mut children = [race.next().await, race.next().await, race.next().await];
    children.sort_by_key(|call| call.ctx.job());
    let [boundary, inside, barrier] = children;
    let jobs = [boundary.ctx.job(), inside.ctx.job()];
    boundary.finish("fixture boundary receipt");
    race.count("SELECT count(*) FROM receipts", 1).await;
    inside.finish("fixture inside receipt");
    race.count("SELECT count(*) FROM receipts", 2).await;

    race.age_receipts(edge.next_up(), edge.next_up());
    assert_eq!(race.fx.engine.step(), 0);
    assert_eq!(race.root_admissions(), 1);
    race.age_receipts(edge, edge.next_up());
    assert_eq!(race.fx.engine.step(), 1);
    assert_eq!(sa_engine::db::now() - window.as_secs_f64(), edge);
    let review = race.receive().await;
    assert_eq!(review.ctx.job(), root_id);
    assert_eq!(
        review
            .receipts()
            .iter()
            .map(|r| r["job"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        jobs
    );
    review.finish("fixture cohort reviewed");
    race.state(root_id, "waiting").await;
    assert_eq!(
        race.fx
            .int("SELECT count(*) FROM receipts WHERE committed=1"),
        2
    );
    assert_eq!(race.fx.engine.step(), 0);
    assert_eq!(race.root_admissions(), 2);
    assert!(!barrier.gate.is_open());
    race.fx.engine.close().await;
}

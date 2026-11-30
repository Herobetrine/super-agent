mod common;

use common::{create_ticket, log, now, writer};
use sa_store::{StatusCode, StatusInputs, Store, resolve_status, triage};
use serde_json::json;

#[test]
fn triage_resolver_has_nine_levels_and_breaks_all_ties() {
    type Level = (StatusCode, fn(&mut StatusInputs));
    let codes: [Level; 8] = [
        (StatusCode::Approval, |i: &mut StatusInputs| {
            i.approval = true
        }),
        (StatusCode::Question, |i: &mut StatusInputs| {
            i.question = true
        }),
        (StatusCode::Running, |i: &mut StatusInputs| i.running = true),
        (StatusCode::Connecting, |i: &mut StatusInputs| {
            i.connecting = true
        }),
        (StatusCode::WaitingBackground, |i: &mut StatusInputs| {
            i.waiting_background = true
        }),
        (StatusCode::FailedUnread, |i: &mut StatusInputs| {
            i.failed_unread = true
        }),
        (StatusCode::PlanReady, |i: &mut StatusInputs| {
            i.plan_ready = true
        }),
        (StatusCode::DoneUnread, |i: &mut StatusInputs| {
            i.done_unread = true
        }),
    ];
    for mask in 0..(1 << codes.len()) {
        let mut inputs = StatusInputs::default();
        let mut expected = StatusCode::None;
        for (level, (code, set)) in codes.iter().enumerate().rev() {
            if mask & (1 << level) != 0 {
                set(&mut inputs);
                expected = *code;
            }
        }
        assert_eq!(resolve_status(inputs), expected, "mask {mask}");
    }
}

#[test]
fn triage_unread_is_root_only_and_visits_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let db = writer(dir.path());
    let root = create_ticket(&db, ".", "Inspect unread delivery", "codex");
    db.execute("UPDATE jobs SET state='done' WHERE id=?", [root.id])
        .unwrap();
    db.execute(
        "INSERT INTO jobs(ticket,parent,agent,body,writing,depth,state)
         VALUES(?1,?2,'claude','child',0,1,'failed')",
        [root.ticket, root.id],
    )
    .unwrap();
    let child = common::Job {
        id: db.last_insert_rowid(),
        ..root
    };
    log(&db, child, "failed", &json!("collaborator"));
    assert!(!store.history("").unwrap()[0].unread);
    let seq = log(&db, root, "report", &json!({"summary":"root delivery"}));
    assert_eq!(store.history("").unwrap()[0].status, StatusCode::DoneUnread);
    assert!(store.snapshot(root.ticket, 0).unwrap().ticket.unread);
    drop(store);
    let store = Store::open_read_only(dir.path()).unwrap();
    assert!(store.history("").unwrap()[0].unread);
    triage::visit(&db, root.ticket, seq, now()).unwrap();
    triage::visit(&db, root.ticket, seq - 1, now()).unwrap();
    assert!(!store.history("").unwrap()[0].unread);
    drop(store);
    let store = Store::open_read_only(dir.path()).unwrap();
    assert!(!store.history("").unwrap()[0].unread);
    log(&db, root, "cancelled", &json!("cancelled"));
    assert!(store.history("").unwrap()[0].unread);
}

#[test]
fn triage_read_model_connecting_running_and_snooze_wakes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let mut db = writer(dir.path());
    db.execute_batch(sa_store::schema::QUESTIONS).unwrap();
    let root = create_ticket(&db, ".", "Inspect triage transitions", "codex");
    let status = |store: &Store| store.history("").unwrap().remove(0);
    log(&db, root, "native", &json!({"frame": "previous attempt"}));
    log(&db, root, "turn.admitted", &json!({}));
    db.execute("UPDATE jobs SET state='running' WHERE id=?", [root.id])
        .unwrap();
    assert_eq!(status(&store).status, StatusCode::Connecting);
    log(&db, root, "native", &json!({"frame": "first"}));
    assert_eq!(status(&store).status, StatusCode::Running);
    db.execute("UPDATE jobs SET state='waiting' WHERE id=?", [root.id])
        .unwrap();
    db.execute("INSERT INTO jobs(ticket,parent,agent,body,writing,depth,state) VALUES(?1,?2,'claude','child',0,1,'running')", [root.ticket, root.id]).unwrap();
    assert_eq!(status(&store).status, StatusCode::WaitingBackground);
    let snooze = |db: &mut rusqlite::Connection| {
        let tx = db.transaction().unwrap();
        triage::snooze(&tx, root.ticket, Some(now() + 300.0), now()).unwrap();
        tx.commit().unwrap();
    };
    snooze(&mut db);
    assert!(status(&store).snoozed_until.is_some());
    log(&db, root, "ask", &json!({"holder": 2, "question": "held"}));
    assert!(status(&store).snoozed_until.is_some());
    db.execute(
        "INSERT INTO questions(ticket,job,turn,msgkey,question,asked) VALUES(?1,?2,1,'request','waiting for user',0)",
        [root.ticket, root.id],
    ).unwrap();
    log(&db, root, "ask", &json!({"question":"waiting for user"}));
    assert_eq!(status(&store).status, StatusCode::Question);
    assert!(status(&store).snoozed_until.is_none());
    assert_eq!(
        store.snapshot(root.ticket, 0).unwrap().ticket.status,
        StatusCode::Question
    );
    db.execute("UPDATE questions SET state='answered'", [])
        .unwrap();
    snooze(&mut db);
    assert!(status(&store).snoozed_until.is_some());
    log(&db, root, "failed", &json!("failed"));
    db.execute("UPDATE jobs SET state='failed' WHERE id=?", [root.id])
        .unwrap();
    assert_eq!(status(&store).status, StatusCode::FailedUnread);
    assert!(status(&store).snoozed_until.is_none());
}

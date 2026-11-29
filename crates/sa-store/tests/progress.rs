//! Port of `tests-node/progress.test.cjs`, plus snapshot projection checks.

mod common;

use common::{create_ticket, log, writer};
use rusqlite::params;
use sa_store::Store;
use serde_json::{Value, json};

fn tool(n: usize) -> Value {
    json!({"type":"assistant","message":{"content":[
        {"type":"tool_use","id":format!("u-{n}"),"name":"Read","input":{"path":"HIDDEN-PATH"}}]}})
}

#[test]
fn successful_turn_leaves_tool_unconfirmed_until_its_late_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut reader = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(&conn, &dir.path().to_string_lossy(), "fixture", "claude");
    let start = log(&conn, job, "native", &tool(1));
    log(&conn, job, "reply", &json!({"text":"done"}));
    log(&conn, job, "turn.ended", &json!({"outcome":"completed","thread_disposition":"reusable"}));
    let snapshot = reader.snapshot(job.ticket, 0).unwrap();
    let pending = snapshot.events.iter().find(|row| row.seq == start).unwrap();
    assert_eq!(pending.payload["state"], "unknown");
    assert!(pending.payload["label"].as_str().unwrap().contains("待确认"));

    log(&conn, job, "native", &json!({"type":"user","message":{"content":[
        {"type":"tool_result","tool_use_id":"u-1","is_error":true,"content":"failed"}
    ]}}));
    let snapshot = reader.snapshot(job.ticket, 0).unwrap();
    let resolved = snapshot.events.iter().find(|row| row.seq == start).unwrap();
    assert_eq!(resolved.payload["state"], "failed");
}

#[test]
fn incremental_snapshot_revises_the_same_tool_at_turn_end_and_late_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let mut reader = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(&conn, "C:/proj", "fixture", "claude");
    let start = log(&conn, job, "native", &tool(1));
    let open = reader.snapshot(job.ticket, 0).unwrap();
    assert_eq!(open.cursor, start);
    assert_eq!(open.events.last().unwrap().payload["state"], "running");

    let end = log(&conn, job, "turn.ended", &json!({"outcome":"completed"}));
    let settled = reader.snapshot(job.ticket, open.cursor).unwrap();
    assert_eq!(settled.cursor, end);
    assert!(settled.events.is_empty());
    let [replacement] = &settled.replaced_activity[..] else { panic!("expected the open tool") };
    assert_eq!(replacement.seq, start);
    assert_eq!(replacement.payload["state"], "unknown");

    let receipt = log(&conn, job, "native", &json!({"type":"user","message":{"content":[
        {"type":"tool_result","tool_use_id":"u-1","is_error":true,"content":"failed"}
    ]}}));
    let late = reader.snapshot(job.ticket, settled.cursor).unwrap();
    let [replacement] = &late.replaced_activity[..] else { panic!("expected the same tool") };
    assert_eq!(replacement.seq, start);
    assert_eq!(replacement.payload["state"], "failed");
    assert_eq!(late.events.last().unwrap().seq, receipt);
    assert!(reader.snapshot(job.ticket, late.cursor).unwrap().replaced_activity.is_empty());
}

#[test]
fn platform_mcp_start_and_result_share_a_journal_identity_across_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(&conn, "C:/proj", "MCP", "codex");
    let id = "call-1";
    let start = log(
        &conn,
        job,
        "mcp.started",
        &json!({"id":id,"server":"s","tool":"t"}),
    );
    let first = store.snapshot(job.ticket, 0).unwrap();
    let activity = first.events.iter().find(|e| e.seq == start).unwrap();
    assert_eq!(activity.kind, "activity");
    let key = activity.payload["callKey"].as_str().unwrap();
    let result = log(
        &conn,
        job,
        "mcp.result",
        &json!({"id":id,"state":"done","result":"PRIVATE"}),
    );
    let next = store.snapshot(job.ticket, first.cursor).unwrap();
    let receipt = next.events.iter().find(|e| e.seq == result).unwrap();
    assert_eq!(receipt.kind, "mcp.result");
    assert_eq!(receipt.payload["id"], id);
    assert_eq!(
        sa_store::mcp_call_key(receipt.payload["id"].as_str().unwrap()).as_deref(),
        Some(key)
    );
    assert!(receipt.payload.get("result").is_none());
}

#[test]
fn late_mcp_receipt_resolves_only_the_matching_unconfirmed_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(&conn, "C:/proj", "MCP", "codex");
    let other = log(&conn, job, "mcp.started", &json!({"id":"call-1"}));
    // An id is opaque text, even if it happens to look like a JSON object.
    let id = r#"{"id":"call-1"}"#;
    let start = log(&conn, job, "mcp.started", &json!({"id":id}));
    log(&conn, job, "turn.ended", &json!({"outcome":"completed","thread_disposition":"reusable"}));
    let ended = store.snapshot(job.ticket, 0).unwrap();
    for seq in [other, start] {
        let row = ended.events.iter().find(|e| e.seq == seq).unwrap();
        assert_eq!(row.payload["state"], "unknown");
    }

    let result = log(&conn, job, "mcp.result", &json!({"id":id,"state":"error","result":"PRIVATE"}));
    let updated = store.snapshot(job.ticket, 0).unwrap();
    let payload = |seq| &updated.events.iter().find(|e| e.seq == seq).unwrap().payload;
    assert_eq!(payload(other)["state"], "unknown");
    assert_eq!(payload(start)["state"], "failed");
    assert_eq!(payload(result)["id"], id);
    assert_eq!(payload(start)["callKey"].as_str(), sa_store::mcp_call_key(id).as_deref());
    assert_ne!(payload(other)["callKey"], payload(start)["callKey"]);
    assert!(payload(result).get("result").is_none());
}

#[test]
fn activity_pages_backfill_prior_turns_and_merge_live_receipts_without_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let _studio = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(
        &conn,
        &dir.path().to_string_lossy(),
        "investigate",
        "claude",
    );
    let ticket = job.ticket;
    // A second, read-only observer on the same journal.
    let mut reader = Store::open_read_only(dir.path()).unwrap();
    conn.execute("UPDATE jobs SET state='running' WHERE id=?", [job.id])
        .unwrap();
    log(
        &conn,
        job,
        "native",
        &json!({"type":"system","subtype":"task_started","task_type":"local_agent","task_id":"sub1","tool_use_id":"parent"}),
    );
    for i in 0..210 {
        log(&conn, job, "native", &tool(i));
    }
    let original = reader.snapshot(ticket, 0).unwrap();
    assert_eq!(original.native_activity.tasks[0].state, "running");
    assert!(
        !serde_json::to_string(&original.native_activity)
            .unwrap()
            .contains("HIDDEN-PATH")
    );

    let mut seqs = Vec::new();
    let mut before = None;
    loop {
        let page = reader.activity_page(ticket, before).unwrap();
        assert!(
            page.events
                .iter()
                .all(|e| e.agent.as_deref() == Some("claude")
                    && e.job == Some(job.id)
                    && e.turn == Some(1)
                    && e.kind == "activity")
        );
        assert!(
            !serde_json::to_string(&page.events)
                .unwrap()
                .contains("HIDDEN-PATH")
        );
        seqs.extend(page.events.iter().map(|e| e.seq));
        if !page.more {
            break;
        }
        before = page.next;
    }
    assert_eq!(seqs.len(), 212);
    let unique: std::collections::HashSet<_> = seqs.iter().collect();
    assert_eq!(unique.len(), 212);

    let mut expected = Vec::new();
    for i in 0..240 {
        expected.push(if i % 2 == 1 {
            log(&conn, job, "native", &tool(i))
        } else {
            log(&conn, job, "delta", &json!("text"))
        });
    }
    let first = reader.snapshot(ticket, original.cursor).unwrap();
    let second = reader.snapshot(ticket, first.cursor).unwrap();
    // 120 activity rows fit one page; the running lead's deltas ride along
    // without using up its 180 rows.
    assert_eq!(first.events.len(), 240);
    assert!(second.events.is_empty());
    let got: Vec<i64> = first
        .events
        .iter()
        .chain(&second.events)
        .map(|e| e.seq)
        .collect();
    assert_eq!(got, expected);

    conn.execute("UPDATE jobs SET state='done' WHERE id=?", [job.id])
        .unwrap();
    assert_eq!(
        reader.snapshot(ticket, 0).unwrap().native_activity.tasks[0].state,
        "unknown"
    );

    // studio.planAdd({ticket, body: 'review'})
    conn.execute(
        "INSERT INTO studio_plan(ticket,body) VALUES(?,?)",
        params![ticket, "review"],
    )
    .unwrap();
    let plan_id = conn.last_insert_rowid();
    log(&conn, job, "plan.add", &json!({ "id": plan_id }));
    let page = reader.activity_page(ticket, None).unwrap();
    assert_eq!(page.events[0].payload["label"], "已添加计划项");
    let snap = reader.snapshot(ticket, 0).unwrap();
    assert_eq!(snap.plan.len(), 1);
    assert_eq!(
        (snap.plan[0].body.as_str(), snap.plan[0].done),
        ("review", false)
    );
}

#[test]
fn snapshot_projects_visible_payloads_and_ticket_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(&conn, "C:/proj_x", "goal 100%", "codex");
    let ticket = job.ticket;
    let long = "长".repeat(70_000);
    let reply = log(
        &conn,
        job,
        "reply",
        &json!({"text": long, "sha256": "x", "session": "PRIVATE"}),
    );
    let mcp = log(
        &conn,
        job,
        "mcp.result",
        &json!({"id":"c1","server":"s","tool":"t","state":"error","result":"PRIVATE"}),
    );
    let follow = log(&conn, job, "user.follow", &json!(long));
    let hidden = log(&conn, job, "turn.admitted", &json!({}));
    conn.execute(
        "INSERT INTO approvals(ticket,job,turn,action) VALUES(?,?,1,?)",
        params![ticket, job.id, r#"{"kind":"shell","command":"ls"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO continuous_runs(ticket,milestone) VALUES(?,2)",
        [ticket],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO native_routes(job,route) VALUES(?,?)",
        params![job.id, r#"{"provider":"p","model":"m","mode":"cli"}"#],
    )
    .unwrap();

    let snap = store.snapshot(ticket, 0).unwrap();
    assert_eq!(snap.ticket.goal, "goal 100%");
    assert_eq!(snap.ticket.state, "queued");
    assert_eq!(snap.ticket.agent_routes, json!({}));
    assert!(snap.ticket.allow_lead_routing);
    assert_eq!(snap.cursor, hidden);
    assert_eq!(
        snap.jobs[0].route,
        Some(json!({"provider":"p","model":"m","mode":"cli"}))
    );
    let by_seq = |seq: i64| {
        snap.events
            .iter()
            .filter(|e| e.seq == seq)
            .collect::<Vec<_>>()
    };
    // Journal rows for VISIBLE kinds; their progress twins are not merged in.
    let r = by_seq(reply);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].kind, "reply");
    assert_eq!(r[0].payload, json!({"text": "长".repeat(64_000)}));
    assert_eq!(
        by_seq(mcp)[0].payload,
        json!({"id":"c1","server":"s","tool":"t","state":"error"})
    );
    assert_eq!(by_seq(follow)[0].payload, json!("长".repeat(64_000)));
    // Non-visible kinds appear only as derived activity rows.
    let h = by_seq(hidden);
    assert_eq!((h.len(), h[0].kind.as_str()), (1, "activity"));
    assert_eq!(
        h[0].payload,
        json!({"label":"调度器已接单","category":"run","state":"running"})
    );
    assert_eq!(h[0].agent.as_deref(), Some("codex"));
    assert!(snap.events.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(
        snap.approvals[0].action,
        json!({"kind":"shell","command":"ls"})
    );
    assert_eq!(
        snap.run.as_ref().map(|r| (r.phase.as_str(), r.milestone)),
        Some(("work", 2))
    );
    assert_eq!(snap.native_activity.latest, None);

    // The activity page includes the VISIBLE originals' progress rows.
    let page = store.activity_page(ticket, None).unwrap();
    let labels: Vec<_> = page
        .events
        .iter()
        .map(|e| e.payload["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        [
            "调度器已接单",
            "已追加指令",
            "MCP 工具调用未成功",
            "本轮已返回答复",
            "已提交目标"
        ]
    );
    assert!(!serde_json::to_string(&page).unwrap().contains("PRIVATE"));

    // History filters escape LIKE wildcards.
    assert_eq!(store.history("100%").unwrap().len(), 1);
    assert_eq!(store.history("proj_").unwrap().len(), 1);
    assert_eq!(store.history("proj%").unwrap().len(), 0);
    assert_eq!(store.history("").unwrap()[0].state, "queued");

    // An empty incremental read keeps the cursor at the journal end.
    let tail = store.snapshot(ticket, snap.cursor).unwrap();
    assert!(tail.events.is_empty());
    assert_eq!(tail.cursor, snap.cursor);
    assert!(store.snapshot(ticket + 1, 0).is_err());
}

#[test]
fn rejected_control_is_visible_and_redacted_without_failing_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let _studio = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(&conn, "C:/proj", "review", "codex");
    conn.execute("UPDATE jobs SET state='running' WHERE id=?", [job.id])
        .unwrap();
    let mut reader = Store::open_read_only(dir.path()).unwrap();
    let before = reader.snapshot(job.ticket, 0).unwrap();
    let rejection = log(
        &conn,
        job,
        "protocol.rejected",
        &json!({
            "tag": "SA_SEND", "id": "PRIVATE-ID", "logical_turn": 1,
            "command_sha256": "PRIVATE-HASH", "reason": "PRIVATE-REASON",
            "command": "PRIVATE-COMMAND", "executed": false,
            "summary": "PRIVATE-SUMMARY", "status": "deny"
        }),
    );
    let expected = json!({
        "label": "控制指令被拒绝，该指令未执行", "category": "task", "state": "running"
    });

    let incremental = reader.snapshot(job.ticket, before.cursor).unwrap();
    assert_eq!(incremental.ticket.state, "running");
    assert_eq!(incremental.events.len(), 1);
    let event = &incremental.events[0];
    assert_eq!((event.seq, event.kind.as_str()), (rejection, "activity"));
    assert_eq!((event.job, event.turn), (Some(job.id), Some(1)));
    assert_eq!(event.agent.as_deref(), Some("codex"));
    assert_eq!(event.payload, expected);

    conn.execute("UPDATE jobs SET state='done',result='业务成果' WHERE id=?", [job.id])
        .unwrap();
    log(&conn, job, "reply", &json!({"text": "业务成果", "state": "done"}));
    let completed = reader.snapshot(job.ticket, 0).unwrap();
    assert_eq!(completed.ticket.state, "done");
    assert_eq!(completed.jobs[0].state, "done");
    assert_eq!(completed.jobs[0].result.as_deref(), Some("业务成果"));
    let projected: Vec<_> = completed.events.iter().filter(|e| e.seq == rejection).collect();
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].kind, "activity");
    assert_eq!(projected[0].payload, expected);
    let page = reader.activity_page(job.ticket, None).unwrap();
    let activity = page.events.iter().find(|e| e.seq == rejection).unwrap();
    assert_eq!(activity.kind, "activity");
    assert_eq!(activity.payload, expected);
    for serialized in [
        serde_json::to_string(&incremental).unwrap(),
        serde_json::to_string(&completed).unwrap(),
        serde_json::to_string(&page).unwrap(),
    ] {
        assert!(!serialized.contains("PRIVATE-"), "rejection payload leaked");
    }
}

#[test]
fn latest_window_keeps_newest_180_events() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let conn = writer(dir.path());
    let job = create_ticket(&conn, "C:/p", "g", "claude");
    let mut last = 0;
    // Text deltas do not count toward the window (see feed_folding.rs);
    // replies and activity rows do.
    for i in 0..300 {
        last = if i % 3 == 0 {
            log(&conn, job, "native", &tool(i))
        } else {
            log(&conn, job, "reply", &json!({"text": format!("reply {i}")}))
        };
    }
    let snap = store.snapshot(job.ticket, 0).unwrap();
    assert_eq!(snap.events.len(), 180);
    assert_eq!(snap.events.last().unwrap().seq, last);
    assert_eq!(snap.cursor, last);
    let seqs: Vec<_> = snap.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, ((last - 179)..=last).collect::<Vec<_>>());
}

#[test]
fn read_only_open_requires_an_existing_journal() {
    let dir = tempfile::tempdir().unwrap();
    assert!(Store::open_read_only(dir.path()).is_err());
    assert!(!dir.path().join(sa_store::DB_FILE).exists());
}

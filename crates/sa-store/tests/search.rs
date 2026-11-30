mod common;

use common::{create_ticket, log, writer};
use rusqlite::Connection;
use sa_store::{Store, TitleSource, search, title};
use serde_json::json;

#[test]
fn search_bundled_sqlite_supports_fts5() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE VIRTUAL TABLE fts_probe USING fts5(text)")
        .unwrap();
}

#[test]
fn search_history_merges_path_and_title_matches_with_fts_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let mut db = writer(dir.path());
    let path_only = create_ticket(&db, "C:/work/Studio", "Inspect the backend", "codex");
    let both = create_ticket(&db, "C:/work/Studio", "Inspect Studio routing", "codex");
    let title_only = create_ticket(&db, ".", "Inspect the cache", "codex");
    title::rename(&db, title_only.ticket, Some("StudioCache")).unwrap();
    let read = Store::open_read_only(dir.path()).unwrap();
    let ids = |query| {
        read.history(query)
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids("Studio"),
        [title_only.ticket, both.ticket, path_only.ticket]
    );
    index(&mut db, 500);
    assert!(
        read.search("Studio", 10)
            .unwrap()
            .iter()
            .all(|hit| hit.ticket != path_only.ticket)
    );
    assert_eq!(ids("work/Studio"), [both.ticket, path_only.ticket]);
    let mut merged = ids("Studio");
    merged.sort_unstable();
    assert_eq!(merged, [path_only.ticket, both.ticket, title_only.ticket]);
    // An infix in the saved title is still discoverable without a token prefix.
    assert_eq!(ids("udioCache"), [title_only.ticket]);
}

#[test]
fn search_history_keeps_old_reply_hits_while_a_new_ticket_waits_for_indexing() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let mut db = writer(dir.path());
    let older = create_ticket(&db, ".", "Inspect the backend", "codex");
    log(
        &db,
        older,
        "reply",
        &json!({"text":"Use the skylark sentinel"}),
    );
    index(&mut db, 500);
    let read = Store::open_read_only(dir.path()).unwrap();
    let found = || read.history("skylark").unwrap()[0].id;
    assert_eq!(found(), older.ticket);
    assert!(!search::needs_backfill(&db).unwrap());

    // A ticket can get its metadata before its first event, while the
    // watermark still covers all event history.
    db.execute_batch(
        "INSERT INTO tickets(goal,cwd,writes,lead,created) VALUES('Inspect new project','.',0,'codex',0);
         INSERT INTO jobs(ticket,agent,body,writing,depth,state)
            VALUES(last_insert_rowid(),'codex','new project',0,0,'queued');",
    ).unwrap();
    let progress = read.search_status().unwrap();
    assert_eq!(progress.indexed_seq, progress.max_seq);
    assert!(search::needs_backfill(&db).unwrap());
    assert_eq!(found(), older.ticket);
    assert!(read.search("project", 10).unwrap().is_empty());
    assert_eq!(index(&mut db, 500).tickets, 1);
    assert_eq!(read.search("project", 10).unwrap()[0].kind, "ticket");
    assert_eq!(found(), older.ticket);
}

#[test]
fn search_history_retains_goal_infix_when_fts_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let mut db = writer(dir.path());
    let root = create_ticket(&db, ".", "Inspect MiddlewareCache behavior", "codex");
    title::rename(&db, root.ticket, Some("Cache investigation")).unwrap();
    index(&mut db, 500);
    let read = Store::open_read_only(dir.path()).unwrap();
    assert!(!search::needs_backfill(&db).unwrap());
    assert!(read.search("wareCache", 10).unwrap().is_empty());
    let rows = read.history("wareCache").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, root.ticket);
}

fn index(db: &mut Connection, size: u32) -> search::Slice {
    let tx = db.transaction().unwrap();
    let slice = search::backfill_slice(&tx, size).unwrap();
    tx.commit().unwrap();
    slice
}

#[test]
fn search_chinese_substrings_english_prefix_and_allowed_payloads() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let mut db = writer(dir.path());
    let root = create_ticket(&db, "C:/work/Studio", "Inspect the backend", "codex");
    let reply = log(
        &db,
        root,
        "reply",
        &json!({"text":"这里测试全文搜索与检索性能。Telemetry works."}),
    );
    log(
        &db,
        root,
        "report",
        &json!({"summary":"Release readiness","payload":{"note":"breadcrumb"}}),
    );
    log(
        &db,
        root,
        "ask",
        &json!({"question":"Choose a database", "options":["cockroach"]}),
    );
    log(&db, root, "note", &json!({"body":"甲乙 乙丙"}));
    log(
        &db,
        root,
        "native",
        &json!({"text":"HiddenNative cannot surface"}),
    );
    log(&db, root, "delta", &json!("HiddenDelta cannot surface"));
    let read = Store::open_read_only(dir.path()).unwrap();
    assert!(
        read.history("Inspect")
            .unwrap()
            .iter()
            .any(|row| row.id == root.ticket)
    );
    assert!(read.history("Telemetry").unwrap().is_empty());
    index(&mut db, 500);
    let hits = read.search("文搜", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].seq, reply);
    assert_eq!(hits[0].kind, "reply");
    assert_eq!(&hits[0].snippet[hits[0].ranges[0].clone()], "文搜");
    assert_eq!(read.search("全文搜索", 10).unwrap()[0].seq, reply);
    assert!(read.search("甲乙丙", 10).unwrap().is_empty());
    let hits = read.search("Telem", 10).unwrap();
    assert_eq!(&hits[0].snippet[hits[0].ranges[0].clone()], "Telem");
    assert_eq!(read.history("Telem").unwrap()[0].id, root.ticket);
    assert_eq!(
        read.search("readiness breadcrumb", 10).unwrap()[0].kind,
        "report"
    );
    assert_eq!(read.search("cockroach", 10).unwrap()[0].kind, "ask");
    assert!(
        read.search("HiddenNative OR HiddenDelta", 10)
            .unwrap()
            .is_empty()
    );
    let forbidden: i64 = db
        .query_row(
            "SELECT count(*) FROM search_fts WHERE kind IN ('native','delta')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(forbidden, 0);
}

#[test]
fn search_backfill_is_bounded_atomic_and_resumes_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let mut db = writer(dir.path());
    let root = create_ticket(&db, ".", "A search target", "codex");
    for _ in 0..503 {
        log(&db, root, "delta", &json!("discard"));
    }
    let tail = log(&db, root, "note", &json!({"body":"Tailneedle"}));
    {
        let txn = db.transaction().unwrap();
        assert_eq!(search::backfill_slice(&txn, 20).unwrap().events, 20);
        txn.rollback().unwrap();
    }
    assert_eq!(index(&mut db, 1000).events, 500);
    drop(db);
    let mut read = Store::open_read_only(dir.path()).unwrap();
    assert_eq!(read.search_status().unwrap().indexed_seq, 500);
    assert_eq!(read.search_status().unwrap().max_seq, tail);
    let cursor = read.snapshot(root.ticket, 0).unwrap().cursor;
    assert!(read.search("Tailneedle", 20).unwrap().is_empty());
    let mut db = writer(dir.path());
    assert_eq!(index(&mut db, 500).events, 5);
    assert_eq!(read.snapshot(root.ticket, 0).unwrap().cursor, cursor);
    assert_eq!(read.search_status().unwrap().indexed_seq, tail);
    assert_eq!(read.search("Tailneedle", 20).unwrap()[0].seq, tail);
    assert_eq!(index(&mut db, 500).events, 0);
}

#[test]
fn search_new_events_are_indexed_while_old_events_are_still_pending() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let mut db = writer(dir.path());
    let root = create_ticket(&db, ".", "Check historical indexing", "codex");
    for _ in 0..510 {
        log(&db, root, "native", &json!(null));
    }
    assert_eq!(index(&mut db, 10).events, 10);
    drop(db);
    let mut db = writer(dir.path());
    let tail = log(&db, root, "note", &json!({"body":"Incoming marker"}));
    assert_eq!(index(&mut db, 10).events, 10);
    let read = Store::open_read_only(dir.path()).unwrap();
    assert_eq!(read.search("Incoming", 5).unwrap()[0].seq, tail);
    assert_eq!(read.search_status().unwrap().indexed_seq, 19);
    assert!(read.history("Incoming").unwrap().is_empty());
    assert_eq!(index(&mut db, 500).events, 492);
    assert_eq!(read.search_status().unwrap().indexed_seq, tail);
    assert_eq!(read.history("Incoming").unwrap()[0].id, root.ticket);
}

#[test]
fn search_schema_absent_or_partial_does_not_change_the_first_snapshot_events() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = sa_store::journal::open_journal(dir.path()).unwrap();
    let root = create_ticket(&db, ".", "Inspect first snapshot", "codex");
    log(
        &db,
        root,
        "reply",
        &json!({"text":"Visible before indexing"}),
    );
    let first = || {
        Store::open_read_only(dir.path())
            .unwrap()
            .snapshot(root.ticket, 0)
            .unwrap()
    };
    let unindexed = first();
    assert_eq!(unindexed.cursor, 2);
    let tx = db.transaction().unwrap();
    sa_store::schema::init_triage(&tx).unwrap();
    tx.commit().unwrap();
    assert_eq!(index(&mut db, 1).events, 1);
    let partial = first();
    assert_eq!(partial.cursor, unindexed.cursor);
    assert_eq!(partial.events, unindexed.events);
    assert_eq!(partial.ticket.status, unindexed.ticket.status);
    assert_eq!(partial.ticket.unread, unindexed.ticket.unread);
}

#[test]
fn search_titles_respect_legacy_and_new_renames_and_setting() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let mut db = writer(dir.path());
    let first = create_ticket(
        &db,
        "C:\\work\\Studio",
        "Goal:\n[Studio] Please fix stale routing, then document the entire incident",
        "codex",
    );
    let vague = create_ticket(&db, ".", "看看", "codex");
    let legacy = create_ticket(&db, ".", "Inspect compatibility", "codex");
    db.execute(
        "INSERT INTO studio_ticket_meta(ticket,title) VALUES(?,'Legacy label')",
        [legacy.ticket],
    )
    .unwrap();
    index(&mut db, 500);
    let store = Store::open_read_only(dir.path()).unwrap();
    let rows = store.history("").unwrap();
    let row = |ticket| rows.iter().find(|row| row.id == ticket).unwrap();
    assert_eq!(
        row(first.ticket).title.as_deref(),
        Some("fix stale routing")
    );
    assert_eq!(row(first.ticket).title_source, TitleSource::Automatic);
    assert!(row(vague.ticket).needs_refinement);
    assert_eq!(row(legacy.ticket).title_source, TitleSource::User);
    assert_eq!(row(legacy.ticket).title.as_deref(), Some("Legacy label"));
    {
        let tx = db.transaction().unwrap();
        title::rename(&tx, first.ticket, Some("Custom nomenclature")).unwrap();
        title::set_automatic_titles(&tx, false).unwrap();
        tx.commit().unwrap();
    }
    let disabled = create_ticket(&db, ".", "Inspect the startup latency", "codex");
    index(&mut db, 500);
    let read_title = || {
        store
            .history("")
            .unwrap()
            .into_iter()
            .find(|row| row.id == disabled.ticket)
            .unwrap()
    };
    assert_eq!(read_title().title_source, TitleSource::Goal);
    title::set_automatic_titles(&db, true).unwrap();
    index(&mut db, 500);
    assert_eq!(read_title().title_source, TitleSource::Automatic);
    assert_eq!(store.search("nomen", 10).unwrap()[0].ticket, first.ticket);
    let rows = store.history("").unwrap();
    let renamed = rows.iter().find(|row| row.id == first.ticket).unwrap();
    assert_eq!(renamed.title_source, TitleSource::User);
    assert_eq!(renamed.title.as_deref(), Some("Custom nomenclature"));
    let cjk = "目标：核对侧栏中文字串，完善日志并验证数据库恢复过程与重启边界";
    assert_eq!(
        title::suggest(cjk, ".").text.as_deref(),
        Some("核对侧栏中文字串")
    );
}

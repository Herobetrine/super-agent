//! Turn-scoped orchestration. Mutations and request receipts share a transaction.
use crate::db::{NoteSource, Q, Who, int_of, str_of};
use crate::engine::Turn;
use crate::protocol::{self as p, stringify};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const NEXT: &str = "Completion wakes this task. Do not poll; end your turn when nothing else is left.";

pub(crate) fn check_live(q: &Q, turn: &Turn) -> Result<()> {
    let job = &turn.job;
    ensure!(
        !turn.aborted() && q.live(job.who())? && matches!(job.profile.as_str(), "auto" | "full"),
        "[forbidden] inactive turn or restricted profile"
    );
    ensure!(
        !(job.continuous && job.is_root() && q.followed_after(job.ticket, job.admission)?),
        "[conflict] turn superseded by operator"
    );
    Ok(())
}

// Waiting is a delivery preference; changing it does not change the dispatch.
fn request_digest(tool: &str, args: &Value) -> String {
    let mut data = crate::context::sort_keys(args);
    if tool == "delegate"
        && let Some(fields) = data.as_object_mut()
    {
        fields.remove("mode");
        fields.remove("wait_seconds");
    }
    p::digest(&stringify(&data))
}

pub(crate) fn replay(q: &Q, parent: i64, tool: &str, args: &Value) -> Result<Option<Value>> {
    let Some(id) = args.get("client_request_id") else {
        return Ok(None);
    };
    ensure!(
        id.as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 96),
        "[invalid] client_request_id"
    );
    let Some(row) = q.one(
        "SELECT tool,arguments,result FROM bus_requests WHERE parent=? AND request=?",
        &[&parent, &id.as_str()],
    )?
    else {
        return Ok(None);
    };
    ensure!(
        row["tool"] == tool && row["arguments"] == request_digest(tool, args),
        "[conflict] client_request_id already used with different arguments"
    );
    Ok(Some(serde_json::from_str(str_of(&row, "result"))?))
}

pub(crate) fn remember(q: &Q, parent: i64, tool: &str, args: &Value, result: &Value) -> Result<()> {
    if let Some(id) = args["client_request_id"].as_str() {
        q.run(
            "INSERT INTO bus_requests(parent,request,tool,arguments,result) VALUES(?,?,?,?,?)",
            &[&parent, &id, &tool, &request_digest(tool, args), &stringify(result)],
        )?;
    }
    Ok(())
}

fn target(q: &Q, who: Who, job: i64, direct: bool, allow_root: bool) -> Result<Map<String, Value>> {
    let row = q
        .one("SELECT * FROM jobs WHERE id=? AND ticket=?", &[&job, &who.ticket])?
        .ok_or_else(|| anyhow!("[not_found] unknown task"))?;
    if row["parent"] == who.id || (allow_root && job == who.id && row["parent"].is_null()) {
        return Ok(row);
    }
    ensure!(
        !direct
            && q.exists(
                "WITH RECURSIVE parents(id) AS (
        SELECT parent FROM jobs WHERE id=?1 AND ticket=?2 UNION SELECT j.parent FROM jobs j
        JOIN parents p ON j.id=p.id WHERE j.ticket=?2) SELECT 1 FROM parents WHERE id=?3",
                &[&job, &who.ticket, &who.id]
            )?,
        "[forbidden] task outside caller's subtree"
    );
    Ok(row)
}

pub(crate) fn claim_receipt(q: &Q, who: Who, id: i64) -> Result<()> {
    let claimed = q.run(
        "UPDATE receipts SET delivered_turn=? WHERE id=? AND parent=? AND ticket=?
         AND delivered_turn IS NULL AND disposed IS NULL", &[&who.turn, &id, &who.id, &who.ticket],
    )?;
    if claimed == 0 && !q.exists(
        "SELECT 1 FROM receipts WHERE id=? AND parent=? AND ticket=?", &[&id, &who.id, &who.ticket],
    )? {
        q.run("INSERT INTO bus_observations(owner,receipt,delivered_turn) VALUES(?,?,?)
            ON CONFLICT(owner,receipt) DO UPDATE SET delivered_turn=excluded.delivered_turn WHERE delivered_turn IS NULL",
            &[&who.id,&id,&who.turn])?;
    }
    Ok(())
}

// A repeated read of an already delivered record stays read-only.
fn collect_claim(q: &Q, who: Who, receipt: i64, claims: &mut Vec<i64>) -> Result<()> {
    if q.exists("SELECT 1 FROM receipts r WHERE r.id=? AND r.ticket=? AND
        CASE WHEN r.parent=?3 THEN r.delivered_turn IS NULL AND r.disposed IS NULL
        ELSE NOT EXISTS(SELECT 1 FROM bus_observations WHERE owner=?3 AND receipt=r.id AND delivered_turn IS NOT NULL) END",
        &[&receipt, &who.ticket, &who.id])? {
        claims.push(receipt);
    }
    Ok(())
}

fn final_record(q: &Q, row: &Map<String, Value>) -> Result<(Option<i64>, Value)> {
    let receipt = q.one(
        "SELECT r.id,r.outcome,COALESCE(json_extract(e.payload,'$.text'),r.result) AS result
        FROM receipts r LEFT JOIN events e ON e.seq=r.reply_seq
        WHERE r.job=? AND r.turn=? AND r.state=? ORDER BY r.id DESC LIMIT 1",
        &[&row["id"].as_i64(), &row["turn"].as_i64(), &row["state"].as_str()],
    )?;
    let outcome = q.one(
        "SELECT payload FROM job_outcomes WHERE job=? AND turn=?",
        &[&row["id"].as_i64(), &row["turn"].as_i64()],
    )?;
    let text = receipt.as_ref().map(|r| &r["result"]).filter(|v| !v.is_null()).unwrap_or(&row["result"]);
    let payload = match &receipt {
        Some(r) => r["outcome"].as_str(),
        None => outcome.as_ref().and_then(|r| r["payload"].as_str()),
    };
    let mut result = terminal_metadata(str_of(row, "state"), text, payload)?;
    result["result"] = text.clone();
    Ok((receipt.and_then(|r| r["id"].as_i64()), result))
}

fn terminal_metadata(state: &str, text: &Value, outcome: Option<&str>) -> Result<Value> {
    let mut item = json!({"work_state":"result_available","state":state});
    if let Some(payload) = outcome {
        item["outcome"] = serde_json::from_str(payload)?;
    }
    if matches!(state, "failed" | "cancelled") {
        item["reason"] = item["outcome"].get("reason").unwrap_or(text).clone();
    }
    Ok(item)
}

fn work_state(state: &str) -> &'static str {
    if p::is_terminal(state) {
        "result_available"
    } else if matches!(state, "waiting" | "draining") {
        "waiting_for_children"
    } else {
        "working"
    }
}

impl Turn {
    /// The bus holds a weak reference paired with the grant for this physical turn.
    pub async fn orchestrate(
        self: &Arc<Self>,
        name: &str,
        args: &Value,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let inner = self.inner();
        let who = self.job.who();
        if name == "delegate" {
            let wait = args["mode"] == "wait";
            let seconds = args["wait_seconds"].as_u64().unwrap_or(30);
            ensure!(seconds <= 45, "[limit] wait_seconds exceeds 45");
            let original = crate::dispatch::bus_delegate(self, args, key).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
            loop {
                let (id, state) = inner.db.with(|q| {
                    check_live(q, self)?;
                    let id = current_replacement(q, original)?;
                    let row = target(q, who, id, true, false)?;
                    Ok((id, work_state(str_of(&row, "state"))))
                })?;
                if state == "result_available" {
                    if !wait {
                        return Ok(json!({"job":id,"work_state":state}));
                    }
                    let result = inner.db.tx(|q| {
                        check_live(q, self)?;
                        if current_replacement(q, original)? != id { return Ok(None); }
                        let row = target(q, who, id, true, false)?;
                        if !p::is_terminal(str_of(&row, "state")) {
                            return Ok(None);
                        }
                        let (receipt, result) = final_record(q, &row)?;
                        if let Some(receipt) = receipt {
                            claim_receipt(q, who, receipt)?;
                        }
                        let mut out = json!({"job":id,"work_state":state});
                        out.as_object_mut().unwrap().extend(result.as_object().unwrap().clone());
                        Ok(Some(out))
                    })?;
                    if let Some(result) = result {
                        return Ok(result);
                    }
                    continue;
                }
                if !wait || tokio::time::Instant::now() >= deadline {
                    return Ok(json!({"job":id,"work_state":if wait {"working"} else {state},"next":NEXT}));
                }
                tokio::select! {
                    _ = cancel.cancelled() => bail!("[conflict] call cancelled"),
                    _ = self.cancel.cancelled() => bail!("[forbidden] turn ended"),
                    _ = tokio::time::sleep_until(deadline.min(tokio::time::Instant::now()+Duration::from_millis(100))) => {}
                }
            }
        }
        if name == "capabilities" {
            inner.db.with(|q| check_live(q, self))?;
            return self.bus_capabilities(args["search"].as_str().unwrap_or(""));
        }
        if name == "read_task" {
            return inner.db.with(|q| {
                let tx = q.conn().unchecked_transaction()?;
                let snapshot = Q(&tx);
                check_live(&snapshot, self)?;
                let mut claims = Vec::new();
                let result = read_page(&snapshot, who, args, &mut claims)?;
                tx.commit()?;
                if !claims.is_empty() {
                    // Immutable receipt ids tie the handoff to the page even if a job reopens.
                    // Close the read snapshot before taking a write lock for this short batch.
                    let tx = q.conn().unchecked_transaction()?;
                    let delivery = Q(&tx);
                    for id in claims { claim_receipt(&delivery, who, id)?; }
                    check_live(&delivery, self)?;
                    tx.commit()?;
                }
                Ok(result)
            });
        }
        let mut stopped = vec![];
        let result = inner.db.tx(|q| {
            check_live(q, self)?;
            let job = args["job"].as_i64().unwrap_or_default();
            match name {
                "background_wait" => background_wait(q, who, args),
                "continue_task" | "cancel_task" => {
                    if let Some(saved) = replay(q, who.id, name, args)? {
                        return Ok(saved);
                    }
                    let out = if name == "continue_task" {
                        continue_task(q, self, job, args, key)?
                    } else {
                        stopped = cancel_task(q, who, job, args)?;
                        let mut out = json!({"cancelled":stopped});
                        if q.pending_children(who.id)? {
                            out["next"] = json!(NEXT);
                        }
                        out
                    };
                    remember(q, who.id, name, args, &out)?;
                    Ok(out)
                }
                _ => bail!("[invalid] unknown orchestration tool"),
            }
        })?;
        inner.abort_jobs(&stopped);
        Ok(result)
    }
}

fn continue_task(q: &Q, turn: &Turn, job: i64, args: &Value, key: &str) -> Result<Value> {
    let who = turn.job.who();
    let row = target(q, who, job, true, false)?;
    let state = str_of(&row, "state");
    if matches!(state, "done" | "partial") {
        crate::dispatch::continue_child(q, turn, &json!({"continue":job,"id":key,"body":args["body"]}))?;
        return Ok(json!({"job":job,"work_state":"working","next":NEXT}));
    }
    ensure!(
        matches!(state, "queued" | "running" | "waiting"),
        "[conflict] child cannot receive a continuation in state {state}"
    );
    ensure!(p::valid_text(args.get("body"), 16384), "[invalid] message body");
    let source = NoteSource {
        who,
        agent: turn.job.agent.clone(),
        logical: who.turn,
    };
    let seq = q.record_note_within(
        who.ticket,
        Some(&json!(job)),
        args.get("body"),
        Some(&source),
        Some(key),
        4096,
    )?;
    ensure!(
        q.exists("SELECT 1 FROM mailbox WHERE seq=? AND target=?", &[&seq, &job])?,
        "[limit] note was refused"
    );
    Ok(json!({"job":job,"work_state":work_state(state),"next":NEXT}))
}

fn cancel_task(q: &Q, who: Who, job: i64, args: &Value) -> Result<Vec<i64>> {
    target(q, who, job, false, false)?;
    ensure!(!q.exists("WITH RECURSIVE branch(id) AS (SELECT ?1 UNION SELECT j.id FROM jobs j
        JOIN branch b ON j.parent=b.id WHERE j.ticket=?2)
        SELECT 1 FROM jobs j JOIN branch b ON j.parent=b.id WHERE j.ticket!=?2", &[&job,&who.ticket])?,
        "[forbidden] subtree crosses a ticket boundary");
    let reason = args["reason"].as_str().unwrap_or("Cancelled by parent");
    let before = q.int("SELECT max(id) FROM receipts", &[])?;
    let stopped = q.cancel_subtree_by(job, reason, &json!(who.id))?;
    if !stopped.is_empty() {
        q.run(
            "UPDATE receipts SET disposed='cancelled_by_parent' WHERE parent=? AND id>? AND state='cancelled' AND reply_seq IS NULL",
            &[&who.id, &before],
        )?;
        for id in &stopped {
            q.run("DELETE FROM bus_waits WHERE owner=? AND job=?", &[&who.id, id])?;
        }
        q.log(
            who,
            "child.cancelled",
            &json!({"job":job,"cancelled":stopped,"reason":reason}),
        )?;
    }
    Ok(stopped)
}

fn current_replacement(q: &Q, original: i64) -> Result<i64> {
    q.int("WITH RECURSIVE chain(id) AS (SELECT ? UNION ALL SELECT f.replacement
        FROM job_failovers f JOIN chain c ON f.original=c.id)
        SELECT id FROM chain WHERE NOT EXISTS(SELECT 1 FROM job_failovers WHERE original=id)", &[&original])
}

fn background_wait(q: &Q, who: Who, args: &Value) -> Result<Value> {
    let jobs = args["jobs"]
        .as_array()
        .ok_or_else(|| anyhow!("[invalid] jobs array required"))?;
    let waiting = args["waiting"]
        .as_bool()
        .ok_or_else(|| anyhow!("[invalid] waiting flag required"))?;
    for id in jobs {
        let id = id.as_i64().ok_or_else(|| anyhow!("[invalid] expected job id"))?;
        target(q, who, id, false, false)?;
        // A caller can still hold the original id after one or more replacements.
        let id = current_replacement(q, id)?;
        if waiting {
            q.run(
                "INSERT INTO bus_waits(owner,job) VALUES(?,?) ON CONFLICT(owner,job) DO UPDATE SET delivered_turn=NULL",
                &[&who.id, &id],
            )?;
        } else {
            q.run("DELETE FROM bus_waits WHERE owner=? AND job=?", &[&who.id, &id])?;
        }
    }
    let ids: Vec<_> = q
        .all(
            "SELECT job FROM bus_waits WHERE owner=? AND delivered_turn IS NULL ORDER BY job",
            &[&who.id],
        )?
        .iter()
        .map(|r| int_of(r, "job"))
        .collect();
    Ok(json!({"waiting":ids,"next":NEXT}))
}

fn tool_activity(data: &Value) -> Option<Value> {
    let item = &data["params"]["item"];
    let update = &data["params"]["update"];
    let step = &data["step_update"];
    let started = (data["method"] == "item/started"
        && matches!(
            item["type"].as_str(),
            Some("commandExecution" | "mcpToolCall" | "webSearch" | "dynamicToolCall")
        ))
        || (data["method"] == "session/update" && update["sessionUpdate"] == "tool_call")
        || (data["event"] == "step_update" && step["step_type"] == "tool" && step["state"] == "ACTIVE")
        || data["type"] == "tool_call";
    let blocks: Vec<_> = data["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use")
        .filter_map(|b| b["name"].as_str())
        .collect();
    if !blocks.is_empty() {
        return Some(json!({"state":"started","tools":blocks}));
    }
    let state = if started { "started" } else { p::tools_proof(data)? };
    let name = [
        data.get("name"),
        item.get("tool"),
        item.get("type"),
        step.get("tool_name"),
        update.get("kind"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str);
    Some(json!({"state":state,"tool":name}))
}

// Count every ticket event against the page budget, including other jobs' events.
const EVENT_PAGE_ROWS: i64 = 128;
const ACTIVITY_PAGE_SQL: &str = "SELECT seq,kind,CASE
    WHEN job IS NOT ?2 THEN NULL
    WHEN kind IN ('job.progress','tool.started','tool.result') THEN payload
    WHEN kind='native' AND (json_extract(payload,'$.method') IN ('item/started','item/completed','session/update')
      OR json_extract(payload,'$.type') IN ('tool_call','tool_result')
      OR json_extract(payload,'$.event')='step_update' OR json_type(payload,'$.message.content')='array')
    THEN payload END FROM events
    WHERE ticket=?1 AND seq>?3 ORDER BY seq LIMIT ?4";

const MESSAGE_PAGE_SQL: &str = "SELECT seq,kind,CASE
    WHEN kind='note' AND EXISTS(SELECT 1 FROM mailbox m WHERE m.seq=e.seq AND
        ((m.source=?5 AND m.target=?2) OR (e.job=?2 AND m.target=?5))) THEN payload
    WHEN kind='reply' AND e.job=?2 AND EXISTS(SELECT 1 FROM jobs WHERE id=?2 AND parent=?5) THEN payload
    END FROM events e WHERE ticket=?1 AND seq>?3 ORDER BY seq LIMIT ?4";

fn event_page(q: &Q, who: Who, job: i64, messages: bool, cursor: i64, limit: u64, claims: &mut Vec<i64>) -> Result<Value> {
    let mut stmt = q.conn().prepare_cached(if messages { MESSAGE_PAGE_SQL } else { ACTIVITY_PAGE_SQL })?;
    let mut rows = if messages {
        stmt.query(rusqlite::params![who.ticket, job, cursor, EVENT_PAGE_ROWS, who.id])?
    } else {
        stmt.query(rusqlite::params![who.ticket, job, cursor, EVENT_PAGE_ROWS])?
    };
    let mut items = Vec::new();
    let mut used = 0;
    let mut inspected = 0;
    let mut last = cursor;
    let mut more = false;
    while let Some(row) = rows.next()? {
        inspected += 1;
        let seq: i64 = row.get(0)?;
        if let Some(payload) = row.get_ref(2)?.as_str_or_null()? {
            let kind = row.get_ref(1)?.as_str()?;
            let data = serde_json::from_str(payload)?;
            let data = if kind == "native" { tool_activity(&data) } else { Some(data) };
            if let Some(data) = data {
                let receipt = if kind == "reply" {
                    q.one("SELECT id,state,outcome FROM receipts WHERE job=? AND reply_seq=?", &[&job, &seq])?
                } else { None };
                let mut item = if let Some(r) = &receipt {
                    terminal_metadata(str_of(r, "state"), &data["text"], r["outcome"].as_str())?
                } else { json!({}) };
                item["seq"] = json!(seq);
                item["kind"] = json!(kind);
                item["data"] = data;
                let size = item.to_string().chars().count() as u64;
                if !items.is_empty() && used + size > limit {
                    more = true;
                    break;
                }
                if let Some(r) = receipt { collect_claim(q, who, int_of(&r, "id"), claims)?; }
                used += size;
                items.push(item);
            }
        }
        last = seq;
    }
    let mut out = json!({"items":items});
    if more || inspected == EVENT_PAGE_ROWS {
        out["next_cursor"] = json!(last);
    }
    Ok(out)
}

fn read_page(q: &Q, who: Who, args: &Value, claims: &mut Vec<i64>) -> Result<Value> {
    let job = args["job"].as_i64().ok_or_else(|| anyhow!("[invalid] job required"))?;
    let row = target(q, who, job, false, true)?;
    let view = args["view"].as_str().unwrap_or("summary");
    let cursor = args["cursor"].as_i64().unwrap_or(-1);
    let limit = args["max_chars"].as_u64().unwrap_or(8000);
    ensure!((1..=32000).contains(&limit), "[limit] max_chars outside 1..32000");
    let terminal = p::is_terminal(str_of(&row, "state"));
    if matches!(view, "activity" | "messages") {
        let mut page = event_page(q, who, job, view == "messages", cursor, limit, claims)?;
        if !terminal { page["next"] = json!(NEXT); }
        return Ok(page);
    }
    ensure!(view == "summary", "[invalid] unknown view");
    let mut items = vec![];
    let mut used = 0;
    let mut last = cursor;
    let mut more = false;
    // A single oversized item travels intact so every cursor can advance.
    let mut append = |seq: i64, item: Value| {
        let chars = item.to_string().chars().count() as u64;
        if !items.is_empty() && used + chars > limit {
            more = true;
            return false;
        }
        used += chars;
        items.push(item);
        last = seq;
        true
    };
    if cursor < 0 {
        let mut item = json!({"seq":0,"job":job,"role":row["role"],"assignment":row["body"],"state":row["state"]});
        if !terminal && let Some(report) = q.one("SELECT payload FROM job_outcomes WHERE job=? AND turn=?",
            &[&job,&row["turn"].as_i64()])? {
            item["outcome"] = serde_json::from_str(str_of(&report,"payload"))?;
        }
        append(0,item);
    }
    if terminal {
        let seq = q.int(
            "SELECT coalesce(max(seq),1) FROM events WHERE ticket=? AND job=?", &[&who.ticket, &job],
        )?;
        if cursor < seq {
            let (receipt, mut item) = final_record(q, &row)?;
            item["seq"] = json!(seq);
            if append(seq, item) && let Some(id) = receipt {
                collect_claim(q, who, id, claims)?;
            }
        }
    }
    let mut out = json!({"items":items});
    if more {
        out["next_cursor"] = json!(last);
    }
    if !terminal {
        out["next"] = json!(NEXT);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_pages_bound_delta_scans_and_preserve_the_first_unreturned_item() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(dir.path()).unwrap();
        let who = Who { ticket: 1, id: 1, turn: 1 };
        db.tx(|q| {
            q.conn().execute_batch("INSERT INTO tickets(id,goal,cwd,writes,lead,created) VALUES(1,'g','.',0,'codex',0);
                INSERT INTO jobs(id,ticket,parent,agent,body,writing,depth,turn,state) VALUES
                (1,1,NULL,'claude','lead',0,0,1,'running'),(2,1,1,'codex','child',0,1,1,'running'),
                (3,1,1,'codex','sibling',0,1,1,'running');
                WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<4100)
                INSERT INTO events(seq,ts,ticket,job,turn,kind,payload,sha256)
                SELECT i,0,1,CASE WHEN i%2=1 THEN 2 ELSE 3 END,1,'native',
                    CASE WHEN i IN (129,131,2049,4099) OR i%16=0
                    THEN '{\"method\":\"item/started\",\"params\":{\"item\":{\"type\":\"commandExecution\"}}}'
                    ELSE '{\"method\":\"item/agentMessage/delta\",\"params\":{\"delta\":\"text\"}}' END,'' FROM n;")?;
            let mut cursor = 0;
            let mut found = Vec::new();
            let mut empty_pages = 0;
            loop {
                let page = read_page(q, who, &json!({"job":2,"view":"activity","cursor":cursor,"max_chars":1}), &mut vec![])?;
                let items = page["items"].as_array().unwrap();
                assert!(items.len() <= 1);
                empty_pages += usize::from(items.is_empty());
                found.extend(items.iter().map(|item| item["seq"].as_i64().unwrap()));
                if cursor == 0 {
                    assert!(items.is_empty());
                    assert_eq!(page["next_cursor"], 128);
                }
                let Some(next) = page["next_cursor"].as_i64() else {
                    assert!(4100 - cursor <= EVENT_PAGE_ROWS);
                    break;
                };
                assert!(next > cursor && next - cursor <= EVENT_PAGE_ROWS);
                cursor = next;
            }
            assert!(empty_pages >= 30);
            assert_eq!(found, [129,131,2049,4099]);
            Ok(())
        }).unwrap();
    }

    #[test]
    fn activity_page_seeks_by_ticket_and_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(dir.path()).unwrap();
        db.with(|q| {
            let mut stmt = q.conn().prepare(&format!("EXPLAIN QUERY PLAN {ACTIVITY_PAGE_SQL}"))?;
            let plan = stmt.query_map(rusqlite::params![1, 2, 1024, EVENT_PAGE_ROWS], |r| r.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert!(plan.iter().any(|s| s.contains("SEARCH events USING INDEX events_ticket (ticket=? AND seq>?)")), "{plan:?}");
            assert!(!plan.iter().any(|s| s.contains("TEMP B-TREE")), "{plan:?}");
            assert!(!q.exists("SELECT 1 FROM sqlite_schema WHERE name='events_bus_activity'", &[])?);
            Ok(())
        }).unwrap();
    }

    #[test]
    fn interrupted_read_returns_only_the_delivered_transition_to_pending() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(dir.path()).unwrap();
        let parent = Who {
            ticket: 1,
            id: 1,
            turn: 4,
        };
        db.tx(|q| {
            q.conn().execute_batch(
                "INSERT INTO tickets(id,goal,cwd,writes,lead,created) VALUES(1,'g','.',0,'codex',0);
                INSERT INTO jobs(id,ticket,parent,agent,body,writing,depth,turn,state) VALUES
                (1,1,NULL,'codex','lead',0,0,4,'running'),(2,1,1,'claude','child',0,1,1,'running');
                UPDATE jobs SET state='failed',result='first attempt' WHERE id=2;
                UPDATE jobs SET state='running' WHERE id=2;
                UPDATE jobs SET state='done',result='second attempt' WHERE id=2;",
            )?;
            let deliver = || -> Result<Value> {
                let mut claims = vec![];
                let page = read_page(q, parent, &json!({"job":2}), &mut claims)?;
                for id in claims { claim_receipt(q, parent, id)?; }
                Ok(page)
            };
            let page = deliver()?;
            assert_eq!(page["items"][1]["result"], "second attempt");
            assert_eq!(
                q.int(
                    "SELECT count(*) FROM receipts WHERE delivered_turn=4 AND state='done'",
                    &[]
                )?,
                1
            );
            assert_eq!(
                q.int(
                    "SELECT count(*) FROM receipts WHERE delivered_turn IS NULL AND state='failed'",
                    &[]
                )?,
                1
            );
            q.end_turn(parent, "interrupted", false)?;
            assert_eq!(
                q.int("SELECT count(*) FROM receipts WHERE delivered_turn IS NULL", &[])?,
                2
            );
            deliver()?;
            q.end_turn(parent, "completed", false)?;
            q.end_turn(parent, "interrupted", false)?;
            assert_eq!(
                q.int(
                    "SELECT count(*) FROM receipts WHERE delivered_turn=4 AND committed=1",
                    &[]
                )?,
                1
            );
            Ok(())
        })
        .unwrap();
    }
}

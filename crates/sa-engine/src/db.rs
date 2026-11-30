//! Journal access for the engine (port of `runtime/engine-store.cjs`).
//!
//! One SQLite connection behind a mutex, like the single synchronous
//! `DatabaseSync` handle in Node. Every write group runs as `BEGIN IMMEDIATE …
//! COMMIT` (SC:69-79). The mutex is never held across an `.await`.

use crate::protocol::{self as p, END_SQL, digest, stringify};
use anyhow::{Result, anyhow};
use rusqlite::{Connection, ToSql, Transaction, TransactionBehavior, types::ValueRef};
use serde_json::{Map, Value, json};
use std::{
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

/// `Date.now()/1000`.
pub fn now() -> f64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_millis() as f64) / 1000.0
}

/// Additive Rust-port side tables (`CREATE … IF NOT EXISTS`). The Node
/// engine never reads them, so the journal stays usable by both engines.
/// - `cancel_receipts`: SA_CANCEL idempotency per `(job, logical turn, id)`.
/// - `ticket_failover`: tickets with automatic failover of read-only
///   children enabled (`mode='readers'`, spec §9.2 F).
/// - `job_failovers`: original child → the sibling that replaced it.
pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS cancel_receipts(
  job INTEGER NOT NULL,source_turn INTEGER NOT NULL,msgkey TEXT NOT NULL,target INTEGER,
  seq INTEGER NOT NULL,PRIMARY KEY(job,source_turn,msgkey)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS ticket_failover(ticket INTEGER PRIMARY KEY,mode TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS quota_windows(agent TEXT NOT NULL,provider TEXT NOT NULL,kind TEXT NOT NULL,
  used REAL,resets_at REAL,exhausted INTEGER NOT NULL DEFAULT 0,minutes INTEGER,observed_at REAL NOT NULL,
  PRIMARY KEY(agent,provider,kind));
CREATE TABLE IF NOT EXISTS job_failovers(original INTEGER PRIMARY KEY,replacement INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS job_failovers_replacement ON job_failovers(replacement);
CREATE TABLE IF NOT EXISTS job_outcomes(job INTEGER PRIMARY KEY,turn INTEGER NOT NULL,payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS bus_requests(parent INTEGER NOT NULL,request TEXT NOT NULL,tool TEXT NOT NULL,
  arguments TEXT NOT NULL,result TEXT NOT NULL,PRIMARY KEY(parent,request)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS bus_outputs(job INTEGER PRIMARY KEY,schema TEXT NOT NULL,turn INTEGER,payload TEXT);
CREATE TABLE IF NOT EXISTS bus_output_staging(job INTEGER NOT NULL,turn INTEGER NOT NULL,payload TEXT NOT NULL,
  PRIMARY KEY(job,turn)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS bus_waits(owner INTEGER NOT NULL,job INTEGER NOT NULL,delivered_turn INTEGER,PRIMARY KEY(owner,job)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS bus_observations(owner INTEGER NOT NULL,receipt INTEGER NOT NULL,delivered_turn INTEGER,
  committed INTEGER,PRIMARY KEY(owner,receipt)) WITHOUT ROWID;
CREATE VIEW IF NOT EXISTS bus_grouped_jobs AS
  WITH RECURSIVE members(owner,job) AS (
    SELECT owner,job FROM bus_waits WHERE delivered_turn IS NULL
    UNION ALL SELECT m.owner,f.original FROM members m JOIN job_failovers f ON f.replacement=m.job)
  SELECT owner,job FROM members;
CREATE VIEW IF NOT EXISTS bus_ready_waits AS SELECT w.owner,w.job FROM bus_waits w WHERE w.delivered_turn IS NULL
  AND NOT EXISTS(SELECT 1 FROM bus_waits m JOIN jobs j ON j.id=m.job WHERE m.owner=w.owner AND m.delivered_turn IS NULL
    AND j.state NOT IN ('done','partial','failed','cancelled'));
CREATE UNIQUE INDEX IF NOT EXISTS questions_pending_job ON questions(job) WHERE state='pending';
CREATE INDEX IF NOT EXISTS questions_ticket_state ON questions(ticket,state);
CREATE TABLE IF NOT EXISTS question_resolutions(question INTEGER PRIMARY KEY REFERENCES questions,
  holder INTEGER NOT NULL REFERENCES jobs, by_job INTEGER REFERENCES jobs, delivered_turn INTEGER, committed INTEGER);
CREATE INDEX IF NOT EXISTS question_resolutions_delivery ON question_resolutions(holder,delivered_turn)
  WHERE committed IS NULL;
CREATE TABLE IF NOT EXISTS job_deps(job INTEGER NOT NULL,needs INTEGER NOT NULL,PRIMARY KEY(job,needs));
CREATE TABLE IF NOT EXISTS project_checks(project TEXT PRIMARY KEY,checks TEXT NOT NULL,updated REAL NOT NULL);
CREATE TABLE IF NOT EXISTS check_passes(project TEXT NOT NULL,directory TEXT NOT NULL,fingerprint TEXT NOT NULL,
  checks_sha TEXT NOT NULL,at REAL NOT NULL,PRIMARY KEY(project,directory));
CREATE TABLE IF NOT EXISTS job_checks(job INTEGER PRIMARY KEY,turn INTEGER NOT NULL,attempt INTEGER NOT NULL,payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS check_bounces(job INTEGER PRIMARY KEY,attempt INTEGER NOT NULL);";

pub const INTERRUPT_REASON: &str = "上次执行中断，可能已经产生副作用，继续前请核对实际状态。";

/// Proof that BEGIN IMMEDIATE failed with BUSY before its closure ran.
/// Transactions that began successfully never receive this marker.
#[derive(Debug)]
pub(crate) struct BeginBusy {
    pub extended_code: i32,
}

impl std::fmt::Display for BeginBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "SQLite BEGIN busy (code {})", self.extended_code)
    }
}

impl std::error::Error for BeginBusy {}

pub(crate) fn sqlite_error_codes(error: &anyhow::Error) -> Option<(i32, i32)> {
    match error.downcast_ref::<rusqlite::Error>()? {
        rusqlite::Error::SqliteFailure(failure, _) => Some((failure.extended_code & 0xff, failure.extended_code)),
        _ => None,
    }
}

pub struct Db {
    conn: Mutex<Option<Connection>>,
}

impl Db {
    pub fn open(dir: &Path) -> Result<Self> {
        let mut conn = sa_store::journal::open_journal(dir)?;
        conn.transaction_with_behavior(TransactionBehavior::Immediate)
            .and_then(|tx| {
                // Additive Rust-port tables; the Node engine ignores them.
                tx.execute_batch(sa_store::knowledge::SCHEMA)?;
                tx.execute_batch(SCHEMA)?;
                tx.execute_batch("CREATE TEMP TABLE claude_result_records(job INTEGER NOT NULL,turn INTEGER NOT NULL,
                    payload TEXT NOT NULL,final_reply INTEGER NOT NULL);
                    CREATE INDEX temp.claude_result_turn ON claude_result_records(job,turn)")?;
                tx.execute_batch(crate::pause::SCHEMA)?;
                tx.execute_batch(crate::advice::SCHEMA)?;
                tx.execute_batch(crate::workspaces::SCHEMA)?;
                tx.execute_batch(crate::workspaces::hydrate::SCHEMA)?;
                tx.execute_batch(crate::scm::SCHEMA)?;
                sa_store::schema::init_triage(&tx)?;
                tx.execute_batch(crate::checkpoints::SCHEMA)?;
                crate::git_checkpoints::install_schema(&tx)?;
                tx.execute_batch(crate::execution_policy::SCHEMA)?;
                tx.execute_batch(sa_store::delivery::SCHEMA)?;
                tx.execute_batch(sa_store::catalog_cache::SCHEMA)?;
                tx.execute_batch(crate::operations::SCHEMA)?;
                tx.commit()
            })
            .map_err(|error| sa_store::journal::classify_open_error(dir, error.into()))?;
        conn.set_prepared_statement_cache_capacity(256);
        Ok(Self {
            conn: Mutex::new(Some(conn)),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Connection>> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` without an explicit transaction (single statements autocommit).
    pub fn with<T>(&self, f: impl FnOnce(&Q) -> Result<T>) -> Result<T> {
        let guard = self.lock();
        let conn = guard.as_ref().ok_or_else(|| anyhow!("调度台已关闭"))?;
        f(&Q(conn))
    }

    /// Read immediately when the connection is available. UI and observation
    /// callers can omit their snapshot while an engine transaction owns it.
    pub fn try_with<T>(&self, f: impl FnOnce(&Q) -> Result<T>) -> Result<Option<T>> {
        let guard = match self.conn.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
        };
        let conn = guard.as_ref().ok_or_else(|| anyhow!("调度台已关闭"))?;
        f(&Q(conn)).map(Some)
    }

    /// `transaction(db, fn)`: BEGIN IMMEDIATE, COMMIT, ROLLBACK on error.
    pub fn tx<T>(&self, f: impl FnOnce(&Q) -> Result<T>) -> Result<T> {
        self.transaction(f, false, false)
    }

    /// Yield to admission and native event writers if the connection or
    /// SQLite's writer slot is already in use.
    pub(crate) fn try_background_tx<T>(&self, f: impl FnOnce(&Q) -> Result<T>) -> Result<Option<T>> {
        self.try_with(|q| {
            let conn = q.conn();
            conn.busy_timeout(std::time::Duration::ZERO)?;
            let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            let transaction = match transaction {
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::DatabaseBusy => return Ok(None),
                result => result?,
            };
            let result = f(&Q(&transaction))?;
            transaction.commit()?;
            Ok(Some(result))
        }).map(Option::flatten)
    }

    /// Admission alone can retry a BUSY begin: its transaction body has not
    /// run and therefore cannot have claimed an in-memory breaker probe.
    pub(crate) fn admission_tx<T>(&self, f: impl FnOnce(&Q) -> Result<T>) -> Result<T> {
        self.transaction(f, true, false)
    }

    /// A transaction for stream telemetry only: model text deltas and raw
    /// adapter frames, which record what a harness already did and decide
    /// nothing. It commits with `synchronous=NORMAL`, so the WAL is not forced
    /// to disk (about 2 ms per commit on the machines measured, against 0.02 ms).
    ///
    /// Every other transaction stays `FULL` and syncs the whole WAL, including
    /// the telemetry before it, so durability is still a prefix of commit
    /// order: a power loss can drop only the newest telemetry, exactly as if it
    /// had happened a moment earlier. A process crash loses nothing in either
    /// mode. Never use this for state transitions, receipts or anything a
    /// later decision reads.
    pub(crate) fn telemetry_tx<T>(&self, f: impl FnOnce(&Q) -> Result<T>) -> Result<T> {
        self.transaction(f, false, true)
    }

    fn transaction<T>(&self, f: impl FnOnce(&Q) -> Result<T>, classify_begin_busy: bool, relaxed: bool) -> Result<T> {
        let guard = self.lock();
        let conn = guard.as_ref().ok_or_else(|| anyhow!("调度台已关闭"))?;
        // `synchronous` cannot change inside a transaction: relax it before
        // BEGIN and restore it after the transaction ends, on every path.
        // Declared first so it is dropped after the transaction below.
        struct Strict<'a>(&'a Connection);
        impl Drop for Strict<'_> {
            fn drop(&mut self) {
                let _ = self.0.execute_batch("PRAGMA synchronous=FULL");
            }
        }
        let _strict = if relaxed && conn.is_autocommit() {
            conn.execute_batch("PRAGMA synchronous=NORMAL")?;
            Some(Strict(conn))
        } else {
            None
        };
        // The transaction rolls back on ordinary errors, commit errors and
        // unwinding. Its lifetime ends before the connection mutex is released.
        let was_autocommit = conn.is_autocommit();
        let transaction = match Transaction::new_unchecked(conn, TransactionBehavior::Immediate) {
            Ok(transaction) => transaction,
            Err(error) => {
                let error = anyhow::Error::from(error);
                if classify_begin_busy && was_autocommit && conn.is_autocommit()
                    && let Some((rusqlite::ffi::SQLITE_BUSY, extended_code)) = sqlite_error_codes(&error)
                {
                    return Err(error.context(BeginBusy { extended_code }));
                }
                return Err(error);
            }
        };
        let value = f(&Q(&transaction))?;
        transaction.commit()?;
        Ok(value)
    }

    pub fn is_closed(&self) -> bool {
        self.lock().is_none()
    }

    pub fn close(&self) {
        if let Some(conn) = self.lock().take() {
            conn.flush_prepared_statement_cache();
            let _ = conn.close();
        }
    }
}

/// Identity used for event rows: `job.ticket`, `job.id` and the in-memory
/// `job.turn` (the admission snapshot, S:35-49).
#[derive(Clone, Copy, Debug)]
pub struct Who {
    pub ticket: i64,
    pub id: i64,
    pub turn: i64,
}

fn to_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => p::seconds_json(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Array(b.iter().map(|x| json!(x)).collect()),
    }
}

/// Query helper bound to a connection (inside or outside a transaction).
pub struct Q<'a>(pub &'a Connection);

impl Q<'_> {
    pub fn conn(&self) -> &Connection {
        self.0
    }

    pub fn run(&self, sql: &str, params: &[&dyn ToSql]) -> Result<usize> {
        Ok(self.0.prepare_cached(sql)?.execute(params)?)
    }

    pub fn insert(&self, sql: &str, params: &[&dyn ToSql]) -> Result<i64> {
        self.0.prepare_cached(sql)?.execute(params)?;
        Ok(self.0.last_insert_rowid())
    }

    pub fn all(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Vec<Map<String, Value>>> {
        let mut stmt = self.0.prepare_cached(sql)?;
        let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let mut rows = stmt.query(params)?;
        let mut out = vec![];
        while let Some(row) = rows.next()? {
            let mut m = Map::new();
            for (i, n) in names.iter().enumerate() {
                m.insert(n.clone(), to_json(row.get_ref(i)?));
            }
            out.push(m);
        }
        Ok(out)
    }

    pub fn one(&self, sql: &str, params: &[&dyn ToSql]) -> Result<Option<Map<String, Value>>> {
        Ok(self.all(sql, params)?.into_iter().next())
    }

    pub fn exists(&self, sql: &str, params: &[&dyn ToSql]) -> Result<bool> {
        let mut stmt = self.0.prepare_cached(sql)?;
        Ok(stmt.exists(params)?)
    }

    pub fn int(&self, sql: &str, params: &[&dyn ToSql]) -> Result<i64> {
        let mut stmt = self.0.prepare_cached(sql)?;
        Ok(stmt.query_row(params, |r| r.get::<_, Option<i64>>(0))?.unwrap_or(0))
    }

    /// `log(job, kind, data)`: payload is `JSON.stringify(data ?? null)`.
    pub fn log(&self, who: Who, kind: &str, data: &Value) -> Result<i64> {
        let payload = stringify(data);
        let sha = digest(&payload);
        self.insert(
            "INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256) VALUES(?,?,?,?,?,?,?)",
            &[&now(), &who.ticket, &who.id, &who.turn, &kind, &payload, &sha],
        )
    }

    pub(crate) fn record_outcome(&self, who: Who, outcome: Option<&Value>, accept_staged: bool) -> Result<()> {
        if accept_staged {
            self.run("UPDATE bus_outputs SET turn=s.turn,payload=s.payload FROM bus_output_staging s
                WHERE bus_outputs.job=s.job AND s.job=? AND s.turn=?", &[&who.id,&who.turn])?;
        }
        self.run("DELETE FROM bus_output_staging WHERE job=? AND turn=?", &[&who.id,&who.turn])?;
        let structured = self.one("SELECT payload FROM bus_outputs WHERE job=? AND payload IS NOT NULL", &[&who.id])?;
        let mut combined = outcome.cloned();
        if let Some(row) = structured {
            combined.get_or_insert_with(|| json!({}))["payload"] = serde_json::from_str(str_of(&row, "payload"))?;
        }
        let outcome = combined.as_ref();
        if let Some(outcome) = outcome {
            self.run("INSERT OR REPLACE INTO job_outcomes(job,turn,payload) VALUES(?,?,?)",
                &[&who.id, &who.turn, &stringify(outcome)])?;
            self.log(who, "report", outcome)?;
        } else {
            self.run("DELETE FROM job_outcomes WHERE job=?", &[&who.id])?;
        }
        Ok(())
    }

    /// Bind the terminal transition to this attempt's immutable reply and
    /// outcome before a continuation can replace the per-job outcome row.
    pub(crate) fn log_reply(&self, who: Who, reply: &Value) -> Result<()> {
        let seq = self.log(who, "reply", reply)?;
        if reply["state"].as_str().is_some_and(p::is_terminal) {
            self.run("UPDATE receipts SET reply_seq=?1,result=NULL,outcome=(
                SELECT payload FROM job_outcomes WHERE job=?2 AND turn=?3)
                WHERE id=(SELECT max(id) FROM receipts WHERE job=?2 AND turn=?3) AND reply_seq IS NULL",
                &[&seq, &who.id, &who.turn])?;
        }
        Ok(())
    }

    /// `live(job)` (S:50-57).
    pub fn live(&self, who: Who) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM jobs WHERE id=? AND ticket=? AND turn=? AND state='running'",
            &[&who.id, &who.ticket, &who.turn],
        )
    }

    /// `root(ticket)`; throws `工单不存在`.
    pub fn root(&self, ticket: i64) -> Result<Map<String, Value>> {
        self.one("SELECT * FROM jobs WHERE ticket=? AND parent IS NULL", &[&ticket])?
            .ok_or_else(|| anyhow!("工单不存在"))
    }

    /// Caller supplies a transaction so policy and manual routes can be
    /// saved atomically. Applies to subsequent collaborator dispatches.
    pub fn set_lead_routing(&self, ticket: i64, enabled: bool) -> Result<()> {
        let root = self.root(ticket)?;
        let current = self.int("SELECT allow_lead_routing FROM tickets WHERE id=?", &[&ticket])? != 0;
        if current != enabled {
            self.run("UPDATE tickets SET allow_lead_routing=? WHERE id=?", &[&(enabled as i64), &ticket])?;
            self.log(who_of(&root), "lead_routing.changed", &json!({"enabled": enabled}))?;
        }
        Ok(())
    }

    /// A `user.follow` exists in the ticket after `admission`.
    pub fn followed_after(&self, ticket: i64, admission: i64) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM events WHERE ticket=? AND kind='user.follow' AND seq>? LIMIT 1",
            &[&ticket, &admission],
        )
    }

    pub fn pending_children(&self, job: i64) -> Result<bool> {
        self.exists(
            &format!("SELECT 1 FROM jobs WHERE parent=? AND state NOT IN {END_SQL} LIMIT 1"),
            &[&job],
        )
    }

    /// `interrupt(job)` (S:63-76).
    pub fn interrupt(&self, who: Who, ticket_profile: &str) -> Result<()> {
        self.end_turn(who, "interrupted", false)?;
        self.escalate_held(who.id, "holder_ended", None)?;
        let root = self.exists("SELECT 1 FROM jobs WHERE id=? AND parent IS NULL", &[&who.id])?;
        if ticket_profile == "auto" {
            if root {
                crate::follow_queue::revoke_assignment(self, who.id)?;
                crate::follow_queue::restore_steering(self, who.id)?;
            }
            self.run(
                "UPDATE jobs SET state='queued',dispatch_turn=coalesce(dispatch_turn,turn),turn=turn+1,result=? WHERE id=?",
                &[&INTERRUPT_REASON, &who.id],
            )?;
            self.log(who, "auto.recover", &json!(INTERRUPT_REASON))?;
        } else {
            self.run(
                "UPDATE jobs SET state='interrupted',result=? WHERE id=?",
                &[&INTERRUPT_REASON, &who.id],
            )?;
            self.log(who, "interrupted", &json!(INTERRUPT_REASON))?;
            if root { crate::follow_queue::hold(self, who.id, sa_store::HoldReason::Interrupted)?; }
        }
        Ok(())
    }

    /// Close the admission in the same transaction as its state transition.
    pub(crate) fn end_turn(&self, who: Who, outcome: &str, broken: bool) -> Result<()> {
        // Manual retry can reuse a turn number. A later failed attempt must
        // never revoke the receipts of an earlier committed reply.
        if outcome == "completed" {
            self.run("DELETE FROM bus_waits WHERE owner=? AND delivered_turn=?", &[&who.id, &who.turn])?;
            self.run("UPDATE bus_observations SET committed=1 WHERE owner=? AND delivered_turn=? AND committed IS NULL",
                &[&who.id, &who.turn])?;
            self.run("UPDATE receipts SET committed=1 WHERE parent=? AND delivered_turn=? AND committed IS NULL",
                &[&who.id, &who.turn])?;
            self.run("UPDATE question_resolutions SET committed=1 WHERE holder=? AND delivered_turn=? AND committed IS NULL",
                &[&who.id, &who.turn])?;
        } else {
            self.run("DELETE FROM bus_output_staging WHERE job=? AND turn=?", &[&who.id,&who.turn])?;
            self.run("UPDATE bus_waits SET delivered_turn=NULL WHERE owner=? AND delivered_turn=?", &[&who.id, &who.turn])?;
            self.run("UPDATE bus_observations SET delivered_turn=NULL WHERE owner=? AND delivered_turn=? AND committed IS NULL",
                &[&who.id,&who.turn])?;
            self.run("UPDATE mailbox SET consumed_turn=NULL WHERE target=?1 AND consumed_turn=?2
                AND seq IN (SELECT holder_note FROM questions WHERE holder=?1 AND state='pending')", &[&who.id, &who.turn])?;
            self.run("UPDATE receipts SET delivered_turn=NULL WHERE parent=? AND delivered_turn=? AND committed IS NULL", &[&who.id, &who.turn])?;
            self.run("UPDATE question_resolutions SET delivered_turn=NULL WHERE holder=? AND delivered_turn=? AND committed IS NULL",
                &[&who.id, &who.turn])?;
        }
        self.run("UPDATE approvals SET decision='expired' WHERE job=? AND turn=? AND decision='pending'",
            &[&who.id, &who.turn])?;
        self.run("DELETE FROM claude_result_records WHERE job=? AND turn=?", &[&who.id,&who.turn])?;
        if broken {
            self.run("UPDATE jobs SET session=NULL WHERE id=? AND turn=?", &[&who.id, &who.turn])?;
        }
        if !self.exists("SELECT 1 FROM events WHERE ticket=?1 AND job=?2 AND turn=?3 AND kind='turn.ended'
            AND seq>coalesce((SELECT max(seq) FROM events WHERE ticket=?1 AND job=?2 AND turn=?3 AND kind='turn.admitted'),0)",
            &[&who.ticket, &who.id, &who.turn])? {
            self.log(who, "turn.ended", &json!({"outcome":outcome,
                "thread_disposition":if broken { "broken" } else { "reusable" }}))?;
        }
        Ok(())
    }

    /// Keep the legacy event body, and bind its sequence and actor to this
    /// transition before a later admission can inspect or confirm the receipt.
    fn record_cancelled(&self, who: Who, reason: &str, by: &Value) -> Result<()> {
        let event = self.log(who, "cancelled", &json!(reason))?;
        let outcome = stringify(&json!({"status":"cancelled","reason":reason,"by":by,"event_seq":event}));
        self.run("UPDATE receipts SET result=CASE WHEN reply_seq IS NULL THEN ?1 ELSE result END,
            outcome=CASE WHEN reply_seq IS NOT NULL AND outcome IS NOT NULL
                THEN json_set(?2,'$.reply_seq',reply_seq,'$.reply_outcome',json(outcome))
                WHEN reply_seq IS NOT NULL THEN json_set(?2,'$.reply_seq',reply_seq) ELSE ?2 END
            WHERE id=(SELECT max(id) FROM receipts WHERE job=?3 AND turn=?4 AND state='cancelled')",
            &[&reason,&outcome,&who.id,&who.turn])?;
        Ok(())
    }

    pub(crate) fn stop_job(&self, who: Who, reason: &str, by: &Value) -> Result<()> {
        let running = self.live(who)?;
        let mut final_record = None;
        if running {
            // A stop can beat the event receiver to one or more native frames.
            // Keep their original usage even when none can finish the turn.
            for row in self.all("SELECT payload,final_reply FROM claude_result_records WHERE job=? AND turn=? ORDER BY rowid",
                &[&who.id, &who.turn])? {
                let payload = str_of(&row, "payload");
                let record: Value = serde_json::from_str(payload)?;
                if !self.exists("SELECT 1 FROM events WHERE ticket=?1 AND job=?2 AND turn=?3 AND kind='native' AND sha256=?4
                    AND seq>coalesce((SELECT max(seq) FROM events WHERE job=?2 AND turn=?3 AND kind='turn.admitted'),0)",
                    &[&who.ticket,&who.id,&who.turn,&digest(payload)])? {
                    self.log(who, "native", &record)?;
                }
                if int_of(&row, "final_reply") == 1 { final_record = Some(record); }
            }
        }
        if let Some(record) = final_record
            && let Some(text) = record["result"].as_str().filter(|s| p::valid_str(s, usize::MAX)) {
            // The native reply won the race. Stop the job (including any
            // remaining checks or follow-up work) without losing that reply.
            self.commit_question_controls(who, text)?;
            let session = record["session_id"].as_str();
            self.run("UPDATE jobs SET state='cancelled',result=?,session=? WHERE id=?", &[&text,&session,&who.id])?;
            self.run("DELETE FROM job_checks WHERE job=? AND turn<?", &[&who.id,&who.turn])?;
            self.record_outcome(who, p::last_final_control(text, "SA_REPORT").as_ref(), true)?;
            self.log_reply(who, &json!({"text":text,"sha256":digest(text),"session":session,"state":"cancelled"}))?;
            self.end_turn(who, "completed", false)?;
            if self.exists("SELECT 1 FROM jobs WHERE id=? AND parent IS NOT NULL", &[&who.id])? {
                self.record_cancelled(who, reason, by)?;
            }
        } else {
            if running { self.end_turn(who, "cancelled", false)?; }
            self.run("UPDATE jobs SET state='cancelled' WHERE id=?", &[&who.id])?;
            self.record_cancelled(who, reason, by)?;
        }
        self.escalate_held(who.id, "holder_ended", None)?;
        let by_job = if by == "user" {
            None
        } else {
            Some(by.as_i64().unwrap_or(who.id))
        };
        self.withdraw_question_by(who, by_job)
    }

    /// Cancel `root` and every non-terminal descendant the way the
    /// operator's cancel treats a ticket (E:63-73): expire their pending
    /// approvals, set `cancelled` and log `cancelled` with `reason` on each.
    /// Returns the cancelled job ids; the caller aborts their running turns
    /// after the transaction commits.
    pub fn cancel_subtree(&self, root: i64, reason: &str) -> Result<Vec<i64>> {
        self.cancel_subtree_by(root, reason, &json!("platform"))
    }

    pub(crate) fn cancel_subtree_by(&self, root: i64, reason: &str, by: &Value) -> Result<Vec<i64>> {
        let rows = self.all(
            &format!(
                "WITH RECURSIVE sub(id) AS (SELECT ? UNION ALL SELECT j.id FROM jobs j JOIN sub ON j.parent=sub.id)
        SELECT j.id,j.ticket,j.turn FROM jobs j JOIN sub ON j.id=sub.id WHERE j.state NOT IN {END_SQL} ORDER BY j.id"
            ),
            &[&root],
        )?;
        let mut ids = vec![];
        for job in rows {
            let id = int_of(&job, "id");
            self.run(
                "UPDATE approvals SET decision='expired' WHERE job=? AND decision='pending'",
                &[&id],
            )?;
            self.stop_job(who_of(&job), reason, by)?;
            ids.push(id);
        }
        // An already-failed descendant is not stopped twice, but cancellation
        // of its ancestor also closes its route back to execution.
        self.run("WITH RECURSIVE sub(id) AS (SELECT ? UNION ALL SELECT j.id FROM jobs j JOIN sub ON j.parent=sub.id)
            UPDATE receipts SET disposed='parent_ended' WHERE parent IN sub AND delivered_turn IS NULL AND disposed IS NULL", &[&root])?;
        Ok(ids)
    }

    /// `recover()` body (S:77-84); call inside a transaction.
    pub fn recover(&self) -> Result<()> {
        self.run("UPDATE approvals SET decision='expired' WHERE decision='pending'", &[])?;
        let rows = self.all(
            "SELECT j.id,j.ticket,j.turn,t.permission_profile AS ticket_profile FROM jobs j
        JOIN tickets t ON j.ticket=t.id WHERE j.state='running'",
            &[],
        )?;
        for r in rows {
            self.interrupt(who_of(&r), str_of(&r, "ticket_profile"))?;
        }
        Ok(())
    }

    /// `notes(id, pending)` (S:276-283): `{seq, ...payload}`.
    pub fn notes(&self, id: i64, pending: bool) -> Result<Vec<Value>> {
        self.read_notes(id, if pending { " AND consumed_turn IS NULL" } else { "" })
    }

    pub(crate) fn packet_notes(&self, id: i64) -> Result<Vec<Value>> {
        self.read_notes(id, " AND (e.kind!='queue.steering' OR consumed_turn IS NOT NULL)
            AND (json_extract(e.payload,'$.question') IS NULL OR EXISTS(
                SELECT 1 FROM questions a WHERE a.id=json_extract(e.payload,'$.question')
                AND a.state='pending' AND a.holder=m.target))")
    }

    fn read_notes(&self, id: i64, filter: &str) -> Result<Vec<Value>> {
        let sql = format!(
            "SELECT m.seq,e.payload FROM mailbox m JOIN events e ON m.seq=e.seq WHERE m.target=?{filter} ORDER BY m.seq"
        );
        let mut out = vec![];
        for r in self.all(&sql, &[&id])? {
            let mut m = Map::new();
            m.insert("seq".into(), r["seq"].clone());
            if let Value::Object(payload) = serde_json::from_str(str_of(&r, "payload"))? {
                for (k, v) in payload {
                    m.insert(k, v);
                }
            }
            out.push(Value::Object(m));
        }
        Ok(out)
    }

    /// `accept(job, seqs)` body (S:284-301); call inside a transaction.
    pub fn accept(&self, who: Who, seqs: &[i64]) -> Result<()> {
        self.accept_via(who, seqs, "native")
    }

    /// [`accept`](Self::accept) recording how the notes reached the turn
    /// (`native` steering or the collaboration bus `inbox`).
    pub fn accept_via(&self, who: Who, seqs: &[i64], via: &str) -> Result<()> {
        if !self.live(who)? {
            return Ok(());
        }
        let mut accepted = vec![];
        for &seq in seqs {
            let changed = self.run(
                "UPDATE mailbox SET consumed_turn=? WHERE seq=? AND target=? AND consumed_turn IS NULL",
                &[&who.turn, &seq, &who.id],
            )?;
            if changed > 0 {
                if self.run("DELETE FROM follow_queue WHERE job=? AND note_seq=? AND state='steering'", &[&who.id, &seq])? == 1 {
                    // Publish the note in the feed only after actual delivery. The
                    // private mailbox event remains the stable native/bus receipt.
                    self.run("INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256)
                        SELECT ?,ticket,job,?,'note',payload,sha256 FROM events WHERE seq=?", &[&now(), &who.turn, &seq])?;
                }
                accepted.push(seq);
            }
        }
        if !accepted.is_empty() {
            self.log(who, "note.accepted", &json!({"seqs": accepted, "via": via}))?;
        }
        Ok(())
    }

    /// `recordNote(ticket, dest, body, source, key)` (S:220-272).
    pub fn record_note(
        &self,
        ticket: i64,
        dest: Option<&Value>,
        body: Option<&Value>,
        source: Option<&NoteSource>,
        key: Option<&str>,
    ) -> Result<i64> {
        self.record_note_within(ticket, dest, body, source, key, 128)
    }

    /// [`record_note`](Self::record_note) with a caller-chosen automated
    /// mailbox budget (the collaboration bus uses its own, larger budget).
    pub fn record_note_within(
        &self,
        ticket: i64,
        dest: Option<&Value>,
        body: Option<&Value>,
        source: Option<&NoteSource>,
        key: Option<&str>,
        budget: i64,
    ) -> Result<i64> {
        self.record_note_checked(ticket, dest, body, source, key, NoteDelivery { budget, answering: false, steering: false, sender: None })
    }

    pub(crate) fn steering_note(&self, ticket: i64, job: i64, body: &Value) -> Result<i64> {
        self.record_note_checked(ticket, Some(&json!(job)), Some(body), None, None,
            NoteDelivery { budget: 128, answering: false, steering: true, sender: None })
    }

    /// A pending question can outlive an interrupted or draining turn. Its
    /// answer remains deliverable while that job is non-terminal.
    pub fn record_answer_note(&self, ticket: i64, job: i64, body: &str) -> Result<i64> {
        self.record_answer_from(ticket, job, body, None)
    }

    pub(crate) fn record_answer_from(&self, ticket: i64, job: i64, body: &str, sender: Option<String>) -> Result<i64> {
        self.record_note_checked(
            ticket, Some(&json!(job)), Some(&json!(body)), None, None,
            NoteDelivery { budget: 128, answering: true, steering: false, sender },
        )
    }

    fn record_note_checked(
        &self,
        ticket: i64,
        dest: Option<&Value>,
        body: Option<&Value>,
        source: Option<&NoteSource>,
        key: Option<&str>,
        delivery: NoteDelivery,
    ) -> Result<i64> {
        let dest = match p::safe_int(dest) {
            Some(d) if d > 0 && p::valid_text(body, usize::MAX) => d,
            _ => return Err(crate::dispatch::rejected("收件任务或正文无效")),
        };
        let body = body.and_then(Value::as_str).unwrap_or_default();
        let turn = source.map(|s| s.logical);
        if let Some(s) = source {
            let old = self.one(
                "SELECT m.seq,e.payload FROM mailbox m JOIN events e ON e.seq=m.seq
        WHERE m.source=? AND m.source_turn=? AND m.msgkey=?",
                &[&s.who.id, &turn, &key],
            )?;
            if let Some(old) = old {
                let payload: Value = serde_json::from_str(str_of(&old, "payload"))?;
                if p::safe_int(payload.get("job")) != Some(dest)
                    || payload.get("body").and_then(Value::as_str) != Some(body)
                {
                    return Err(crate::dispatch::rejected("同一 SA_NOTE ID 的内容不一致"));
                }
                return Ok(old["seq"].as_i64().unwrap_or_default());
            }
        }
        let receiver = self.one("SELECT * FROM jobs WHERE id=? AND ticket=?", &[&dest, &ticket])?;
        let mut rejection: Option<&str> = None;
        let inbox = receiver.as_ref().is_some_and(|r| {
            if delivery.answering { !p::is_terminal(str_of(r, "state")) }
            else { matches!(str_of(r, "state"), "queued" | "running" | "waiting") }
        });
        if !inbox {
            rejection = Some("目标不属于本工单或已停止收信");
        } else if source.is_some() {
            let n = self.int(
                &format!(
                    "SELECT count(*) AS n FROM mailbox m JOIN jobs j ON j.id=m.target
      WHERE j.ticket=? AND m.source IS NOT NULL AND (NOT EXISTS(SELECT 1 FROM continuous_runs WHERE ticket=?)
      OR (m.consumed_turn IS NULL AND j.state NOT IN {END_SQL}))"
                ),
                &[&ticket, &ticket],
            )?;
            if n >= delivery.budget {
                rejection = Some("自动信箱达到预算");
            }
        }
        if source.is_none()
            && let Some(r) = rejection
        {
            return Err(anyhow!(r));
        }
        let mut payload = Map::new();
        payload.insert("job".into(), json!(dest));
        payload.insert(
            "sender".into(),
            json!(match source {
                Some(s) => format!("{} (#{})", s.agent, s.who.id),
                None => delivery.sender.unwrap_or_else(|| "user".into()),
            }),
        );
        payload.insert("body".into(), json!(body));
        payload.insert("sha256".into(), json!(digest(body)));
        if let Some(k) = key {
            payload.insert("id".into(), json!(k));
        }
        if let Some(r) = rejection {
            payload.insert("reason".into(), json!(r));
        }
        let who = match (source, &receiver) {
            (Some(s), _) => s.who,
            (None, Some(r)) => who_of(r),
            (None, None) => return Err(anyhow!("目标不属于本工单或已停止收信")),
        };
        let kind = if rejection.is_some() { "note.rejected" }
            else if delivery.steering { "queue.steering" } else { "note" };
        let seq = self.log(who, kind, &Value::Object(payload))?;
        let target = if rejection.is_some() { None } else { Some(dest) };
        let source_id = source.map(|s| s.who.id);
        self.run(
            "INSERT INTO mailbox(seq,target,source,source_turn,msgkey) VALUES(?,?,?,?,?)",
            &[&seq, &target, &source_id, &turn, &key],
        )?;
        Ok(seq)
    }

    /// A question survives unrelated turns only when the agent repeats it.
    /// Call in the same transaction as the state change that closes it.
    pub fn withdraw_question(&self, who: Who) -> Result<()> {
        self.withdraw_question_by(who, Some(who.id))
    }

    fn withdraw_question_by(&self, who: Who, by_job: Option<i64>) -> Result<()> {
        if let Some(row) = self.one("SELECT id FROM questions WHERE job=? AND state='pending'", &[&who.id])? {
            let id = int_of(&row, "id");
            self.run("UPDATE questions SET state='withdrawn',parked=0,closed=? WHERE id=?", &[&now(), &id])?;
            self.retire_question_note(id)?;
            self.log(who, "ask.withdrawn", &json!({"id": id}))?;
            self.record_question_resolution(id, by_job)?;
        }
        Ok(())
    }

    /// Platform pauses share the durable question/wake contract with agent asks.
    pub(crate) fn platform_question(&self, who: Who, key: &str, question: &str, options: &[&str]) -> Result<()> {
        self.withdraw_question(who)?;
        let options = json!(options);
        let id = self.insert(
            "INSERT INTO questions(id,ticket,job,turn,msgkey,question,options,origin,parked,asked)
             VALUES(?,?,?,?,?,?,?,'platform',1,?)",
            &[&self.next_request_id()?, &who.ticket, &who.id, &who.turn, &key, &question, &stringify(&options), &now()],
        )?;
        self.log(who, "ask", &json!({"id":id,"key":key,"question":question,"options":options,"origin":"platform"}))?;
        self.run("UPDATE jobs SET state='waiting',ready_after=0 WHERE id=?", &[&who.id])?;
        Ok(())
    }

    pub fn commit_question(&self, who: Who, ask: Option<&Value>, parked: bool) -> Result<()> {
        let pending = self.one("SELECT * FROM questions WHERE job=? AND state='pending'", &[&who.id])?;
        if let (Some(row), Some(ask)) = (&pending, ask) {
            let options: Value = serde_json::from_str(str_of(row, "options"))?;
            if row.get("msgkey") == ask.get("id") && row.get("question") == ask.get("question")
                && options == ask["options"]
            {
                let id = int_of(row, "id");
                self.run("UPDATE questions SET parked=? WHERE id=?", &[&i64::from(parked), &id])?;
                if let Some(holder) = row["holder"].as_i64() {
                    self.forward_if_holder_parked(id, holder)?;
                }
                return Ok(());
            }
        }
        self.withdraw_question(who)?;
        if let Some(ask) = ask {
            let parent = self.one("SELECT p.id,p.state,p.parent,p.agent FROM jobs j JOIN jobs p ON p.id=j.parent WHERE j.id=?", &[&who.id])?;
            let holder = parent.as_ref().map(|p| int_of(p, "id"));
            let id = self.insert(
                "INSERT INTO questions(id,ticket,job,turn,msgkey,question,options,fallback,parked,asked,holder)
                 VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                &[&self.next_request_id()?, &who.ticket, &who.id, &who.turn, &ask["id"].as_str(), &ask["question"].as_str(),
                    &stringify(&ask["options"]), &ask.get("default").and_then(Value::as_str), &i64::from(parked), &now(), &holder],
            )?;
            if let Some(holder) = holder {
                let body = format!("Question #{id} from job #{}: {}\nOptions: {}\nDefault: {}\nAnswer with SA_ANSWER {{\"question\":{id},\"answer\":\"...\"}} or forward it to the user with SA_ESCALATE {{\"question\":{id},\"note\":\"...\"}}.",
                    who.id, ask["question"].as_str().unwrap_or_default(), ask["options"], ask["default"]);
                let seq = self.log(who, "note", &json!({"job":holder,"sender":"platform","body":body,"sha256":digest(&body),"question":id}))?;
                self.run("INSERT INTO mailbox(seq,target) VALUES(?,?)", &[&seq, &holder])?;
                self.run("UPDATE questions SET holder_note=? WHERE id=?", &[&seq, &id])?;
            }
            let mut event = json!({"id":id, "key":ask["id"], "question":ask["question"],
                "options":ask["options"], "default":ask.get("default")});
            if let Some(parent) = &parent {
                event["holder"] = parent["id"].clone();
                event["holder_agent"] = parent["agent"].clone();
                event["holder_root"] = json!(parent["parent"].is_null());
            }
            self.log(who, "ask", &event)?;
            if let Some(parent) = parent {
                let holder = int_of(&parent,"id");
                if p::is_terminal(str_of(&parent,"state")) || str_of(&parent,"state") == "interrupted" {
                    self.escalate_held(holder, "holder_ended", None)?;
                } else {
                    self.forward_if_holder_parked(id, holder)?;
                }
            }
        }
        Ok(())
    }

    /// Failed or cancelled prerequisites, and partial isolated writers, cancel
    /// queued work before admission. A later pass propagates the cancellation
    /// along the dependency chain.
    pub fn skip_dependents(&self) -> Result<()> {
        let rows = self.all(&format!("{} SELECT j.*,n.id AS needs,n.state AS needs_state
            FROM jobs j JOIN effective_deps d ON d.job=j.id JOIN jobs n ON n.id=d.needs
            WHERE j.state='queued' AND n.state IN ('partial','failed','cancelled') AND NOT {} ORDER BY j.id,n.id",
            crate::job::EFFECTIVE_DEPS_SQL, crate::job::PREREQUISITE_SETTLED_SQL), &[])?;
        for row in rows {
            let who = who_of(&row);
            let needs = int_of(&row, "needs");
            let state = str_of(&row, "needs_state");
            let result = format!("前置任务 #{needs} 以「{state}」结束，本任务未执行。");
            if self.run("UPDATE jobs SET state='cancelled',result=? WHERE id=? AND state='queued'", &[&result, &who.id])? > 0 {
                self.escalate_held(who.id, "holder_ended", None)?;
                self.withdraw_question(who)?;
                self.record_cancelled(who, &result, &json!("platform"))?;
                self.log(who, "skipped", &json!({"needs":needs,"state":state}))?;
            }
        }
        Ok(())
    }

    /// `wake()` (E:126-137).
    pub fn wake(&self) -> Result<()> {
        self.wake_with_window(std::time::Duration::from_secs(3))
    }

    pub(crate) fn wake_with_window(&self, window: std::time::Duration) -> Result<()> {
        let settled =
            format!("NOT EXISTS(SELECT 1 FROM jobs c WHERE c.parent=p.id AND c.state NOT IN {END_SQL})");
        self.run(
            &format!(
                "UPDATE jobs AS p SET state='queued',turn=turn+1 WHERE state='waiting' AND (((({settled} AND NOT EXISTS(SELECT 1 FROM bus_waits WHERE owner=p.id))
                    OR EXISTS(SELECT 1 FROM bus_ready_waits WHERE owner=p.id)
                    OR EXISTS(SELECT 1 FROM bus_observations o JOIN receipts r ON r.id=o.receipt
                       WHERE o.owner=p.id AND o.delivered_turn IS NULL
                       AND NOT EXISTS(SELECT 1 FROM bus_grouped_jobs w WHERE w.owner=p.id AND w.job=r.job))
                    OR EXISTS(SELECT 1 FROM receipts r JOIN jobs c ON c.id=r.job
                    WHERE r.parent=p.id AND r.delivered_turn IS NULL AND r.disposed IS NULL AND c.wake_on='complete' AND r.created<=?
                    AND NOT EXISTS(SELECT 1 FROM bus_grouped_jobs WHERE owner=p.id AND job=c.id))) AND NOT EXISTS(SELECT 1 FROM questions a WHERE a.job=p.id AND a.state='pending' AND a.parked=1
                    AND (a.origin='platform' OR NOT EXISTS(SELECT 1 FROM follow_queue_status s WHERE s.job=p.id AND s.delivery_turn=p.turn+1)))) OR EXISTS(SELECT 1 FROM mailbox m JOIN events e ON e.seq=m.seq WHERE m.target=p.id AND m.consumed_turn IS NULL
            AND (NOT EXISTS(SELECT 1 FROM questions a WHERE a.job=p.id AND a.state='pending' AND a.origin='platform' AND a.parked=1)
              OR (m.source IS NULL AND json_extract(e.payload,'$.sender')='user'))))"
            ),
            &[&(now() - window.as_secs_f64())],
        )?;
        for j in self.all(&format!("SELECT p.* FROM jobs p WHERE state='draining' AND {settled}"), &[])? {
            self.run("UPDATE jobs SET state='failed' WHERE id=?", &[&j["id"].as_i64()])?;
            self.escalate_held(int_of(&j,"id"), "holder_ended", None)?;
            self.withdraw_question(who_of(&j))?;
            self.log(who_of(&j), "failed", &j["result"])?;
            if j["parent"].is_null() {
                crate::follow_queue::drain_finished(self, int_of(&j, "ticket"))?;
            }
        }
        Ok(())
    }
}

struct NoteDelivery {
    sender: Option<String>,
    steering: bool,
    budget: i64,
    answering: bool,
}

/// Source of an agent note: the sending job and its logical turn.
pub struct NoteSource {
    pub who: Who,
    pub agent: String,
    pub logical: i64,
}

pub fn str_of<'a>(m: &'a Map<String, Value>, k: &str) -> &'a str {
    m.get(k).and_then(Value::as_str).unwrap_or_default()
}

pub fn int_of(m: &Map<String, Value>, k: &str) -> i64 {
    m.get(k).and_then(Value::as_i64).unwrap_or_default()
}

pub fn opt_int(m: &Map<String, Value>, k: &str) -> Option<i64> {
    m.get(k).and_then(Value::as_i64)
}

pub fn opt_str(m: &Map<String, Value>, k: &str) -> Option<String> {
    m.get(k).and_then(Value::as_str).map(str::to_string)
}

pub fn who_of(m: &Map<String, Value>) -> Who {
    Who {
        ticket: int_of(m, "ticket"),
        id: int_of(m, "id"),
        turn: int_of(m, "turn"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synchronous(db: &Db) -> i64 {
        db.with(|q| q.int("PRAGMA synchronous", &[])).unwrap()
    }

    #[test]
    fn telemetry_commits_are_relaxed_only_for_their_own_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        assert_eq!(synchronous(&db), 2);
        // A table of its own: events need an existing ticket and job.
        db.tx(|q| q.run("CREATE TABLE telemetry_probe(text TEXT NOT NULL)", &[])).unwrap();
        let rows = |db: &Db| db.with(|q| q.int("SELECT count(*) FROM telemetry_probe", &[])).unwrap();

        // Inside the transaction the connection does not force the WAL.
        let inside = db
            .telemetry_tx(|q| {
                q.run("INSERT INTO telemetry_probe VALUES(?)", &[&"片段"])?;
                q.int("PRAGMA synchronous", &[])
            })
            .unwrap();
        assert_eq!(inside, 1);
        assert_eq!(synchronous(&db), 2, "strict durability restored after commit");
        assert_eq!(rows(&db), 1);

        // A failed telemetry transaction rolls back and still restores it.
        let failed: Result<()> = db.telemetry_tx(|q| {
            q.run("INSERT INTO telemetry_probe VALUES(?)", &[&"丢弃"])?;
            Err(anyhow!("stop"))
        });
        assert!(failed.is_err());
        assert_eq!(synchronous(&db), 2, "strict durability restored after rollback");
        assert_eq!(rows(&db), 1);

        // Ordinary transactions never run relaxed.
        assert_eq!(db.tx(|q| q.int("PRAGMA synchronous", &[])).unwrap(), 2);
    }
}

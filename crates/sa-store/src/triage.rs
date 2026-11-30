//! Shared sidebar and notification status, and bounded engine maintenance.

use anyhow::{Result, ensure};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ticket_triage(
    ticket INTEGER PRIMARY KEY REFERENCES tickets,
    last_visited_seq INTEGER, last_visited_at REAL, snoozed_until REAL,
    settled_at REAL, settle_reason TEXT, auto_settle INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS ticket_triage_clock(
    ticket INTEGER PRIMARY KEY REFERENCES tickets,
    snoozed_seq INTEGER, settled_seq INTEGER, consumed_merge INTEGER
);";

pub(crate) fn init_badge_changes(conn: &Connection) -> rusqlite::Result<()> {
    // Keep one revision per ticket. Streaming events use their existing
    // journal sequence, so no trigger runs on the event write path.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ticket_badge_changes(ticket INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS ticket_badge_revision ON ticket_badge_changes(revision);",
    )?;
    for (table, columns, changed) in [
        (
            "jobs",
            "state,turn",
            "OLD.state IS NOT NEW.state OR OLD.turn IS NOT NEW.turn",
        ),
        (
            "ticket_triage",
            "last_visited_seq,snoozed_until,settled_at,settle_reason",
            "OLD.last_visited_seq IS NOT NEW.last_visited_seq OR OLD.snoozed_until IS NOT NEW.snoozed_until
             OR OLD.settled_at IS NOT NEW.settled_at OR OLD.settle_reason IS NOT NEW.settle_reason",
        ),
        (
            "ticket_triage_clock",
            "snoozed_seq,settled_seq",
            "OLD.snoozed_seq IS NOT NEW.snoozed_seq OR OLD.settled_seq IS NOT NEW.settled_seq",
        ),
    ] {
        let update = format!("UPDATE OF {columns} ON {table} WHEN {changed}");
        for (suffix, operation, row) in [
            ("insert", format!("INSERT ON {table}"), "NEW"),
            ("update", update, "NEW"),
            ("delete", format!("DELETE ON {table}"), "OLD"),
        ] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS badge_{table}_{suffix} AFTER {operation}
                 BEGIN
                    INSERT INTO ticket_badge_changes(ticket,revision)
                    VALUES({row}.ticket,(SELECT coalesce(max(revision),0)+1 FROM ticket_badge_changes))
                    ON CONFLICT(ticket) DO UPDATE SET revision=excluded.revision;
                 END;"
            ))?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusCode {
    #[default]
    None,
    DoneUnread,
    PlanReady,
    FailedUnread,
    WaitingBackground,
    Connecting,
    Running,
    Question,
    Approval,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StatusInputs {
    pub approval: bool,
    pub question: bool,
    pub running: bool,
    pub connecting: bool,
    pub waiting_background: bool,
    pub failed_unread: bool,
    pub plan_ready: bool,
    pub done_unread: bool,
}

pub fn resolve_status(input: StatusInputs) -> StatusCode {
    [
        (input.approval, StatusCode::Approval),
        (input.question, StatusCode::Question),
        (input.running, StatusCode::Running),
        (input.connecting, StatusCode::Connecting),
        (input.waiting_background, StatusCode::WaitingBackground),
        (input.failed_unread, StatusCode::FailedUnread),
        (input.plan_ready, StatusCode::PlanReady),
        (input.done_unread, StatusCode::DoneUnread),
    ]
    .into_iter()
    .find_map(|(active, code)| active.then_some(code))
    .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Projection {
    pub status: StatusCode,
    pub unread: bool,
    unread_seq: Option<i64>,
    pub snoozed_until: Option<f64>,
    pub settled_at: Option<f64>,
}

impl Projection {
    pub fn attention(self, state: &str) -> Option<String> {
        let reason = match self.status {
            StatusCode::Approval => "approval",
            StatusCode::Question => "question",
            _ if state == "failed" => "failed",
            _ if state == "partial" => "partial",
            _ => return None,
        };
        Some(reason.into())
    }
}

pub(crate) fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?")?
        .exists([name])
}

const HEAD: &str =
    "coalesce((SELECT seq FROM events e WHERE e.ticket=t.id ORDER BY seq DESC LIMIT 1),0)";
const APPROVAL: &str =
    "EXISTS(SELECT 1 FROM approvals a WHERE a.ticket=t.id AND a.decision='pending')";

// These fragments classify the journal's result events (aliased as e) for
// completion notices, unread projection and snooze wakeups.
const RESULT_KINDS: &str =
    "'reply','turn.pause_failure','done','failed','partial','interrupted','cancelled'";
const RESULT_STATES: &str = "'done','failed','partial','interrupted','cancelled'";
const FAILURE_STATES: &str = "'failed','interrupted'";
const RESULT_STATE: &str = "CASE WHEN e.kind IN ('reply','turn.pause_failure')
    THEN CASE WHEN json_valid(e.payload) THEN json_extract(e.payload,'$.state') END
    ELSE e.kind END";

pub fn completion_rows_sql() -> String {
    // Keep the new rowid range first. An explicit user cancellation stays
    // unread but does not generate a completion card.
    format!(
        "SELECT seq,ticket,job,turn,state FROM (
           SELECT e.seq,e.ticket,e.job,coalesce(e.turn,j.turn) AS turn,{RESULT_STATE} AS state
           FROM events e CROSS JOIN jobs j ON j.id=e.job AND j.ticket=e.ticket
           WHERE e.seq>?1 AND e.seq<=?2 AND j.parent IS NULL AND e.kind IN ({RESULT_KINDS})
         ) WHERE state IN ({RESULT_STATES}) AND state!='cancelled' ORDER BY seq"
    )
}

fn snooze_wake() -> String {
    format!(
        "(EXISTS(SELECT 1 FROM events e WHERE e.ticket=t.id AND e.seq>c.snoozed_seq
            AND e.kind IN ('approval.request','question.escalated','ask')
            AND (e.kind!='ask' OR CASE WHEN json_valid(e.payload) THEN json_extract(e.payload,'$.holder') END IS NULL))
          OR EXISTS(SELECT 1 FROM events e WHERE e.ticket=t.id AND e.job=j.id AND e.seq>c.snoozed_seq
            AND e.kind IN ({RESULT_KINDS}) AND e.kind NOT IN ('delta','native')
            AND ({RESULT_STATE}) IN ({FAILURE_STATES})))"
    )
}

/// Columns shared by history, snapshots and the desktop notification reader.
/// The optional joins let older journals be observed without a writer.
pub(crate) struct ReadSql {
    pub columns: String,
    pub joins: &'static str,
}

impl ReadSql {
    pub fn new(conn: &Connection) -> rusqlite::Result<Self> {
        Self::with_clock(conn, "unixepoch('subsec')")
    }

    fn with_clock(conn: &Connection, clock: &str) -> rusqlite::Result<Self> {
        let durable = has_table(conn, "ticket_triage")?;
        let question = if has_table(conn, "questions")? {
            let holder = conn
                .prepare_cached("SELECT 1 FROM pragma_table_info('questions') WHERE name='holder'")?
                .exists([])?;
            if holder {
                "EXISTS(SELECT 1 FROM questions q WHERE q.ticket=t.id AND q.state='pending' AND q.holder IS NULL)"
            } else {
                "EXISTS(SELECT 1 FROM questions q WHERE q.ticket=t.id AND q.state='pending')"
            }
        } else {
            "0"
        };
        let visit = if durable {
            "coalesce(x.last_visited_seq,0)"
        } else {
            "0"
        };
        let latest = |kind: &str, condition: &str| {
            format!(
                "(SELECT max(seq) FROM events e WHERE e.ticket=t.id AND e.job=j.id
            AND e.kind='{kind}' AND e.kind NOT IN ('delta','native') AND e.seq>{visit} {condition})"
            )
        };
        let terminal = format!("AND ({RESULT_STATE}) IN ({RESULT_STATES})");
        let result_kinds = RESULT_KINDS.split(',').map(|kind| kind.trim_matches('\''));
        let unread = result_kinds
            .clone()
            .chain(["report"])
            .map(|kind| {
                let condition = if kind == "turn.pause_failure" {
                    terminal.as_str()
                } else {
                    ""
                };
                format!("coalesce({},0)", latest(kind, condition))
            })
            .collect::<Vec<_>>()
            .join(",");
        let unread = format!("nullif(max({unread}),0)");
        // One indexed seek per kind keeps the terminal lookup off the raw
        // event sequence even for a large ticket with no recorded result.
        let terminal_seqs = result_kinds
            .map(|kind| {
                let condition = if matches!(kind, "reply" | "turn.pause_failure") {
                    &terminal
                } else {
                    ""
                };
                format!("coalesce({},0)", latest(kind, condition))
            })
            .collect::<Vec<_>>()
            .join(",");
        let result = format!(
            "CASE WHEN j.state IN ({RESULT_STATES}) THEN (
            SELECT {RESULT_STATE} FROM events e WHERE e.seq=nullif(max({terminal_seqs}),0)) END"
        );
        let connecting = "CASE WHEN j.state='running' THEN EXISTS(
            SELECT 1 FROM events a WHERE a.ticket=t.id AND a.job=j.id AND a.kind='turn.admitted'
            AND a.seq=(SELECT max(seq) FROM events WHERE ticket=t.id AND kind='turn.admitted' AND job=j.id)
            AND a.turn=j.turn AND NOT EXISTS(
                SELECT 1 FROM events n WHERE n.ticket=t.id AND n.kind='native' AND n.seq>a.seq
                AND n.job=j.id AND n.turn=j.turn)) ELSE 0 END";
        let mut waiting_children = "EXISTS(SELECT 1 FROM jobs child WHERE child.ticket=t.id
            AND child.parent=j.id AND child.state NOT IN ('done','partial','failed','cancelled'))"
            .to_owned();
        if has_table(conn, "receipts")? {
            waiting_children.push_str(
                " OR EXISTS(SELECT 1 FROM receipts r WHERE r.parent=j.id
                AND r.delivered_turn IS NULL AND r.disposed IS NULL)",
            );
        }
        let waiting_children =
            format!("j.state='draining' OR (j.state='waiting' AND ({waiting_children}))");
        let (snooze, settle, joins) = if durable {
            let wake = snooze_wake();
            (
                format!(
                    "CASE WHEN x.snoozed_until>{clock} AND NOT {wake} THEN x.snoozed_until END"
                ),
                format!(
                    "CASE WHEN x.settled_at IS NOT NULL AND c.settled_seq={HEAD} THEN x.settled_at END"
                ),
                "LEFT JOIN ticket_triage x ON x.ticket=t.id LEFT JOIN ticket_triage_clock c ON c.ticket=t.id",
            )
        } else {
            ("NULL".into(), "NULL".into(), "")
        };
        Ok(Self {
            columns: format!(
                "{APPROVAL},{question},({connecting}),({waiting_children}),{result},{unread},{snooze},{settle}"
            ),
            joins,
        })
    }

    pub fn project(row: &Row<'_>, offset: usize, state: &str) -> rusqlite::Result<Projection> {
        let connecting: bool = row.get(offset + 2)?;
        let unread_seq: Option<i64> = row.get(offset + 5)?;
        let unread = unread_seq.is_some();
        let result: Option<String> = row.get(offset + 4)?;
        // Older replies/reports may omit a terminal outcome. In that case the
        // current root state supplies the result.
        let unread_result = unread && result.as_deref().is_none_or(|result| result == state);
        let status = resolve_status(StatusInputs {
            approval: row.get(offset)?,
            question: row.get(offset + 1)?,
            running: state == "running" && !connecting,
            connecting,
            waiting_background: row.get(offset + 3)?,
            failed_unread: unread_result && matches!(state, "failed" | "interrupted"),
            // A studio plan is a checklist and has no awaiting-start state.
            plan_ready: false,
            done_unread: unread_result && matches!(state, "done" | "partial" | "cancelled"),
        });
        Ok(Projection {
            status,
            unread,
            unread_seq,
            snoozed_until: row.get(offset + 6)?,
            settled_at: row.get(offset + 7)?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TicketBadge {
    pub ticket: i64,
    pub status: StatusCode,
    pub unread_seq: Option<i64>,
    pub snoozed_until: Option<f64>,
}

/// `None` indicates a journal opened before durable triage was installed.
/// A supplied ticket set is projected through ticket and root-job lookups.
pub fn read_badges(
    conn: &Connection,
    at: f64,
    tickets: Option<&BTreeSet<i64>>,
) -> rusqlite::Result<Option<Vec<TicketBadge>>> {
    if !has_table(conn, "ticket_triage")? {
        return Ok(None);
    }
    let read = ReadSql::with_clock(conn, "?1")?;
    let ids = tickets.map(|tickets| serde_json::json!(tickets).to_string());
    let (from, parameters): (_, &[&dyn rusqlite::ToSql]) = if let Some(ids) = &ids {
        (
            "json_each(?2) ids CROSS JOIN tickets t ON t.id=ids.value",
            &[&at, ids],
        )
    } else {
        ("tickets t", &[&at])
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT t.id,j.state,{} FROM {from} JOIN jobs j ON j.ticket=t.id AND j.parent IS NULL {}",
        read.columns, read.joins
    ))?;
    stmt.query_map(parameters, |row| {
        let state: String = row.get(1)?;
        let triage = ReadSql::project(row, 2, &state)?;
        Ok(TicketBadge {
            ticket: row.get(0)?,
            status: triage.status,
            unread_seq: triage.unread_seq,
            snoozed_until: triage.snoozed_until,
        })
    })?
    .collect::<rusqlite::Result<Vec<_>>>()
    .map(Some)
}

pub fn badge_revision(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    if !has_table(conn, "ticket_badge_changes")? {
        return Ok(None);
    }
    conn.query_row(
        "SELECT coalesce(max(revision),0) FROM ticket_badge_changes",
        [],
        |row| row.get(0),
    )
    .map(Some)
}

pub fn changed_badge_tickets(
    conn: &Connection,
    previous_head: i64,
    head: i64,
    previous_revision: i64,
    connecting: &BTreeSet<i64>,
) -> rusqlite::Result<BTreeSet<i64>> {
    let mut changed = conn
        .prepare_cached("SELECT ticket FROM ticket_badge_changes WHERE revision>?1")?
        .query_map([previous_revision], |row| row.get(0))?
        .collect::<rusqlite::Result<BTreeSet<i64>>>()?;
    if previous_head < head {
        let mut events = conn.prepare_cached(
            "SELECT DISTINCT ticket FROM events WHERE seq>?1 AND seq<=?2 AND kind NOT IN ('native','delta')",
        )?;
        for ticket in events.query_map([previous_head, head], |row| row.get(0))? {
            changed.insert(ticket?);
        }
        if !connecting.is_empty() {
            let mut first_frames = conn.prepare_cached(
                "SELECT j.ticket FROM json_each(?1) ids
                 CROSS JOIN jobs j ON j.ticket=ids.value AND j.parent IS NULL
                 WHERE EXISTS(SELECT 1 FROM events e WHERE e.ticket=j.ticket AND e.kind='native'
                     AND e.seq>?2 AND e.seq<=?3 AND e.job=j.id AND e.turn=j.turn)",
            )?;
            let ids = serde_json::json!(connecting).to_string();
            for ticket in
                first_frames.query_map(params![ids, previous_head, head], |row| row.get(0))?
            {
                changed.insert(ticket?);
            }
        }
    }
    Ok(changed)
}

fn ensure_ticket(conn: &Connection, ticket: i64) -> Result<()> {
    ensure!(
        conn.prepare_cached("SELECT 1 FROM tickets WHERE id=?")?
            .exists([ticket])?,
        "ticket_not_found"
    );
    Ok(())
}

/// Store only events up to the supplied cursor and never regress on a late visit.
pub fn visit(conn: &Connection, ticket: i64, seq: i64, now: f64) -> Result<()> {
    ensure!(seq >= 0, "invalid_visit_sequence");
    ensure_ticket(conn, ticket)?;
    conn.execute(
        "INSERT INTO ticket_triage(ticket,last_visited_seq,last_visited_at)
         VALUES(?1,coalesce((SELECT max(seq) FROM events WHERE ticket=?1 AND seq<=?2),0),?3)
         ON CONFLICT(ticket) DO UPDATE SET last_visited_seq=excluded.last_visited_seq,
            last_visited_at=excluded.last_visited_at
         WHERE excluded.last_visited_seq>=coalesce(ticket_triage.last_visited_seq,0)",
        params![ticket, seq, now],
    )?;
    Ok(())
}

/// Run in the engine transaction that handles the host action.
pub fn snooze(conn: &Connection, ticket: i64, until: Option<f64>, now: f64) -> Result<()> {
    ensure!(
        until.is_none_or(|t| t.is_finite() && t > now),
        "invalid_snooze_until"
    );
    ensure_ticket(conn, ticket)?;
    conn.execute(
        "INSERT INTO ticket_triage(ticket,snoozed_until) VALUES(?1,?2)
         ON CONFLICT(ticket) DO UPDATE SET snoozed_until=excluded.snoozed_until",
        params![ticket, until],
    )?;
    if until.is_some() {
        conn.execute(
            "INSERT INTO ticket_triage_clock(ticket,snoozed_seq)
             VALUES(?1,coalesce((SELECT max(seq) FROM events WHERE ticket=?1),0))
             ON CONFLICT(ticket) DO UPDATE SET snoozed_seq=excluded.snoozed_seq",
            [ticket],
        )?;
    }
    Ok(())
}

pub fn set_auto_settle(conn: &Connection, ticket: i64, on: bool) -> Result<()> {
    ensure_ticket(conn, ticket)?;
    conn.execute(
        "INSERT INTO ticket_triage(ticket,auto_settle) VALUES(?1,?2)
         ON CONFLICT(ticket) DO UPDATE SET auto_settle=excluded.auto_settle",
        params![ticket, on],
    )?;
    Ok(())
}

/// The scheduler advances this cursor even past ineligible tickets, and wraps
/// at the end so historical PR observations and expired snoozes are revisited.
pub fn maintain_slice(conn: &Connection, after: i64, limit: u32, now: f64) -> Result<i64> {
    let ids = conn
        .prepare_cached("SELECT id FROM tickets WHERE id>?1 ORDER BY id LIMIT ?2")?
        .query_map(params![after, limit], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let wake = snooze_wake();
    let candidates = format!(
        "SELECT x.settled_at IS NOT NULL, c.settled_seq=?2,
            x.snoozed_until IS NOT NULL AND (x.snoozed_until<=?3 OR {wake}),
            j.state IN ('done','partial','failed','cancelled') AND coalesce(x.auto_settle,1)<>0
                AND NOT ({APPROVAL})
                AND NOT EXISTS(SELECT 1 FROM questions q WHERE q.ticket=t.id AND q.state='pending')
                AND NOT EXISTS(SELECT 1 FROM jobs active WHERE active.ticket=t.id
                    AND active.state NOT IN ('done','partial','failed','cancelled'))
                AND NOT EXISTS(SELECT 1 FROM follow_queue f WHERE f.job=j.id)
                AND NOT EXISTS(SELECT 1 FROM jobs owner JOIN receipts r ON r.parent=owner.id
                    WHERE owner.ticket=t.id AND r.delivered_turn IS NULL AND r.disposed IS NULL)
                AND NOT EXISTS(SELECT 1 FROM jobs owner JOIN receipts r ON r.parent=owner.id
                    WHERE owner.ticket=t.id AND r.delivered_turn IS NOT NULL AND r.disposed IS NULL AND r.committed IS NULL)
                AND NOT EXISTS(SELECT 1 FROM jobs owner JOIN mailbox m ON m.target=owner.id
                    WHERE owner.ticket=t.id AND m.consumed_turn IS NULL)
                AND NOT EXISTS(SELECT 1 FROM jobs owner JOIN bus_waits w ON w.owner=owner.id
                    WHERE owner.ticket=t.id AND w.delivered_turn IS NULL)
                AND NOT EXISTS(SELECT 1 FROM jobs owner JOIN bus_observations o ON o.owner=owner.id
                    WHERE owner.ticket=t.id AND o.committed IS NULL)
                AND NOT EXISTS(SELECT 1 FROM jobs owner JOIN integration_queue i ON i.job=owner.id
                    WHERE owner.ticket=t.id AND i.state NOT IN ('merged','cancelled')),
            j.state IN ('done','partial') AND coalesce((SELECT ts FROM events WHERE seq=?2),t.created)<=?3-604800,
            (SELECT max(o.id) FROM jobs k
             JOIN scm_bindings b ON b.job=k.id
             JOIN scm_observations o ON o.id=(SELECT max(id) FROM scm_observations
                                             WHERE job=b.job AND url=b.url)
             WHERE k.ticket=t.id AND o.id>coalesce(c.consumed_merge,0)
             AND json_extract(o.summary,'$.state')='MERGED')
         FROM tickets t JOIN jobs j ON j.ticket=t.id AND j.parent IS NULL
         LEFT JOIN ticket_triage x ON x.ticket=t.id LEFT JOIN ticket_triage_clock c ON c.ticket=t.id
         WHERE t.id=?1"
    );
    let mut select = conn.prepare_cached(&candidates)?;
    for &ticket in &ids {
        let head: i64 = conn.query_row(
            "SELECT coalesce(max(seq),0) FROM events WHERE ticket=?",
            [ticket],
            |row| row.get(0),
        )?;
        let mut rows = select.query(params![ticket, head, now])?;
        let Some(row) = rows.next()? else { continue };
        let settled: bool = row.get(0)?;
        let unchanged: Option<bool> = row.get(1)?;
        let wake: bool = row.get(2)?;
        let eligible: bool = row.get(3)?;
        let quiet: bool = row.get(4)?;
        let merged: Option<i64> = row.get(5)?;
        if wake {
            conn.execute(
                "UPDATE ticket_triage SET snoozed_until=NULL WHERE ticket=?",
                [ticket],
            )?;
        }
        if settled {
            if unchanged != Some(true) {
                conn.execute(
                    "UPDATE ticket_triage SET settled_at=NULL,settle_reason=NULL WHERE ticket=?",
                    [ticket],
                )?;
            }
            continue;
        }
        if eligible && (quiet || merged.is_some()) {
            let reason = if merged.is_some() {
                "pr_merged"
            } else {
                "quiet_7d"
            };
            conn.execute(
                "INSERT INTO ticket_triage(ticket,settled_at,settle_reason) VALUES(?1,?2,?3)
                 ON CONFLICT(ticket) DO UPDATE SET settled_at=excluded.settled_at,settle_reason=excluded.settle_reason",
                params![ticket, now, reason],
            )?;
            conn.execute(
                "INSERT INTO ticket_triage_clock(ticket,settled_seq,consumed_merge) VALUES(?1,?2,?3)
                 ON CONFLICT(ticket) DO UPDATE SET settled_seq=excluded.settled_seq,
                    consumed_merge=coalesce(excluded.consumed_merge,ticket_triage_clock.consumed_merge)",
                params![ticket, head, merged],
            )?;
        }
    }
    Ok(ids.last().copied().unwrap_or(0))
}

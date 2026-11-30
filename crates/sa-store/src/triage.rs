//! Shared sidebar and notification status, and bounded engine maintenance.

use anyhow::{Result, ensure};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};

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
const WAKE: &str = "EXISTS(SELECT 1 FROM events e WHERE e.ticket=t.id AND e.seq>c.snoozed_seq
    AND e.kind IN ('approval.request','question.escalated','ask','failed','reply')
    AND (e.kind IN ('approval.request','question.escalated')
      OR (e.kind='failed' AND e.job=j.id)
      OR (e.kind='reply' AND e.job=j.id AND j.state='failed'
          AND CASE WHEN json_valid(e.payload) THEN json_extract(e.payload,'$.state') END='failed')
      OR (e.kind='ask' AND CASE WHEN json_valid(e.payload) THEN json_extract(e.payload,'$.holder') END IS NULL)))";

/// Columns shared by history, snapshots and the desktop notification reader.
/// The optional joins let older journals be observed without a writer.
pub(crate) struct ReadSql {
    pub columns: String,
    pub joins: &'static str,
}

impl ReadSql {
    pub fn new(conn: &Connection) -> rusqlite::Result<Self> {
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
        let latest = |kind| {
            format!(
                "(SELECT max(seq) FROM events e WHERE e.ticket=t.id AND e.job=j.id
            AND e.kind='{kind}' AND e.kind NOT IN ('delta','native') AND e.seq>{visit})"
            )
        };
        let unread = ["reply", "report", "failed", "done", "partial", "cancelled"]
            .map(|kind| format!("coalesce({},0)", latest(kind)))
            .join(",");
        let unread = format!("nullif(max({unread}),0)");
        let failed = format!("{} IS NOT NULL", latest("failed"));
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
        let waiting_children = format!("j.state='waiting' AND ({waiting_children})");
        let (snooze, settle, joins) = if durable {
            (
                format!(
                    "CASE WHEN x.snoozed_until>unixepoch('subsec') AND NOT ({WAKE}) THEN x.snoozed_until END"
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
                "{APPROVAL},{question},({connecting}),({waiting_children}),{failed},{unread},{snooze},{settle}"
            ),
            joins,
        })
    }

    pub fn project(row: &Row<'_>, offset: usize, state: &str) -> rusqlite::Result<Projection> {
        let connecting: bool = row.get(offset + 2)?;
        let unread_seq: Option<i64> = row.get(offset + 5)?;
        let unread = unread_seq.is_some();
        let status = resolve_status(StatusInputs {
            approval: row.get(offset)?,
            question: row.get(offset + 1)?,
            running: state == "running" && !connecting,
            connecting,
            waiting_background: row.get(offset + 3)?,
            failed_unread: row.get(offset + 4)? || (state == "failed" && unread),
            // A studio plan is a checklist and has no awaiting-start state.
            plan_ready: false,
            done_unread: unread,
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
    pub snoozed: bool,
}

/// `None` indicates a journal opened before durable triage was installed.
pub fn read_badges(conn: &Connection) -> rusqlite::Result<Option<Vec<TicketBadge>>> {
    if !has_table(conn, "ticket_triage")? {
        return Ok(None);
    }
    let read = ReadSql::new(conn)?;
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT t.id,j.state,{} FROM tickets t JOIN jobs j ON j.ticket=t.id AND j.parent IS NULL {}",
        read.columns, read.joins
    ))?;
    stmt.query_map([], |row| {
        let state: String = row.get(1)?;
        let triage = ReadSql::project(row, 2, &state)?;
        Ok(TicketBadge {
            ticket: row.get(0)?,
            status: triage.status,
            unread_seq: triage.unread_seq,
            snoozed: triage.snoozed_until.is_some(),
        })
    })?
    .collect::<rusqlite::Result<Vec<_>>>()
    .map(Some)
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
    let candidates = format!(
        "SELECT {HEAD}, x.settled_at IS NOT NULL, c.settled_seq=?2,
            x.snoozed_until IS NOT NULL AND (x.snoozed_until<=?3 OR {WAKE}),
            coalesce(x.auto_settle,1)<>0
                AND NOT ({APPROVAL})
                AND NOT EXISTS(SELECT 1 FROM questions q WHERE q.ticket=t.id AND q.state='pending')
                AND NOT EXISTS(SELECT 1 FROM jobs active WHERE active.ticket=t.id
                    AND active.state IN ('running','draining'))
                AND NOT EXISTS(SELECT 1 FROM follow_queue f WHERE f.job=j.id),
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
        let settled: bool = row.get(1)?;
        let unchanged: Option<bool> = row.get(2)?;
        let wake: bool = row.get(3)?;
        let eligible: bool = row.get(4)?;
        let quiet: bool = row.get(5)?;
        let merged: Option<i64> = row.get(6)?;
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

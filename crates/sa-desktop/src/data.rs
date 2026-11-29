//! Read-only data sources behind the observer UI.
//!
//! A source is created and used only on the background worker thread, so it
//! does not need to be `Send` or `Sync` (the SQLite-backed `Store` is neither
//! guaranteed to be).

use anyhow::{Result, bail};
use sa_store::{DB_FILE, JobsPage, Snapshot, Store, TicketSummary};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub trait DataSource {
    fn question_cards(&self, _ticket: i64) -> Result<crate::conversation::question_cards::Cards> {
        Ok(Default::default())
    }

    /// Short description shown in the sidebar footer.
    fn label(&self) -> String;
    /// Sidebar history, newest first.
    fn history(&mut self, q: &str) -> Result<Vec<TicketSummary>>;
    /// Ticket snapshot; `after == 0` loads the latest events.
    fn snapshot(&mut self, ticket: i64, after: i64) -> Result<Snapshot>;
    /// Like `snapshot`, but a source with a long history may stop replaying
    /// it after `budget` and return a `loading` snapshot instead (see
    /// `Store::snapshot_within`). Sources without a replay load in full.
    fn snapshot_within(&mut self, ticket: i64, after: i64, budget: Duration) -> Result<Snapshot> {
        let _ = budget;
        self.snapshot(ticket, after)
    }
    /// Collaboration jobs, newest first, 80 per page.
    fn jobs_page(&mut self, ticket: i64, before: Option<i64>) -> Result<JobsPage>;
    /// A value that changes when the underlying data does, or `None` when the
    /// source cannot tell cheaply (it is then read on a fixed cadence).
    fn version(&mut self) -> Option<i64> {
        None
    }
}

/// Opens a source on the worker thread. Called again after failures.
pub type Opener = Box<dyn Fn() -> Result<Box<dyn DataSource>> + Send>;

/// The ticket journal, opened read-only next to the running scheduler.
pub struct StoreSource {
    store: Store,
    routed_questions: Option<rusqlite::Connection>,
    _reader_lock: Option<File>,
    dir: PathBuf,
}

impl StoreSource {
    pub fn open(dir: &Path) -> Result<Self> {
        let db = dir.join(DB_FILE);
        if !db.is_file() {
            bail!("未找到工单数据库：{}", db.display());
        }
        let reader_lock = sa_store::journal::lock_journal_reader(dir)?;
        let store = Store::open_read_only(dir)
            .map_err(|e| anyhow::anyhow!("无法以只读方式打开工单数据库：{e:#}"))?;
        let conn = rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(1))?;
        let routed = conn.prepare("SELECT 1 FROM pragma_table_info('questions') WHERE name='holder_note'")?.exists([])?;
        Ok(Self {
            store,
            routed_questions: routed.then_some(conn),
            _reader_lock: reader_lock,
            dir: dir.to_path_buf(),
        })
    }

    // Read the three new decision kinds up to the store snapshot's cursor.
    // The shared v2 feed reader filters event kinds before applying its page limit.
    fn routed_snapshot(&self, mut snap: Snapshot, after: i64) -> Result<Snapshot> {
        let Some(conn) = &self.routed_questions else { return Ok(snap) };
        if snap.ticket.attention.as_deref() == Some("question") && !conn.prepare_cached(
            "SELECT 1 FROM questions WHERE ticket=? AND state='pending' AND holder IS NULL LIMIT 1")?.exists([snap.ticket.id])? {
            snap.ticket.attention = matches!(snap.ticket.state.as_str(),"failed" | "partial").then(|| snap.ticket.state.clone());
        }
        let order = if after == 0 { "DESC" } else { "ASC" };
        let mut stmt = conn.prepare_cached(&format!("SELECT e.seq,e.kind,e.ts,e.job,e.turn,j.agent,e.payload
            FROM events e INDEXED BY events_ticket_kind LEFT JOIN jobs j ON j.id=e.job
            WHERE e.ticket=?1 AND e.seq>?2 AND e.seq<=?3 AND e.kind IN ('answer.rejected','job.cancelled','question.escalated')
            ORDER BY e.seq {order} LIMIT 180"))?;
        let mut extra = stmt.query([snap.ticket.id,after,snap.cursor])?;
        while let Some(row) = extra.next()? {
            snap.events.push(sa_store::EventView { seq:row.get(0)?,kind:row.get(1)?,ts:row.get(2)?,
                job:row.get(3)?,turn:row.get(4)?,agent:row.get(5)?,payload:serde_json::from_str(row.get_ref(6)?.as_str()?)? });
        }
        snap.events.sort_by_key(|e| e.seq);
        snap.events.dedup_by_key(|e| e.seq);
        if snap.events.len() >= 180 {
            if after == 0 {
                snap.events.drain(..snap.events.len()-180);
            } else {
                snap.events.truncate(180);
                snap.cursor = snap.events[179].seq;
            }
        }
        Ok(snap)
    }

    pub fn opener(dir: PathBuf) -> Opener {
        Box::new(move || Ok(Box::new(StoreSource::open(&dir)?) as Box<dyn DataSource>))
    }
}

impl DataSource for StoreSource {
    fn label(&self) -> String {
        format!("只读连接 · {}", self.dir.join(DB_FILE).display())
    }

    fn history(&mut self, q: &str) -> Result<Vec<TicketSummary>> {
        let mut rows = self.store.history(q)?;
        if let Some(conn) = &self.routed_questions && rows.iter().any(|r| r.attention.as_deref() == Some("question")) {
            let mut stmt = conn.prepare_cached("SELECT DISTINCT ticket FROM questions WHERE state='pending' AND holder IS NULL")?;
            let human = stmt.query_map([], |r| r.get::<_,i64>(0))?.collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
            for row in &mut rows {
                if row.attention.as_deref() == Some("question") && !human.contains(&row.id) {
                    row.attention = matches!(row.state.as_str(),"failed" | "partial").then(|| row.state.clone());
                }
            }
        }
        Ok(rows)
    }

    fn snapshot(&mut self, ticket: i64, after: i64) -> Result<Snapshot> {
        let snap = self.store.snapshot(ticket, after)?;
        self.routed_snapshot(snap, after)
    }

    fn snapshot_within(&mut self, ticket: i64, after: i64, budget: Duration) -> Result<Snapshot> {
        let snap = self.store.snapshot_within(ticket, after, budget)?;
        self.routed_snapshot(snap, after)
    }

    fn jobs_page(&mut self, ticket: i64, before: Option<i64>) -> Result<JobsPage> {
        self.store.jobs_page(ticket, before)
    }

    fn question_cards(&self, ticket: i64) -> Result<crate::conversation::question_cards::Cards> {
        self.routed_questions.as_ref().map(|conn| crate::conversation::question_cards::read(conn,ticket)).transpose().map(Option::unwrap_or_default)
    }

    fn version(&mut self) -> Option<i64> {
        self.store.data_version().ok()
    }
}

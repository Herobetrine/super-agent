//! Opportunistic maintenance on the engine writer.

use crate::db::{Db, now};
use sa_store::{search, title, triage};
use std::time::{Duration, Instant};

pub(crate) struct Maintenance {
    ticket_cursor: i64,
    next_triage: Option<Instant>,
    next_search: Option<Instant>,
}

impl Maintenance {
    pub fn new(started: Instant) -> Self {
        let first = Some(started + Duration::from_secs(1));
        Self {
            ticket_cursor: 0,
            next_triage: first,
            next_search: first,
        }
    }

    pub fn pass(&mut self, db: &Db, tick: Instant) -> anyhow::Result<()> {
        let search_due = self.next_search.is_none_or(|next| next <= tick);
        let triage_due = self.next_triage.is_none_or(|next| next <= tick);
        if search_due {
            self.next_search = Some(tick + Duration::from_secs(1));
            let ready = db.try_with(|q| Ok(!search::needs_backfill(q.conn())?))?;
            let completed = match ready {
                Some(false) => db.try_background_tx(|q| {
                    search::backfill_slice(q.conn(), search::SLICE_EVENTS)
                })?,
                _ => None,
            };
            let delay = if completed.is_some_and(|slice| slice.events != 0 || slice.tickets != 0) {
                Duration::from_millis(160)
            } else {
                Duration::from_secs(1)
            };
            self.next_search = Some(tick + delay);
        }
        if triage_due {
            self.next_triage = Some(tick + Duration::from_millis(250));
            if let Some(cursor) = db.try_background_tx(|q| {
                triage::maintain_slice(q.conn(), self.ticket_cursor, 64, now())
            })? {
                self.ticket_cursor = cursor;
                if cursor == 0 {
                    self.next_triage = Some(tick + Duration::from_secs(2));
                }
            }
        }
        Ok(())
    }
}

impl crate::Engine {
    pub fn ticket_visited(&self, ticket: i64, seq: i64) -> anyhow::Result<()> {
        self.db()
            .tx(|q| triage::visit(q.conn(), ticket, seq, now()))
    }

    pub fn snooze(&self, ticket: i64, until: Option<f64>) -> anyhow::Result<()> {
        self.db()
            .tx(|q| triage::snooze(q.conn(), ticket, until, now()))
    }

    pub fn set_auto_settle(&self, ticket: i64, on: bool) -> anyhow::Result<()> {
        self.db()
            .tx(|q| triage::set_auto_settle(q.conn(), ticket, on))
    }

    pub fn automatic_titles_enabled(&self) -> anyhow::Result<bool> {
        self.db()
            .with(|q| Ok(title::automatic_titles_enabled(q.conn())?))
    }

    pub fn set_automatic_titles(&self, on: bool) -> anyhow::Result<()> {
        self.db()
            .tx(|q| Ok(title::set_automatic_titles(q.conn(), on)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, EngineOptions, db::Q};
    use sa_store::{StatusCode, Store};

    const NOW: f64 = 1_000_000.0;

    fn root(q: &Q<'_>, id: i64, state: &str, ts: f64) -> anyhow::Result<()> {
        q.run(
            "INSERT INTO tickets(id,goal,cwd,writes,lead,created) VALUES(?1,'Inspect triage','.',0,'codex',?2)",
            &[&id, &ts],
        )?;
        q.run(
            "INSERT INTO jobs(id,ticket,agent,body,writing,depth,state) VALUES(?1,?1,'codex','root',0,0,?2)",
            &[&id, &state],
        )?;
        q.run(
            "INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256) VALUES(?1,?2,?2,1,'reply','{}','')",
            &[&ts, &id],
        )?;
        Ok(())
    }

    #[test]
    fn triage_settles_only_eligible_tickets_and_activity_unsettles() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::open(dir.path(), vec![], EngineOptions::default())?;
        let db = engine.db();
        db.tx(|q| {
            for id in 1..=8 {
                root(q, id, if id == 2 { "partial" } else { "done" }, NOW - 604_800.0)?;
            }
            root(q, 9, "done", NOW - 10.0)?;
            q.conn().execute_batch(
                "INSERT INTO approvals(id,ticket,job,turn,action) VALUES(1,3,3,1,'test');
                 INSERT INTO questions(ticket,job,turn,msgkey,question,asked) VALUES(4,4,1,'test','Held?',0);
                 UPDATE questions SET holder=4;
                 INSERT INTO jobs(id,ticket,parent,agent,body,writing,depth,state)
                  VALUES(20,5,5,'codex','child',0,1,'running');
                 INSERT INTO follow_queue(ticket,job,position,body,manifest,resume,state)
                  VALUES(6,6,1,'continue','[]',0,'queued');
                 INSERT INTO scm_bindings(job,url) VALUES(9,'https://github.com/a/b/pull/1');
                 INSERT INTO scm_observations(job,url,head,digest,summary,created)
                  VALUES(9,'https://github.com/a/b/pull/1','head','digest','{\"state\":\"MERGED\"}',999999);",
            )?;
            Ok(())
        })?;
        engine.set_auto_settle(7, false)?;
        db.with(|q| {
            q.run("UPDATE events SET ts=ts+1 WHERE ticket=8", &[])?;
            Ok(())
        })?;
        // No processing occurred in Engine::open.
        assert_eq!(
            db.with(|q| q.int(
                "SELECT count(*) FROM ticket_triage WHERE settled_at IS NOT NULL",
                &[]
            ))?,
            0
        );
        for after in [0, 4, 8] {
            db.tx(|q| triage::maintain_slice(q.conn(), after, 4, NOW))?;
        }
        let settled = db.with(|q| q.all(
            "SELECT ticket,settle_reason FROM ticket_triage WHERE settled_at IS NOT NULL ORDER BY ticket",
            &[],
        ))?;
        let reasons: Vec<_> = settled
            .iter()
            .map(|r| {
                (
                    r["ticket"].as_i64().unwrap(),
                    r["settle_reason"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            reasons,
            [(1, "quiet_7d"), (2, "quiet_7d"), (9, "pr_merged")]
        );
        db.tx(|q| {
            q.run(
                "INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256)
                 VALUES(?1,1,1,1,'delta','null',''),(?1,9,9,1,'note','null','')",
                &[&NOW],
            )?;
            Ok(())
        })?;
        let store = Store::open_read_only(dir.path())?;
        for row in store
            .history("")?
            .iter()
            .filter(|row| [1, 9].contains(&row.id))
        {
            assert!(row.settled_at.is_none());
        }
        for _ in 0..2 {
            db.tx(|q| triage::maintain_slice(q.conn(), 0, 64, NOW))?;
        }
        assert_eq!(
            db.with(|q| q.int(
                "SELECT count(*) FROM ticket_triage WHERE settled_at IS NOT NULL",
                &[]
            ))?,
            1
        );
        Ok(())
    }

    #[test]
    fn triage_background_clears_snoozes_and_advances_the_search_cursor() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::open(dir.path(), vec![], EngineOptions::default())?;
        let db = engine.db();
        db.tx(|q| {
            root(q, 1, "done", now())?;
            root(q, 2, "failed", now())?;
            Ok(())
        })?;
        for ticket in [1, 2] {
            engine.snooze(ticket, Some(now() + 300.0))?;
        }
        db.tx(|q| {
            q.run("INSERT INTO questions(ticket,job,turn,msgkey,question,asked) VALUES(1,1,1,'test','Question?',?1)", &[&now()])?;
            q.run(
                "INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256)
                 VALUES(?1,1,1,1,'ask','{\"question\":\"Question?\"}',''),
                       (?1,2,2,1,'failed','null','')", &[&now()],
            )?;
            Ok(())
        })?;
        let started = Instant::now();
        let mut maintenance = Maintenance::new(started);
        let store = Store::open_read_only(dir.path())?;
        maintenance.pass(db, started)?;
        assert_eq!(store.search_status()?.indexed_seq, 0);
        maintenance.pass(db, started + Duration::from_secs(1))?;
        assert_eq!(store.search_status()?.indexed_seq, 4);
        assert_eq!(
            db.with(|q| q.int(
                "SELECT count(*) FROM ticket_triage WHERE snoozed_until IS NOT NULL",
                &[]
            ))?,
            0
        );
        let rows = store.history("")?;
        assert_eq!(rows[0].status, StatusCode::FailedUnread);
        assert_eq!(rows[1].status, StatusCode::Question);
        Ok(())
    }

    #[test]
    fn triage_merged_child_pr_waits_for_the_root_and_pending_receipts() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::open(dir.path(), vec![], EngineOptions::default())?;
        let db = engine.db();
        db.tx(|q| {
            root(q, 1, "queued", NOW)?;
            q.conn().execute_batch(
                "UPDATE jobs SET ready_after=1000010 WHERE id=1;
                 INSERT INTO jobs(id,ticket,parent,agent,body,writing,depth,state)
                    VALUES(2,1,1,'codex','child',0,1,'done');
                 INSERT INTO scm_bindings(job,url) VALUES(2,'https://github.com/a/b/pull/1');
                 INSERT INTO scm_observations(job,url,head,digest,summary,created)
                    VALUES(2,'https://github.com/a/b/pull/1','head','digest','{\"state\":\"MERGED\"}',999999);",
            )?;
            Ok(())
        })?;
        let settle = || {
            db.tx(|q| {
                triage::maintain_slice(q.conn(), 0, 64, NOW)?;
                q.int(
                    "SELECT count(*) FROM ticket_triage WHERE settled_at IS NOT NULL",
                    &[],
                )
            })
        };
        assert_eq!(settle()?, 0, "queued root in backoff");
        db.tx(|q| {
            q.conn().execute_batch(
                "UPDATE jobs SET state='done' WHERE id=1;
                 INSERT INTO receipts(ticket,parent,job,turn,state,created) VALUES(1,1,2,1,'done',1000000);",
            )?;
            Ok(())
        })?;
        assert_eq!(settle()?, 0, "pending child receipt");
        db.tx(|q| {
            q.run("UPDATE receipts SET delivered_turn=1", &[])?;
            Ok(())
        })?;
        assert_eq!(settle()?, 0, "delivery has not committed");
        db.tx(|q| {
            q.run("UPDATE receipts SET committed=1", &[])?;
            Ok(())
        })?;
        assert_eq!(settle()?, 1, "terminal root and no pending work");
        Ok(())
    }

    #[test]
    fn triage_waits_for_integration_confirmation_and_publication_on_both_paths()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::open(dir.path(), vec![], EngineOptions::default())?;
        let db = engine.db();
        db.tx(|q| {
            root(q, 1, "done", NOW - 604_800.0)?;
            root(q, 2, "done", NOW)?;
            q.conn().execute_batch(
                "INSERT INTO integration_queue(job,ticket,turn,state,version,commands)
                    VALUES(1,1,1,'awaiting_confirmation','fixture','[]'),
                          (2,2,1,'awaiting_confirmation','fixture','[]');
                 INSERT INTO scm_bindings(job,url) VALUES(2,'https://github.com/a/b/pull/1');
                 INSERT INTO scm_observations(job,url,head,digest,summary,created)
                    VALUES(2,'https://github.com/a/b/pull/1','head','digest','{\"state\":\"MERGED\"}',999999);",
            )?;
            Ok(())
        })?;
        let settle = || {
            db.tx(|q| {
                triage::maintain_slice(q.conn(), 0, 64, NOW)?;
                q.int(
                    "SELECT count(*) FROM ticket_triage WHERE settled_at IS NOT NULL",
                    &[],
                )
            })
        };
        assert_eq!(settle()?, 0, "waiting for the operator");
        for state in [
            "queued",
            "validating",
            "repairing",
            "confirmed",
            "publishing",
            "blocked",
            "stale",
        ] {
            db.tx(|q| q.run("UPDATE integration_queue SET state=?", &[&state]))?;
            assert_eq!(settle()?, 0, "{state} still needs work");
        }
        db.tx(|q| q.run("UPDATE integration_queue SET state='merged'", &[]))?;
        assert_eq!(settle()?, 2);
        let reasons = db.with(|q| {
            q.all(
                "SELECT settle_reason FROM ticket_triage ORDER BY ticket",
                &[],
            )
        })?;
        assert_eq!(reasons[0]["settle_reason"], "quiet_7d");
        assert_eq!(reasons[1]["settle_reason"], "pr_merged");
        Ok(())
    }

    #[test]
    fn triage_draining_root_waits_for_children_then_shows_failure() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let engine = Engine::open(dir.path(), vec![], EngineOptions::default())?;
        let db = engine.db();
        db.tx(|q| {
            root(q, 1, "draining", NOW)?;
            q.conn().execute_batch(
                "INSERT INTO jobs(id,ticket,parent,agent,body,writing,depth,state)
                    VALUES(2,1,1,'codex','child',0,1,'running');",
            )?;
            q.wake()?;
            Ok(())
        })?;
        let mut store = Store::open_read_only(dir.path())?;
        assert_eq!(store.history("")?[0].status, StatusCode::WaitingBackground);
        assert_eq!(
            store.snapshot(1, 0)?.ticket.status,
            StatusCode::WaitingBackground
        );
        db.tx(|q| {
            q.run("UPDATE jobs SET state='done' WHERE id=2", &[])?;
            q.wake()?;
            Ok(())
        })?;
        let ticket = store.snapshot(1, 0)?.ticket;
        assert!(ticket.unread);
        assert_eq!(ticket.status, StatusCode::FailedUnread);
        Ok(())
    }
}

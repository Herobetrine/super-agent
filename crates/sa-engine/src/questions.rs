//! Holder changes and the corresponding mailbox and journal writes run in the caller's transaction.
use crate::db::{Q, Who, int_of, now, str_of, who_of};
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::time::Duration;

pub(crate) const QUESTION_RESOLUTIONS_MAX_BYTES: usize = 64 * 1024;

impl Q<'_> {
    fn holder_details(&self, event: &mut Value, holder: i64) -> Result<()> {
        if let Some(job) = self.one("SELECT agent,parent FROM jobs WHERE id=?", &[&holder])? {
            event["holder_agent"] = job["agent"].clone();
            event["holder_root"] = json!(job["parent"].is_null());
        }
        Ok(())
    }

    pub(crate) fn commit_question_controls(&self, who: Who, reply: &str) -> Result<()> {
        for line in reply.lines() {
            let Some((tag @ ("SA_ANSWER" | "SA_ESCALATE"), raw)) = line.split_once(' ') else {
                continue;
            };
            match crate::protocol::final_control(tag, raw) {
                Ok(command) => self.agent_question_control(who, tag, &command)?,
                Err(_) => {
                    let target = serde_json::from_str::<Value>(raw)
                        .ok()
                        .and_then(|v| crate::protocol::safe_int(v.get("question")));
                    self.log(who, "answer.rejected", &json!({"question":target,"by":who.id,"reason":"not_a_question","command":tag}))?;
                }
            }
        }
        Ok(())
    }

    // A new held question must never alias a pending or future approval.
    pub(crate) fn next_request_id(&self) -> Result<i64> {
        self.int(
            "SELECT max(coalesce((SELECT max(id) FROM questions),0),
            coalesce((SELECT max(id) FROM approvals),0))+1",
            &[],
        )
    }

    pub(crate) fn retire_question_note(&self, question: i64) -> Result<()> {
        self.run("DELETE FROM mailbox WHERE consumed_turn IS NULL AND seq=(SELECT holder_note FROM questions WHERE id=?)",
            &[&question])?;
        Ok(())
    }

    pub(crate) fn record_question_resolution(&self, question: i64, by_job: Option<i64>) -> Result<()> {
        // Escalation clears the active holder. Its original delivery event
        // still identifies the holder even after the mailbox entry is retired.
        self.run(
            "INSERT INTO question_resolutions(question,holder,by_job)
             SELECT a.id,coalesce(a.holder,json_extract(e.payload,'$.job')),?2
             FROM questions a LEFT JOIN events e ON e.seq=a.holder_note
             WHERE a.id=?1 AND (a.holder IS NOT NULL OR e.seq IS NOT NULL)",
            &[&question, &by_job],
        )?;
        Ok(())
    }

    pub(crate) fn claim_question_resolutions(&self, who: Who, budget: usize) -> Result<Vec<Value>> {
        let mut batch = Vec::new();
        let mut last = None;
        let mut remaining = budget.min(QUESTION_RESOLUTIONS_MAX_BYTES).saturating_sub(2);
        {
            let mut stmt = self.conn().prepare_cached(
                "SELECT r.question,json_object(
                    'question', a.id, 'from_job', a.job, 'question_text', a.question,
                    'answer', a.answer, 'answered_by', coalesce(r.by_job,'user'), 'state', a.state)
                 FROM question_resolutions r JOIN questions a ON a.id=r.question
                 WHERE r.holder=? AND r.delivered_turn IS NULL AND r.committed IS NULL
                 ORDER BY r.question",
            )?;
            let mut rows = stmt.query([who.id])?;
            while let Some(row) = rows.next()? {
                let resolution: Value = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
                let bytes =
                    crate::protocol::stringify(&resolution).len() + usize::from(!batch.is_empty());
                // The question and answer limits keep any single entry below the cap.
                if bytes > remaining {
                    break;
                }
                remaining -= bytes;
                last = Some(row.get::<_, i64>(0)?);
                batch.push(resolution);
            }
        }
        if let Some(last) = last {
            self.run(
                "UPDATE question_resolutions SET delivered_turn=? WHERE holder=?
                 AND delivered_turn IS NULL AND committed IS NULL AND question<=?",
                &[&who.turn, &who.id, &last],
            )?;
        }
        Ok(batch)
    }

    pub(crate) fn save_answer(
        &self,
        row: &Map<String, Value>,
        question: i64,
        body: &str,
        by: Value,
    ) -> Result<()> {
        self.run("UPDATE questions SET state='answered',parked=0,answer=?,closed=? WHERE id=? AND state='pending'",
            &[&body,&now(),&question])?;
        self.retire_question_note(question)?;
        let mut event = json!({"id":question,"key":row["question_key"],"answer":body,"by":by});
        if let Some(holder) = by.as_i64() {
            self.holder_details(&mut event, holder)?;
        }
        let seq = self.log(who_of(row), "answer", &event)?;
        self.run(
            "UPDATE questions SET resolution_event=? WHERE id=?",
            &[&seq, &question],
        )?;
        self.record_question_resolution(question, by.as_i64())?;
        Ok(())
    }

    fn agent_question_control(&self, who: Who, tag: &str, cmd: &Value) -> Result<()> {
        let id =
            crate::protocol::safe_int(cmd.get("question")).expect("validated question control");
        let row = self.one(
            "SELECT a.state AS question_state,a.msgkey AS question_key,a.holder,
                   (SELECT agent FROM jobs WHERE id=a.holder) AS holder_agent,j.*
            FROM questions a JOIN jobs j ON j.id=a.job WHERE a.id=? AND a.ticket=?",
            &[&id, &who.ticket],
        )?;
        // A v2 journal may already contain overlapping ids from the two
        // independent rowid sequences. None of its questions is lead-held.
        let approval = self.exists(
            "SELECT 1 FROM approvals WHERE id=? AND ticket=? AND decision='pending'",
            &[&id, &who.ticket],
        )?;
        let reason = match &row {
            _ if approval => Some("not_a_question"),
            None => Some("not_a_question"),
            Some(r) if r["question_state"] == "answered" => Some("already_answered"),
            Some(r) if r["question_state"] != "pending" || r["holder"].as_i64() != Some(who.id) => {
                Some("not_held")
            }
            _ => None,
        };
        if let Some(reason) = reason {
            let mut event = json!({"question":id,"by":who.id,"reason":reason,"approval":approval,"command":tag});
            self.holder_details(&mut event, who.id)?;
            self.log(who, "answer.rejected", &event)?;
        } else if tag == "SA_ANSWER" {
            let row = row.expect("held question");
            let body = cmd["answer"].as_str().expect("validated answer");
            self.save_answer(&row, id, body, json!(who.id))?;
            let note = format!(
                "Answer to your question \"{}\": {body}",
                str_of(&row, "question_key")
            );
            let sender = format!("{} (#{})", str_of(&row,"holder_agent"), who.id);
            self.record_answer_from(who.ticket, int_of(&row, "id"), &note, Some(sender))?;
        } else {
            self.escalate(id, who.id, cmd["note"].as_str(), None, None)?;
        }
        Ok(())
    }

    pub(crate) fn forward_if_holder_parked(&self, question: i64, holder: i64) -> Result<()> {
        if self.exists("SELECT 1 FROM questions WHERE job=? AND state='pending' AND origin='platform' AND parked=1", &[&holder])? {
            self.escalate(question, holder, None, Some("holder_parked"), None)?;
        }
        Ok(())
    }

    fn escalate(
        &self,
        id: i64,
        holder: i64,
        note: Option<&str>,
        cause: Option<&str>,
        limit: Option<Duration>,
    ) -> Result<()> {
        if self.run(
            "UPDATE questions SET holder=NULL WHERE id=? AND state='pending' AND holder=?",
            &[&id, &holder],
        )? == 1
        {
            self.retire_question_note(id)?;
            let row = self
                .one(
                    "SELECT j.* FROM questions a JOIN jobs j ON j.id=a.job WHERE a.id=?",
                    &[&id],
                )?
                .expect("question owner");
            let mut event = json!({"question":id,"by":holder,"note":note,"auto":cause.is_some()});
            self.holder_details(&mut event, holder)?;
            if let Some(cause) = cause {
                event["cause"] = json!(cause);
            }
            if let Some(limit) = limit {
                event["limit_minutes"] = json!(limit.as_secs_f64() / 60.0);
            }
            let seq = self.log(who_of(&row), "question.escalated", &event)?;
            self.run(
                "UPDATE questions SET resolution_event=? WHERE id=?",
                &[&seq, &id],
            )?;
        }
        Ok(())
    }

    pub(crate) fn escalate_held(
        &self,
        holder: i64,
        cause: &str,
        received_turn: Option<i64>,
    ) -> Result<()> {
        for row in self.all(
            "SELECT a.id FROM questions a LEFT JOIN mailbox m ON m.seq=a.holder_note
            WHERE a.holder=?1 AND a.state='pending' AND (?2 IS NULL OR m.consumed_turn=?2)",
            &[&holder, &received_turn],
        )? {
            self.escalate(int_of(&row, "id"), holder, None, Some(cause), None)?;
        }
        Ok(())
    }

    pub(crate) fn expire_held(&self, limit: Duration) -> Result<()> {
        for row in self.all("SELECT id,holder FROM questions WHERE state='pending' AND holder IS NOT NULL AND asked<=?",
            &[&(now()-limit.as_secs_f64())])? {
            self.escalate(int_of(&row,"id"),int_of(&row,"holder"),None,Some("timeout"),Some(limit))?;
        }
        Ok(())
    }
}

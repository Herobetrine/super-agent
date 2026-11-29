//! Durable presentation of collaborator questions, including the outcome of a racing submit.
use crate::labels::agent_name;
use anyhow::Result;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) type Cards = BTreeMap<i64, Card>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Card {
    pub job: i64,
    pub question: String,
    pub holder: String,
    pub status: String,
    pub line: String,
    pub held: bool,
    pub closed: bool,
    pub answered_by_holder: bool,
}

pub(crate) fn holder_name(root: bool, agent: &str) -> String {
    if root {
        "主控".into()
    } else {
        agent_name(agent)
    }
}

pub(crate) fn forwarded(holder: &str, event: &Value) -> String {
    if event["cause"] == "timeout" {
        let minutes = event["limit_minutes"].as_f64().unwrap_or(10.);
        format!("{holder}超过 {minutes} 分钟未处理，已自动转给你")
    } else if event["auto"] == true {
        format!("{holder}本轮未处理，已自动转给你")
    } else if let Some(note) = event["note"].as_str().filter(|s| !s.is_empty()) {
        format!("{holder}转给你：{note}")
    } else {
        format!("{holder}已将此问题转给你")
    }
}

pub(crate) fn read(conn: &Connection, ticket: i64) -> Result<Cards> {
    let mut rows = conn.prepare_cached("SELECT a.id,a.job,a.question,a.state,a.holder,j.agent,p.agent,p.parent IS NULL,
          a.answer,e.payload
        FROM questions a JOIN jobs j ON j.id=a.job JOIN jobs p ON p.id=j.parent
        LEFT JOIN events e ON e.seq=a.resolution_event
        WHERE a.ticket=?1 AND a.holder_note IS NOT NULL AND (a.state='pending' OR a.id IN (
            SELECT max(id) FROM questions WHERE ticket=?1 AND holder_note IS NOT NULL AND state!='pending' GROUP BY job))
        ORDER BY a.id")?;
    let mut rows = rows.query([ticket])?;
    let mut cards = Cards::new();
    while let Some(r) = rows.next()? {
        let holder = holder_name(r.get(7)?, r.get_ref(6)?.as_str()?);
        let asker = agent_name(r.get_ref(5)?.as_str()?);
        let state: String = r.get(3)?;
        let held = state == "pending" && r.get::<_, Option<i64>>(4)?.is_some();
        let event: Value = r
            .get::<_, Option<String>>(9)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or(Value::Null);
        let answered_by_holder = state == "answered" && event["by"].is_i64();
        let (status, line) = match state.as_str() {
            "pending" if held => (
                format!("待{holder}回答"),
                format!("{asker} 向{holder}提问，你也可直接回答"),
            ),
            "pending" => ("等你回答".into(), forwarded(&holder, &event)),
            "answered" if answered_by_holder => {
                let answer: String = r.get(8)?;
                (
                    "已回答".into(),
                    format!("{holder}已回答：{}", crate::labels::compact(&answer, 80)),
                )
            }
            "answered" => ("已回答".into(), "你的回答已送达".into()),
            _ => ("问题已撤回".into(), String::new()),
        };
        cards.insert(
            r.get(0)?,
            Card {
                job: r.get(1)?,
                question: r.get(2)?,
                holder,
                status,
                line,
                held,
                closed: state != "pending",
                answered_by_holder,
            },
        );
    }
    Ok(cards)
}

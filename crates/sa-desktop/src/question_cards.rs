//! Durable presentation of collaborator questions, including the outcome of a racing submit.
use crate::labels::agent_name;
use anyhow::Result;
use sa_store::Store;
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

pub(crate) enum Row<'a> {
    Pending(&'a sa_store::Question),
    Closed(i64, &'a Card),
}

pub(crate) fn ordered<'a>(
    questions: &'a [sa_store::Question],
    cards: Option<&'a Cards>,
) -> Vec<Row<'a>> {
    let mut pending: Vec<_> = questions
        .iter()
        .filter(|q| !cards.and_then(|c| c.get(&q.id)).is_some_and(|c| c.closed))
        .collect();
    pending.sort_by(|a, b| a.asked.total_cmp(&b.asked).then(a.id.cmp(&b.id)));
    pending
        .into_iter()
        .map(Row::Pending)
        .chain(
            cards
                .into_iter()
                .flatten()
                .filter(|(_, c)| c.closed)
                .map(|(id, c)| Row::Closed(*id, c)),
        )
        .collect()
}

pub(crate) fn holder_name(root: bool, agent: &str) -> String {
    if root {
        "主控".into()
    } else {
        agent_name(agent)
    }
}

pub(crate) fn forwarded(holder: &str, event: &Value) -> String {
    if event["cause"] == "holder_parked" {
        format!("{holder}在等你决定，已自动转给你")
    } else if event["cause"] == "timeout" {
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

pub(crate) fn read(store: &Store, ticket: i64) -> Result<Cards> {
    let mut cards = Cards::new();
    for row in store.collaborator_questions(ticket)? {
        let holder = holder_name(row.holder_root, &row.holder_agent);
        let asker = agent_name(&row.asker);
        let state = row.state;
        let held = state == "pending" && row.held;
        let event = row.resolution;
        let answered_by_holder = state == "answered" && event["by"].is_i64();
        let (status, line) = match state.as_str() {
            "pending" if held => (
                format!("待{holder}回答"),
                format!("{asker} 向{holder}提问，你也可直接回答"),
            ),
            "pending" => ("等你回答".into(), forwarded(&holder, &event)),
            "answered" if answered_by_holder => {
                let answer = row.answer.unwrap_or_default();
                (
                    "已回答".into(),
                    format!("{holder}已回答：{}", crate::labels::compact(&answer, 80)),
                )
            }
            "answered" => ("已回答".into(), "你的回答已送达".into()),
            _ => ("问题已撤回".into(), String::new()),
        };
        cards.insert(
            row.id,
            Card {
                job: row.job,
                question: row.question,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_cards_precede_closed_cards() {
        let qs = [
            serde_json::from_value(serde_json::json!({"id":9,"asked":2})).unwrap(),
            serde_json::from_value(serde_json::json!({"id":7,"asked":1})).unwrap(),
        ];
        let closed = Card {
            job: 1,
            question: String::new(),
            holder: String::new(),
            status: String::new(),
            line: String::new(),
            held: false,
            closed: true,
            answered_by_holder: true,
        };
        let cards = Cards::from([(1, closed)]);
        let ids: Vec<_> = ordered(&qs, Some(&cards))
            .into_iter()
            .map(|row| match row {
                Row::Pending(q) => q.id,
                Row::Closed(id, _) => id,
            })
            .collect();
        assert_eq!(ids, [7, 9, 1]);
    }
}

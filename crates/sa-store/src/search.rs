//! Incremental FTS5 indexing. The journal is the source of truth.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt::Write as _;
use std::ops::Range;

pub const SLICE_EVENTS: u32 = 500;
const SLICE_TICKETS: u32 = 32;

pub const SCHEMA: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(
    terms, body UNINDEXED, ticket UNINDEXED, seq UNINDEXED, kind UNINDEXED, ts UNINDEXED,
    tokenize='unicode61 remove_diacritics 0'
);
CREATE TABLE IF NOT EXISTS search_backfill(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    next_seq INTEGER NOT NULL,
    next_ticket INTEGER NOT NULL,
    historical_end INTEGER NOT NULL,
    next_live_seq INTEGER NOT NULL
);";

const KINDS: &str = "'user','user.follow','reply','report','note','answer','ask'";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub ticket: i64,
    /// Zero for a ticket goal/title document.
    pub seq: i64,
    pub kind: String,
    pub snippet: String,
    /// Half-open UTF-8 byte ranges within `snippet`.
    pub ranges: Vec<Range<usize>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchStatus {
    pub indexed_seq: i64,
    pub max_seq: i64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Slice {
    /// Includes non-indexed journal rows traversed by this slice.
    pub events: usize,
    pub tickets: usize,
}

pub(crate) fn init(conn: &Connection) -> rusqlite::Result<()> {
    crate::title::init(conn)?;
    conn.execute_batch(SCHEMA)
}

pub(crate) struct BackfillStatus {
    pub progress: SearchStatus,
    history_ready: bool,
    metadata_pending: bool,
}

pub(crate) fn status(conn: &Connection) -> rusqlite::Result<BackfillStatus> {
    let max_seq = "coalesce((SELECT max(seq) FROM events),0)";
    if !crate::triage::has_table(conn, "search_backfill")? {
        let max_seq = conn.query_row(&format!("SELECT {max_seq}"), [], |r| r.get(0))?;
        return Ok(BackfillStatus {
            progress: SearchStatus {
                indexed_seq: 0,
                max_seq,
            },
            history_ready: false,
            metadata_pending: false,
        });
    }
    conn.query_row(
        &format!(
            "SELECT coalesce((SELECT next_seq-1 FROM search_backfill WHERE singleton=1),0),
            {max_seq},
            coalesce((SELECT next_ticket FROM search_backfill WHERE singleton=1),1)
                <=coalesce((SELECT max(id) FROM tickets),0),
            coalesce((SELECT historical_end FROM search_backfill WHERE singleton=1),{max_seq})"
        ),
        [],
        |row| {
            let progress = SearchStatus {
                indexed_seq: row.get(0)?,
                max_seq: row.get(1)?,
            };
            Ok(BackfillStatus {
                history_ready: progress.indexed_seq >= row.get::<_, i64>(3)?,
                metadata_pending: row.get(2)?,
                progress,
            })
        },
    )
}

pub fn needs_backfill(conn: &Connection) -> rusqlite::Result<bool> {
    status(conn).map(|status| {
        !status.history_ready
            || status.metadata_pending
            || status.progress.indexed_seq < status.progress.max_seq
    })
}

/// Index one ordered slice inside the caller's immediate transaction. Each
/// metadata row and journal event has a disjoint, stable FTS rowid.
pub fn backfill_slice(conn: &Connection, limit: u32) -> Result<Slice> {
    let (next_seq, next_ticket, historical_end, live_seq) = conn.query_row(
        "SELECT coalesce(b.next_seq,1),coalesce(b.next_ticket,1),
                coalesce(b.historical_end,h.seq),coalesce(b.next_live_seq,h.seq+1)
         FROM (SELECT coalesce(max(seq),0) seq FROM events) h
         LEFT JOIN search_backfill b ON b.singleton=1",
        [],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    let mut next_meta = next_ticket;
    let limit = limit.min(SLICE_EVENTS);
    // Reserve part of each slice for newly written events during the initial
    // replay. next_seq still represents the contiguous indexed prefix.
    let live_limit = if next_seq <= historical_end {
        limit / 5
    } else {
        limit
    };
    let (next_live, live_count) = index_events(conn, live_seq, i64::MAX, live_limit)?;
    let (next_history, historical_count) = if next_seq <= historical_end {
        index_events(conn, next_seq, historical_end, limit - live_count)?
    } else {
        (next_seq, 0)
    };
    let next_event = if next_history > historical_end {
        next_live
    } else {
        next_history
    };
    let mut slice = Slice {
        events: (live_count + historical_count) as usize,
        tickets: 0,
    };
    {
        let automatic = crate::title::automatic_titles_enabled(conn)?;
        let mut statement = conn
            .prepare_cached("SELECT id,goal,cwd FROM tickets WHERE id>=?1 ORDER BY id LIMIT ?2")?;
        let mut rows = statement.query(params![next_ticket, SLICE_TICKETS])?;
        while let Some(row) = rows.next()? {
            let ticket: i64 = row.get(0)?;
            if automatic {
                crate::title::generate(
                    conn,
                    ticket,
                    row.get_ref(1)?.as_str()?,
                    row.get_ref(2)?.as_str()?,
                )?;
            }
            refresh_ticket(conn, ticket)?;
            next_meta = ticket + 1;
            slice.tickets += 1;
        }
    }
    if slice.events != 0 || slice.tickets != 0 {
        conn.execute(
            "INSERT INTO search_backfill VALUES(1,?1,?2,?3,?4)
             ON CONFLICT(singleton) DO UPDATE SET next_seq=excluded.next_seq,
                 next_ticket=excluded.next_ticket,next_live_seq=excluded.next_live_seq",
            params![next_event, next_meta, historical_end, next_live],
        )?;
    }
    Ok(slice)
}

fn index_events(conn: &Connection, first: i64, last: i64, limit: u32) -> Result<(i64, u32)> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT seq,ticket,kind,ts,CASE WHEN kind IN ({KINDS}) THEN payload END
         FROM events WHERE seq BETWEEN ?1 AND ?2 ORDER BY seq LIMIT ?3"
    ))?;
    let mut rows = statement.query(params![first, last, limit])?;
    let mut next = first;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        if let Some(payload) = row.get::<_, Option<String>>(4)? {
            let kind: String = row.get(2)?;
            if let Some(body) = event_text(&kind, &payload) {
                insert(conn, seq, row.get(1)?, seq, &kind, row.get(3)?, &body)?;
            }
        }
        next = seq + 1;
        count += 1;
    }
    Ok((next, count))
}

pub(crate) fn refresh_ticket(conn: &Connection, ticket: i64) -> rusqlite::Result<()> {
    let (goal, title, created): (String, Option<String>, f64) = conn.query_row(
        "SELECT t.goal,m.title,t.created FROM tickets t
         LEFT JOIN studio_ticket_meta m ON m.ticket=t.id WHERE t.id=?",
        [ticket],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let body = match title {
        Some(title) if title != goal => format!("{title}\n{goal}"),
        _ => goal,
    };
    conn.prepare_cached("DELETE FROM search_fts WHERE rowid=?")?
        .execute([-ticket])?;
    insert(conn, -ticket, ticket, 0, "ticket", created, &body)
}

fn insert(
    conn: &Connection,
    rowid: i64,
    ticket: i64,
    seq: i64,
    kind: &str,
    ts: f64,
    body: &str,
) -> rusqlite::Result<()> {
    let terms = index_text(body);
    if !terms.is_empty() {
        conn.prepare_cached(
            "INSERT INTO search_fts(rowid,terms,body,ticket,seq,kind,ts) VALUES(?,?,?,?,?,?,?)",
        )?
        .execute(params![rowid, terms, body, ticket, seq, kind, ts])?;
    }
    Ok(())
}

fn collect_text(value: &Value, text: &mut Vec<String>) {
    match value {
        Value::String(s) if !s.trim().is_empty() => text.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|value| collect_text(value, text)),
        Value::Object(fields) => fields.values().for_each(|value| collect_text(value, text)),
        Value::Number(number) => text.push(number.to_string()),
        _ => {}
    }
}

fn event_text(kind: &str, payload: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(payload).ok()?;
    let mut text = Vec::new();
    if let Some(s) = value.as_str() {
        text.push(s.to_owned());
    } else {
        let fields: &[&str] = match kind {
            "user" | "user.follow" | "note" => &["text", "body"],
            "reply" => &["text"],
            "ask" => &["question", "options", "default"],
            "answer" => &["answer", "text", "body"],
            "report" => &["summary"],
            _ => return None,
        };
        for field in fields {
            collect_text(&value[field], &mut text);
        }
        if kind == "report"
            && let Some(fields) = value.as_object()
        {
            for (name, value) in fields {
                if name != "summary" {
                    collect_text(value, &mut text);
                }
            }
        }
    }
    (!text.is_empty()).then(|| text.join("\n"))
}

pub(crate) fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30ff | 0x3100..=0x312f | 0x3130..=0x318f | 0x31a0..=0x31ff |
        0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xa960..=0xa97f | 0xac00..=0xd7ff |
        0xf900..=0xfaff | 0x1100..=0x11ff | 0x20000..=0x323af)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Cjk,
    Word,
    Separator,
}

fn units(text: &str) -> impl Iterator<Item = (usize, Unit, &str)> {
    let kind = |c: char| {
        if is_cjk(c) {
            Unit::Cjk
        } else if c.is_alphanumeric() {
            Unit::Word
        } else {
            Unit::Separator
        }
    };
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (_, first) = chars.next()?;
        let unit = kind(first);
        while chars.next_if(|&(_, c)| kind(c) == unit).is_some() {}
        let end = chars.peek().map_or(text.len(), |&(i, _)| i);
        let piece = (start, unit, &text[start..end]);
        start = end;
        Some(piece)
    })
}

fn bigrams(run: &str, out: &mut String) {
    for (a, b) in run.chars().zip(run.chars().skip(1)) {
        // A reserved token prefix followed by both code points, with an
        // explicit separator between the two variable-width hex values.
        let _ = write!(out, " c{:x}z{:x}", a as u32, b as u32);
    }
}

fn index_text(body: &str) -> String {
    let mut indexed = String::new();
    for (_, unit, piece) in units(body) {
        match unit {
            Unit::Cjk => {
                bigrams(piece, &mut indexed);
                // A phrase may not span separate CJK runs.
                indexed.push_str(" gap");
            }
            Unit::Word => {
                indexed.push_str(" w");
                indexed.push_str(&piece.to_lowercase());
            }
            Unit::Separator => {}
        }
    }
    indexed
}

#[derive(Clone, Copy)]
struct Term<'a> {
    cjk: bool,
    text: &'a str,
}

fn query_terms(query: &str) -> Vec<Term<'_>> {
    units(query)
        .filter_map(|(_, unit, text)| {
            let min = match unit {
                Unit::Cjk => 2,
                Unit::Word => 3,
                Unit::Separator => return None,
            };
            (text.chars().count() >= min).then_some(Term {
                cjk: unit == Unit::Cjk,
                text,
            })
        })
        .collect()
}

fn expression(terms: &[Term<'_>]) -> String {
    terms
        .iter()
        .map(|term| {
            if term.cjk {
                let mut encoded = String::new();
                bigrams(term.text, &mut encoded);
                format!("\"{}\"", encoded.trim())
            } else {
                format!("\"w{}\"*", term.text.to_lowercase())
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn excerpt(body: &str, terms: &[Term<'_>]) -> (String, Vec<Range<usize>>) {
    let mut matches = Vec::new();
    for (start, unit, piece) in units(body) {
        for term in terms {
            if term.cjk && unit == Unit::Cjk {
                matches.extend(piece.char_indices().filter_map(|(i, _)| {
                    piece[i..]
                        .starts_with(term.text)
                        .then_some(start + i..start + i + term.text.len())
                }));
            } else if !term.cjk
                && unit == Unit::Word
                && piece.to_lowercase().starts_with(&term.text.to_lowercase())
            {
                let end = piece
                    .char_indices()
                    .nth(term.text.chars().count())
                    .map_or(piece.len(), |(i, _)| i);
                matches.push(start..start + end);
            }
        }
    }
    matches.sort_unstable_by_key(|range| (range.start, range.end));
    let start = matches.first().map_or(0, |first| {
        body[..first.start]
            .char_indices()
            .rev()
            .nth(35)
            .map_or(0, |(i, _)| i)
    });
    let minimum_end = matches.first().map_or(start, |first| first.end);
    let end = body[start..]
        .char_indices()
        .nth(160)
        .map_or(body.len(), |(i, _)| start + i)
        .max(minimum_end);
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for range in matches.into_iter().take_while(|range| range.start < end) {
        let range = range.start - start..range.end.min(end) - start;
        if let Some(last) = ranges.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            ranges.push(range);
        }
    }
    (body[start..end].to_owned(), ranges)
}

pub(crate) fn hits(conn: &Connection, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
    let terms = query_terms(query);
    if limit == 0 || terms.is_empty() || !crate::triage::has_table(conn, "search_fts")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT ticket,seq,kind,body FROM search_fts WHERE search_fts MATCH ?1
         ORDER BY bm25(search_fts),ts DESC,seq DESC,ticket DESC LIMIT ?2",
    )?;
    let mut rows = stmt.query(params![
        expression(&terms),
        i64::try_from(limit).unwrap_or(i64::MAX)
    ])?;
    let mut hits = Vec::new();
    while let Some(row) = rows.next()? {
        let (snippet, ranges) = excerpt(row.get_ref(3)?.as_str()?, &terms);
        hits.push(SearchHit {
            ticket: row.get(0)?,
            seq: row.get(1)?,
            kind: row.get(2)?,
            snippet,
            ranges,
        });
    }
    Ok(hits)
}

/// Rank each ticket by its best matching document, without a fixed cap on the
/// number of matches one busy ticket is allowed to contribute.
pub(crate) fn matching_tickets(
    conn: &Connection,
    query: &str,
) -> rusqlite::Result<Option<Vec<i64>>> {
    let terms = query_terms(query);
    if terms.is_empty() || !status(conn)?.history_ready {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(
        "WITH hits AS MATERIALIZED (
            SELECT ticket,bm25(search_fts) score,ts,seq FROM search_fts WHERE search_fts MATCH ?1
        ), ranked AS (
            SELECT *,row_number() OVER (PARTITION BY ticket ORDER BY score,ts DESC,seq DESC) n FROM hits
        )
        SELECT ticket FROM ranked WHERE n=1 ORDER BY score,ts DESC,seq DESC,ticket DESC LIMIT 150",
    )?;
    stmt.query_map([expression(&terms)], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map(Some)
}

/// Storage allocated to the SQLite FTS shadow tables, excluding journal pages.
pub fn allocated_bytes(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT coalesce(sum(pgsize),0) FROM dbstat WHERE name GLOB 'search_fts_*'",
        [],
        |row| row.get(0),
    )
}

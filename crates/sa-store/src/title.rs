//! Local, deterministic titles for tickets that have no operator title.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub(crate) const SETTINGS: &str = "CREATE TABLE IF NOT EXISTS ticket_title_settings(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), automatic INTEGER NOT NULL
);";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleSource {
    #[default]
    Goal,
    Automatic,
    User,
}

pub(crate) fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(crate::TICKET_META)?;
    if !conn
        .prepare("SELECT 1 FROM pragma_table_info('studio_ticket_meta') WHERE name='title_source'")?
        .exists([])?
    {
        conn.execute_batch(
            "ALTER TABLE studio_ticket_meta ADD COLUMN title_source TEXT;
             ALTER TABLE studio_ticket_meta ADD COLUMN needs_refinement INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    conn.execute_batch(SETTINGS)
}

pub(crate) struct ReadSql {
    pub columns: &'static str,
    pub joins: &'static str,
}

impl ReadSql {
    pub fn new(conn: &Connection) -> rusqlite::Result<Self> {
        if !crate::triage::has_table(conn, "studio_ticket_meta")? {
            return Ok(Self {
                columns: "NULL,0,0,NULL,0",
                joins: "",
            });
        }
        let versioned = conn
            .prepare_cached(
                "SELECT 1 FROM pragma_table_info('studio_ticket_meta') WHERE name='title_source'",
            )?
            .exists([])?;
        Ok(Self {
            columns: if versioned {
                "m.title,coalesce(m.pinned,0),coalesce(m.archived,0),m.title_source,coalesce(m.needs_refinement,0)"
            } else {
                "m.title,coalesce(m.pinned,0),coalesce(m.archived,0),NULL,0"
            },
            joins: "LEFT JOIN studio_ticket_meta m ON m.ticket=t.id",
        })
    }
}

pub(crate) fn source(flag: Option<&str>, title: Option<&str>) -> TitleSource {
    match (flag, title) {
        (Some("automatic"), Some(_)) => TitleSource::Automatic,
        (Some("user"), _) | (_, Some(_)) => TitleSource::User,
        _ => TitleSource::Goal,
    }
}

pub fn automatic_titles_enabled(conn: &Connection) -> rusqlite::Result<bool> {
    if !crate::triage::has_table(conn, "ticket_title_settings")? {
        return Ok(true);
    }
    Ok(conn
        .query_row(
            "SELECT automatic FROM ticket_title_settings WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(true))
}

/// Use the same transaction for the setting and the reset of the metadata cursor.
pub fn set_automatic_titles(conn: &Connection, on: bool) -> rusqlite::Result<()> {
    let was_on = automatic_titles_enabled(conn)?;
    conn.execute(
        "INSERT INTO ticket_title_settings VALUES(1,?1)
         ON CONFLICT(singleton) DO UPDATE SET automatic=excluded.automatic",
        [on],
    )?;
    if on && !was_on {
        conn.execute(
            "UPDATE search_backfill SET next_ticket=1 WHERE singleton=1",
            [],
        )?;
    }
    Ok(())
}

pub fn rename(conn: &Connection, ticket: i64, title: Option<&str>) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO studio_ticket_meta(ticket,title,title_source) VALUES(?1,?2,'user')
         ON CONFLICT(ticket) DO UPDATE SET title=excluded.title,title_source='user',needs_refinement=0",
        params![ticket, title],
    )?;
    crate::search::refresh_ticket(conn, ticket)?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct SuggestedTitle {
    pub text: Option<String>,
    pub needs_refinement: bool,
}

const BOILERPLATE: &[&str] = &[
    "please help me",
    "i would like you to",
    "can you",
    "could you",
    "please",
    "task:",
    "work order:",
    "goal:",
    "request:",
    "请帮我",
    "帮我",
    "请你",
    "麻烦你",
    "任务：",
    "目标：",
    "需求：",
];

fn remove_prefix<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let left = line.get(..prefix.len())?;
    if !left.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let rest = &line[prefix.len()..];
    if prefix.ends_with(|c: char| c.is_ascii_alphanumeric())
        && rest.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(rest.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, ':' | '：' | '-' | '—' | '，' | ',')
    }))
}

pub fn suggest(goal: &str, project: &str) -> SuggestedTitle {
    let project = project
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    let bracketed = format!("[{project}]");
    let mut first = None;
    for line in goal.lines() {
        let mut line = line
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '-' | '*' | '>'))
            .trim();
        loop {
            let next = BOILERPLATE
                .iter()
                .copied()
                .chain(
                    [project, &bracketed]
                        .into_iter()
                        .filter(|_| !project.is_empty()),
                )
                .find_map(|prefix| remove_prefix(line, prefix));
            match next {
                Some(rest) if rest.len() < line.len() => line = rest,
                _ => break,
            }
        }
        if line.chars().any(char::is_alphanumeric) {
            first = Some(line);
            break;
        }
    }
    let Some(line) = first else {
        return SuggestedTitle {
            text: None,
            needs_refinement: true,
        };
    };

    let cjk = line.chars().filter(|&c| crate::search::is_cjk(c)).count();
    let vague = matches!(
        line.trim_end_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
            .as_str(),
        "fix it"
            | "fix this"
            | "help"
            | "review"
            | "investigate"
            | "看看"
            | "看一下"
            | "帮忙"
            | "修复问题"
            | "处理一下"
    );
    let needs_refinement = vague
        || if cjk != 0 {
            cjk < 4 && line.chars().filter(|c| c.is_alphanumeric()).count() < 8
        } else {
            line.split_whitespace().count() < 2
                || line.chars().filter(|c| c.is_alphanumeric()).count() < 6
        };
    let limit = if cjk != 0 { 24 } else { 48 };
    let end = line
        .char_indices()
        .nth(limit)
        .map_or(line.len(), |(byte, _)| byte);
    let prefix = &line[..end];
    let clause = prefix
        .rfind([
            '。', '，', '、', '；', '！', '？', ';', ',', ':', '：', '!', '?',
        ])
        .filter(|&byte| prefix[..byte].chars().count() >= limit / 3);
    let word = (end < line.len() && cjk == 0)
        .then(|| prefix.rfind(char::is_whitespace))
        .flatten();
    let text = prefix[..clause.or(word).unwrap_or(end)].trim().to_owned();
    SuggestedTitle {
        text: Some(text),
        needs_refinement,
    }
}

pub(crate) fn generate(
    conn: &Connection,
    ticket: i64,
    goal: &str,
    project: &str,
) -> rusqlite::Result<()> {
    let suggestion = suggest(goal, project);
    conn.prepare_cached(
        "INSERT INTO studio_ticket_meta(ticket,title,title_source,needs_refinement)
         VALUES(?1,?2,'automatic',?3)
         ON CONFLICT(ticket) DO UPDATE SET title=excluded.title,title_source=excluded.title_source,
            needs_refinement=excluded.needs_refinement
         WHERE studio_ticket_meta.title IS NULL AND studio_ticket_meta.title_source IS NULL",
    )?
    .execute(params![
        ticket,
        suggestion.text,
        suggestion.needs_refinement
    ])?;
    Ok(())
}

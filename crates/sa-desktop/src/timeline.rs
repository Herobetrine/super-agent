//! The visible timeline is a projection of the feed. Rows borrow reply bodies
//! and activity records; changing a filter does not rebuild or parse a ticket.
use crate::feed::{ControlKind, Item, LineKind, ProgressRow, Tone};
use crate::virtual_list::{Metric, RowId, RowKind, VirtualList};
use std::collections::HashSet;

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Level {
    #[default]
    All,
    Collapse,
    Hide,
    Conclusions,
}

impl Level {
    pub const ALL: [Self; 4] = [Self::All, Self::Collapse, Self::Hide, Self::Conclusions];
    pub fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Collapse => "collapse",
            Self::Hide => "hide",
            Self::Conclusions => "conclusions",
        }
    }
    pub fn load(key: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|l| Some(l.key()) == key)
            .unwrap_or_default()
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部过程",
            Self::Collapse => "折叠成功调用",
            Self::Hide => "隐藏成功调用",
            Self::Conclusions => "只看结论",
        }
    }
    pub fn short(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Collapse => "折叠",
            Self::Hide => "隐藏",
            Self::Conclusions => "结论",
        }
    }
    pub fn control(self, c: ControlKind, show_text: bool) -> bool {
        match self {
            Self::All | Self::Collapse => true,
            _ => {
                matches!(
                    c,
                    ControlKind::Ask
                        | ControlKind::Blocked
                        | ControlKind::ReportBlocked
                        | ControlKind::CheckFail
                        | ControlKind::ReportPartial
                ) || (show_text && matches!(c, ControlKind::ReportDone | ControlKind::Finish))
            }
        }
    }
}

#[derive(Default)]
pub struct Reading {
    pub list: VirtualList,
    pub seen: Option<i64>,
    pub following: bool,
    pub last_max: f32,
    pub visited: bool,
    // Failure groups default open. Store an explicit override only after a click.
    pub groups: std::collections::HashMap<(Level, (i64, usize)), bool>,
}

#[derive(Clone, Copy)]
pub enum Row<'a> {
    Body(&'a Item, bool), // whether this reply's text is visible
    Activity(&'a ProgressRow),
    Summary {
        rows: &'a [ProgressRow],
        failures: usize,
        calls: usize,
        open: bool,
    },
    Success {
        key: (i64, usize),
        count: usize,
        open: bool,
    },
}

impl Item {
    pub fn key(&self) -> i64 {
        match self {
            Self::User { key, .. }
            | Self::Reply { key, .. }
            | Self::Line { key, .. }
            | Self::Alert { key, .. }
            | Self::Approval { key, .. }
            | Self::Report { key, .. }
            | Self::Progress { key, .. } => *key,
        }
    }
}

impl Row<'_> {
    pub fn source(self) -> (i64, usize) {
        match self {
            Self::Body(item, _) => (item.key(), 0),
            Self::Activity(r) => (r.seq, r.part),
            Self::Summary { rows, .. } => (rows[0].seq, rows[0].part),
            Self::Success { key, .. } => key,
        }
    }

    pub fn metric(self) -> Metric {
        let (kind, estimate) = match self {
            Self::Body(item, _) => (
                RowKind::Body,
                match item {
                    Item::User { .. } => 76.,
                    Item::Reply { text, .. } => (96. + text.len() as f32 * 0.11).min(4000.),
                    Item::Line { .. } => 30.,
                    _ => 86.,
                },
            ),
            Self::Activity(_) => (RowKind::Activity, 48.),
            Self::Summary { .. } => (RowKind::Summary, 30.),
            Self::Success { .. } => (RowKind::Success, 30.),
        };
        let (seq, part) = self.source();
        Metric {
            id: RowId { seq, part, kind },
            estimate,
        }
    }

    fn quiet(self) -> bool {
        !matches!(self, Self::Body(i, _) if !matches!(i, Item::Line {..}))
    }

    pub fn gap(self, prev: Option<Self>) -> f32 {
        let Some(prev) = prev else {
            return 0.;
        };
        if self.quiet() && prev.quiet() {
            2.
        } else if matches!(self, Self::Body(Item::User { .. }, _)) {
            28.
        } else if self.quiet() || prev.quiet() {
            14.
        } else {
            22.
        }
    }
}

#[derive(Default)]
pub struct Projection<'a> {
    pub rows: Vec<Row<'a>>,
    pub hidden: usize,
    pub latest: i64,
}

impl<'a> Projection<'a> {
    pub fn new(items: &'a [Item], level: Level, reading: &Reading, expand: bool) -> Self {
        let mut p = Self::default();
        let open = |key, default| {
            reading
                .groups
                .get(&(level, key))
                .copied()
                .unwrap_or(expand || default)
        };
        let mut last_turns = HashSet::new();
        let finals: HashSet<_> = if level == Level::Conclusions {
            items
                .iter()
                .rev()
                .filter_map(|item| match item {
                    Item::Reply {
                        key,
                        job,
                        turn,
                        streaming: false,
                        ..
                    } if turn.is_none() || last_turns.insert((*job, *turn)) => Some(*key),
                    _ => None,
                })
                .collect()
        } else {
            HashSet::new()
        };
        // Index of the current consecutive success header, including across
        // platform MCP receipts and native activity groups.
        let mut success = None;
        for item in items {
            if item.key() != i64::MAX {
                p.latest = p.latest.max(item.key());
            }
            if let Item::Reply {
                committed: Some(seq),
                ..
            } = item
            {
                p.latest = p.latest.max(*seq);
            }
            if let Item::Progress { rows, .. } = item {
                if let Some(r) = rows.last() {
                    p.latest = p.latest.max(r.seq);
                }
                if rows.is_empty() {
                    continue;
                }
                if level == Level::All {
                    let calls = rows.iter().filter(|r| r.is_call()).count();
                    let failures = rows.iter().filter(|r| r.is_call() && r.failed()).count();
                    let expanded = open(
                        (rows[0].seq, rows[0].part),
                        rows.iter().any(ProgressRow::failed),
                    );
                    p.rows.push(Row::Summary {
                        rows,
                        failures,
                        calls,
                        open: expanded,
                    });
                    p.rows.extend(
                        rows.iter()
                            .filter(|r| expanded || r.failed() || r.interrupted())
                            .map(Row::Activity),
                    );
                    continue;
                }
                for r in rows {
                    let row = Row::Activity(r);
                    if level == Level::Collapse && r.successful_call() {
                        p.success(&mut success, row, open(row.source(), false));
                    } else {
                        success = None;
                        if level == Level::Collapse || r.failed() || r.interrupted() {
                            p.rows.push(row);
                        } else {
                            p.hidden += 1;
                        }
                    }
                }
                continue;
            }
            if level == Level::Collapse
                && matches!(
                    item,
                    Item::Line {
                        kind: LineKind::Tool,
                        tone: Tone::Normal,
                        ..
                    }
                )
            {
                p.success(
                    &mut success,
                    Row::Body(item, true),
                    open((item.key(), 0), false),
                );
                continue;
            }
            success = None;
            let mut body = true;
            let visible = match item {
                _ if matches!(level, Level::All | Level::Collapse) => true,
                Item::User { .. } | Item::Approval { .. } | Item::Alert { .. } => true,
                Item::Line { kind, tone, .. } => {
                    *tone == Tone::Error
                        || matches!(
                            kind,
                            LineKind::Decision | LineKind::Question | LineKind::Interrupted
                        )
                }
                Item::Reply {
                    key,
                    text,
                    controls,
                    ..
                } => {
                    body = level == Level::Hide || finals.contains(key);
                    (body && !text.is_empty())
                        || controls.iter().any(|c| level.control(c.kind, body))
                }
                _ => false,
            };
            if visible {
                p.rows.push(Row::Body(item, body));
            } else {
                p.hidden += 1;
            }
        }
        // A goal synthesized for a truncated feed is not a message from the
        // loaded range. Allow the empty-state action when that range is hidden.
        if p.hidden > 0
            && matches!(
                p.rows.as_slice(),
                [Row::Body(Item::User { key: i64::MIN, .. }, _)]
            )
        {
            p.rows.clear();
        }
        p
    }

    fn success(&mut self, active: &mut Option<usize>, row: Row<'a>, default_open: bool) {
        let index = *active.get_or_insert_with(|| {
            self.rows.push(Row::Success {
                key: row.source(),
                count: 0,
                open: default_open,
            });
            self.rows.len() - 1
        });
        if let Row::Success { count, open, .. } = &mut self.rows[index] {
            *count += 1;
            if *open {
                self.rows.push(row);
            }
        }
    }

    /// Headers and their expanded first detail share a journal sequence. One
    /// new message remains one even when the user opens its disclosure.
    pub fn unread(&self, since: i64, level: Level) -> usize {
        let ids: HashSet<_> = self
            .rows
            .iter()
            .map(|r| match r {
                Row::Body(
                    Item::Reply {
                        committed: Some(seq),
                        ..
                    },
                    true,
                ) if level == Level::Conclusions => (*seq, 0),
                _ => r.source(),
            })
            .filter(|(seq, _)| *seq > since && *seq != i64::MAX)
            .collect();
        ids.len()
    }
}

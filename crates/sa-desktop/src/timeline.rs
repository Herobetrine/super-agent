//! The visible timeline is a projection of the feed for one visibility
//! level. Rows borrow reply bodies and activity records; changing the level
//! neither rebuilds the feed nor parses a reply again.
use crate::feed::{
    ControlKind, Feed, Item, LineKind, ProgressRow, Tone, failed_state, interrupted_state,
};
use crate::timeline_calls::{Calls, Display, slots};
use crate::virtual_list::{Metric, RowId, RowKind, VirtualList};
use std::collections::{HashMap, HashSet};

/// How much of the execution process the timeline shows. Chosen in the
/// conversation header; applies to every ticket.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Level {
    /// Today's timeline: consecutive calls fold into an expandable summary.
    #[default]
    All,
    /// Successful calls collapse into one expandable line.
    Collapse,
    /// No successful calls: text replies and failure notes remain.
    Hide,
    /// Your messages, each turn's final reply, questions and approvals,
    /// failure and interruption notes.
    Conclusions,
}

impl Level {
    pub const ALL: [Self; 4] = [Self::All, Self::Collapse, Self::Hide, Self::Conclusions];

    /// Key in the window preferences.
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

    /// Name next to the icon when the header is narrow.
    pub fn short(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Collapse => "折叠",
            Self::Hide => "隐藏",
            Self::Conclusions => "结论",
        }
    }

    /// Whether a reply shows one of its control lines. `body` tells whether
    /// the reply's text is shown: its outcome belongs with it.
    pub fn control(self, c: ControlKind, body: bool) -> bool {
        match self {
            Self::All | Self::Collapse => true,
            Self::Hide | Self::Conclusions => {
                matches!(
                    c,
                    ControlKind::Ask
                        | ControlKind::Blocked
                        | ControlKind::ReportBlocked
                        | ControlKind::ReportPartial
                        | ControlKind::CheckFail
                ) || (body
                    && matches!(
                        c,
                        ControlKind::ReportDone | ControlKind::Finish | ControlKind::Exhausted
                    ))
            }
        }
    }
}

/// How one ticket is being read in this run: the scroll anchor, whether the
/// view follows the bottom, and groups opened or closed by hand.
#[derive(Default)]
pub struct Reading {
    pub list: VirtualList,
    /// Highest journal sequence shown while the view followed the bottom.
    pub seen: Option<i64>,
    pub following: bool,
    pub last_max: f32,
    pub visited: bool,
    /// Explicit choices by (level, group). Groups with a failure otherwise
    /// open by default, all others are closed.
    pub groups: HashMap<(Level, (i64, usize)), bool>,
    /// Pass in which the ticket was last drawn, to evict old readings.
    pub used: u64,
}

impl Reading {
    pub fn near_bottom(offset: f32, max: f32) -> bool {
        offset >= max - 48.0
    }
}

/// One process record of the timeline.
#[derive(Clone, Copy)]
pub enum Part<'a> {
    Row(&'a ProgressRow),
    /// One step of a receipt for several calls.
    Step(&'a ProgressRow, usize),
    /// A platform MCP receipt.
    Line(&'a Item),
}

impl Part<'_> {
    pub fn source(self) -> (i64, usize) {
        match self {
            Self::Row(r) => (r.seq, 0),
            Self::Step(r, i) => (r.seq, i + 1),
            Self::Line(item) => (item.key(), 0),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Row<'a> {
    /// A feed item; the flag tells whether a reply's text is shown.
    Body(&'a Item, bool),
    /// A process record shown on its own: a failure or an interruption.
    Activity(Part<'a>),
    Detail(Part<'a>),
    /// `全部过程`: a feed group of consecutive process records. Failed rows
    /// stay visible when it is closed.
    Group {
        rows: &'a [ProgressRow],
        open: bool,
    },
    /// `折叠成功调用`: consecutive records without a failure, as one line.
    Folded {
        key: (i64, usize),
        first_result: i64,
        calls: usize,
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

/// Height of a process row inside a group (two lines and spacing).
const RECORD: f32 = 48.0;
/// Height of a group header.
const HEADER: f32 = 28.0;

impl Row<'_> {
    pub fn source(self) -> (i64, usize) {
        match self {
            Self::Body(item, _) => (item.key(), 0),
            Self::Activity(part) | Self::Detail(part) => part.source(),
            Self::Group { rows, .. } => (rows[0].seq, 0),
            Self::Folded { key, .. } => key,
        }
    }

    /// Identity and estimated height before the row is measured.
    pub fn metric(self) -> Metric {
        let nested = |n: usize| if n == 0 { 0.0 } else { 8.0 + n as f32 * RECORD };
        let (kind, estimate) = match self {
            Self::Body(item, body) => (
                RowKind::Body,
                match item {
                    Item::User { text, .. } => 70.0 + (text.len() as f32 / 120.0).floor() * 24.0,
                    Item::Reply { text, .. } if body => {
                        (96.0 + text.len() as f32 * 0.11).min(4000.0)
                    }
                    Item::Reply { .. } => 64.0,
                    Item::Line { .. } => 28.0,
                    _ => 86.0,
                },
            ),
            Self::Activity(_) | Self::Detail(_) => (RowKind::Activity, RECORD),
            Self::Group { rows, open } => {
                let shown = if open {
                    rows.len()
                } else {
                    rows.iter()
                        .filter(|r| r.failed() || r.interrupted())
                        .count()
                };
                (RowKind::Group, HEADER + nested(shown))
            }
            Self::Folded { .. } => (RowKind::Folded, HEADER),
        };
        let (seq, part) = self.source();
        Metric {
            id: RowId { seq, part, kind },
            estimate,
        }
    }

    /// Process records and status lines sit close together.
    fn quiet(self) -> bool {
        !matches!(self, Self::Body(item, _) if !matches!(item, Item::Line { .. }))
    }

    /// Space above this row, as between feed items before.
    pub fn gap(self, prev: Option<Self>) -> f32 {
        let Some(prev) = prev else {
            return 0.0;
        };
        if self.quiet() && prev.quiet() {
            2.0
        } else if matches!(self, Self::Body(Item::User { .. }, _)) {
            28.0
        } else if self.quiet() || prev.quiet() {
            14.0
        } else {
            22.0
        }
    }
}

#[derive(Default)]
pub struct Projection<'a> {
    pub rows: Vec<Row<'a>>,
    /// Feed records this level hides.
    pub hidden: usize,
    /// Highest journal sequence in the feed.
    pub latest: i64,
}

type Open<'r> = dyn Fn((i64, usize), bool) -> bool + 'r;

/// Collect consecutive non-exceptional records before deciding whether they
/// have a completed call to summarize.
#[derive(Default)]
struct PendingFold<'a> {
    parts: Vec<Part<'a>>,
    /// First receipt that made the header visible, and total completed calls.
    completion: Option<(i64, usize)>,
}

impl<'a> PendingFold<'a> {
    fn push(&mut self, part: Part<'a>, calls: usize) {
        self.parts.push(part);
        if calls > 0 {
            self.completion.get_or_insert((part.source().0, 0)).1 += calls;
        }
    }

    fn finish(&mut self, rows: &mut Vec<Row<'a>>, open: &Open<'_>) {
        let Some(first) = self.parts.first() else {
            return;
        };
        let Some((first_result, calls)) = self.completion.take() else {
            // A paired start with its receipt in a later run is already
            // complete. Do not resurrect it as a standalone running call.
            rows.extend(
                self.parts
                    .drain(..)
                    .filter(|part| matches!(part, Part::Row(row) if !row.is_call()))
                    .map(Row::Activity),
            );
            return;
        };
        let key = first.source();
        let open = open(key, false);
        rows.push(Row::Folded {
            key,
            first_result,
            calls,
            open,
        });
        if open {
            rows.extend(self.parts.drain(..).map(Row::Detail));
        } else {
            self.parts.clear();
        }
    }
}

impl<'a> Projection<'a> {
    pub fn new(feed: &'a Feed, level: Level, reading: &Reading, expand: bool) -> Self {
        let items = &feed.items;
        let mut p = Self::default();
        let open = |key, default: bool| {
            reading
                .groups
                .get(&(level, key))
                .copied()
                .unwrap_or(expand || default)
        };
        let finals = if level == Level::Conclusions {
            final_replies(items)
        } else {
            HashSet::new()
        };
        // The folded line that the next successful record joins.
        let mut run = PendingFold::default();
        for item in items {
            p.note(item);
            match item {
                Item::Progress { rows, .. } if rows.is_empty() => {}
                Item::Progress { rows, .. } if level == Level::All => {
                    let failed = rows.iter().any(ProgressRow::failed);
                    p.rows.push(Row::Group {
                        rows,
                        open: open((rows[0].seq, 0), failed),
                    });
                }
                Item::Progress { rows, .. } => {
                    for r in rows {
                        p.record(r, &feed.calls, level, &mut run, &open);
                    }
                }
                Item::Line {
                    kind: LineKind::Tool,
                    tone: Tone::Normal,
                    ..
                } if level != Level::All => {
                    if level == Level::Collapse {
                        run.push(Part::Line(item), 1);
                    } else {
                        p.hidden += 1;
                    }
                }
                _ => {
                    run.finish(&mut p.rows, &open);
                    match shown(item, level, &finals) {
                        Some(body) => p.rows.push(Row::Body(item, body)),
                        None if matches!(
                            item,
                            Item::Line {
                                kind: LineKind::Auto | LineKind::Retry,
                                ..
                            }
                        ) =>
                        {
                            p.hidden += 1
                        }
                        None => {}
                    }
                }
            }
        }
        run.finish(&mut p.rows, &open);
        p
    }

    fn note(&mut self, item: &Item) {
        let seq = match item {
            Item::Progress { rows, .. } => rows.last().map_or(i64::MIN, |r| r.seq),
            Item::Reply {
                key,
                committed: Some(seq),
                ..
            } => (*seq).max(*key),
            other => other.key(),
        };
        if seq != i64::MAX {
            self.latest = self.latest.max(seq);
        }
    }

    /// A process record outside `全部过程`: failures and interruptions are
    /// shown on their own; in `折叠成功调用` the rest folds.
    fn record(
        &mut self,
        r: &'a ProgressRow,
        calls: &Calls,
        level: Level,
        run: &mut PendingFold<'a>,
        open: &Open<'_>,
    ) {
        // The empty-state count is in journal records. A batch is one record
        // even when its members would have different folding behavior.
        if level != Level::Collapse && !r.failed() && !r.interrupted() {
            self.hidden += 1;
            return;
        }
        let mut part = |p: Part<'a>, display: Display, exceptional: bool| {
            if exceptional || (level == Level::Collapse && display == Display::Direct) {
                run.finish(&mut self.rows, open);
                self.rows.push(Row::Activity(p));
            } else if level == Level::Collapse {
                if let Display::Fold(n) = display {
                    run.push(p, n);
                }
            } else {
                self.hidden += 1;
            }
        };
        if !r.is_call() {
            part(
                Part::Row(r),
                Display::Fold(0),
                r.failed() || r.interrupted(),
            );
            return;
        }
        let describe = |slot, state: &str| {
            (
                calls.display((r.seq, slot), state),
                failed_state(state) || interrupted_state(state),
            )
        };
        // Keep a homogeneous batch together. Individual exceptional steps,
        // or starts with different outcomes, need their own rows.
        let mut members = slots(r);
        let Some((slot, _, state)) = members.next() else {
            return;
        };
        let (display, exceptional) = describe(slot, state);
        if r.steps.is_empty()
            || (!exceptional && members.all(|(i, _, s)| describe(i, s) == (display, exceptional)))
        {
            let display = match display {
                Display::Fold(n) => Display::Fold(n * r.steps.len().max(1)),
                other => other,
            };
            part(
                Part::Row(r),
                display,
                exceptional || r.failed() || r.interrupted(),
            );
        } else {
            for (slot, _, state) in slots(r) {
                let (display, exceptional) = describe(slot, state);
                part(Part::Step(r, slot - 1), display, exceptional);
            }
        }
    }

    /// The loaded range holds only records this level hides. The goal that
    /// the feed adds above a truncated range is not one of its records.
    pub fn only_hidden(&self) -> bool {
        self.hidden > 0
            && self
                .rows
                .iter()
                .all(|r| matches!(r, Row::Body(Item::User { key: i64::MIN, .. }, _)))
    }

    /// Count visible arrivals since the last read. A completion header arrives
    /// with its first receipt; later receipts inside a closed group stay hidden.
    pub fn unread(&self, since: i64, level: Level) -> usize {
        fn add(seqs: &mut HashSet<i64>, since: i64, seq: i64) {
            if seq > since && seq != i64::MAX {
                seqs.insert(seq);
            }
        }
        let mut seqs = HashSet::new();
        for row in &self.rows {
            match *row {
                Row::Body(item, body) => {
                    let seq = match item {
                        // A final reply appears in this level only when it is committed.
                        Item::Reply {
                            committed: Some(seq),
                            ..
                        } if level == Level::Conclusions && body => *seq,
                        _ => item.key(),
                    };
                    add(&mut seqs, since, seq);
                }
                Row::Activity(part) | Row::Detail(part) => add(&mut seqs, since, part.source().0),
                Row::Group { rows, open } => {
                    add(&mut seqs, since, rows[0].seq);
                    for r in rows[1..]
                        .iter()
                        .filter(|r| open || r.failed() || r.interrupted())
                    {
                        add(&mut seqs, since, r.seq);
                    }
                }
                Row::Folded { first_result, .. } => add(&mut seqs, since, first_result),
            }
        }
        seqs.len()
    }
}

/// Whether a feed item is shown at `level` outside the process records, and
/// whether a reply shows its text.
fn shown(item: &Item, level: Level, finals: &HashSet<i64>) -> Option<bool> {
    if matches!(item, Item::Line { kind: LineKind::Detailed, .. }) {
        return (level == Level::All).then_some(true);
    }
    if matches!(level, Level::All | Level::Collapse) {
        return Some(true);
    }
    let visible = match item {
        Item::User { .. } | Item::Approval { .. } | Item::Alert { .. } => true,
        Item::Report { .. } => level == Level::Hide,
        Item::Line { kind, tone, .. } => {
            *tone == Tone::Error
                || matches!(
                    kind,
                    LineKind::Decision
                        | LineKind::Question
                        | LineKind::Interrupted
                        | LineKind::Stalled
                )
        }
        Item::Reply {
            key,
            text,
            controls,
            ..
        } => {
            let body = level == Level::Hide || finals.contains(key);
            let visible = (body && !text.trim().is_empty())
                || controls.iter().any(|c| level.control(c.kind, body));
            return visible.then_some(body);
        }
        Item::Progress { .. } => false,
    };
    visible.then_some(true)
}

/// The last committed reply of each job's turn.
fn final_replies(items: &[Item]) -> HashSet<i64> {
    let mut turns = HashSet::new();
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
            } if turn.is_none() || turns.insert((*job, *turn)) => Some(*key),
            _ => None,
        })
        .collect()
}

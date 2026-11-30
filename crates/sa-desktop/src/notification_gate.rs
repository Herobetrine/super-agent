//! Desktop routing and the journal snapshot it consumes.

use super::{
    CompletionRow, Notice, NoticeKind, PendingRequest, PendingWatch, completion_head, open_journal,
    read_completion_rows,
};
use crate::host::Action;
use crate::ops::Pending;
use sa_store::{StatusCode, triage::TicketBadge};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const GRACE: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const VISIT_RETRY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    #[default]
    Visual,
    Sound,
    Both,
}

impl Mode {
    pub(crate) const ALL: [Self; 4] = [Self::Off, Self::Visual, Self::Sound, Self::Both];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Off => "关闭",
            Self::Visual => "仅通知",
            Self::Sound => "仅声音",
            Self::Both => "通知和声音",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Off => "0",
            Self::Visual => "1",
            Self::Sound => "sound",
            Self::Both => "both",
        }
    }

    fn from_key(key: Option<String>) -> Self {
        match key.as_deref() {
            Some("0") => Self::Off,
            Some("sound") => Self::Sound,
            Some("both") => Self::Both,
            _ => Self::Visual,
        }
    }

    pub(crate) fn visual(self) -> bool {
        matches!(self, Self::Visual | Self::Both)
    }

    fn sound(self) -> bool {
        matches!(self, Self::Sound | Self::Both)
    }
}

#[derive(Default)]
pub(crate) struct Preferences {
    mode: Mode,
    last_on: Mode,
}

impl Preferences {
    pub(crate) fn load(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut prefs = Self {
            mode: Mode::Off,
            ..Self::default()
        };
        prefs.set(Mode::from_key(get("notifications_last_on")));
        prefs.set(Mode::from_key(get("notifications")));
        prefs
    }

    pub(crate) fn save(&self, storage: &mut dyn eframe::Storage) {
        storage.set_string("notifications", self.mode.key().into());
        storage.set_string("notifications_last_on", self.last_on.key().into());
    }

    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }

    pub(crate) fn set(&mut self, mode: Mode) {
        self.mode = mode;
        if mode != Mode::Off {
            self.last_on = mode;
        }
    }

    pub(crate) fn toggled(&self) -> Mode {
        if self.mode == Mode::Off {
            self.last_on
        } else {
            Mode::Off
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Window {
    pub main: bool,
    pub focused: bool,
    pub ticket: Option<i64>,
    pub mode: Mode,
}

impl Window {
    fn viewed(self) -> Option<i64> {
        self.ticket.filter(|_| self.main && self.focused)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Visual {
    None,
    Toast,
    Card,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Delivery {
    pub notice: Notice,
    pub visual: Visual,
    pub sound: bool,
    pub title: Option<String>,
}

fn route(notice: Notice, window: Window) -> Option<Delivery> {
    if !window.main || window.viewed() == Some(notice.ticket) || window.mode == Mode::Off {
        return None;
    }
    let visual = if !window.mode.visual() {
        Visual::None
    } else if window.focused {
        Visual::Card
    } else {
        Visual::Toast
    };
    Some(Delivery {
        notice,
        visual,
        sound: window.mode.sound(),
        title: None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ResultKey {
    ticket: i64,
    job: i64,
    turn: i64,
    attempt: i64,
    state: String,
}

struct Ending {
    row: CompletionRow,
    attempt: i64,
}

struct DueResult {
    key: ResultKey,
    deadline: Instant,
}

#[derive(Default)]
struct Snapshot {
    head: i64,
    pending: Vec<PendingRequest>,
    results: Vec<Ending>,
    /// Grace periods checked against a journal transaction started after the deadline.
    checked: Vec<(ResultKey, bool)>,
    badges: BadgeUpdate,
}

#[derive(Default)]
enum BadgeUpdate {
    #[default]
    Legacy,
    Unchanged,
    Projected(Vec<TicketBadge>),
    Updated {
        tickets: BTreeSet<i64>,
        rows: Vec<TicketBadge>,
    },
}

struct VisitWrite {
    desired: i64,
    pending: Option<i64>,
    retry_at: Instant,
}

impl VisitWrite {
    fn submit(&mut self, ticket: i64, now: Instant, submit: impl FnOnce(Action) -> bool) -> bool {
        if self.pending.is_some() || now < self.retry_at {
            return false;
        }
        if submit(Action::TicketVisited { ticket, seq: self.desired }) {
            self.pending = Some(self.desired);
            true
        } else {
            self.retry_at = now + VISIT_RETRY;
            false
        }
    }
}

#[derive(Default)]
pub(crate) struct Gate {
    cursor: Option<i64>,
    pending: PendingWatch,
    needs_you: HashSet<i64>,
    unread: HashSet<i64>,
    durable_unread: Option<HashMap<i64, i64>>,
    snoozed: HashSet<i64>,
    displayed: HashMap<i64, i64>,
    viewed: Option<i64>,
    recorded_view: bool,
    visit_writes: HashMap<i64, VisitWrite>,
    persisted_visits: HashMap<i64, i64>,
    last_result: HashMap<i64, ResultKey>,
    waiting: BTreeMap<i64, DueResult>,
}

impl Gate {
    #[cfg(test)]
    pub(crate) fn has_baseline(&self) -> bool {
        self.cursor.is_some()
    }

    #[cfg(test)]
    pub(crate) fn processed(&self, seq: i64) -> bool {
        self.cursor.is_some_and(|cursor| cursor >= seq)
    }

    #[cfg(test)]
    pub(crate) fn result_waiting(&self, ticket: i64) -> bool {
        self.waiting.contains_key(&ticket)
    }

    pub(crate) fn view(&mut self, window: Window) {
        let viewed = window.viewed();
        if self.viewed != viewed {
            let previous = std::mem::replace(&mut self.viewed, viewed);
            self.recorded_view = false;
            if let Some(ticket) = previous {
                self.sync_unread(ticket);
            }
        }
        if let Some(ticket) = viewed {
            self.unread.remove(&ticket);
            self.waiting.remove(&ticket);
        }
    }

    pub(crate) fn displayed(&mut self, window: Window, seq: i64) {
        if let Some(ticket) = window.viewed() {
            let seen = self.displayed.entry(ticket).or_insert(seq);
            *seen = (*seen).max(seq);
        }
    }

    /// Call after the focused conversation has rendered the snapshot at `seq`.
    pub(crate) fn record_visit(
        &mut self,
        window: Window,
        seq: i64,
        unread: bool,
        submit: impl FnOnce(Action) -> bool,
    ) {
        let Some(ticket) = window.viewed() else { return };
        self.view(window);
        self.displayed(window, seq);
        let seen = self.visit_writes.get(&ticket).map(|visit| visit.desired)
            .or_else(|| self.persisted_visits.get(&ticket).copied());
        if self.recorded_view && (!unread || seen.is_some_and(|seen| seq <= seen)) {
            return;
        }
        self.recorded_view = true;
        let now = Instant::now();
        let visit = self.visit_writes.entry(ticket).or_insert(VisitWrite {
            desired: seq, pending: None, retry_at: now,
        });
        visit.desired = visit.desired.max(seq);
        visit.submit(ticket, now, submit);
    }

    pub(crate) fn visit_finished(&mut self, ticket: i64, seq: i64, ok: bool, now: Instant) {
        let Some(visit) = self.visit_writes.get_mut(&ticket).filter(|v| v.pending == Some(seq)) else {
            return;
        };
        visit.pending = None;
        visit.retry_at = if ok { now } else { now + VISIT_RETRY };
        if ok {
            let persisted = self.persisted_visits.entry(ticket).or_insert(seq);
            *persisted = (*persisted).max(seq);
            if visit.desired <= seq {
                self.visit_writes.remove(&ticket);
            }
        }
        self.sync_unread(ticket);
    }

    pub(crate) fn retry_visits(&mut self, ctx: &egui::Context, now: Instant, mut submit: impl FnMut(Action) -> bool) {
        let mut submitted = Vec::new();
        for (&ticket, visit) in &mut self.visit_writes {
            if visit.submit(ticket, now, &mut submit) {
                submitted.push(ticket);
            }
            if visit.pending.is_none() {
                ctx.request_repaint_after(visit.retry_at.saturating_duration_since(now));
            }
        }
        for ticket in submitted {
            self.sync_unread(ticket);
        }
    }

    fn is_durable_unread(&self, ticket: i64, seq: i64) -> bool {
        self.viewed != Some(ticket)
            && self.persisted_visits.get(&ticket).is_none_or(|&seen| seq > seen)
            && self.visit_writes.get(&ticket).and_then(|visit| visit.pending).is_none_or(|seen| seq > seen)
    }

    fn sync_unread(&mut self, ticket: i64) {
        if let Some(badges) = &self.durable_unread {
            if badges.get(&ticket).is_some_and(|&seq| self.is_durable_unread(ticket, seq)) {
                self.unread.insert(ticket);
            } else {
                self.unread.remove(&ticket);
            }
        }
    }

    pub(crate) fn unread(&self, ticket: i64) -> bool {
        self.unread.contains(&ticket)
    }

    pub(crate) fn count(&self) -> usize {
        self.unread.len() + self.needs_you.difference(&self.unread).count()
            - self.snoozed.iter().filter(|id| self.needs_you.contains(id) || self.unread.contains(id)).count()
    }

    fn apply_badge(&mut self, row: TicketBadge) {
        if let Some(seq) = row.unread_seq {
            self.durable_unread
                .get_or_insert_with(HashMap::new)
                .insert(row.ticket, seq);
        }
        if row.snoozed_until.is_some() {
            self.snoozed.insert(row.ticket);
        }
        if matches!(row.status, StatusCode::Approval | StatusCode::Question) {
            self.needs_you.insert(row.ticket);
        }
        self.sync_unread(row.ticket);
    }

    fn due(&self, now: Instant) -> Vec<ResultKey> {
        self.waiting
            .values()
            .filter(|result| now >= result.deadline)
            .map(|result| result.key.clone())
            .collect()
    }

    fn next_poll(&self, last: Instant) -> Instant {
        self.waiting
            .values()
            .map(|result| result.deadline)
            .filter(|&deadline| deadline > last)
            .fold(last + POLL_INTERVAL, std::cmp::min)
    }

    fn ingest(&mut self, snapshot: Snapshot, now: Instant, window: Window) -> Vec<Delivery> {
        if !window.main {
            return Vec::new();
        }
        self.view(window);
        let mut deliveries = Vec::new();
        let baseline = self.cursor.is_none_or(|cursor| snapshot.head < cursor);
        if baseline && self.cursor.is_some() {
            self.displayed.clear();
            self.persisted_visits.clear();
            self.visit_writes.clear();
            self.recorded_view = false;
        }
        match snapshot.badges {
            BadgeUpdate::Projected(badges) => {
                self.durable_unread = Some(HashMap::new());
                self.unread.clear();
                self.snoozed.clear();
                self.needs_you.clear();
                for row in badges {
                    self.apply_badge(row);
                }
            }
            BadgeUpdate::Updated { tickets, rows } => {
                let stored = self.durable_unread.get_or_insert_with(HashMap::new);
                for ticket in &tickets {
                    stored.remove(ticket);
                    self.unread.remove(ticket);
                    self.snoozed.remove(ticket);
                    self.needs_you.remove(ticket);
                }
                for row in rows {
                    self.apply_badge(row);
                }
            }
            BadgeUpdate::Legacy => {
                if self.durable_unread.take().is_some() {
                    self.unread.clear();
                }
                self.needs_you = snapshot.pending.iter().map(|row| row.ticket).collect();
                self.snoozed.clear();
            }
            BadgeUpdate::Unchanged => {}
        }
        if baseline {
            self.pending = PendingWatch::default();
        }
        deliveries.extend(
            self.pending
                .observe(&snapshot.pending)
                .into_iter()
                .filter(|notice| !self.snoozed.contains(&notice.ticket))
                .filter_map(|notice| route(notice, window)),
        );
        if baseline {
            self.last_result.clear();
            self.waiting.clear();
        } else {
            for ending in snapshot.results {
                self.record_result(ending, now, window, self.durable_unread.is_some());
            }
            for (key, valid) in snapshot.checked {
                if self
                    .waiting
                    .get(&key.ticket)
                    .is_some_and(|result| result.key == key && now >= result.deadline)
                {
                    self.waiting.remove(&key.ticket);
                    if valid && !self.snoozed.contains(&key.ticket) {
                        deliveries.extend(route(
                            Notice {
                                ticket: key.ticket,
                                kind: NoticeKind::Completion,
                                status: crate::labels::job_state(&key.state),
                            },
                            window,
                        ));
                    }
                }
            }
        }
        self.cursor = Some(snapshot.head);
        deliveries
    }

    fn record_result(&mut self, Ending { row, attempt }: Ending, now: Instant, window: Window, durable: bool) {
        if self.cursor.is_some_and(|cursor| row.seq <= cursor) {
            return;
        }
        let key = ResultKey {
            ticket: row.ticket,
            job: row.job,
            turn: row.turn,
            attempt,
            state: row.state,
        };
        if self.last_result.get(&key.ticket) == Some(&key) {
            return;
        }
        self.last_result.insert(key.ticket, key.clone());
        let displayed = self
            .displayed
            .get(&key.ticket)
            .is_some_and(|&seq| row.seq <= seq);
        if !displayed && window.viewed() != Some(key.ticket) {
            if !durable {
                self.unread.insert(key.ticket);
            }
            if self.snoozed.contains(&key.ticket) {
                return;
            }
            self.waiting.insert(
                key.ticket,
                DueResult {
                    key,
                    deadline: now + GRACE,
                },
            );
        }
    }
}

#[derive(Default)]
pub(crate) struct Watch {
    last: Option<Instant>,
    pending: Option<Pending<Snapshot>>,
    card_titles: Option<CardTitles>,
    phone: PendingWatch,
    reader: Arc<Mutex<JournalReader>>,
}

#[derive(Default)]
pub(crate) struct PollResult {
    pub deliveries: Vec<Delivery>,
    pub phone: Vec<Notice>,
}

struct CardTitles {
    cards: Vec<Delivery>,
    titles: Pending<HashMap<i64, String>>,
}

fn split_card_deliveries(deliveries: Vec<Delivery>) -> (Vec<Delivery>, Vec<Delivery>) {
    let mut tickets = HashSet::new();
    let mut immediate = Vec::new();
    let mut cards = Vec::new();
    for mut delivery in deliveries.into_iter().rev() {
        if delivery.visual != Visual::Card {
            immediate.push(delivery);
        } else if cards.len() < super::cards::MAX_VISIBLE && tickets.insert(delivery.notice.ticket)
        {
            cards.push(delivery);
        } else if delivery.sound {
            delivery.visual = Visual::None;
            immediate.push(delivery);
        }
    }
    immediate.reverse();
    cards.reverse();
    (immediate, cards)
}

impl Watch {
    #[cfg(test)]
    pub(crate) fn hold_snapshot(
        &mut self,
        path: std::path::PathBuf,
        gate: &Gate,
    ) -> impl FnOnce() + use<> {
        let cursor = gate.cursor;
        let (pending, tx) = Pending::controlled();
        self.pending = Some(pending);
        move || {
            tx.send(read_snapshot(&path, cursor, Vec::new()).map_err(|error| error.to_string()))
                .unwrap();
        }
    }

    pub(crate) fn view(&mut self, ticket: i64) {
        if let Some(lookup) = &mut self.card_titles {
            lookup.cards.retain(|card| card.notice.ticket != ticket);
        }
    }

    pub(crate) fn poll(
        &mut self,
        ctx: &egui::Context,
        data: &Path,
        gate: &mut Gate,
        window: Window,
    ) -> PollResult {
        let now = Instant::now();
        let mut output = PollResult::default();
        if let Some(lookup) = self.card_titles.take() {
            let Some(titles) = lookup.titles.poll() else {
                self.card_titles = Some(lookup);
                return output;
            };
            let titles = titles.unwrap_or_default();
            output
                .deliveries
                .extend(lookup.cards.into_iter().filter_map(|card| {
                    let mut delivery = route(card.notice, window)?;
                    if delivery.visual == Visual::Card {
                        delivery.title = titles.get(&delivery.notice.ticket).cloned();
                    }
                    Some(delivery)
                }));
        }
        if let Some(result) = self.pending.as_ref().and_then(Pending::poll) {
            self.pending = None;
            if let Ok(snapshot) = result {
                output.phone = self.phone.observe(&snapshot.pending);
                let (immediate, cards) = split_card_deliveries(gate.ingest(snapshot, now, window));
                output.deliveries.extend(immediate);
                if !cards.is_empty() {
                    let path = data.join(sa_store::DB_FILE);
                    let tickets = cards.iter().map(|card| card.notice.ticket).collect();
                    let titles = Pending::spawn(ctx, move || {
                        Ok(read_titles(&open_journal(&path)?, tickets)?)
                    });
                    self.card_titles = Some(CardTitles { cards, titles });
                }
            }
        }
        if self.pending.is_none() && self.card_titles.is_none() {
            let next = self.last.map_or(now, |last| gate.next_poll(last));
            if now >= next {
                let path = data.join(sa_store::DB_FILE);
                let cursor = gate.cursor;
                let due = gate.due(now);
                let reader = self.reader.clone();
                self.pending = Some(Pending::spawn(ctx, move || {
                    reader.lock().unwrap_or_else(|error| error.into_inner())
                        .read(&path, cursor, due, sa_engine::db::now())
                }));
                self.last = Some(now);
            } else {
                ctx.request_repaint_after(next - now);
            }
        }
        output
    }
}

#[derive(Default)]
struct JournalReader {
    connection: Option<(PathBuf, rusqlite::Connection)>,
    badges: BadgeCursor,
}

#[derive(Default)]
struct BadgeCursor {
    version: Option<i64>,
    head: Option<i64>,
    revision: Option<i64>,
    connecting: BTreeSet<i64>,
    snoozes: HashMap<i64, f64>,
    pending: HashSet<(i64, NoticeKind)>,
}

impl BadgeCursor {
    fn project(
        &self,
        conn: &rusqlite::Connection,
        head: i64,
        version: i64,
        pending: &HashSet<(i64, NoticeKind)>,
        at: f64,
    ) -> anyhow::Result<(BadgeUpdate, Option<i64>)> {
        let changed = self.version != Some(version) || self.head != Some(head);
        let revision = if changed {
            sa_store::triage::badge_revision(conn)?
        } else {
            self.revision
        };
        if self.head.is_none_or(|previous| head < previous)
            || (changed && (self.revision.is_none() || revision < self.revision))
        {
            let rows = sa_store::triage::read_badges(conn, at, None)?;
            return Ok((rows.map_or(BadgeUpdate::Legacy, BadgeUpdate::Projected), revision));
        }
        let mut tickets: BTreeSet<i64> = self.snoozes
            .iter()
            .filter_map(|(&ticket, &until)| (until <= at).then_some(ticket))
            .collect();
        tickets.extend(
            self.pending.symmetric_difference(pending).map(|&(ticket, _)| ticket),
        );
        if changed
            && let (Some(previous_head), Some(previous_revision)) = (self.head, self.revision)
        {
            tickets.extend(sa_store::triage::changed_badge_tickets(
                conn, previous_head, head, previous_revision, &self.connecting,
            )?);
        }
        if tickets.is_empty() {
            return Ok((BadgeUpdate::Unchanged, revision));
        }
        let rows = sa_store::triage::read_badges(conn, at, Some(&tickets))?;
        let update = rows.map_or(BadgeUpdate::Legacy, |rows| BadgeUpdate::Updated { tickets, rows });
        Ok((update, revision))
    }

    fn accept(
        &mut self,
        version: i64,
        head: i64,
        revision: Option<i64>,
        pending: HashSet<(i64, NoticeKind)>,
        update: &BadgeUpdate,
    ) {
        self.version = Some(version);
        self.head = Some(head);
        self.revision = revision;
        self.pending = pending;
        if matches!(update, BadgeUpdate::Legacy | BadgeUpdate::Projected(_)) {
            self.connecting.clear();
            self.snoozes.clear();
        }
        let rows = match update {
            BadgeUpdate::Projected(rows) => rows,
            BadgeUpdate::Updated { tickets, rows } => {
                for ticket in tickets {
                    self.connecting.remove(ticket);
                    self.snoozes.remove(ticket);
                }
                rows
            }
            BadgeUpdate::Legacy | BadgeUpdate::Unchanged => return,
        };
        for row in rows {
            if row.status == StatusCode::Connecting {
                self.connecting.insert(row.ticket);
            }
            if let Some(until) = row.snoozed_until {
                self.snoozes.insert(row.ticket, until);
            }
        }
    }
}

impl JournalReader {
    fn read(
        &mut self,
        path: &Path,
        cursor: Option<i64>,
        due: Vec<ResultKey>,
        at: f64,
    ) -> anyhow::Result<Snapshot> {
        if self.connection.as_ref().is_none_or(|(opened, _)| opened != path) {
            self.connection = Some((path.to_owned(), open_journal(path)?));
            self.badges = BadgeCursor::default();
        }
        let (_, conn) = self.connection.as_ref().expect("journal is open");
        // Read the version before starting the snapshot. A commit racing with
        // this read can cause one extra projection, never an undetected change.
        let version: i64 = conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        read_snapshot_on(conn, cursor, due, version, &mut self.badges, at)
    }
}

#[cfg(test)]
fn read_snapshot(
    path: &Path,
    cursor: Option<i64>,
    due: Vec<ResultKey>,
) -> anyhow::Result<Snapshot> {
    JournalReader::default().read(path, cursor, due, sa_engine::db::now())
}

fn read_snapshot_on(
    conn: &rusqlite::Connection,
    cursor: Option<i64>,
    due: Vec<ResultKey>,
    version: i64,
    cache: &mut BadgeCursor,
    at: f64,
) -> anyhow::Result<Snapshot> {
    let tx = conn.unchecked_transaction()?;
    let head = completion_head(&tx)?;
    let pending = super::read_pending(&tx)?;
    let pending_kinds = pending.iter().map(|row| (row.ticket, row.kind)).collect();
    let (badges, revision) = cache.project(&tx, head, version, &pending_kinds, at)?;
    let rows = read_completion_rows(&tx, cursor, head)?;
    let mut results = Vec::with_capacity(rows.len());
    let mut checked = Vec::with_capacity(due.len());
    if !rows.is_empty() || !due.is_empty() {
        let mut attempt = tx.prepare(
            "SELECT coalesce(max(seq),0) FROM events
             WHERE ticket=?1 AND job=?2 AND seq<=?3
               AND kind IN ('turn.admitted','retry') AND kind NOT IN ('delta','native')",
        )?;
        for row in rows {
            let seq = attempt
                .query_row(rusqlite::params![row.ticket, row.job, row.seq - 1], |r| {
                    r.get(0)
                })?;
            results.push(Ending { row, attempt: seq });
        }
        let mut current = tx.prepare(
            "SELECT 1 FROM jobs WHERE id=?1 AND ticket=?2 AND turn=?3 AND state=?4 AND parent IS NULL",
        )?;
        for key in due {
            let attempt_now: i64 =
                attempt.query_row(rusqlite::params![key.ticket, key.job, head], |r| r.get(0))?;
            let valid = attempt_now == key.attempt
                && current.exists(rusqlite::params![key.job, key.ticket, key.turn, key.state])?;
            checked.push((key, valid));
        }
    }
    tx.commit()?;
    cache.accept(version, head, revision, pending_kinds, &badges);
    Ok(Snapshot {
        head,
        pending,
        results,
        checked,
        badges,
    })
}

fn read_titles(
    connection: &rusqlite::Connection,
    tickets: BTreeSet<i64>,
) -> rusqlite::Result<HashMap<i64, String>> {
    use rusqlite::OptionalExtension as _;
    let mut titles = HashMap::new();
    if tickets.is_empty() {
        return Ok(titles);
    }
    let sql = if super::table_exists(connection, "studio_ticket_meta")? {
        if connection
            .prepare("SELECT 1 FROM pragma_table_info('studio_ticket_meta') WHERE name='title_source'")?
            .exists([])?
        {
            // Automatic titles are part of the sidebar read model. Cards
            // keep their operator title or goal while the sidebar is updated.
            "SELECT m.title,t.goal FROM tickets t LEFT JOIN studio_ticket_meta m
             ON m.ticket=t.id AND m.title_source IS NOT 'automatic' WHERE t.id=?1"
        } else {
            "SELECT m.title,t.goal FROM tickets t
             LEFT JOIN studio_ticket_meta m ON m.ticket=t.id WHERE t.id=?1"
        }
    } else {
        "SELECT NULL,goal FROM tickets WHERE id=?1"
    };
    let mut statement = connection.prepare(sql)?;
    for ticket in tickets {
        let title = statement
            .query_row([ticket], |row| {
                let title: Option<String> = row.get(0)?;
                let goal: String = row.get(1)?;
                Ok(super::cards::ticket_title(title.as_deref(), &goal))
            })
            .optional()?;
        if let Some(title) = title {
            titles.insert(ticket, title);
        }
    }
    Ok(titles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn card_titles_keep_the_goal_after_sidebar_title_generation() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE tickets(id INTEGER PRIMARY KEY,goal TEXT);
             CREATE TABLE studio_ticket_meta(ticket INTEGER PRIMARY KEY,title TEXT,title_source TEXT);
             INSERT INTO tickets VALUES (1,'Full goal'),(2,'Renamed goal'),(3,'Legacy goal');
             INSERT INTO studio_ticket_meta VALUES
                (1,'Automatic sidebar title','automatic'),
                (2,'Operator title','user'),
                (3,'Legacy operator title',NULL);",
        ).unwrap();
        let titles = read_titles(&conn, BTreeSet::from([1, 2, 3])).unwrap();
        assert_eq!(titles[&1], "Full goal");
        assert_eq!(titles[&2], "Operator title");
        assert_eq!(titles[&3], "Legacy operator title");
    }

    fn window(focused: bool, ticket: Option<i64>, mode: Mode) -> Window {
        Window {
            main: true,
            focused,
            ticket,
            mode,
        }
    }

    fn result(seq: i64, ticket: i64, turn: i64, state: &str) -> Ending {
        Ending {
            row: CompletionRow {
                seq,
                ticket,
                job: ticket,
                turn,
                state: state.into(),
            },
            attempt: 0,
        }
    }

    fn requests(approvals: &[(i64, i64)], questions: &[(i64, i64)]) -> Vec<PendingRequest> {
        [
            (NoticeKind::Approval, approvals),
            (NoticeKind::Question, questions),
        ]
        .into_iter()
        .flat_map(|(kind, rows)| {
            rows.iter()
                .map(move |&(id, ticket)| PendingRequest { id, ticket, kind })
        })
        .collect()
    }

    #[test]
    fn startup_baseline_counts_pending_tickets_without_announcements_or_unread() {
        let now = Instant::now();
        let mut gate = Gate::default();
        let deliveries = gate.ingest(
            Snapshot {
                head: 30,
                pending: requests(&[(1, 8), (2, 8)], &[(1, 8), (2, 9)]),
                results: vec![result(30, 3, 1, "done")],
                ..Snapshot::default()
            },
            now,
            window(false, None, Mode::Both),
        );
        assert!(deliveries.is_empty());
        assert!(!gate.unread(3));
        assert!(gate.due(now + GRACE).is_empty());
        assert_eq!(gate.count(), 2);
    }

    #[test]
    fn durable_baseline_uses_the_journal_and_ignores_already_persisted_sequences() {
        let mut gate = Gate::default();
        let now = Instant::now();
        let other = window(false, None, Mode::Both);
        let badge = TicketBadge {
            ticket: 8,
            status: StatusCode::FailedUnread,
            unread_seq: Some(15),
            snoozed_until: None,
        };
        assert!(gate.ingest(
            Snapshot { head: 15, badges: BadgeUpdate::Projected(vec![badge]), ..Snapshot::default() },
            now, other,
        ).is_empty());
        assert!(gate.unread(8));
        let foreground = window(true, Some(8), Mode::Both);
        gate.record_visit(foreground, 15, true, |_| true);
        gate.visit_finished(8, 15, true, now);
        gate.ingest(
            Snapshot { head: 15, badges: BadgeUpdate::Projected(vec![badge]), ..Snapshot::default() },
            now, other,
        );
        assert!(!gate.unread(8));
    }

    #[test]
    fn focused_render_submits_a_visit_once_then_at_new_unread_activity() {
        let mut gate = Gate::default();
        let focused = window(true, Some(8), Mode::Off);
        let unfocused = window(false, Some(8), Mode::Off);
        let mut visits = Vec::new();
        let mut submit = |action| {
            if let crate::host::Action::TicketVisited { ticket, seq } = action {
                visits.push((ticket, seq));
            }
            true
        };
        gate.record_visit(unfocused, 3, true, &mut submit);
        gate.record_visit(focused, 3, false, &mut submit);
        gate.visit_finished(8, 3, true, Instant::now());
        gate.record_visit(focused, 4, false, &mut submit);
        gate.record_visit(focused, 6, true, &mut submit);
        gate.record_visit(focused, 6, true, &mut submit);
        gate.visit_finished(8, 6, true, Instant::now());
        gate.view(unfocused);
        gate.record_visit(focused, 6, false, &mut submit);
        assert_eq!(visits, [(8, 3), (8, 6), (8, 6)]);
    }

    #[test]
    fn failed_visit_is_retried_after_switching_and_is_then_durable() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join(sa_store::DB_FILE);
        let host = crate::host::Host::start_with(data.path().into(), |_| vec![], || {}).unwrap();
        let db = host.engine().db();
        db.tx(|q| {
            q.conn().execute_batch(
                "INSERT INTO tickets(id,goal,cwd,writes,lead,created)
                    VALUES(1,'Inspect','.',0,'codex',unixepoch());
                 INSERT INTO jobs(id,ticket,agent,body,writing,depth,state)
                    VALUES(1,1,'codex','root',0,0,'done');
                 INSERT INTO events(seq,ts,ticket,job,turn,kind,payload,sha256)
                    VALUES(1,unixepoch(),1,1,1,'done','{}','');
                 CREATE TEMP TRIGGER reject_visit BEFORE INSERT ON ticket_triage
                   BEGIN SELECT raise(ABORT,'injected visit failure'); END;",
            )?;
            Ok(())
        }).unwrap();
        let mut gate = Gate::default();
        let now = Instant::now();
        let focused = window(true, Some(1), Mode::Both);
        let other = window(true, Some(2), Mode::Both);
        gate.ingest(read_snapshot(&path, None, Vec::new()).unwrap(), now, other);
        assert!(gate.unread(1));
        gate.record_visit(focused, 1, true, |action| host.submit(action));
        gate.view(other);
        assert!(!gate.unread(1));
        let next_outcome = || host.visit_outcomes.recv_timeout(Duration::from_secs(10)).unwrap();
        let failed = next_outcome();
        assert_eq!((failed.ticket, failed.seq, failed.persisted), (1, 1, false));
        gate.visit_finished(failed.ticket, failed.seq, failed.persisted, now);
        assert!(gate.unread(1));
        db.with(|q| Ok(q.conn().execute_batch("DROP TRIGGER reject_visit")?)).unwrap();
        let ctx = egui::Context::default();
        gate.retry_visits(&ctx, now, |_| panic!("retried before the delay"));
        gate.retry_visits(&ctx, now + VISIT_RETRY, |action| host.submit(action));
        let passed = next_outcome();
        assert_eq!((passed.ticket, passed.seq, passed.persisted), (1, 1, true));
        gate.visit_finished(passed.ticket, passed.seq, passed.persisted, now + VISIT_RETRY);
        assert!(!gate.unread(1));
        assert!(host.rx.try_recv().is_err());
        let reopened = sa_store::Store::open_read_only(data.path()).unwrap();
        assert!(!reopened.history("").unwrap()[0].unread);
    }

    #[test]
    fn journal_reader_projects_badges_only_on_change_or_snooze_expiry() {
        let data = tempfile::tempdir().unwrap();
        drop(sa_store::Store::open(data.path()).unwrap());
        let path = data.path().join(sa_store::DB_FILE);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch(
            "INSERT INTO tickets(id,goal,cwd,writes,lead,created) VALUES(1,'Inspect','.',0,'codex',0);
             INSERT INTO jobs(id,ticket,agent,body,writing,depth,state) VALUES(1,1,'codex','root',0,0,'done');",
        ).unwrap();
        let mut reader = JournalReader::default();
        assert!(matches!(reader.read(&path, None, vec![], 100.0).unwrap().badges, BadgeUpdate::Projected(_)));
        assert!(matches!(reader.read(&path, Some(0), vec![], 101.0).unwrap().badges, BadgeUpdate::Unchanged));
        sa_store::triage::snooze(&writer, 1, Some(104.0), 101.0).unwrap();
        assert!(matches!(reader.read(&path, Some(0), vec![], 102.0).unwrap().badges,
            BadgeUpdate::Updated { tickets, rows } if tickets == BTreeSet::from([1]) && rows[0].snoozed_until == Some(104.0)));
        assert!(matches!(reader.read(&path, Some(0), vec![], 103.0).unwrap().badges, BadgeUpdate::Unchanged));
        assert!(matches!(reader.read(&path, Some(0), vec![], 104.0).unwrap().badges,
            BadgeUpdate::Updated { tickets, rows } if tickets == BTreeSet::from([1]) && rows[0].snoozed_until.is_none()));
        assert!(matches!(reader.read(&path, Some(0), vec![], 105.0).unwrap().badges, BadgeUpdate::Unchanged));
    }

    #[test]
    fn streaming_badges_project_only_first_native_or_other_changed_tickets() {
        let data = tempfile::tempdir().unwrap();
        drop(sa_store::Store::open(data.path()).unwrap());
        let path = data.path().join(sa_store::DB_FILE);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch(
            "INSERT INTO tickets(id,goal,cwd,writes,lead,created)
               VALUES(1,'Historic unread','.',0,'codex',0),(2,'Historic read','.',0,'codex',0),
                     (3,'Streaming root','.',0,'codex',0);
             INSERT INTO jobs(id,ticket,parent,agent,body,writing,depth,state)
               VALUES(1,1,NULL,'codex','root',0,0,'done'),(2,2,NULL,'codex','root',0,0,'done'),
                     (3,3,NULL,'codex','root',0,0,'running'),(4,3,3,'codex','child',0,1,'running');
             INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256)
               VALUES(1,1,1,1,'done','{}',''),(1,3,3,1,'turn.admitted','{}','');",
        ).unwrap();
        let mut reader = JournalReader::default();
        let mut gate = Gate::default();
        let window = window(false, None, Mode::Off);
        let now = Instant::now();
        let baseline = reader.read(&path, None, vec![], 100.0).unwrap();
        assert!(matches!(&baseline.badges, BadgeUpdate::Projected(rows)
            if rows.len() == 3 && rows.iter().any(|row| row.ticket == 3 && row.status == StatusCode::Connecting)));
        gate.ingest(baseline, now, window);
        assert!(gate.unread(1));

        let mut poll = || reader.read(&path, None, vec![], 101.0).unwrap();
        writer.execute_batch(
            "INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256)
               VALUES(2,3,4,1,'native','{}',''),(2,3,3,1,'delta','{}','');",
        ).unwrap();
        assert!(matches!(poll().badges, BadgeUpdate::Unchanged));

        writer.execute(
            "INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256) VALUES(2,3,3,1,'native','{}','')",
            [],
        ).unwrap();
        let first = poll();
        assert!(matches!(&first.badges, BadgeUpdate::Updated { tickets, rows }
            if *tickets == BTreeSet::from([3]) && rows.len() == 1 && rows[0].status == StatusCode::Running));
        gate.ingest(first, now, window);
        assert!(gate.unread(1), "an unrelated cached badge is preserved");

        for _ in 0..2 {
            writer.execute_batch(
                "INSERT INTO events(ts,ticket,job,turn,kind,payload,sha256)
                   VALUES(2,3,3,1,'native','{}',''),(2,3,3,1,'delta','{}','');",
            ).unwrap();
            assert!(matches!(poll().badges, BadgeUpdate::Unchanged));
        }

        // State and visit writes can change badges without adding any event.
        writer.execute("UPDATE jobs SET state='waiting' WHERE id=3", []).unwrap();
        assert!(matches!(poll().badges, BadgeUpdate::Updated { tickets, rows }
            if tickets == BTreeSet::from([3]) && rows[0].status == StatusCode::WaitingBackground));
        sa_store::triage::visit(&writer, 1, 1, 102.0).unwrap();
        let visited = poll();
        assert!(matches!(&visited.badges, BadgeUpdate::Updated { tickets, rows }
            if *tickets == BTreeSet::from([1]) && rows[0].unread_seq.is_none()));
        gate.ingest(visited, now, window);
        assert!(!gate.unread(1));
        writer.execute("UPDATE ticket_triage SET settled_at=103 WHERE ticket=1", []).unwrap();
        assert!(matches!(poll().badges, BadgeUpdate::Updated { tickets, rows }
            if tickets == BTreeSet::from([1]) && rows.len() == 1));
    }

    #[test]
    fn routing_respects_focus_selection_and_all_four_modes() {
        for (mode, visual, sound) in [
            (Mode::Off, false, false),
            (Mode::Visual, true, false),
            (Mode::Sound, false, true),
            (Mode::Both, true, true),
        ] {
            for (focused, selected, expected) in [
                (false, Some(8), Visual::Toast),
                (true, Some(9), Visual::Card),
                (true, Some(8), Visual::None),
            ] {
                let notice = Notice {
                    ticket: 8,
                    kind: NoticeKind::Approval,
                    status: String::new(),
                };
                let delivery = route(notice.clone(), window(focused, selected, mode));
                if expected == Visual::None || mode == Mode::Off {
                    assert!(delivery.is_none());
                } else {
                    let delivery = delivery.unwrap();
                    assert_eq!(delivery.notice, notice);
                    assert_eq!(
                        delivery.visual,
                        if visual { expected } else { Visual::None }
                    );
                    assert_eq!(delivery.sound, sound);
                }
            }
        }
    }

    #[test]
    fn observer_does_not_initialize_the_gate_or_receive_notifications() {
        let mut gate = Gate::default();
        let observer = Window {
            main: false,
            ..window(false, None, Mode::Both)
        };
        assert!(
            gate.ingest(
                Snapshot {
                    head: 1,
                    pending: requests(&[(1, 4)], &[]),
                    results: vec![result(1, 5, 1, "failed")],
                    ..Snapshot::default()
                },
                Instant::now(),
                observer
            )
            .is_empty()
        );
        assert!(!gate.has_baseline());
        assert_eq!(gate.count(), 0);
        assert!(
            route(
                Notice {
                    ticket: 8,
                    kind: NoticeKind::Approval,
                    status: String::new()
                },
                observer
            )
            .is_none()
        );
    }

    #[test]
    fn repeated_pending_ids_and_result_rows_do_not_notify_twice() {
        let now = Instant::now();
        let mut gate = Gate::default();
        let view = window(false, None, Mode::Both);
        gate.ingest(Snapshot::default(), now, view);
        let pending = requests(&[(1, 8), (2, 8)], &[(1, 8)]);
        let first = gate.ingest(
            Snapshot {
                head: 2,
                pending: pending.clone(),
                results: vec![result(1, 8, 1, "failed"), result(2, 8, 1, "failed")],
                ..Snapshot::default()
            },
            now,
            view,
        );
        assert_eq!(
            first.into_iter().map(|d| d.notice.kind).collect::<Vec<_>>(),
            [NoticeKind::Approval, NoticeKind::Question]
        );
        let checked = gate
            .due(now + GRACE)
            .into_iter()
            .map(|key| (key, true))
            .collect();
        let second = gate.ingest(
            Snapshot {
                head: 3,
                pending,
                results: vec![result(2, 8, 1, "failed"), result(3, 8, 1, "failed")],
                checked,
                badges: BadgeUpdate::Legacy,
            },
            now + GRACE,
            view,
        );
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].notice.title(), "工单 #8 失败");
        assert!(gate.due(now + GRACE * 2).is_empty());
        assert_eq!(
            gate.count(),
            1,
            "pending approvals, question and unread result share a ticket"
        );
        assert_eq!(
            gate.ingest(
                Snapshot {
                    head: 4,
                    pending: requests(&[(3, 8)], &[]),
                    results: vec![result(4, 8, 2, "failed")],
                    ..Snapshot::default()
                },
                now + GRACE,
                view
            )
            .len(),
            1,
            "a later approval can alert again"
        );
        assert_eq!(
            gate.due(now + GRACE * 2).len(),
            1,
            "a later turn can alert again"
        );
    }

    #[test]
    fn grace_requires_five_seconds_and_a_fresh_matching_result() {
        let now = Instant::now();
        let view = window(false, Some(9), Mode::Both);
        let mut gate = Gate::default();
        gate.ingest(Snapshot::default(), now, view);
        let batch = Snapshot {
            head: 2,
            results: vec![result(1, 8, 1, "done"), result(2, 9, 1, "failed")],
            ..Snapshot::default()
        };
        assert!(gate.ingest(batch, now, view).is_empty());
        assert!(gate.due(now + GRACE - Duration::from_millis(1)).is_empty());
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join(sa_store::DB_FILE);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE events(seq INTEGER PRIMARY KEY, ticket INTEGER, job INTEGER,
                                 turn INTEGER, kind TEXT, payload TEXT);
             CREATE TABLE jobs(id INTEGER PRIMARY KEY, ticket INTEGER, turn INTEGER, state TEXT, parent INTEGER);
             CREATE TABLE tickets(id INTEGER PRIMARY KEY, goal TEXT);
             CREATE TABLE approvals(id INTEGER PRIMARY KEY, ticket INTEGER, decision TEXT);
             INSERT INTO events(seq) VALUES (2);
             INSERT INTO jobs VALUES (8,8,1,'done',NULL),(9,9,2,'failed',NULL);
             INSERT INTO tickets VALUES (8,'目标');",
        ).unwrap();
        let snapshot = read_snapshot(&path, gate.cursor, gate.due(now + GRACE)).unwrap();
        let delivered = gate.ingest(snapshot, now + GRACE, window(true, None, Mode::Both));
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].notice.ticket, 8);
        assert_eq!(delivered[0].visual, Visual::Card);
        assert!(gate.due(now + GRACE * 2).is_empty());
    }

    #[test]
    fn manual_retry_rearms_the_same_turn_and_status_once_per_attempt() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join(sa_store::DB_FILE);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE events(seq INTEGER PRIMARY KEY, ticket INTEGER, job INTEGER,
                                 turn INTEGER, kind TEXT, payload TEXT);
             CREATE TABLE jobs(id INTEGER PRIMARY KEY, ticket INTEGER, turn INTEGER, state TEXT, parent INTEGER);
             CREATE TABLE approvals(id INTEGER PRIMARY KEY, ticket INTEGER, decision TEXT);
             INSERT INTO jobs VALUES (8,8,1,'failed',NULL);
             INSERT INTO events VALUES (1,8,8,1,'turn.admitted','{}');",
        ).unwrap();
        let now = Instant::now();
        let other = window(true, Some(9), Mode::Visual);
        let mut gate = Gate::default();
        gate.ingest(read_snapshot(&path, None, Vec::new()).unwrap(), now, other);
        for (index, marker) in [(0_u32, 1_i64), (1, 4)] {
            if index == 1 {
                conn.execute("UPDATE jobs SET state='queued' WHERE id=8", [])
                    .unwrap();
                conn.execute("INSERT INTO events VALUES (4,8,8,1,'retry','null')", [])
                    .unwrap();
            }
            conn.execute("UPDATE jobs SET state='failed' WHERE id=8", [])
                .unwrap();
            conn.execute(
                "INSERT INTO events VALUES (?1,8,8,1,'failed','null'),(?2,8,8,1,'failed','null')",
                [marker + 1, marker + 2],
            )
            .unwrap();
            let now = now + GRACE * (2 * index);
            let snapshot = read_snapshot(&path, gate.cursor, Vec::new()).unwrap();
            assert!(gate.ingest(snapshot, now, other).is_empty());
            assert!(gate.unread(8));
            let due = gate.due(now + GRACE);
            assert_eq!(
                due.len(),
                1,
                "duplicate failure rows collapse within the attempt"
            );
            assert_eq!(due[0].attempt, marker);
            let snapshot = read_snapshot(&path, gate.cursor, due).unwrap();
            let deliveries = gate.ingest(snapshot, now + GRACE, other);
            assert_eq!(deliveries.len(), 1);
            assert_eq!(deliveries[0].notice.title(), "工单 #8 失败");
            gate.view(window(true, Some(8), Mode::Visual));
            assert!(!gate.unread(8));
        }
    }

    #[test]
    fn titles_are_read_only_for_cards_that_will_be_shown() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join(sa_store::DB_FILE);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE events(seq INTEGER PRIMARY KEY, ticket INTEGER, kind TEXT, payload TEXT);
             CREATE TABLE approvals(id INTEGER PRIMARY KEY, ticket INTEGER, decision TEXT);
             CREATE TABLE tickets(id INTEGER PRIMARY KEY, goal TEXT);
             INSERT INTO approvals VALUES (1,1,'pending');
             INSERT INTO tickets VALUES (1,x'FF'),(2,x'FF'),(3,x'FF'),
                                        (4,'目标 4'),(5,'目标 5'),(6,'目标 6'),(7,x'FF'),(8,x'FF');",
        )
        .unwrap();
        let now = Instant::now();
        let mut gate = Gate::default();
        let view = window(true, Some(3), Mode::Visual);
        gate.ingest(read_snapshot(&path, None, Vec::new()).unwrap(), now, view);
        conn.execute_batch(
            "INSERT INTO approvals VALUES (2,2,'pending'),(3,3,'pending'),(4,4,'pending'),
                                         (5,5,'pending'),(6,6,'pending');",
        )
        .unwrap();
        let batch = read_snapshot(&path, gate.cursor, Vec::new()).unwrap();
        let (immediate, cards) = split_card_deliveries(gate.ingest(batch, now, view));
        assert!(immediate.is_empty());
        let tickets: BTreeSet<_> = cards.iter().map(|card| card.notice.ticket).collect();
        assert_eq!(tickets, BTreeSet::from([4, 5, 6]));
        assert_eq!(read_titles(&conn, tickets).unwrap()[&4], "目标 4");

        conn.execute("INSERT INTO approvals VALUES (7,7,'pending')", [])
            .unwrap();
        let batch = read_snapshot(&path, gate.cursor, Vec::new()).unwrap();
        let (immediate, cards) =
            split_card_deliveries(gate.ingest(batch, now, window(false, None, Mode::Visual)));
        assert!(cards.is_empty());
        assert_eq!(immediate[0].visual, Visual::Toast);
        assert_eq!(immediate[0].notice.ticket, 7);

        conn.execute("INSERT INTO approvals VALUES (8,8,'pending')", [])
            .unwrap();
        let batch = read_snapshot(&path, gate.cursor, Vec::new()).unwrap();
        let (immediate, cards) =
            split_card_deliveries(gate.ingest(batch, now, window(true, None, Mode::Sound)));
        assert!(cards.is_empty());
        assert_eq!(immediate[0].visual, Visual::None);
        assert!(immediate[0].sound);
        assert_eq!(immediate[0].notice.ticket, 8);
    }

    #[test]
    fn pending_cards_keep_the_three_latest_requests_in_journal_order() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join(sa_store::DB_FILE);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE events(seq INTEGER PRIMARY KEY, ticket INTEGER, job INTEGER,
                                 turn INTEGER, kind TEXT, payload TEXT);
             CREATE TABLE jobs(id INTEGER PRIMARY KEY, ticket INTEGER, turn INTEGER, state TEXT, parent INTEGER);
             CREATE TABLE approvals(id INTEGER PRIMARY KEY, ticket INTEGER, decision TEXT);
             CREATE TABLE questions(id INTEGER PRIMARY KEY, ticket INTEGER, state TEXT);",
        ).unwrap();
        let now = Instant::now();
        let mut gate = Gate::default();
        let view = window(true, None, Mode::Visual);
        gate.ingest(read_snapshot(&path, None, Vec::new()).unwrap(), now, view);
        conn.execute_batch(
            r#"INSERT INTO approvals VALUES (1,40,'pending'),(2,20,'pending'),(3,10,'pending');
               INSERT INTO questions VALUES (1,30,'pending');
               INSERT INTO events VALUES
                 (1,40,40,1,'approval.request','{"approval":1}'),
                 (2,30,30,1,'ask','{"id":1}'),
                 (3,20,20,1,'approval.request','{"approval":2}'),
                 (4,10,10,1,'approval.request','{"approval":3}');"#,
        )
        .unwrap();
        let snapshot = read_snapshot(&path, gate.cursor, Vec::new()).unwrap();
        let (_, cards) = split_card_deliveries(gate.ingest(snapshot, now, view));
        assert_eq!(
            cards
                .iter()
                .rev()
                .map(|card| card.notice.ticket)
                .collect::<Vec<_>>(),
            [10, 20, 30],
        );

        conn.execute_batch(
            r#"INSERT INTO approvals VALUES (4,20,'pending'),(5,10,'pending'),(6,20,'pending');
               INSERT INTO questions VALUES (2,10,'pending');
               INSERT INTO events VALUES
                 (5,20,20,1,'approval.request','{"approval":4}'),
                 (6,10,10,1,'approval.request','{"approval":5}'),
                 (7,20,20,1,'approval.request','{"approval":6}'),
                 (8,10,10,1,'ask','{"id":2}');"#,
        )
        .unwrap();
        let snapshot = read_snapshot(&path, gate.cursor, Vec::new()).unwrap();
        let (_, cards) = split_card_deliveries(gate.ingest(snapshot, now, view));
        assert_eq!(
            cards
                .iter()
                .rev()
                .map(|card| (card.notice.ticket, card.notice.kind))
                .collect::<Vec<_>>(),
            [(10, NoticeKind::Question), (20, NoticeKind::Approval)],
        );
    }

    #[test]
    fn opening_a_ticket_cancels_grace_even_after_leaving_it() {
        let now = Instant::now();
        let mut gate = Gate::default();
        let other = window(true, Some(9), Mode::Both);
        gate.ingest(Snapshot::default(), now, other);
        gate.ingest(
            Snapshot {
                head: 1,
                results: vec![result(1, 8, 1, "partial")],
                ..Snapshot::default()
            },
            now,
            other,
        );
        assert!(gate.unread(8));
        gate.view(window(true, Some(8), Mode::Both));
        gate.view(other);
        assert!(!gate.unread(8));
        assert!(gate.due(now + GRACE).is_empty());
    }

    #[test]
    fn unread_counts_in_off_mode_including_selected_tickets_while_unfocused() {
        let now = Instant::now();
        let background = window(false, Some(8), Mode::Off);
        let mut gate = Gate::default();
        let approvals = [(1, 8), (2, 8), (3, 7)];
        gate.ingest(
            Snapshot {
                pending: requests(&approvals, &[]),
                ..Snapshot::default()
            },
            now,
            background,
        );
        assert!(
            gate.ingest(
                Snapshot {
                    head: 2,
                    pending: requests(&approvals, &[(1, 8)]),
                    results: vec![result(1, 8, 1, "interrupted"), result(2, 9, 1, "done")],
                    ..Snapshot::default()
                },
                now,
                background
            )
            .is_empty()
        );
        assert!(gate.unread(8));
        assert_eq!(gate.count(), 3);
        gate.view(window(true, Some(8), Mode::Off));
        assert!(!gate.unread(8));
        assert_eq!(
            gate.count(),
            3,
            "the pending approval/question still counts"
        );
        gate.view(window(true, Some(9), Mode::Off));
        assert!(!gate.unread(9));
        assert_eq!(gate.count(), 2);
        gate.ingest(
            Snapshot {
                head: 2,
                ..Snapshot::default()
            },
            now,
            background,
        );
        assert_eq!(gate.count(), 0, "resolved requests leave the badge count");
    }

    #[test]
    fn preferences_load_legacy_values_and_restore_the_persisted_last_mode() {
        #[derive(Default)]
        struct Storage(HashMap<String, String>);
        impl eframe::Storage for Storage {
            fn get_string(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn set_string(&mut self, key: &str, value: String) {
                self.0.insert(key.into(), value);
            }
            fn flush(&mut self) {}
        }
        use eframe::Storage as _;
        let mut storage = Storage::default();
        assert_eq!(
            Preferences::load(|key| storage.get_string(key)).mode(),
            Mode::Visual
        );
        storage.set_string("notifications", "0".into());
        let mut prefs = Preferences::load(|key| storage.get_string(key));
        assert_eq!(prefs.mode(), Mode::Off);
        assert_eq!(prefs.toggled(), Mode::Visual);
        prefs.set(Mode::Sound);
        prefs.set(prefs.toggled());
        prefs.save(&mut storage);
        let mut reopened = Preferences::load(|key| storage.get_string(key));
        assert_eq!(reopened.mode(), Mode::Off);
        reopened.set(reopened.toggled());
        assert_eq!(reopened.mode(), Mode::Sound);
        reopened.set(Mode::Both);
        reopened.save(&mut storage);
        assert_eq!(
            Preferences::load(|key| storage.get_string(key)).mode(),
            Mode::Both
        );
    }
}

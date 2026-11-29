//! Pair native calls within their execution. Older journals without a key use FIFO.
use crate::feed::{Item, ProgressRow, completed_state, failed_state};
use std::collections::{HashMap, HashSet, VecDeque};

type Source = (i64, usize);
/// Platform receipts are plain feed lines. Their ids are scoped to a job and turn.
pub type McpResults = HashMap<(Option<i64>, Option<i64>), HashMap<String, bool>>;

fn running(state: &str) -> bool {
    matches!(state, "running" | "started" | "waiting" | "queued")
}

/// Slot zero identifies the parent. Batch members occupy slots 1..=len.
pub fn slots(row: &ProgressRow) -> impl Iterator<Item = (usize, &str, &str)> {
    let name = if row.tool.is_empty() {
        row.label
            .trim_start_matches("调用 ")
            .trim_end_matches("已返回")
            .trim_end_matches("返回错误")
            .trim()
    } else {
        &row.tool
    };
    row.steps
        .is_empty()
        .then_some((0, name, row.state.as_str()))
        .into_iter()
        .chain(
            row.steps
                .iter()
                .enumerate()
                .map(|(i, step)| (i + 1, step.tool.as_str(), step.state.as_str())),
        )
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Calls {
    owner: HashMap<Source, Source>,
    settled: HashMap<Source, bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Display {
    Fold(usize),
    Direct,
    Superseded,
}

impl Calls {
    pub fn collect(items: &[Item], mcp_results: &McpResults) -> Self {
        let mut calls = Self::default();
        let mut keyed = HashMap::new();
        let mut pending: HashMap<_, VecDeque<(Source, bool)>> = HashMap::new();
        for item in items {
            let Item::Progress { rows, .. } = item else {
                continue;
            };
            for row in rows.iter().filter(|r| r.is_call()) {
                if let Some(done) = mcp_results
                    .get(&(row.job, row.turn))
                    .and_then(|results| results.get(&row.call_key))
                {
                    calls.settled.insert((row.seq, 0), *done);
                    continue;
                }
                for (slot, tool, state) in slots(row) {
                    let source = (row.seq, slot);
                    let key = if slot == 0 {
                        &row.call_key
                    } else {
                        &row.steps[slot - 1].call_key
                    };
                    let scope = (row.job, row.turn, row.agent.as_str());
                    let identity = (scope, key);
                    let known = keyed.get(&identity).copied();
                    let queue = pending
                        .entry((scope, row.task_id.as_str(), tool))
                        .or_default();
                    while queue
                        .front()
                        .is_some_and(|(start, _)| calls.settled.contains_key(start))
                    {
                        queue.pop_front();
                    }
                    let start = if let Some(start) = known {
                        start
                    } else if running(state) {
                        let progress =
                            row.label.ends_with(" 执行中") || row.label == "子代理等待模型请求重试";
                        if key.is_empty()
                            && progress
                            && let Some(&(start, _)) = queue.front()
                        {
                            start
                        } else {
                            queue.push_back((source, !key.is_empty()));
                            source
                        }
                    } else if key.is_empty() {
                        queue.pop_front().map_or(source, |(start, _)| start)
                    } else {
                        // A keyed receipt can claim a legacy start, never a
                        // different keyed start with the same display name.
                        queue
                            .iter()
                            .position(|(start, has_key)| {
                                !has_key && !calls.settled.contains_key(start)
                            })
                            .and_then(|i| queue.remove(i))
                            .map_or(source, |(start, _)| start)
                    };
                    if !key.is_empty() {
                        keyed.insert(identity, start);
                    }
                    calls.owner.insert(source, start);
                    if !running(state) {
                        calls.settled.insert(start, completed_state(state));
                    }
                }
            }
        }
        calls
    }

    pub fn display(&self, source: Source, state: &str) -> Display {
        if completed_state(state) {
            return Display::Fold(1);
        }
        if running(state) {
            match self.settled.get(self.owner.get(&source).unwrap_or(&source)) {
                Some(true) => return Display::Fold(0),
                Some(false) => return Display::Superseded,
                None => {}
            }
        }
        Display::Direct
    }

    pub fn totals(&self, rows: &[ProgressRow]) -> (usize, usize) {
        let mut ids = HashSet::new();
        let mut failed_calls = HashSet::new();
        let mut other_failures = 0;
        for row in rows {
            if row.is_call() {
                let mut member_failed = false;
                for (slot, _, state) in slots(row) {
                    let source = (row.seq, slot);
                    let owner = *self.owner.get(&source).unwrap_or(&source);
                    ids.insert(owner);
                    if failed_state(state) {
                        failed_calls.insert(owner);
                        member_failed = true;
                    }
                }
                if row.failed() && !member_failed {
                    // Some batches report only an overall failure.
                    failed_calls.insert((row.seq, 0));
                }
            } else {
                other_failures += usize::from(row.failed());
            }
        }
        (ids.len(), failed_calls.len() + other_failures)
    }
}

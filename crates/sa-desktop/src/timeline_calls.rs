//! Native activity preserves tool names and per-batch positions, but strips
//! invocation IDs. Pair receipts in arrival order within the same execution.
use crate::feed::{Item, ProgressRow, completed_state, failed_state};
use std::collections::{HashMap, HashSet, VecDeque};

type Source = (i64, usize);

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
                .map(|(i, (tool, state))| (i + 1, tool.as_str(), state.as_str())),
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
    pub fn collect(items: &[Item]) -> Self {
        let mut calls = Self::default();
        let mut pending: HashMap<_, VecDeque<Source>> = HashMap::new();
        for item in items {
            let Item::Progress { rows, .. } = item else {
                continue;
            };
            for row in rows.iter().filter(|r| r.is_call()) {
                for (slot, tool, state) in slots(row) {
                    let source = (row.seq, slot);
                    let scope = (
                        row.job,
                        row.turn,
                        row.agent.as_str(),
                        row.task_id.as_str(),
                        tool,
                    );
                    let queue = pending.entry(scope).or_default();
                    if running(state) {
                        // Claude tool_progress is an update to an existing
                        // call, whereas two starts of the same tool are two calls.
                        if (row.label.ends_with(" 执行中") || row.label == "子代理等待模型请求重试")
                            && let Some(&start) = queue.front()
                        {
                            calls.owner.insert(source, start);
                        } else {
                            queue.push_back(source);
                        }
                    } else if let Some(start) = queue.pop_front() {
                        calls.owner.insert(source, start);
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
        let mut failures = 0;
        for row in rows {
            if row.is_call() {
                let mut failed_steps = 0;
                for (slot, _, state) in slots(row) {
                    let source = (row.seq, slot);
                    ids.insert(*self.owner.get(&source).unwrap_or(&source));
                    failed_steps += usize::from(failed_state(state));
                }
                failures += failed_steps.max(usize::from(row.failed()));
            } else {
                failures += usize::from(row.failed());
            }
        }
        (ids.len(), failures)
    }
}

//! The M2.3 timeline: virtual list, levels, failure rule, loading states and
//! the step 1 benchmark.
use crate::app::App;
use crate::cli::Options;
use crate::data::DataSource;
use crate::timeline::Level;
use crate::virtual_list::RowKind;
use crate::worker::{Cmd, Msg, Worker};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use sa_store::{EventView, Snapshot};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

struct Window {
    ui: Harness<'static, App>,
    messages: mpsc::Sender<Msg>,
    commands: mpsc::Receiver<Cmd>,
}

impl Window {
    fn new(baseline: bool) -> Self {
        Self::with(baseline, false)
    }

    /// `baseline` draws the feed with the pre-M2.3 loop.
    fn with(baseline: bool, expand_all: bool) -> Self {
        let (messages, rx) = mpsc::channel();
        let (tx, commands) = mpsc::channel();
        let ui = Harness::builder()
            .with_size(egui::vec2(1280., 860.))
            .build_eframe(move |cc| {
                crate::theme::install_fonts(&cc.egui_ctx);
                let opts = Options {
                    demo: true,
                    at_top: true,
                    expand_all,
                    ..Default::default()
                };
                let mut app = App::new(
                    cc,
                    opts,
                    Worker { tx, rx },
                    Arc::new(Mutex::new(None)),
                    Err("演示数据".into()),
                );
                app.sidebar_open = false;
                app.inspector_open = false;
                app.timeline_baseline = baseline.then_some(0.);
                app
            });
        Self {
            ui,
            messages,
            commands,
        }
    }

    fn show(&mut self, snapshot: Snapshot, full: bool) {
        let ticket = snapshot.ticket.id;
        self.ui.state_mut().select(Some(ticket));
        self.messages
            .send(Msg::Snapshot {
                epoch: self.ui.state().epoch,
                ticket,
                full,
                snap: Box::new(snapshot),
            })
            .unwrap();
        self.ui.step();
    }

    fn wheel(&mut self, delta: f32) {
        self.ui.input_mut().events.extend([
            egui::Event::PointerMoved(egui::pos2(550., 260.)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0., delta),
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        self.ui.step();
    }

    fn reading(&self) -> &crate::timeline::Reading {
        let app = self.ui.state();
        &app.timelines[&app.view.as_ref().unwrap().id]
    }

    /// Whether a text run with exactly `text` was painted in the last frame.
    fn painted(&self, text: &str) -> bool {
        self.ui.output().shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::Shape::Text(t) if t.galley.job.text == text)
        })
    }
}

fn event(seq: i64, kind: &str, payload: Value) -> EventView {
    EventView {
        seq,
        kind: kind.into(),
        ts: 1000. + seq as f64,
        job: Some(101),
        turn: Some(seq),
        agent: Some("codex".into()),
        payload,
    }
}

fn snapshot() -> Snapshot {
    let mut s = crate::demo::DemoSource::new().snapshot(42, 0).unwrap();
    s.events.clear();
    s.cursor = 0;
    s.questions.clear();
    s.approvals.clear();
    s.jobs.clear();
    s.run = None;
    s.loading = false;
    s
}

/// 500 long messages: Markdown with code blocks and tables, and groups of
/// six tool calls.
fn mixed_ticket() -> Snapshot {
    let mut s = snapshot();
    let prose = "一段带有 **重点**、行内 `code` 和换行的长消息。".repeat(12);
    for n in 0..500 {
        let seq = n * 10 + 1;
        match n % 5 {
            0 => s.events.push(event(
                seq,
                if n == 0 { "user" } else { "user.follow" },
                json!(format!("目标 {n} {prose}")),
            )),
            1..=3 => {
                let body = format!(
                    "## 消息 {n}\n\n{prose}\n\n```rust\n{}\n```\n\n| 项 | 值 |\n|---|---|\n| {n} | 示例 |\n\n{prose}",
                    "let answer = 42;\n".repeat(7)
                );
                s.events.push(event(seq, "reply", json!({"text":body})));
            }
            _ => {
                for i in 0..6 {
                    s.events.push(event(seq + i, "activity", json!({"label":format!("读取文件 {n}-{i}"), "category":"tool","tool":"read","state":"completed"})));
                }
            }
        }
    }
    s
}

#[test]
#[ignore = "release scrolling benchmark; run with --release -- --ignored --nocapture --test-threads=1"]
fn timeline_scroll_benchmark() {
    for baseline in [true, false] {
        let mut w = Window::new(baseline);
        let snapshot = mixed_ticket();
        let start = Instant::now();
        w.show(snapshot, true);
        let first = start.elapsed();
        assert_eq!(w.ui.state().view.as_ref().unwrap().feed.items.len(), 500);
        let mut ms = Vec::new();
        for _ in 0..120 {
            let start = Instant::now();
            w.wheel(-320.);
            ms.push(start.elapsed().as_secs_f64() * 1000.);
        }
        let app = w.ui.state();
        let ticket = app.view.as_ref().unwrap().id;
        let offset = app
            .timeline_baseline
            .unwrap_or_else(|| app.timelines[&ticket].list.offset);
        assert!(
            offset > 1000.,
            "wheel did not move the benchmark viewport: {offset}"
        );
        ms.sort_by(f64::total_cmp);
        let mean = ms.iter().sum::<f64>() / ms.len() as f64;
        let p95 = ms[(ms.len() * 95).div_ceil(100) - 1];
        println!(
            "{}: first_frame_ms={:.2} mean_ms={mean:.2} p95_ms={:.2} frames={} offset={offset:.0}",
            if baseline { "before" } else { "after" },
            first.as_secs_f64() * 1000.,
            p95,
            ms.len()
        );
        assert!(
            baseline || p95 < 16.,
            "virtual p95 {p95:.2} ms exceeds the 16 ms budget"
        );
    }
}

#[test]
#[ignore = "requires SA_TIMELINE_JOURNAL pointing at a generated synthetic journal"]
fn timeline_journal_first_screen() {
    let path = std::path::PathBuf::from(
        std::env::var_os("SA_TIMELINE_JOURNAL").expect("synthetic journal directory"),
    );
    assert_ne!(
        path.canonicalize().unwrap(),
        sa_store::default_data_dir()
            .canonicalize()
            .unwrap_or_default()
    );
    let mut window = Window::new(false);
    window.ui.state_mut().opts.at_top = false;
    let start = Instant::now();
    let mut store = sa_store::Store::open_read_only(&path).unwrap();
    let ticket = store.history("").unwrap()[0].id;
    let snapshot = store
        .snapshot_within(ticket, 0, Duration::from_millis(120))
        .unwrap();
    let read = start.elapsed();
    let events = snapshot.events.len();
    let loading = snapshot.loading;
    window.show(snapshot, true);
    let elapsed = start.elapsed();
    println!(
        "journal: ticket={ticket} events={events} loading={loading} cold_read_ms={:.2} first_screen_ms={:.2}",
        read.as_secs_f64() * 1000.,
        elapsed.as_secs_f64() * 1000.
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "first screen took {elapsed:?}"
    );
}

fn tool(seq: i64, state: &str, name: &str) -> EventView {
    event(
        seq,
        "activity",
        json!({"label":name,"category":"tool","tool":"read","state":state}),
    )
}

/// An activity row of turn 1, as the store projects native frames.
fn act(seq: i64, category: &str, state: &str, label: &str) -> EventView {
    let name = label
        .trim_start_matches("调用 ")
        .trim_end_matches("已返回")
        .trim_end_matches("返回错误")
        .trim();
    let mut e = event(
        seq,
        "activity",
        json!({"label":label,"category":category,"state":state,"tool":if category == "tool" {name} else {""}}),
    );
    e.turn = Some(1);
    e
}

fn select_level(w: &mut Window, level: Level) {
    let current = w.ui.state().timeline_level;
    w.ui.get_by_label(&format!("显示：{}", current.label()))
        .click();
    w.ui.run_steps(2);
    w.ui.get_by_label(level.label()).click();
    w.ui.run_steps(3);
    assert_eq!(w.ui.state().timeline_level, level);
}

#[test]
fn open_timeline_replaces_a_tool_in_place_on_settlement_and_late_failure() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    let start = act(1, "tool", "running", "调用 Read");
    s.cursor = start.seq;
    s.events.push(start.clone());
    w.show(s.clone(), true);
    s.events.clear();
    for (cursor, state) in [(2, "unknown"), (3, "failed")] {
        let mut replacement = start.clone();
        replacement.payload["state"] = json!(state);
        s.cursor = cursor;
        s.replaced_activity = vec![replacement];
        if state == "failed" {
            s.events.push(act(cursor, "tool", state, "Read 返回错误"));
        }
        w.show(s.clone(), false);
        let v = w.ui.state().view.as_ref().unwrap();
        let rows: Vec<_> = v.feed.items.iter().filter_map(|item| match item {
            crate::feed::Item::Progress { rows, .. } => Some(rows),
            _ => None,
        }).flatten().collect();
        assert_eq!(rows.len(), if state == "unknown" { 1 } else { 2 });
        assert_eq!((rows[0].seq, rows[0].state.as_str()), (start.seq, state));
    }
}

#[test]
fn reopened_failed_start_and_receipt_count_as_one_failure() {
    let mut s = snapshot();
    let mut start = act(1, "tool", "failed", "Bash · 失败");
    start.payload["callKey"] = json!("call-1");
    let mut receipt = act(2, "tool", "failed", "Bash 返回错误");
    receipt.payload["callKey"] = json!("call-1");
    let mut unconfirmed = act(3, "tool", "failed", "Read · 失败");
    unconfirmed.payload["callKey"] = json!("call-2");
    s.events = vec![start, receipt, unconfirmed];
    let feed = crate::feed::build(&s.ticket, &s.jobs, &s.events);
    let rows = feed.items.iter().find_map(|item| match item {
        crate::feed::Item::Progress { rows, .. } => Some(rows),
        _ => None,
    }).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(feed.calls.totals(&rows[..2]), (1, 1));
    assert_eq!(feed.calls.totals(rows), (2, 2));
}

#[test]
fn failure_survives_collapsing_and_all_four_levels() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![
        event(1, "user", json!("目标")),
        tool(2, "completed", "读取甲"),
        tool(3, "completed", "读取乙"),
        tool(4, "failed", "读取丙失败"),
    ];
    w.show(s, true);
    w.ui.run_steps(3);
    // The group with a failure is open, with the failure word in red.
    let title = "3 次调用，含 1 次失败";
    assert!(w.ui.query_by_label("读取甲").is_some());
    assert!(w.ui.query_by_label("读取丙失败").is_some());
    let red = w.ui.state().pal.fail.fg;
    assert!(w.ui.output().shapes.iter().any(|shape| {
        let egui::Shape::Text(t) = &shape.shape else {
            return false;
        };
        let job = &t.galley.job;
        job.text == title
            && job
                .sections
                .iter()
                .any(|s| s.format.color == red && &job.text[s.byte_range.clone()] == "失败")
            && job
                .sections
                .iter()
                .all(|s| s.format.color != red || &job.text[s.byte_range.clone()] == "失败")
    }));
    // Closing it never folds the failure.
    w.ui.get_by_label(title).click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("读取甲").is_none());
    assert!(w.ui.query_by_label("读取丙失败").is_some());
    select_level(&mut w, Level::Collapse);
    assert!(w.ui.query_by_label("读取甲").is_none());
    assert!(w.ui.query_by_label("读取丙失败").is_some());
    w.ui.get_by_label("已完成 2 次调用").click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("读取甲").is_some());
    assert!(w.ui.query_by_label("读取乙").is_some());
    assert!(w.ui.query_by_label("读取丙失败").is_some());
    for level in [Level::Hide, Level::Conclusions] {
        select_level(&mut w, level);
        assert!(w.ui.query_by_label("已完成 2 次调用").is_none());
        assert!(w.ui.query_by_label("读取乙").is_none());
        assert!(w.ui.query_by_label("读取丙失败").is_some());
        assert!(w.ui.query_by_label("目标").is_some());
    }
}

#[test]
fn native_calls_count_once_and_fold_with_routine_progress() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![
        event(1, "user", json!("修复")),
        act(2, "run", "running", "Claude Code 已启动"),
        act(3, "tool", "running", "调用 Read"),
        act(4, "tool", "completed", "Read 已返回"),
        act(5, "tool", "running", "调用 Bash"),
        act(6, "tool", "failed", "Bash 返回错误"),
        act(7, "tool", "running", "调用 Edit"),
        event(8, "reply", json!({"text":"第一轮回复"})),
        act(9, "run", "running", "调度器已接单"),
        act(10, "tool", "running", "调用 Grep"),
        act(11, "tool", "completed", "Grep 已返回"),
    ];
    w.show(s, true);
    w.ui.run_steps(3);
    // A start row and its result are one call; the running Edit is one more.
    assert!(w.ui.query_by_label("3 次调用，含 1 次失败").is_some());
    assert!(w.ui.query_by_label("调用 Read").is_some(), "a group with a failure starts open");
    // A group without failures starts closed under today's summary.
    let summary = match &w.ui.state().view.as_ref().unwrap().feed.items[3] {
        crate::feed::Item::Progress { rows, .. } => crate::feed::group_summary(rows),
        other => panic!("expected a group, got {other:?}"),
    };
    assert!(summary.starts_with("3 条进展 · "), "{summary}");
    assert!(w.ui.query_by_label("调用 Grep").is_none());
    w.ui.get_by_label(&summary).click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("调用 Grep").is_some());

    select_level(&mut w, Level::Collapse);
    assert!(w.ui.query_by_label("调用 Edit").is_some(), "unmatched start");
    assert!(w.ui.query_by_label("Bash 返回错误").is_some());
    for hidden in ["Claude Code 已启动", "调用 Read", "Read 已返回", "调用 Bash", "调度器已接单"] {
        assert!(w.ui.query_by_label(hidden).is_none(), "{hidden}");
    }
    assert_eq!(w.ui.get_all_by_label("已完成 1 次调用").count(), 2);
    w.ui.get_all_by_label("已完成 1 次调用").next().unwrap().click();
    w.ui.run_steps(2);
    for shown in ["Claude Code 已启动", "调用 Read", "Read 已返回", "调用 Edit"] {
        assert!(w.ui.query_by_label(shown).is_some(), "{shown}");
    }
    select_level(&mut w, Level::Hide);
    assert!(w.ui.query_by_label("Bash 返回错误").is_some());
    assert!(w.ui.query_by_label("第一轮回复").is_some());
    for hidden in ["已完成 1 次调用", "Read 已返回", "调用 Edit", "Grep 已返回"] {
        assert!(w.ui.query_by_label(hidden).is_none(), "{hidden}");
    }
}

#[test]
fn conclusions_keep_turn_finals_questions_approvals_and_interruptions() {
    let mut s = snapshot();
    let mut draft = event(2, "reply", json!({"text":"第一轮中途"}));
    draft.turn = Some(1);
    let mut final1 = event(3, "reply", json!({"text":"第一轮结论"}));
    final1.turn = Some(1);
    s.events = vec![
        event(1, "user", json!("目标")),
        draft,
        final1,
        event(4, "reply", json!({"text":"第二轮结论"})),
        event(5, "ask", json!({"id":3,"question":"继续吗？"})),
        event(6, "interrupted", json!("操作已中断")),
        event(
            7,
            "approval.request",
            json!({"approval":2,"action":{"tool":"read"}}),
        ),
        event(8, "send", json!({"to":"claude","role":"派发的审查"})),
        event(9, "activity", json!({"label":"进展汇报 · 阶段进展","category":"report","state":"reported"})),
    ];
    let mut w = Window::new(false);
    w.ui.set_size(egui::vec2(1280., 1250.));
    w.show(s, true);
    w.ui.run_steps(3);
    select_level(&mut w, Level::Hide);
    assert!(w.ui.query_by_label("第一轮中途").is_some());
    assert!(w.ui.query_by_label("阶段进展").is_some(), "the executor's own report is text");
    assert!(w.ui.query_by_label("派发的审查").is_none());
    select_level(&mut w, Level::Conclusions);
    assert!(w.ui.query_by_label("第一轮中途").is_none());
    assert!(w.ui.query_by_label("阶段进展").is_none());
    for text in ["目标", "第一轮结论", "第二轮结论", "向你提问", "操作已中断", "审批请求"] {
        assert!(w.ui.query_by_label(text).is_some(), "{text}");
    }
}

#[test]
fn process_only_range_can_show_everything_again() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![tool(5, "completed", "已读"), tool(6, "running", "正在读")];
    w.show(s, true);
    w.ui.run_steps(3);
    select_level(&mut w, Level::Hide);
    assert!(w.ui.query_by_label("当前视图已隐藏 2 条过程记录").is_some());
    w.ui.get_by_label("显示全部过程").click();
    w.ui.run_steps(2);
    assert_eq!(w.ui.state().timeline_level, Level::All);
    assert!(w.ui.query_by_label("当前视图已隐藏 2 条过程记录").is_none());
}

#[test]
fn replay_failure_retries_and_then_shows_the_beginning() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![event(1, "user", json!("目标"))];
    s.loading = true;
    w.show(s.clone(), true);
    w.ui.run_steps(2);
    assert!(
        w.ui.query_by_label("正在载入较早的执行记录 · 工具与子任务活动稍后显示")
            .is_some()
    );
    assert!(w.ui.query_by_label("已到对话开头").is_none());
    w.messages
        .send(Msg::SnapshotError {
            epoch: w.ui.state().epoch,
            ticket: s.ticket.id,
            error: "读取超时".into(),
        })
        .unwrap();
    w.ui.run_steps(3);
    assert!(w.ui.query_by_label("无法载入较早记录：读取超时").is_some());
    assert!(w.ui.query_by_label("无法读取这个工单").is_none());
    assert!(w.ui.query_by_label("目标").is_some(), "the loaded messages stay");
    // Both a preliminary poll and a completed poll preserve the error
    // until the explicit retry acknowledges it.
    w.show(s.clone(), true);
    assert!(w.ui.query_by_label("无法载入较早记录：读取超时").is_some());
    let mut caught_up = s.clone();
    caught_up.loading = false;
    w.show(caught_up, true);
    assert!(w.ui.query_by_label("无法载入较早记录：读取超时").is_some());
    w.show(s.clone(), true);
    w.ui.get_by_label("重试").click();
    w.ui.run_steps(2);
    assert!(w.commands.try_iter().any(|c| matches!(c, Cmd::Refresh)));
    assert!(
        w.ui.query_by_label("正在载入较早的执行记录 · 工具与子任务活动稍后显示")
            .is_some()
    );
    s.loading = false;
    w.show(s, true);
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("已到对话开头").is_some());
    assert!(w.ui.query_by_label("重试").is_none());
}

#[test]
fn platform_mcp_receipts_settle_only_the_matching_start() {
    use crate::timeline_calls::Display;
    const RUNNING: &str = "正在调用已授权的 MCP 工具";
    let start = |seq, id| {
        let mut e = event(
            seq,
            "activity",
            json!({"label":RUNNING, "category":"tool", "state":"running",
            "callKey":sa_store::mcp_call_key(id).unwrap()}),
        );
        e.turn = Some(2);
        e
    };
    let receipt = |seq, id, state| {
        let mut e = event(
            seq,
            "mcp.result",
            json!({"id":id, "server":"s", "tool":"read", "state":state}),
        );
        e.turn = Some(2);
        e
    };
    let mut w = Window::new(false);
    let mut s = snapshot();
    w.ui.state_mut().timeline_level = Level::Collapse;
    let mut other_turn = receipt(1, "a", "error");
    other_turn.turn = Some(1);
    other_turn.payload["tool"] = json!("other");
    s.events = vec![other_turn, start(2, "a"), start(3, "b")];
    w.show(s.clone(), true);
    w.ui.run_steps(2);
    assert_eq!(w.ui.get_all_by_label(RUNNING).count(), 2);

    s.events = vec![receipt(4, "b", "done")];
    w.show(s.clone(), false);
    w.ui.run_steps(2);
    assert_eq!(w.ui.get_all_by_label(RUNNING).count(), 1);
    let calls = &w.ui.state().view.as_ref().unwrap().feed.calls;
    assert!(calls.display((2, 0), "running") == Display::Direct);
    assert!(calls.display((3, 0), "running") == Display::Fold(0));
    assert!(w.ui.query_by_label("已完成 1 次调用").is_some());
    assert!(w.ui.query_by_label("工具调用完成 · s / read").is_none());

    s.events = vec![receipt(5, "a", "error")];
    w.show(s, false);
    w.ui.run_steps(2);
    let calls = &w.ui.state().view.as_ref().unwrap().feed.calls;
    assert!(calls.display((2, 0), "running") == Display::Superseded);
    assert!(w.ui.query_by_label(RUNNING).is_none());
    assert!(w.ui.query_by_label("已完成 1 次调用").is_some());
    assert!(w.ui.query_by_label("工具调用失败 · s / read").is_some());
    w.ui.get_by_label("已完成 1 次调用").click();
    w.ui.run_steps(2);
    assert_eq!(
        w.ui.get_all_by_label(RUNNING).count(),
        1,
        "only the successful start belongs in the fold"
    );
    assert!(w.ui.query_by_label("工具调用完成 · s / read").is_some());
    assert!(w.ui.query_by_label("工具调用失败 · s / read").is_some());
}

#[test]
fn a_fold_header_becomes_unread_when_its_first_result_arrives() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    w.ui.state_mut().opts.at_top = false;
    w.ui.state_mut().timeline_level = Level::Collapse;
    s.events = (1..=30)
        .map(|seq| event(seq, "reply", json!({"text":format!("回复 {seq}")})))
        .collect();
    s.events.push(act(31, "tool", "running", "调用 Read"));
    w.show(s.clone(), true);
    w.ui.run_steps(4);
    assert!(w.ui.query_by_label("调用 Read").is_some());
    w.wheel(600.);
    w.ui.run_steps(10);
    assert!(w.ui.query_by_label("↓ 跳到最新").is_some());

    s.events = vec![act(32, "tool", "completed", "Read已返回")];
    w.show(s.clone(), false);
    w.ui.run_steps(3);
    w.ui.get_by_label("↓ 1 条新消息").click();
    w.ui.run_steps(4);
    assert!(w.ui.query_by_label("已完成 1 次调用").is_some());
    // The start still anchors the group and its expand/collapse state.
    let feed = &w.ui.state().view.as_ref().unwrap().feed;
    let projection = crate::timeline::Projection::new(feed, Level::Collapse, w.reading(), false);
    assert!(
        projection
            .rows
            .iter()
            .any(|row| matches!(row, crate::timeline::Row::Folded { key: (31, 0), .. }))
    );
    w.wheel(600.);
    w.ui.run_steps(10);
    s.events = vec![act(33, "tool", "completed", "Grep已返回")];
    w.show(s, false);
    w.ui.run_steps(3);
    // Updating an already-read, closed header does not create another visible item.
    assert!(w.ui.query_by_label("↓ 跳到最新").is_some());
}

#[test]
fn scrolled_up_counts_only_visible_arrivals_and_jumps_to_latest() {
    let mut w = Window::new(false);
    let mut s = mixed_ticket();
    let ticket = s.ticket.id;
    w.ui.state_mut().opts.at_top = false;
    w.ui.state_mut().timeline_level = Level::Hide;
    w.show(s.clone(), true);
    w.ui.run_steps(4);
    assert!(w.ui.state().timelines[&ticket].following);
    w.wheel(950.);
    w.ui.run_steps(8);
    assert!(w.ui.query_by_label("↓ 跳到最新").is_some());
    s.events = vec![
        tool(6000, "completed", "隐藏的成功"),
        tool(6001, "error", "可见的失败"),
        event(6002, "reply", json!({"text":"新回复"})),
    ];
    w.show(s.clone(), false);
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("↓ 2 条新消息").is_some());
    s.events = (6003..6104)
        .map(|n| event(n, "user.follow", json!(format!("跟进 {n}"))))
        .collect();
    w.show(s, false);
    w.ui.run_steps(2);
    w.ui.get_by_label("↓ 99+ 条新消息").click();
    w.ui.run_steps(4);
    assert!(w.ui.state().timelines[&ticket].following);
    assert!(w.ui.query_by_label("↓ 99+ 条新消息").is_none());
    assert!(w.ui.query_by_label("跟进 6103").is_some());
}

#[test]
fn the_bottom_follows_new_content_within_48_px() {
    let mut w = Window::new(false);
    let mut s = mixed_ticket();
    w.ui.state_mut().opts.at_top = false;
    w.show(s.clone(), true);
    w.ui.run_steps(4);
    let at_bottom = |w: &Window| {
        let r = w.reading();
        (r.list.offset - r.last_max).abs() < 0.5
    };
    assert!(w.reading().following && at_bottom(&w));
    let mut next = 6000;
    let mut arrive = |w: &mut Window, s: &mut Snapshot| {
        s.events = vec![event(next, "reply", json!({"text":format!("新到达 {next}\n\n{}", "长段落。".repeat(80))}))];
        next += 1;
        w.show(s.clone(), false);
        w.ui.run_steps(3);
    };
    let before = w.reading().last_max;
    arrive(&mut w, &mut s);
    assert!(w.reading().last_max > before + 100.0);
    assert!(at_bottom(&w), "the view followed the new reply");
    assert!(w.ui.query_by_label("↓ 跳到最新").is_none());

    // Up to 48 px above the bottom still counts as the bottom.
    w.wheel(30.);
    w.ui.run_steps(10);
    let r = w.reading();
    assert!(r.list.offset < r.last_max - 20.0 && r.following);
    arrive(&mut w, &mut s);
    assert!(at_bottom(&w));

    // Further up, new content does not move the view.
    w.wheel(200.);
    w.ui.run_steps(10);
    assert!(!w.reading().following);
    let (offset, anchor) = (w.reading().list.offset, w.reading().list.anchor());
    arrive(&mut w, &mut s);
    assert!((w.reading().list.offset - offset).abs() < 1.0);
    assert_eq!(w.reading().list.anchor(), anchor);
    assert!(w.ui.query_by_label("↓ 1 条新消息").is_some());
}

#[test]
fn virtual_rows_measure_around_the_viewport_and_restore_each_ticket() {
    let mut w = Window::new(false);
    let a = mixed_ticket();
    let id = a.ticket.id;
    w.show(a.clone(), true);
    for _ in 0..8 {
        w.wheel(-370.);
    }
    w.ui.run_steps(25);
    let first = &w.ui.state().timelines[&id].list;
    assert!(first.offset > 500.);
    assert!((1..30).contains(&first.laid_out));
    let original = first.offset;
    let anchor = first.anchor().unwrap();
    let mut b = a.clone();
    b.ticket.id = id + 1;
    w.show(b.clone(), true);
    assert!(w.ui.state().timelines[&(id + 1)].list.offset < 1.);
    w.wheel(-600.);
    w.ui.run_steps(25);
    let second = w.ui.state().timelines[&(id + 1)].list.offset;
    w.show(a.clone(), true);
    w.ui.run_steps(2);
    assert!((w.ui.state().timelines[&id].list.offset - original).abs() < 1.);
    // Move an unmeasured variable-height row immediately before the anchor,
    // as can happen when a budgeted history snapshot is replaced.
    let mut updated = a;
    let at = updated
        .events
        .iter()
        .position(|event| event.seq >= anchor.0.seq)
        .unwrap();
    let seq = updated.events[at].seq - 1;
    updated.events.insert(
        at,
        event(seq, "user.follow", json!("较早的补录 ".repeat(180))),
    );
    w.show(updated, true);
    w.ui.run_steps(4);
    let measured = &w.ui.state().timelines[&id].list;
    let (row, inset) = measured.anchor().unwrap();
    assert_eq!(row, anchor.0);
    assert!((inset - anchor.1).abs() < 1.);
    assert!(measured.offset > original);
    // Rewrapping at another width keeps the same row at the top.
    w.ui.set_size(egui::vec2(680., 860.));
    w.ui.run_steps(4);
    let narrow = w.ui.state().timelines[&id].list.anchor().unwrap();
    assert_eq!(narrow.0, row);
    assert!((narrow.1 - inset).abs() < 1.);
    w.ui.set_size(egui::vec2(1280., 860.));
    w.show(b, true);
    w.ui.run_steps(2);
    assert!((w.ui.state().timelines[&(id + 1)].list.offset - second).abs() < 1.);
}

#[test]
fn another_level_keeps_the_record_at_the_top() {
    let mut w = Window::with(false, true);
    let s = mixed_ticket();
    w.show(s, true);
    // Scroll until an open group of calls is at the top of the view.
    let mut tries = 0;
    while w.reading().list.anchor().is_none_or(|(id, _)| id.kind != RowKind::Group) {
        w.wheel(-90.);
        w.ui.run_steps(4);
        tries += 1;
        assert!(tries < 200, "no group reached the top");
    }
    let (group, _) = w.reading().list.anchor().unwrap();
    // `隐藏成功调用` hides it: the nearest preceding reply takes its place.
    select_level(&mut w, Level::Hide);
    w.ui.run_steps(3);
    let (next, inset) = w.reading().list.anchor().unwrap();
    assert_eq!((next.seq, next.kind), (group.seq - 10, RowKind::Body));
    assert!(inset < 1.0, "{inset}");
    // A reply visible in both levels keeps its exact place.
    w.wheel(-150.);
    w.ui.run_steps(10);
    let (reply, inset) = w.reading().list.anchor().unwrap();
    select_level(&mut w, Level::Conclusions);
    w.ui.run_steps(3);
    let (same, kept) = w.reading().list.anchor().unwrap();
    assert_eq!(same, reply);
    assert!((kept - inset).abs() < 1.0);
}

#[test]
fn all_level_lays_out_rows_like_the_previous_feed() {
    let mut s = snapshot();
    s.events = vec![
        event(1, "user", json!("甲的目标")),
        event(2, "reply", json!({"text":"第一段回复\n\n- 条目一\n- 条目二"})),
        act(3, "tool", "running", "调用 Read"),
        act(4, "tool", "completed", "Read 已返回"),
        act(5, "run", "completed", "原生轮次已完成"),
        event(6, "send", json!({"to":"claude","role":"审查改动"})),
        event(7, "reply", json!({"text":"第二段回复"})),
        event(8, "user.follow", json!("追加的指令")),
        act(9, "tool", "running", "调用 Bash"),
        event(10, "reply", json!({"text":"第三段回复"})),
    ];
    let labels = [
        "甲的目标",
        "第一段回复",
        "条目二",
        "调用 Read",
        "Read 已返回",
        "原生轮次已完成",
        "审查改动",
        "第二段回复",
        "追加的指令",
        "调用 Bash",
        "第三段回复",
    ];
    let mut tops = Vec::new();
    for baseline in [true, false] {
        let mut w = Window::with(baseline, true);
        // Measure every label in one viewport, at the same wrapping width.
        // Off-screen rows need not exist in the virtual list's accessibility tree.
        w.ui.set_size(egui::vec2(1280., 1600.));
        w.show(s.clone(), true);
        w.ui.run_steps(4);
        if !baseline {
            assert_eq!(w.reading().last_max, 0.0, "the layout fixture must fit");
        }
        let y: Vec<f32> = labels
            .iter()
            .map(|l| w.ui.get_by_label(l).rect().top())
            .collect();
        tops.push(y.iter().map(|t| t - y[0]).collect::<Vec<_>>());
    }
    for (i, label) in labels.iter().enumerate() {
        assert!(
            (tops[0][i] - tops[1][i]).abs() < 0.5,
            "{label}: {} before, {} after",
            tops[0][i],
            tops[1][i]
        );
    }
}

#[test]
fn streaming_crlf_bom_markdown_renders_as_it_grows() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![event(
        1,
        "delta",
        json!("\u{feff}## 流式标题\r\n\r\n```rust\r\nlet a = 1;\r\n```\r\n正"),
    )];
    w.show(s.clone(), true);
    s.events = vec![event(2, "delta", json!("文"))];
    w.show(s, false);
    w.ui.run_steps(2);
    for text in ["流式标题", "let a = 1;", "正文"] {
        assert!(w.ui.query_by_label(text).is_some(), "{text}");
    }
}

#[test]
fn only_the_main_window_writes_the_global_level() {
    use crate::host::{Host, tests::fakes};
    use eframe::{App as _, Storage};
    #[derive(Default)]
    struct Settings(std::collections::HashMap<String, String>);
    impl Storage for Settings {
        fn get_string(&self, k: &str) -> Option<String> {
            self.0.get(k).cloned()
        }
        fn set_string(&mut self, k: &str, v: String) {
            self.0.insert(k.to_owned(), v);
        }
        fn flush(&mut self) {}
    }
    let dir = tempfile::tempdir().unwrap();
    let new_app = |saved: &Settings, host| {
        let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        cc.storage = Some(saved);
        let (tx, _) = mpsc::channel();
        let (_, rx) = mpsc::channel();
        App::new(
            &cc,
            Options::default(),
            Worker { tx, rx },
            Arc::default(),
            host,
        )
    };
    let mut saved = Settings::default();
    let host = Host::start_with(dir.path().into(), fakes, || {}).map_err(|e| format!("{e:#}"));
    let mut main = new_app(&saved, host);
    assert!(main.writable());
    assert_eq!(main.timeline_level, Level::All);
    main.timeline_level = Level::Collapse;
    main.save(&mut saved);
    assert_eq!(
        saved.get_string("timeline_level").as_deref(),
        Some("collapse")
    );
    let mut observer = new_app(&saved, Err("观察窗口".into()));
    assert_eq!(observer.timeline_level, Level::Collapse);
    observer.timeline_level = Level::Hide;
    observer.save(&mut saved);
    assert_eq!(
        saved.get_string("timeline_level").as_deref(),
        Some("collapse")
    );
}

#[test]
fn narrow_header_shows_an_icon_and_short_name_with_the_level_on_hover() {
    let mut w = Window::new(false);
    w.show(snapshot(), true);
    w.ui.run_steps(3);
    let wide = format!("显示：全部过程 {}", egui_phosphor::regular::CARET_DOWN);
    assert!(w.painted(&wide));
    w.ui.set_size(egui::vec2(500., 860.));
    w.ui.run_steps(3);
    let short = format!("{}  全部", egui_phosphor::regular::LIST);
    assert!(w.painted(&short));
    assert!(!w.painted(&wide));
    assert!(w.ui.query_by_label("时间线显示：全部过程").is_none());
    w.ui.get_by_label("显示：全部过程").hover();
    w.ui.run_steps(50);
    assert!(w.ui.query_by_label("时间线显示：全部过程").is_some());
}

#[test]
fn batch_results_keep_each_failure_separate_from_successes() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![
        event(1, "user", json!("批次")),
        event(
            2,
            "activity",
            json!({"category":"run","state":"completed","label":"轮次结束"}),
        ),
        event(
            3,
            "activity",
            json!({"category":"tool","state":"failed","label":"批次回执",
             "steps":[{"tool":"读取","state":"completed"},{"tool":"转换","state":"failed"},{"tool":"验证","state":"error"}]}),
        ),
    ];
    w.show(s, true);
    w.ui.run_steps(3);
    // `全部过程` keeps today's receipt row; closing the group keeps it.
    w.ui.get_by_label("3 次调用，含 2 次失败").click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("轮次结束").is_none());
    assert!(w.ui.query_by_label("批次回执").is_some());
    // Other levels show each failed call on its own.
    select_level(&mut w, Level::Collapse);
    assert!(w.ui.query_by_label("已完成 1 次调用").is_some());
    assert!(w.ui.query_by_label("读取 · 已完成").is_none());
    for label in ["转换 · 失败", "验证 · 失败"] {
        assert!(w.ui.query_by_label(label).is_some());
    }
    w.ui.get_by_label("已完成 1 次调用").click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("读取 · 已完成").is_some());
    assert!(w.ui.query_by_label("轮次结束").is_some());
    select_level(&mut w, Level::Hide);
    assert!(w.ui.query_by_label("读取 · 已完成").is_none());
    assert!(w.ui.query_by_label("批次回执").is_none());
    for label in ["转换 · 失败", "验证 · 失败"] {
        assert!(w.ui.query_by_label(label).is_some());
    }
}

#[test]
fn interleaved_native_starts_pair_by_tool_and_count_once() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![
        act(1, "run", "running", "已开始执行本轮"),
        act(2, "tool", "running", "调用 Edit"),
        act(3, "tool", "running", "调用 Read"),
        act(4, "tool", "completed", "Read已返回"),
        act(5, "tool", "running", "调用 Bash"),
        act(6, "tool", "failed", "Bash返回错误"),
        act(7, "run", "completed", "本轮已返回答复"),
    ];
    w.show(s.clone(), true);
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("3 次调用，含 1 次失败").is_some());
    assert!(w.painted("1 条失败"));
    select_level(&mut w, Level::Collapse);
    assert!(w.ui.query_by_label("调用 Edit").is_some());
    assert!(w.ui.query_by_label("已完成 1 次调用").is_some());
    s.events = vec![act(8, "tool", "completed", "Edit已返回")];
    w.show(s, false);
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("调用 Edit").is_none());
    assert_eq!(w.ui.get_all_by_label("已完成 1 次调用").count(), 2);
    assert!(w.ui.query_by_label("Bash返回错误").is_some());
}

#[test]
fn non_call_failure_has_a_red_title_and_is_always_visible() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![
        act(1, "run", "running", "已开始执行本轮"),
        act(2, "run", "failed", "原生轮次失败"),
    ];
    w.show(s, true);
    w.ui.run_steps(2);
    let title = "0 次调用，含 1 次失败";
    assert!(w.ui.query_by_label("已开始执行本轮").is_some());
    assert!(w.painted("1 条失败"));
    let red = w.ui.state().pal.fail.fg;
    assert!(w.ui.output().shapes.iter().any(|shape| {
        matches!(&shape.shape, egui::Shape::Text(t) if t.galley.job.text == title &&
            t.galley.job.sections.iter().any(|s| s.format.color == red && &t.galley.job.text[s.byte_range.clone()] == "失败"))
    }));
    w.ui.get_by_label(title).click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("原生轮次失败").is_some());
}

#[test]
fn empty_view_counts_only_hidden_process_records() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![
        tool(1, "completed", "已读"),
        event(2, "send", json!({"body":"派发"})),
        event(3, "note", json!({"body":"备注"})),
        event(4, "delta", json!("尚在输出")),
        act(5, "run", "completed", "本轮已返回答复"),
    ];
    w.show(s, true);
    w.ui.run_steps(2);
    select_level(&mut w, Level::Conclusions);
    assert!(w.ui.query_by_label("当前视图已隐藏 2 条过程记录").is_some());
}

#[test]
fn readings_evict_the_least_recently_viewed_ticket_at_64() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    for ticket in (1..=64).chain([1, 65]) {
        s.ticket.id = ticket;
        w.show(s.clone(), true);
        assert!(w.ui.state().timelines.len() <= 64);
    }
    let saved = &w.ui.state().timelines;
    assert_eq!(saved.len(), 64);
    assert!(saved.contains_key(&1) && saved.contains_key(&65));
    assert!(!saved.contains_key(&2));
}

#[test]
fn follow_threshold_includes_exactly_48_pixels() {
    use crate::timeline::Reading;
    assert!(Reading::near_bottom(952.0, 1000.0));
    assert!(!Reading::near_bottom(951.75, 1000.0));
    assert!(Reading::near_bottom(0.0, 0.0));
}

#[test]
fn keyed_receipts_match_across_labels_and_out_of_order() {
    let keyed = |seq, state, label, tool, key| {
        let mut e = act(seq, "tool", state, label);
        e.payload["tool"] = json!(tool);
        e.payload["callKey"] = json!(key);
        e
    };
    for result_tool in ["工具", "读取文件"] {
        let mut w = Window::new(false);
        let mut s = snapshot();
        s.events = vec![
            keyed(1, "running", "第一笔读取", "读取文件", "a"),
            keyed(2, "running", "第二笔读取", "读取文件", "b"),
            keyed(3, "completed", "第二笔已返回", result_tool, "b"),
        ];
        w.show(s.clone(), true);
        select_level(&mut w, Level::Collapse);
        assert!(w.ui.query_by_label("第一笔读取").is_some());
        assert!(w.ui.query_by_label("第二笔读取").is_none());
        w.ui.get_by_label("已完成 1 次调用").click();
        w.ui.run_steps(2);
        assert!(w.ui.query_by_label("第二笔读取").is_some());
        s.events = vec![keyed(4, "failed", "第一笔失败", result_tool, "a")];
        w.show(s, false);
        select_level(&mut w, Level::All);
        assert!(w.ui.query_by_label("2 次调用，含 1 次失败").is_some());
    }
}

#[test]
fn expanded_success_group_lays_out_only_nearby_records() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = (1..=300)
        .map(|i| tool(i, "completed", &format!("记录 {i}")))
        .collect();
    w.show(s, true);
    select_level(&mut w, Level::Collapse);
    w.ui.get_by_label("已完成 300 次调用").click();
    w.ui.run_steps(3);
    w.wheel(-4500.);
    w.ui.run_steps(20);
    crate::conversation::RECORD_LAYOUTS.with(|n| n.set(0));
    w.ui.step();
    let count = crate::conversation::RECORD_LAYOUTS.with(|n| n.get());
    assert!((1..40).contains(&count), "laid out {count} of 300 records");
    let (anchor, _) = w.reading().list.anchor().unwrap();
    assert!((10..295).contains(&anchor.seq), "anchor {anchor:?}");
}

#[test]
fn normal_read_errors_clear_when_a_snapshot_arrives() {
    let mut w = Window::new(false);
    let s = snapshot();
    w.ui.state_mut().select(Some(s.ticket.id));
    for full in [true, false] {
        w.messages
            .send(Msg::SnapshotError {
                epoch: w.ui.state().epoch,
                ticket: s.ticket.id,
                error: "暂时不可用".into(),
            })
            .unwrap();
        w.ui.run_steps(2);
        assert!(w.ui.query_by_label("暂时不可用").is_some());
        w.show(s.clone(), full);
        w.ui.run_steps(2);
        assert!(w.ui.state().view.as_ref().unwrap().error.is_none());
        assert!(w.ui.query_by_label("暂时不可用").is_none());
    }
}

#[test]
fn at_top_stays_put_on_growth_and_allows_explicit_jump() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![event(1, "user", json!("目标"))];
    w.show(s.clone(), true);
    w.ui.run_steps(3);
    assert_eq!(w.reading().last_max, 0.);
    s.events = vec![event(2, "reply", json!({"text": "长段落\n\n".repeat(120)}))];
    w.show(s, false);
    w.ui.run_steps(4);
    assert!(w.reading().last_max > 100.);
    assert!(w.reading().list.offset < 1.);
    w.ui.get_by_label("↓ 1 条新消息").click();
    w.ui.run_steps(4);
    assert!((w.reading().list.offset - w.reading().last_max).abs() < 1.);
}

#[test]
fn status_only_run_shows_its_original_rows() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![
        act(1, "run", "running", "已启动"),
        act(2, "run", "waiting", "等待模型请求重试"),
    ];
    w.show(s, true);
    select_level(&mut w, Level::Collapse);
    assert!(w.ui.query_by_label("已完成 0 次调用").is_none());
    for label in ["已启动", "等待模型请求重试"] {
        assert!(w.ui.query_by_label(label).is_some(), "{label}");
    }
}

#[test]
fn copy_reply_preserves_whitespace_around_control_lines() {
    let mut w = Window::new(false);
    let mut s = snapshot();
    s.events = vec![event(
        1,
        "reply",
        json!({"text":
        "    let x = 1;  \r\nSA_ASK {\"question\":\"继续？\"}\r\n\r\n尾段  \r\n"}),
    )];
    w.show(s, true);
    w.ui.run_steps(2);
    w.ui.get_by_label("复制回复").click_accesskit();
    w.ui.step();
    assert!(w.ui.output().platform_output.commands.iter().any(|cmd|
        matches!(cmd, egui::OutputCommand::CopyText(text) if text == "    let x = 1;  \r\n\r\n尾段  \r\n")
    ));
}

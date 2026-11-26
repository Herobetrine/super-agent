use crate::app::App;
use crate::cli::Options;
use crate::data::DataSource;
use crate::timeline::Level;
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
        let (messages, rx) = mpsc::channel();
        let (tx, commands) = mpsc::channel();
        let ui = Harness::builder()
            .with_size(egui::vec2(1280., 860.))
            .build_eframe(move |cc| {
                crate::theme::install_fonts(&cc.egui_ctx);
                let opts = Options {
                    demo: true,
                    at_top: true,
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
#[ignore = "release scrolling benchmark; run with --ignored --nocapture --test-threads=1"]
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
            "{}: first_frame_ms={:.2} mean_ms={mean:.2} p95_ms={:.2} frames={}",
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
    window.show(snapshot, true);
    let elapsed = start.elapsed();
    println!(
        "journal: cold_read_ms={:.2} first_screen_ms={:.2}",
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

fn select_level(w: &mut Window, level: Level) {
    let current = w.ui.state().timeline_level;
    w.ui.get_by_label(&format!("显示：{} ▾", current.label()))
        .click();
    w.ui.run_steps(2);
    w.ui.get_by_label(level.label()).click();
    w.ui.run_steps(3);
    assert_eq!(w.ui.state().timeline_level, level);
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
    let title = "3 次调用，含 1 次失败";
    assert!(w.ui.query_by_label("读取甲").is_some());
    assert!(w.ui.query_by_label("读取丙失败").is_some());
    // Inspect the actual text shape emitted by the mixed group's button.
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
    }));
    w.ui.get_by_label(title).click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("读取甲").is_none());
    assert!(w.ui.query_by_label("读取丙失败").is_some());
    select_level(&mut w, Level::Collapse);
    assert!(w.ui.query_by_label("读取甲").is_none());
    w.ui.get_by_label("已完成 2 次调用").click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("读取乙").is_some());
    assert!(w.ui.query_by_label("读取丙失败").is_some());
    for level in [Level::Hide, Level::Conclusions] {
        select_level(&mut w, level);
        assert!(w.ui.query_by_label("已完成 2 次调用").is_none());
        assert!(w.ui.query_by_label("读取乙").is_none());
        assert!(w.ui.query_by_label("读取丙失败").is_some());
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
    ];
    let mut w = Window::new(false);
    w.ui.set_size(egui::vec2(1280., 1250.));
    w.show(s, true);
    w.ui.run_steps(3);
    select_level(&mut w, Level::Hide);
    assert!(w.ui.query_by_label("第一轮中途").is_some());
    select_level(&mut w, Level::Conclusions);
    assert!(w.ui.query_by_label("第一轮中途").is_none());
    for text in ["第一轮结论", "第二轮结论", "操作已中断", "审批请求"] {
        assert!(w.ui.query_by_label(text).is_some(), "{text}");
    }
    assert!(w.ui.query_by_label_contains("继续吗？").is_some());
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
    s.loading = true;
    w.show(s.clone(), true);
    w.messages
        .send(Msg::SnapshotError {
            epoch: w.ui.state().epoch,
            ticket: s.ticket.id,
            error: "读取超时".into(),
        })
        .unwrap();
    w.ui.run_steps(3);
    assert!(w.ui.query_by_label("无法载入较早记录：读取超时").is_some());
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
fn narrow_header_exposes_the_current_level_on_hover() {
    let mut w = Window::new(false);
    w.ui.set_size(egui::vec2(500., 860.));
    w.show(snapshot(), true);
    w.ui.run_steps(3);
    w.ui.get_by_label(&format!("{} 全部", egui_phosphor::regular::LIST))
        .hover();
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
    w.ui.get_by_label("3 次调用，含 2 次失败").click();
    w.ui.run_steps(2);
    assert!(w.ui.query_by_label("读取 · 已完成").is_none());
    for label in ["转换 · 失败", "验证 · 失败"] {
        assert!(w.ui.query_by_label(label).is_some());
    }
    select_level(&mut w, Level::Collapse);
    assert!(w.ui.query_by_label("已完成 1 次调用").is_some());
    select_level(&mut w, Level::Hide);
    assert!(w.ui.query_by_label("读取 · 已完成").is_none());
    for label in ["转换 · 失败", "验证 · 失败"] {
        assert!(w.ui.query_by_label(label).is_some());
    }
}

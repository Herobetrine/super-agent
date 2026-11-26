//! Benchmark reference: the pre-M2.3 full-layout loop.
use super::*;
impl App {
    pub(super) fn baseline_feed_area(&mut self, ui: &mut Ui, snap: &Snapshot) {
        let pal = self.pal.clone();
        let Some(view) = self.view.as_mut() else {
            return;
        };
        let ticket = view.id;
        let at_top = self.opts.at_top;
        let jump = std::mem::take(&mut self.scroll_to_bottom) && !at_top;
        let feed = view.feed.clone();
        let partial = view.partial_history;
        let mut open_groups = std::mem::take(&mut view.open_groups);
        let pending: Vec<i64> = snap.approvals.iter().map(|a| a.id).collect();
        let writable = self.writable();

        let out = egui::ScrollArea::vertical()
            .id_salt(("feed", ticket))
            .auto_shrink([false, false])
            .stick_to_bottom(!at_top)
            .show(ui, |ui| {
                ui.add_space(12.0);
                centered(ui, COLUMN, 24.0, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    if snap.loading {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("正在载入较早的执行记录 · 工具与子任务活动稍后显示")
                                    .font(theme::body(theme::TINY))
                                    .color(pal.faint),
                            );
                        });
                        ui.add_space(14.0);
                    }
                    if partial {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("仅显示最近的记录 · 更早的内容保留在工单日志中")
                                    .font(theme::body(theme::TINY))
                                    .color(pal.faint),
                            );
                        });
                        ui.add_space(14.0);
                    }
                    let mut prev: Option<&Item> = None;
                    for item in &feed.items {
                        ui.add_space(gap(prev, item));
                        if let Item::Progress { key, rows } = item {
                            progress_group(ui, *key, rows, snap, &pal, &mut open_groups);
                        } else {
                            show_item(ui, item, snap, &pal, &pending, writable, Level::All, true);
                        }
                        prev = Some(item);
                    }
                    ui.add_space(28.0);
                });
                if jump {
                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                }
            });
        self.timeline_baseline = Some(out.state.offset.y);
        if let Some(v) = self.view.as_mut() {
            v.open_groups = open_groups;
        }
    }
}

/// Vertical space between two feed items.
fn gap(prev: Option<&Item>, item: &Item) -> f32 {
    let Some(prev) = prev else { return 0.0 };
    let quiet = |i: &Item| matches!(i, Item::Line { .. } | Item::Progress { .. });
    match (quiet(prev), quiet(item)) {
        (true, true) => 2.0,
        _ if matches!(item, Item::User { .. }) => 28.0,
        (true, false) | (false, true) => 14.0,
        _ => 22.0,
    }
}

fn progress_group(
    ui: &mut Ui,
    key: i64,
    rows: &[ProgressRow],
    snap: &Snapshot,
    pal: &Palette,
    open_groups: &mut std::collections::HashSet<i64>,
) {
    let open = open_groups.contains(&key);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(
            rect.expand2(vec2(4.0, 0.0)),
            CornerRadius::same(theme::CONTROL_RADIUS),
            pal.hover,
        );
    }
    let y = rect.center().y;
    p.text(
        pos2(rect.left() + 11.0, y),
        Align2::CENTER_CENTER,
        if open {
            icon::CARET_DOWN
        } else {
            icon::CARET_RIGHT
        },
        theme::body(11.0),
        pal.faint,
    );
    let summary = feed::group_summary(rows);
    let last_state = rows.last().map(|r| r.state.as_str()).unwrap_or("");
    let failed = rows
        .iter()
        .filter(|r| matches!(r.state.as_str(), "failed" | "error"))
        .count();
    let x = rect.left() + GUTTER;
    let mut right = rect.right();
    if failed > 0 {
        let fg = widgets::line_galley(
            ui,
            &format!("{failed} 条失败"),
            theme::body(theme::TINY),
            pal.fail.fg,
            120.0,
        );
        right -= fg.size().x;
        p.galley(pos2(right, y - fg.size().y / 2.0), fg, pal.fail.fg);
        right -= 8.0;
    }
    let color = if last_state == "failed" {
        pal.fail.fg
    } else {
        pal.mute
    };
    let g = widgets::line_galley(
        ui,
        &summary,
        theme::body(theme::SMALL),
        color,
        right - x - 8.0,
    );
    p.galley(pos2(x, y - g.size().y / 2.0), g, color);
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        if open {
            open_groups.remove(&key);
        } else {
            open_groups.insert(key);
        }
    }
    if !open {
        return;
    }
    ui.add_space(2.0);
    let resp = Frame::new()
        .inner_margin(Margin {
            left: GUTTER as i8,
            right: 0,
            top: 2,
            bottom: 4,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            for r in rows {
                progress_row(ui, r, snap, pal);
            }
        });
    let rr = resp.response.rect;
    ui.painter().rect_filled(
        Rect::from_min_size(pos2(rect.left() + 10.5, rr.top()), vec2(1.0, rr.height())),
        0.0,
        pal.line,
    );
}

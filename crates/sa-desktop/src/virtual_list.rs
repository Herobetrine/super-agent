//! Variable-height egui rows. Prefix positions are cheap to rebuild; only
//! visible widgets and a small band around the viewport perform text layout.
use egui::{Align, Layout, Rect, Ui, UiBuilder, pos2, vec2};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKind {
    Body,
    Activity,
    Summary,
    Success,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowId {
    pub seq: i64,
    pub part: usize,
    pub kind: RowKind,
}
pub const BOTTOM_PADDING: f32 = 28.;

#[derive(Clone, Copy)]
pub struct Metric {
    pub id: RowId,
    pub estimate: f32,
}

#[derive(Default)]
pub struct VirtualList {
    // Preserve both column widths when the inspector is toggled, while
    // bounding the number of caches created by dragging a window edge.
    heights: HashMap<(RowId, u32), f32>,
    widths: VecDeque<u32>,
    starts: Vec<f32>,
    anchor: Option<(RowId, f32)>,
    pub offset: f32,
    #[cfg(test)]
    pub laid_out: usize,
}

impl VirtualList {
    /// All y coordinates are relative to the scroll area's content origin.
    /// Return the adjustment to the offset after egui processes wheel input.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        rows: &[Metric],
        start: f32,
        viewport: Rect,
        jump_to_bottom: bool,
        mut draw: impl FnMut(&mut Ui, usize),
    ) -> f32 {
        const OVERSCAN: f32 = 120.0;
        let width = ui.available_width();
        let width_key = width.to_bits();
        if self.widths.back() != Some(&width_key) {
            self.widths.retain(|w| *w != width_key);
            self.widths.push_back(width_key);
            if self.widths.len() > 2 && let Some(old) = self.widths.pop_front() {
                self.heights.retain(|(_, w), _| *w != old);
            }
        }
        self.starts.clear();
        self.starts.push(start);
        let mut y = start;
        for row in rows {
            y += self
                .heights
                .get(&(row.id, width_key))
                .copied()
                .unwrap_or(row.estimate);
            self.starts.push(y);
        }
        // Insertion, expiry, resize or a changed header can move the old row.
        // Carry any concurrent user scroll through as a delta from its old offset.
        let anchor_top = self
            .anchor
            .and_then(|(id, inset)| {
                rows.iter()
                    .position(|row| row.id == id)
                    .map(|i| self.starts[i] + inset + viewport.top() - self.offset)
            })
            .unwrap_or(viewport.top())
            .max(0.0);
        let limit = (y + BOTTOM_PADDING - viewport.height()).max(0.);
        let top = if jump_to_bottom {
            limit
        } else {
            anchor_top.min(limit)
        };
        let first = self.index_at(top - OVERSCAN);
        let anchor = self.index_at(top);
        let origin = ui.cursor().min;
        let mut adjustment = top - viewport.top();
        let mut change = 0.0;
        let mut end = first;
        while end < rows.len() {
            let row_y = self.starts[end] + change;
            if row_y > viewport.bottom() + adjustment + OVERSCAN {
                break;
            }
            let rect =
                Rect::from_min_size(pos2(origin.x, origin.y + row_y - start), vec2(width, 0.0));
            let mut child = ui.new_child(
                UiBuilder::new()
                    .id(ui.id().with(rows[end].id))
                    .max_rect(rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            draw(&mut child, end);
            let height = child.min_rect().height().max(1.0);
            self.heights.insert((rows[end].id, width_key), height);
            let diff = height - (self.starts[end + 1] - self.starts[end]);
            if end < anchor {
                adjustment += diff;
            } else if end == anchor {
                // After wrapping at a new width, the old inset may be beyond
                // the end of this row. Keep its last pixel in the viewport.
                let inset = top - self.starts[end];
                adjustment -= (inset - (height - 1.)).max(0.);
            }
            self.starts[end] = row_y;
            change += diff;
            end += 1;
        }
        for pos in &mut self.starts[end..] {
            *pos += change;
        }
        #[cfg(test)]
        {
            self.laid_out = end - first;
        }
        // Rows belong to independent child UIs. Reserve their entire extent,
        // including unmeasured leading and trailing rows, in the parent.
        ui.add_space((y + change - start).max(0.0));
        if self.heights.len() > (rows.len() + 256) * self.widths.len() {
            let live: std::collections::HashSet<_> = rows.iter().map(|row| row.id).collect();
            self.heights.retain(|(id, _), _| live.contains(id));
        }
        adjustment
    }

    pub fn anchor(&self) -> Option<(RowId, f32)> {
        self.anchor
    }

    fn index_at(&self, y: f32) -> usize {
        self.starts.partition_point(|v| *v <= y).saturating_sub(1)
    }

    pub fn remember(&mut self, rows: &[Metric], offset: f32) {
        self.offset = offset;
        let i = self.index_at(offset);
        self.anchor = rows
            .get(i)
            .filter(|_| offset >= self.starts[i])
            .map(|row| (row.id, offset - self.starts[i]));
    }
}

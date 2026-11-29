//! Variable-height egui rows. Prefix positions are cheap to rebuild; only
//! rows in the viewport and a small band around it perform text layout.
use egui::{Align, Layout, Rect, Ui, UiBuilder, pos2, vec2};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKind {
    Body,
    Activity,
    Group,
    Folded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RowId {
    pub seq: i64,
    pub part: usize,
    pub kind: RowKind,
}

pub const BOTTOM_PADDING: f32 = 28.;
/// Rows laid out beyond each edge of the viewport.
const OVERSCAN: f32 = 120.0;

#[derive(Clone, Copy)]
pub struct Metric {
    pub id: RowId,
    pub estimate: f32,
}

#[derive(Default)]
pub struct VirtualList {
    // Keep both column widths when the inspector is toggled, while
    // bounding the caches created by dragging a window edge.
    heights: HashMap<(RowId, u32), f32>,
    widths: VecDeque<u32>,
    starts: Vec<f32>,
    anchor: Option<(RowId, f32)>,
    pub offset: f32,
    #[cfg(test)]
    pub laid_out: usize,
}

impl VirtualList {
    /// Lay out the rows near `viewport` below `start`. All y coordinates are
    /// relative to the scroll area's content origin. Returns how far the
    /// offset must move so the anchored row keeps its place on screen, after
    /// rows above it were measured or the rows changed.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        rows: &[Metric],
        start: f32,
        viewport: Rect,
        jump_to_bottom: bool,
        mut draw: impl FnMut(&mut Ui, usize),
    ) -> f32 {
        let width = ui.available_width();
        let width_key = width.to_bits();
        if self.widths.back() != Some(&width_key) {
            self.widths.retain(|w| *w != width_key);
            self.widths.push_back(width_key);
            if self.widths.len() > 2
                && let Some(old) = self.widths.pop_front()
            {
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
        let limit = (y + BOTTOM_PADDING - viewport.height()).max(0.);
        // Insertion, expiry, a resize or another level can move the row that
        // was at the top: keep it there. A scroll since the last frame moves
        // the view relative to that row; a scroll of more than a screen
        // leaves it behind.
        let scrolled = viewport.top() - self.offset;
        let anchored = self
            .anchor
            .filter(|_| !jump_to_bottom && scrolled.abs() <= viewport.height())
            .and_then(|(id, inset)| self.find(rows, id, inset));
        let (anchor, inset, top) = match anchored {
            Some((i, inset)) => (
                Some(i),
                inset,
                (self.starts[i] + inset + scrolled).clamp(0.0, limit),
            ),
            None if jump_to_bottom => (None, 0.0, limit),
            None => (None, 0.0, viewport.top().clamp(0.0, limit)),
        };
        // Measured heights above this row move the view with them.
        let anchor = anchor.unwrap_or_else(|| self.index_at(top));
        // The anchored row is laid out even when its estimate ends above the
        // remembered inset.
        let first = self.index_at(top - OVERSCAN).min(anchor);
        let origin = ui.cursor().min;
        let mut adjustment = top - viewport.top();
        let mut change = 0.0;
        let mut end = first;
        while end < rows.len() {
            let row_y = self.starts[end] + change;
            // The viewport after the adjustment, in measured positions.
            if end > anchor && row_y > viewport.bottom() + adjustment + OVERSCAN {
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
            } else if end == anchor && anchored.is_some() {
                // After wrapping at a new width, the old inset may be beyond
                // the end of this row. Keep its last pixel in the viewport.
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

    /// The anchored row in `rows`. When it is gone (another level hides it,
    /// or it changed kind), the preceding visible record takes its
    /// place, falling forward only when none precedes it.
    fn find(&self, rows: &[Metric], id: RowId, inset: f32) -> Option<(usize, f32)> {
        if let Some(i) = rows.iter().position(|row| row.id == id) {
            return Some((i, inset));
        }
        if let Some(i) = rows
            .iter()
            .position(|row| (row.id.seq, row.id.part) == (id.seq, id.part))
        {
            return Some((i, 0.0));
        }
        let key = |row: &Metric| (row.id.seq, row.id.part);
        let source = (id.seq, id.part);
        let nearest = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| key(r) < source)
            .max_by_key(|(_, r)| key(r))
            .or_else(|| {
                rows.iter()
                    .enumerate()
                    .filter(|(_, r)| key(r) > source)
                    .min_by_key(|(_, r)| key(r))
            });
        nearest.map(|(i, _)| (i, 0.0))
    }

    fn index_at(&self, y: f32) -> usize {
        self.starts.partition_point(|v| *v <= y).saturating_sub(1)
    }

    /// Remember the row at the top of the viewport for the next frame.
    pub fn remember(&mut self, rows: &[Metric], offset: f32) {
        self.offset = offset;
        let i = self.index_at(offset);
        self.anchor = rows
            .get(i)
            .filter(|_| offset >= self.starts[i])
            .map(|row| (row.id, offset - self.starts[i]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_anchor_prefers_the_previous_visible_source_then_the_next() {
        let list = VirtualList::default();
        let id = |seq| RowId {
            seq,
            part: 0,
            kind: RowKind::Body,
        };
        // Feed display order can differ from source order when a final reply
        // replaces its first streaming delta.
        let rows = [30, 10, 40].map(|seq| Metric {
            id: id(seq),
            estimate: 30.0,
        });
        assert_eq!(list.find(&rows, id(29), 9.0), Some((1, 0.0)));
        assert_eq!(list.find(&rows, id(5), 9.0), Some((1, 0.0)));
        assert_eq!(list.find(&rows, id(30), 9.0), Some((0, 9.0)));
        assert_eq!(list.find(&[], id(5), 9.0), None);
    }
}

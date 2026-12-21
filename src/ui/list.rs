//! Long lists: bounded in memory, and only the visible rows are laid out.

use std::collections::{HashMap, VecDeque};

use egui::{Rect, ScrollArea, Ui};

/// Draws the visible rows of a list whose rows have different heights. `heights` holds the height
/// of every row: an estimate until the row was visible once, then the measured value.
pub fn virtual_rows(ui: &mut Ui, area: ScrollArea, heights: &mut [f32], mut add: impl FnMut(&mut Ui, usize)) {
    area.show_viewport(ui, |ui, view| {
        let total: f32 = heights.iter().sum();
        let (mut y, mut i) = (0.0, 0);
        while i < heights.len() && y + heights[i] < view.min.y {
            y += heights[i];
            i += 1;
        }
        let area = ui.max_rect();
        ui.set_height(total);
        let mut changed = false;
        while i < heights.len() && y < view.max.y {
            let row = Rect::from_x_y_ranges(area.x_range(), area.top() + y..=area.top() + y + heights[i]);
            let r = ui.scope_builder(egui::UiBuilder::new().max_rect(row).id_salt(i), |ui| {
                ui.set_width(ui.available_width());
                add(ui, i);
            });
            let h = r.response.rect.height() + ui.spacing().item_spacing.y;
            changed |= (h - heights[i]).abs() > 0.5;
            heights[i] = h;
            y += h;
            i += 1;
        }
        if changed {
            // the scroll bar was drawn with the estimates
            ui.ctx().request_repaint();
        }
    });
}

/// Height of a monospace text that is wrapped at `width`
pub fn text_height(ui: &Ui, text: &str, width: f32) -> f32 {
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let (w, h) = ui.ctx().fonts_mut(|f| (f.glyph_width(&font, 'x'), f.row_height(&font)));
    let columns = (width / w.max(1.0)).max(1.0) as usize;
    text.split('\n').map(|l| l.len() / columns + 1).sum::<usize>() as f32 * h
}

pub trait Text {
    fn text(&self) -> &str;
}

/// The newest entries of a log, limited in number and size.
pub struct Log<T> {
    items: VecDeque<T>,
    bytes: usize,
    /// number of the first entry since the start; entries keep their number when older ones are dropped
    first: u64,
    max_len: usize,
    max_bytes: usize,
    heights: HashMap<u64, f32>,
    width: f32,
    filter: String,
    /// numbers of the entries that contain `filter`, looked up to `searched`
    found: VecDeque<u64>,
    searched: u64,
}

impl<T: Text> Log<T> {
    pub fn new(max_len: usize, max_bytes: usize) -> Self {
        Log { items: VecDeque::new(), bytes: 0, first: 0, max_len, max_bytes, heights: HashMap::new(), width: 0.0, filter: String::new(), found: VecDeque::new(), searched: 0 }
    }
    pub fn push(&mut self, t: T) {
        self.bytes += t.text().len();
        self.items.push_back(t);
        // the newest entry always stays
        while self.items.len() > 1 && (self.items.len() > self.max_len || self.bytes > self.max_bytes) {
            self.drop_first();
        }
    }
    fn drop_first(&mut self) {
        if let Some(t) = self.items.pop_front() {
            self.bytes -= t.text().len();
            self.heights.remove(&self.first);
            if self.found.front() == Some(&self.first) {
                self.found.pop_front();
            }
            self.first += 1;
        }
    }
    pub fn clear(&mut self) {
        while !self.items.is_empty() {
            self.drop_first();
        }
    }
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        self.items.iter()
    }
    pub fn into_items(self) -> VecDeque<T> {
        self.items
    }

    /// Only entries that are new since the last call are searched.
    fn search(&mut self, filter: &str) {
        let f = filter.to_lowercase();
        if f != self.filter {
            self.filter = f;
            self.found.clear();
            self.searched = 0;
        }
        let end = self.first + self.items.len() as u64;
        for id in self.searched.max(self.first)..end {
            if self.items[(id - self.first) as usize].text().to_lowercase().contains(&self.filter) {
                self.found.push_back(id);
            }
        }
        self.searched = end;
    }

    /// Shows the entries that contain `filter`, the newest at the bottom. `add` gets a number that identifies the entry.
    pub fn show(&mut self, ui: &mut Ui, filter: &str, mut add: impl FnMut(&mut Ui, u64, &T)) {
        let width = ui.available_width();
        if (width - self.width).abs() > 0.5 {
            self.width = width;
            self.heights.clear();
        }
        let ids: Vec<u64> = if filter.is_empty() {
            (self.first..self.first + self.items.len() as u64).collect()
        } else {
            self.search(filter);
            self.found.iter().copied().collect()
        };
        let item = |id: u64| &self.items[(id - self.first) as usize];
        let gap = ui.spacing().item_spacing.y;
        let mut heights: Vec<f32> = ids.iter().map(|id| self.heights.get(id).copied().unwrap_or_else(|| text_height(ui, item(*id).text(), width) + gap)).collect();
        let area = ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true);
        virtual_rows(ui, area, &mut heights, |ui, i| add(ui, ids[i], item(ids[i])));
        self.heights.extend(ids.into_iter().zip(heights));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    impl Text for String {
        fn text(&self) -> &str {
            self
        }
    }
    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, mut f: impl FnMut(&mut Ui)) {
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0))), events, ..Default::default() };
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| f(ui));
        })
        .textures_delta
        .clear();
    }

    /// The list follows new rows to its end, also with wrong estimates.
    #[test]
    fn the_end_stays_visible_when_rows_are_higher_than_estimated() {
        let ctx = egui::Context::default();
        let mut heights: Vec<f32> = vec![];
        let mut last = 0;
        for f in 0..70 {
            if f < 50 {
                heights.extend([15.0; 20]);
            }
            frame(&ctx, vec![], |ui| {
                virtual_rows(ui, ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(true), &mut heights, |ui, i| {
                    ui.add_space(20.0 + (i % 3) as f32 * 10.0);
                    last = i;
                });
            });
        }
        assert_eq!(last, 999);
    }

    #[test]
    fn log_is_bounded_and_keeps_numbers() {
        let mut l = Log::new(3, 100);
        for i in 0..5 {
            l.push(format!("entry {i}"));
        }
        assert_eq!((l.len(), l.first), (3, 2));
        l.search("entry");
        assert_eq!(l.found, [2, 3, 4]);
        l.push("other".into());
        l.push("Entry 6".into());
        l.search("ENTRY");
        assert_eq!(l.found, [4, 6]);
        l.push("x".repeat(500));
        assert_eq!((l.len(), l.bytes), (1, 500));
        l.clear();
        assert_eq!((l.len(), l.bytes, l.heights.len()), (0, 0, 0));
    }

    /// Rows of different heights, more than fit on the screen: the last ones are shown, few are drawn.
    #[test]
    fn only_visible_rows_are_drawn() {
        let ctx = egui::Context::default();
        let mut l = Log::new(5000, 10_000_000);
        for i in 0..3000 {
            l.push(format!("{i} {}", "word ".repeat(i % 90)));
        }
        let mut drawn = vec![];
        let mut show = |l: &mut Log<String>, events: Vec<egui::Event>| {
            drawn.clear();
            frame(&ctx, events, |ui| {
                drawn.clear();
                l.show(ui, "", |ui, id, t| {
                    drawn.push(id);
                    ui.add(egui::Label::new(egui::RichText::new(t.as_str()).monospace()));
                })
            });
            drawn.clone()
        };
        for _ in 0..4 {
            show(&mut l, vec![]);
        }
        let d = show(&mut l, vec![]);
        assert!(d.last() == Some(&2999) && d.len() < 40, "{d:?}");
        // new entries: the list follows
        l.push("new".into());
        show(&mut l, vec![]);
        assert_eq!(show(&mut l, vec![]).last(), Some(&3000));
        // scrolling up shows older rows, without gaps
        let up = |y: f32| vec![egui::Event::PointerMoved(egui::pos2(100.0, 100.0)), egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, y), phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown, modifiers: Default::default() }];
        for _ in 0..30 {
            show(&mut l, up(200.0));
        }
        let d = show(&mut l, vec![]);
        assert!(*d.last().unwrap() < 2990 && d.len() < 40 && d.windows(2).all(|w| w[1] == w[0] + 1), "{d:?}");
    }
}

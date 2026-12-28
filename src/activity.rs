//! Preserve the bounded Activity log verbatim for Copy, and only paint the
//! rows intersecting the scroll viewport. Re-index once per visible change.
use eframe::egui;
use std::ops::Range;

const LIMIT: usize = 96 * 1024;

#[derive(Default)]
pub struct ActivityLog {
    text: String,
    ranges: Vec<Range<usize>>,
    max_chars: usize,
    dirty: bool,
}
impl ActivityLog {
    pub fn append(&mut self, message: &str) {
        if message.is_empty() { return; }
        self.text.push_str(message);
        if self.text.len() > LIMIT {
            let mut start = self.text.len() - LIMIT;
            while !self.text.is_char_boundary(start) { start += 1; }
            self.text.drain(..start);
        }
        self.dirty = true;
    }
    pub fn text(&self) -> &str { &self.text }
    pub fn clear(&mut self) {
        self.text.clear();
        self.ranges.clear();
        self.max_chars = 0;
        self.dirty = false;
    }
    fn index(&mut self) {
        if !self.dirty { return; }
        self.ranges.clear();
        self.max_chars = 0;
        let mut offset = 0;
        for chunk in self.text.split_inclusive('\n') {
            let line = chunk.strip_suffix('\n').unwrap_or(chunk);
            let line = line.strip_suffix('\r').unwrap_or(line);
            self.ranges.push(offset..offset + line.len());
            self.max_chars = self.max_chars.max(line.chars().count());
            offset += chunk.len();
        }
        self.dirty = false;
    }
    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.index();
        let font = egui::FontId::monospace(11.0);
        let color = ui.visuals().text_color();
        let row_height = ui.painter().layout_no_wrap("M".into(), font.clone(), color).size().y.max(1.0);
        // Keep the horizontal range stable as vertically visible rows change.
        // An em per character conservatively fits the VGA font and its fallbacks.
        let text_width = (self.max_chars as f32 * font.size + 4.0).max(1.0);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::both().id_salt("activity").stick_to_bottom(true)
                .animated(false).auto_shrink([false, false])
                .show_rows(ui, row_height, self.ranges.len(), |ui, rows| {
                    let width = text_width.max(ui.available_width());
                    for i in rows {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, row_height), egui::Sense::hover());
                        ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER,
                            &self.text[self.ranges[i].clone()], font.clone(), color);
                    }
                });
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indexes_partial_and_unicode_lines_without_changing_copied_text() {
        let mut log = ActivityLog::default();
        log.append("Árbol\r\n\nfirst");
        log.index();
        log.append(" part\n");
        log.index();
        let rows: Vec<&str> = log.ranges.iter().map(|r| &log.text[r.clone()]).collect();
        assert_eq!(rows, vec!["Árbol", "", "first part"]);
        assert_eq!(log.text(), "Árbol\r\n\nfirst part\n");
        log.clear();
        assert!(log.ranges.is_empty() && log.text().is_empty());
    }
    #[test]
    fn eviction_stays_bounded_and_on_a_utf8_boundary() {
        let mut log = ActivityLog::default();
        log.append(&"🎵é\n".repeat(LIMIT));
        log.index();
        assert!(log.text().len() <= LIMIT);
        for r in &log.ranges { assert!(log.text.is_char_boundary(r.start) && log.text.is_char_boundary(r.end)); }
    }
}

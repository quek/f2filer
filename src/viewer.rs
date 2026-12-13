use std::io::Read;
use std::path::Path;

use eframe::egui;

/// Maximum bytes to read for text preview (1 MB).
const MAX_PREVIEW_BYTES: u64 = 1_024 * 1024;

pub struct TextPreview {
    pub title: String,
    pub content: String,
    truncated: bool,
}

impl TextPreview {
    /// Blocking file I/O, through a symlink into whatever filesystem it
    /// points to: call it off the UI thread.
    pub fn load(path: &Path) -> Option<Self> {
        let (content, truncated) = read_text_file(path)?;
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        Some(TextPreview { title, content, truncated })
    }

    pub fn ui(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(&self.title);
            if self.truncated {
                ui.label(egui::RichText::new("(先頭1MBのみ表示)").weak());
            }
        });
        ui.separator();
        egui::ScrollArea::both()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.content.as_str())
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY),
                );
            });
    }
}

fn read_text_file(path: &Path) -> Option<(String, bool)> {
    // Regular files only: open() on a FIFO blocks until a writer shows up, and
    // reading a device node can have side effects. (The caller filters these too.)
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;

    // Decide truncation by what was read, not by st_size: /proc and /sys files
    // report size 0 but have content
    let mut buf = Vec::new();
    file.take(MAX_PREVIEW_BYTES + 1).read_to_end(&mut buf).ok()?;
    let truncated = buf.len() as u64 > MAX_PREVIEW_BYTES;
    buf.truncate(MAX_PREVIEW_BYTES as usize);

    // Check if it looks like binary
    let sample = &buf[..buf.len().min(8192)];
    let null_count = sample.iter().filter(|&&b| b == 0).count();
    if null_count > sample.len() / 10 {
        return None;
    }

    let content = String::from_utf8_lossy(&buf).to_string();
    Some((content, truncated))
}

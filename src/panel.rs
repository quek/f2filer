use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use parking_lot::Mutex;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;

use crate::file_item::{
    mode_string, read_directory, read_directory_recursive_streaming, AccountNames, FileItem, LinkLookups, UnixAttrs,
};
use crate::name_filter::NameFilter;
use crate::sort::{sort_entries, SortKey, SortOrder};

/// Display width of a character (2 for CJK/fullwidth, 1 otherwise).
/// Terminal-style character display width (CJK=2, ASCII=1). Used in tests only.
#[cfg(test)]
fn char_display_width(c: char) -> usize {
    let cp = c as u32;
    // CJK Unified Ideographs, Hiragana, Katakana, Hangul, fullwidth forms, etc.
    if matches!(cp,
        0x1100..=0x115F   // Hangul Jamo
        | 0x2E80..=0x303E // CJK Radicals, Kangxi, Ideographic Description, CJK Symbols
        | 0x3041..=0x33BF // Hiragana, Katakana, Bopomofo, Hangul Compat, Kanbun, CJK Letters
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xA000..=0xA4CF // Yi
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFE30..=0xFE6F // CJK Compatibility Forms
        | 0xFF01..=0xFF60 // Fullwidth Forms
        | 0xFFE0..=0xFFE6 // Fullwidth Signs
        | 0x20000..=0x2FA1F // CJK Extensions B-F, Compat Supplement
    ) {
        2
    } else {
        1
    }
}

/// Display width of a string (accounts for fullwidth characters). Used in tests only.
#[cfg(test)]
fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// How far below a row's centre line text is placed by its baseline, in em.
pub(crate) const BASELINE_BELOW_CENTER_EM: f32 = 0.35;

/// Paint one line of list text vertically centred on `y_center`, with `x` its
/// left edge (`Align::LEFT`) or right edge (`Align::RIGHT`).
///
/// `Align2::*_CENTER` centres the font's line box, which centres the glyphs
/// only when the font's ascent and descent are balanced. On Linux the font
/// comes from fontconfig, and some fonts have a line box far taller than their
/// glyphs (IBM Plex Sans JP: 2 em, with the baseline 0.88 em from the top): the
/// text sat half a row high and the first row was cut off. A baseline 0.35 em
/// below the centre line centres cap-height text in any font; with Meiryo it
/// lands within half a pixel of the line-box centre.
fn paint_row_text(
    painter: &egui::Painter,
    x: f32,
    align: egui::Align,
    y_center: f32,
    text: &str,
    font_id: &egui::FontId,
    color: egui::Color32,
) {
    let galley = painter.layout_no_wrap(text.to_owned(), font_id.clone(), color);
    let Some(baseline) = galley
        .rows
        .first()
        .and_then(|row| Some(row.pos.y + row.row.glyphs.first()?.pos.y))
    else {
        return; // nothing to draw
    };
    let left = match align {
        egui::Align::Max => x - galley.size().x,
        _ => x,
    };
    let top = y_center + font_id.size * BASELINE_BELOW_CENTER_EM - baseline;
    let pos = egui::emath::GuiRounding::round_to_pixels(egui::pos2(left, top), painter.pixels_per_point());
    painter.galley(pos, galley, color);
}

/// Truncate a string in the middle with "…" using actual pixel widths from font metrics.
/// `glyph_w` measures the pixel width of a single character in the target font.
pub(crate) fn truncate_middle_px(s: &str, max_px: f32, glyph_w: impl Fn(char) -> f32) -> String {
    let total: f32 = s.chars().map(|c| glyph_w(c)).sum();
    if total <= max_px {
        return s.to_string();
    }
    let ellipsis_w = glyph_w('…');
    if max_px <= ellipsis_w * 3.0 {
        // Too narrow for middle truncation, just take from front
        let mut result = String::new();
        let mut w = 0.0f32;
        for c in s.chars() {
            let cw = glyph_w(c);
            if w + cw > max_px {
                break;
            }
            result.push(c);
            w += cw;
        }
        return result;
    }
    let budget = max_px - ellipsis_w;
    let front_budget = budget / 2.0;
    let back_budget = budget - front_budget;

    // Build front part
    let mut front_str = String::new();
    let mut front_w = 0.0f32;
    for c in s.chars() {
        let cw = glyph_w(c);
        if front_w + cw > front_budget {
            break;
        }
        front_str.push(c);
        front_w += cw;
    }

    // Build back part (collect from end)
    let chars: Vec<char> = s.chars().collect();
    let mut back_chars = Vec::new();
    let mut back_w = 0.0f32;
    for &c in chars.iter().rev() {
        let cw = glyph_w(c);
        if back_w + cw > back_budget {
            break;
        }
        back_chars.push(c);
        back_w += cw;
    }
    back_chars.reverse();
    let back_str: String = back_chars.into_iter().collect();

    format!("{}…{}", front_str, back_str)
}

/// Truncate a string at the end with "…" if it exceeds max pixel width.
/// Returns (truncated_string, was_truncated).
fn truncate_end_px(s: &str, max_px: f32, glyph_w: impl Fn(char) -> f32) -> (String, bool) {
    let total: f32 = s.chars().map(|c| glyph_w(c)).sum();
    if total <= max_px {
        return (s.to_string(), false);
    }
    let ellipsis_w = glyph_w('…');
    let budget = (max_px - ellipsis_w).max(0.0);
    let mut result = String::new();
    let mut w = 0.0f32;
    for c in s.chars() {
        let cw = glyph_w(c);
        if w + cw > budget {
            break;
        }
        result.push(c);
        w += cw;
    }
    result.push('…');
    (result, true)
}

/// Truncate a string in the middle with "…" if it exceeds max display width.
/// Uses terminal-style width (CJK=2, ASCII=1). Used in tests.
#[cfg(test)]
fn truncate_middle(s: &str, max_width: usize) -> String {
    truncate_middle_px(s, max_width as f32, |c| char_display_width(c) as f32)
}

/// Check if any file entry's size, permissions or owner on disk differ from
/// the in-memory values (none of these change the directory's mtime).
/// Uses `symlink_metadata` (fresh lstat call per file) to bypass any directory
/// cache. Symlinks are skipped: their listed size is the target's, and this
/// runs on the UI thread every 2 s, where stat()ing through a link would block
/// for as long as the filesystem it points into does.
fn any_entry_changed(entries: &[FileItem]) -> bool {
    for item in entries {
        if item.name == ".." || item.is_dir || item.is_special || item.is_symlink {
            continue;
        }
        let Ok(meta) = item.path.symlink_metadata() else {
            continue;
        };
        if meta.len() != item.size || UnixAttrs::of(&meta) != item.attrs {
            return true;
        }
    }
    false
}

/// Horizontal layout of the file list, as offsets from its left edge; shared
/// by the header and the rows. A column that is not shown is None.
struct Columns {
    pad: f32,
    name_w: f32,
    ext_w: f32,
    size_w: f32,
    date_w: f32,
    owner_w: f32,
    ext_x: f32,
    size_right_x: Option<f32>,
    date_x: Option<f32>,
    mode_x: Option<f32>,
    owner_x: Option<f32>,
}

impl Columns {
    /// Ext/Size fixed, Date and Mode measured from actual text, Name gets the
    /// rest of `width`. `mode_text_w` is given when the permissions and owner
    /// are shown: where that leaves too little for the name (panels side by
    /// side), they take the place of the date, then also of the size.
    fn new(width: f32, char_w: f32, date_text_w: f32, mode_text_w: Option<f32>) -> Self {
        const EXT_W: f32 = 90.0;
        const SIZE_W: f32 = 90.0;
        const MIN_NAME_W: f32 = 100.0;
        let pad = char_w; // padding between data columns
        let date_w = date_text_w + pad * 2.0;
        // Room for "user:group" of about the date's length; longer is truncated
        let (mode_w, owner_w) = mode_text_w.map_or((0.0, 0.0), |w| (w + pad * 2.0, date_w));
        let rest = width - EXT_W - mode_w - owner_w;
        let comfortable = MIN_NAME_W.max(char_w * 12.0);
        let show_date = mode_text_w.is_none() || rest - SIZE_W - date_w >= comfortable;
        let show_size = show_date || rest - SIZE_W >= comfortable;
        let size_end = if show_size { SIZE_W } else { 0.0 };
        let date_end = size_end + if show_date { date_w } else { 0.0 };
        let name_w = (rest - date_end).max(MIN_NAME_W);
        let ext_end = name_w + EXT_W;
        let attrs_x = ext_end + date_end + pad;
        Columns {
            pad,
            name_w,
            ext_w: EXT_W,
            size_w: SIZE_W,
            date_w,
            owner_w,
            ext_x: name_w + pad,
            size_right_x: show_size.then_some(ext_end + size_end - pad),
            date_x: show_date.then_some(ext_end + size_end + pad),
            mode_x: mode_text_w.map(|_| attrs_x),
            owner_x: mode_text_w.map(|_| attrs_x + mode_w),
        }
    }
}

pub struct FilePanel {
    pub current_dir: PathBuf,
    pub entries: Vec<FileItem>,
    pub cursor: usize,
    pub selected: HashSet<usize>,
    pub sort_key: SortKey,
    pub sort_order: SortOrder,
    pub filter: String,
    pub show_hidden: bool,
    filtered_indices: Vec<usize>,
    pub focus_filter: bool,
    pub filter_has_focus: bool,
    pub drag_request: Option<Vec<PathBuf>>,
    pub drop_highlight: bool,
    pub clicked: bool,
    scroll_offset: f32,
    viewport_h: f32,
    pub is_loading: bool,
    loading_result: Arc<Mutex<Option<(u64, Vec<FileItem>, Option<PathBuf>)>>>,
    loading_generation: u64,
    pub(crate) loading_old_name: Option<String>,
    last_dir_modified: Option<SystemTime>,
    last_dir_check: Instant,
    pub cursor_history: HashMap<PathBuf, String>,
    /// Directories whose cursor_history was modified in this session.
    pub(crate) cursor_dirty: HashSet<PathBuf>,
    pub sort_history: HashMap<PathBuf, (SortKey, SortOrder)>,
    pub(crate) sort_dirty: HashSet<PathBuf>,
    pub back_stack: Vec<PathBuf>,
    pub forward_stack: Vec<PathBuf>,
    pub recursive_filter: bool,
    is_searching: bool,
    search_sink: Arc<Mutex<Vec<FileItem>>>,
    search_done: Arc<AtomicBool>,
    cached_headers: Option<(SortKey, SortOrder, [String; 4])>,
    /// Full filename (entry.name) when name or ext column is truncated. None if neither is truncated.
    pub cursor_full_name: Option<String>,
    /// Set by UI events (sort click, filter Enter) that need preview update but lack ctx.
    pub preview_needs_update: bool,
    /// Symlinks of the listing described by their targets, looked up off the
    /// UI thread and applied by `apply_resolved_links`.
    link_lookups: LinkLookups,
    /// For background lookups started without a ctx at hand (set by `ui`).
    repaint_ctx: Option<egui::Context>,
}

/// How long a directory load waits for its symlinks' targets before it shows
/// the listing without the rest (applied as they arrive).
const LINK_WAIT: Duration = Duration::from_millis(200);

fn symlink_paths(entries: &[FileItem]) -> Vec<PathBuf> {
    entries.iter().filter(|e| e.is_symlink).map(|e| e.path.clone()).collect()
}

/// On a directory loader thread: look up the targets of the listing's
/// symlinks, waiting up to `LINK_WAIT` so that the listing normally appears
/// with them (`check_loading_complete` applies what has arrived).
fn wait_for_link_targets(entries: &[FileItem], lookups: &LinkLookups, repaint: &egui::Context) {
    let done = lookups.start(symlink_paths(entries), Some(repaint.clone()));
    let _ = done.recv_timeout(LINK_WAIT);
}

/// Give the symlinks of a fresh (lstat) listing what `old` knew about their
/// targets, so a re-read does not flash them back to the links' own data.
/// A link `old` had not resolved yet stays unresolved.
fn keep_link_targets(entries: &mut [FileItem], old: &[FileItem]) {
    let known: HashMap<&Path, &FileItem> = old
        .iter()
        .filter(|e| e.is_symlink && e.resolved)
        .map(|e| (e.path.as_path(), e))
        .collect();
    for entry in entries.iter_mut().filter(|e| e.is_symlink) {
        if let Some(&prev) = known.get(entry.path.as_path()) {
            *entry = prev.clone();
        }
    }
}

impl FilePanel {
    pub fn new(dir: PathBuf) -> Self {
        let mut panel = FilePanel {
            current_dir: dir,
            entries: Vec::new(),
            cursor: 0,
            selected: HashSet::new(),
            sort_key: SortKey::Name,
            sort_order: SortOrder::Ascending,
            filter: String::new(),
            show_hidden: true,
            filtered_indices: Vec::new(),
            focus_filter: false,
            filter_has_focus: false,
            drag_request: None,
            drop_highlight: false,
            clicked: false,
            scroll_offset: 0.0,
            viewport_h: 0.0,
            is_loading: false,
            loading_result: Arc::new(Mutex::new(None)),
            loading_generation: 0,
            loading_old_name: None,
            last_dir_modified: None,
            last_dir_check: Instant::now(),
            cursor_history: HashMap::new(),
            cursor_dirty: HashSet::new(),
            sort_history: HashMap::new(),
            sort_dirty: HashSet::new(),
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            recursive_filter: false,
            is_searching: false,
            search_sink: Arc::new(Mutex::new(Vec::new())),
            search_done: Arc::new(AtomicBool::new(false)),
            cached_headers: None,
            cursor_full_name: None,
            preview_needs_update: false,
            link_lookups: LinkLookups::default(),
            repaint_ctx: None,
        };
        panel.refresh();
        panel
    }

    fn header_labels(&mut self) -> [String; 4] {
        let needs_update = self.cached_headers.as_ref()
            .map_or(true, |(k, o, _)| *k != self.sort_key || *o != self.sort_order);
        if needs_update {
            let indicator = |key: SortKey| -> &'static str {
                if self.sort_key == key {
                    match self.sort_order {
                        SortOrder::Ascending => " ^",
                        SortOrder::Descending => " v",
                    }
                } else {
                    ""
                }
            };
            self.cached_headers = Some((
                self.sort_key,
                self.sort_order,
                [
                    if matches!(self.sort_key, SortKey::Random { .. }) {
                        "Name (rnd)".to_string()
                    } else {
                        format!("Name{}", indicator(SortKey::Name))
                    },
                    format!("Ext{}", indicator(SortKey::Extension)),
                    format!("Size{}", indicator(SortKey::Size)),
                    format!("Date{}", indicator(SortKey::Date)),
                ],
            ));
        }
        self.cached_headers.as_ref().unwrap().2.clone()
    }

    /// Remove entries whose paths are in the given set (for recursive mode after delete/move).
    pub fn remove_paths(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let set: std::collections::HashSet<&PathBuf> = paths.iter().collect();
        self.entries.retain(|item| !set.contains(&item.path));
        self.rebuild_filter();
        self.selected.clear();
        if self.cursor >= self.visible_count() {
            self.cursor = self.visible_count().saturating_sub(1);
        }
    }

    pub fn refresh(&mut self) {
        if self.recursive_filter {
            // In recursive mode, preserve search results; just clear selection.
            self.selected.clear();
            if self.cursor >= self.visible_count() {
                self.cursor = self.visible_count().saturating_sub(1);
            }
            return;
        }
        let old = std::mem::take(&mut self.entries);
        self.entries = read_directory(&self.current_dir);
        keep_link_targets(&mut self.entries, &old);
        sort_entries(&mut self.entries, self.sort_key, self.sort_order);
        self.rebuild_filter();
        self.selected.clear();
        if self.cursor >= self.visible_count() {
            self.cursor = self.visible_count().saturating_sub(1);
        }
        self.update_dir_mtime();
        self.look_up_link_targets();
    }

    /// After a synchronous re-read (which lists symlinks by themselves), look
    /// up their targets in the background: all of them, to see a changed
    /// target, except those whose lookup is still running. A link into an
    /// unreachable mount keeps its lookup stuck, and starting another on
    /// every refresh would pile up stuck threads.
    fn look_up_link_targets(&self) {
        self.link_lookups.start(symlink_paths(&self.entries), self.repaint_ctx.clone());
    }

    /// Put the symlink targets looked up in the background into the listing,
    /// keeping the cursor and the selection on the same names. Returns true if
    /// any entry changed.
    fn apply_resolved_links(&mut self) -> bool {
        let resolved = self.link_lookups.take_results();
        let mut resolved: HashMap<PathBuf, FileItem> =
            resolved.into_iter().map(|item| (item.path.clone(), item)).collect();
        // Lookups for a directory the panel has since left match nothing
        if !self.entries.iter().any(|e| e.is_symlink && resolved.contains_key(&e.path)) {
            return false;
        }
        self.update_entries_keeping_cursor(|entries| {
            for entry in entries.iter_mut().filter(|e| e.is_symlink) {
                if let Some(item) = resolved.remove(&entry.path) {
                    *entry = item;
                }
            }
        });
        true
    }

    /// Change the listing with `update`, then re-sort and re-filter it with
    /// the cursor and the selection kept on the same names.
    fn update_entries_keeping_cursor(&mut self, update: impl FnOnce(&mut Vec<FileItem>)) {
        let cursor_name = self.current_entry().map(|e| e.name.clone());
        let selected_names: HashSet<String> = self
            .selected
            .iter()
            .filter_map(|&idx| self.entries.get(idx).map(|e| e.name.clone()))
            .collect();

        update(&mut self.entries);
        sort_entries(&mut self.entries, self.sort_key, self.sort_order);
        self.rebuild_filter();

        // Restore selection by filename
        self.selected.clear();
        if !selected_names.is_empty() {
            for &idx in &self.filtered_indices {
                if selected_names.contains(&self.entries[idx].name) {
                    self.selected.insert(idx);
                }
            }
        }

        // Restore cursor position by filename
        if let Some(idx) = cursor_name.and_then(|name| self.find_visible_by_name(&name)) {
            self.cursor = idx;
        } else if self.cursor >= self.visible_count() {
            self.cursor = self.visible_count().saturating_sub(1);
        }
    }

    fn rebuild_filter(&mut self) {
        let name_filter = NameFilter::new(&self.filter);
        self.filtered_indices = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                (self.show_hidden || !item.is_hidden) && name_filter.matches(&item.name)
            })
            .map(|(i, _)| i)
            .collect();
    }

    pub fn visible_count(&self) -> usize {
        self.filtered_indices.len()
    }

    pub fn visible_entry(&self, visible_idx: usize) -> Option<&FileItem> {
        self.filtered_indices
            .get(visible_idx)
            .and_then(|&real_idx| self.entries.get(real_idx))
    }

    pub fn current_entry(&self) -> Option<&FileItem> {
        self.visible_entry(self.cursor)
    }

    fn real_index(&self, visible_idx: usize) -> Option<usize> {
        self.filtered_indices.get(visible_idx).copied()
    }

    pub fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        self.rebuild_filter();
        if self.cursor >= self.visible_count() {
            self.cursor = self.visible_count().saturating_sub(1);
        }
        // Auto-move cursor to first matching file
        if !self.filter.is_empty() && !self.filtered_indices.is_empty() {
            self.cursor = 0;
        }
    }

    pub fn set_sort(&mut self, key: SortKey) {
        if self.sort_key == key {
            self.sort_order = self.sort_order.toggle();
        } else {
            self.sort_key = key;
            self.sort_order = SortOrder::Ascending;
        }
        self.resort();
        if matches!(key, SortKey::Random { .. }) {
            // Start at the top of the new order: its first file
            self.cursor = self
                .filtered_indices
                .iter()
                .position(|&idx| !self.entries[idx].is_dir)
                .unwrap_or(0);
        }
        // Save sort state for this directory
        let dir = self.current_dir.clone();
        self.sort_dirty.insert(dir.clone());
        self.sort_history.insert(dir, (self.sort_key, self.sort_order));
    }

    /// Sort the entries, keeping the same files selected (`selected` holds
    /// positions in `entries`).
    fn resort(&mut self) {
        let selected: HashSet<PathBuf> = self
            .selected
            .drain()
            .filter_map(|idx| self.entries.get(idx).map(|e| e.path.clone()))
            .collect();
        sort_entries(&mut self.entries, self.sort_key, self.sort_order);
        if !selected.is_empty() {
            self.selected =
                (0..self.entries.len()).filter(|&idx| selected.contains(&self.entries[idx].path)).collect();
        }
        self.rebuild_filter();
    }

    /// Start a recursive search. If one is already open, keep its results and
    /// filter text and only return to the filter input.
    pub fn open_recursive_search(&mut self, ctx: &egui::Context) {
        self.focus_filter = true;
        if !self.recursive_filter {
            self.recursive_filter = true;
            self.start_recursive_search(ctx);
        }
    }

    fn start_recursive_search(&mut self, ctx: &egui::Context) {
        self.is_searching = true;
        self.entries.clear();
        self.filtered_indices.clear();
        self.selected.clear();
        self.cursor = 0;
        if matches!(self.sort_key, SortKey::Random { .. }) {
            // Every search in a shuffled folder gives a new order
            self.sort_key = SortKey::random();
        }

        // Reset shared state
        self.search_sink = Arc::new(Mutex::new(Vec::new()));
        self.search_done = Arc::new(AtomicBool::new(false));

        let root = self.current_dir.clone();
        let show_hidden = self.show_hidden;
        let sink = Arc::clone(&self.search_sink);
        let done = Arc::clone(&self.search_done);
        let repaint_ctx = ctx.clone();
        std::thread::spawn(move || {
            read_directory_recursive_streaming(&root, show_hidden, &sink, &done, &repaint_ctx);
        });
    }

    /// Drain buffered search results from background thread into entries.
    pub fn drain_search_results(&mut self) {
        if !self.recursive_filter {
            return;
        }
        let mut new_items = {
            let mut lock = self.search_sink.lock();
            if lock.is_empty() {
                // Check if search finished
                if self.is_searching && self.search_done.load(Ordering::Acquire) {
                    self.is_searching = false;
                }
                return;
            }
            std::mem::take(&mut *lock)
        };
        if matches!(self.sort_key, SortKey::Random { .. }) {
            // Results arrive folder by folder: shuffle them into the others
            let current = self.current_entry().map(|e| e.name.clone());
            self.entries.append(&mut new_items);
            self.resort();
            // While the filter is typed, the cursor stays on the first match
            self.cursor = current
                .filter(|_| !self.filter_has_focus)
                .and_then(|name| self.find_visible_by_name(&name))
                .unwrap_or(0);
        } else {
            self.entries.append(&mut new_items);
            self.rebuild_filter();
        }
        if self.search_done.load(Ordering::Acquire) {
            self.is_searching = false;
        }
    }

    pub fn exit_recursive_search(&mut self) {
        self.recursive_filter = false;
        self.is_searching = false;
        self.search_sink = Arc::new(Mutex::new(Vec::new()));
        self.search_done = Arc::new(AtomicBool::new(false));
        self.filter.clear();
        self.refresh();
    }

    /// Find the visible index of an entry by name.
    fn find_visible_by_name(&self, name: &str) -> Option<usize> {
        self.filtered_indices
            .iter()
            .enumerate()
            .find_map(|(i, &idx)| {
                if self.entries[idx].name == name {
                    Some(i)
                } else {
                    None
                }
            })
    }

    /// Restore sort state from history for the current directory.
    pub fn restore_sort_from_history(&mut self) {
        if let Some(&(key, order)) = self.sort_history.get(&self.current_dir) {
            self.sort_key = key;
            self.sort_order = order;
            self.resort();
        }
    }

    /// Restore cursor position from history for the current directory.
    pub fn restore_cursor_from_history(&mut self) {
        if let Some(idx) = self
            .cursor_history
            .get(&self.current_dir)
            .and_then(|name| self.find_visible_by_name(name))
        {
            self.cursor = idx;
        }
    }

    /// Save current cursor filename to history.
    pub(crate) fn save_cursor_position(&mut self) {
        if let Some(entry) = self.current_entry() {
            let dir = self.current_dir.clone();
            let name = entry.name.clone();
            self.cursor_dirty.insert(dir.clone());
            self.cursor_history.insert(dir, name);
        }
    }

    pub fn navigate_to(&mut self, dir: PathBuf, ctx: &egui::Context) {
        self.push_history();
        self.navigate_to_inner(dir, ctx);
    }

    /// Navigate with a resolver function that runs in a background thread.
    /// The resolver determines the actual directory path (e.g., drive path resolution
    /// with exists() checks), avoiding UI thread blocking.
    pub fn navigate_to_with_resolver(
        &mut self,
        placeholder_dir: PathBuf,
        resolver: impl FnOnce() -> PathBuf + Send + 'static,
        ctx: &egui::Context,
    ) {
        self.push_history();
        self.navigate_to_with_resolver_inner(placeholder_dir, resolver, ctx);
    }

    fn navigate_to_inner(&mut self, dir: PathBuf, ctx: &egui::Context) {
        self.save_cursor_position();
        // Only set loading_old_name when going up to parent directory.
        // This positions the cursor on the directory we came from.
        let is_going_up = self
            .current_dir
            .parent()
            .map_or(false, |p| p == dir.as_path());
        self.loading_old_name = if is_going_up {
            self.current_dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
        } else {
            None
        };
        self.current_dir = dir.clone();
        self.cursor = 0;
        self.filter.clear();
        self.entries.clear();
        self.filtered_indices.clear();
        self.selected.clear();
        self.is_loading = true;
        self.loading_generation += 1;

        let generation = self.loading_generation;
        let result = Arc::clone(&self.loading_result);
        let links = self.link_lookups.clone();
        let repaint_ctx = ctx.clone();
        std::thread::spawn(move || {
            let entries = read_directory(&dir);
            wait_for_link_targets(&entries, &links, &repaint_ctx);
            *result.lock() = Some((generation, entries, None));
            repaint_ctx.request_repaint();
        });
    }

    fn navigate_to_with_resolver_inner(
        &mut self,
        placeholder_dir: PathBuf,
        resolver: impl FnOnce() -> PathBuf + Send + 'static,
        ctx: &egui::Context,
    ) {
        self.save_cursor_position();
        self.current_dir = placeholder_dir;
        self.cursor = 0;
        self.filter.clear();
        self.entries.clear();
        self.filtered_indices.clear();
        self.selected.clear();
        self.is_loading = true;
        self.loading_generation += 1;
        self.loading_old_name = None;

        let generation = self.loading_generation;
        let result = Arc::clone(&self.loading_result);
        let links = self.link_lookups.clone();
        let repaint_ctx = ctx.clone();
        std::thread::spawn(move || {
            let dir = resolver();
            let entries = read_directory(&dir);
            wait_for_link_targets(&entries, &links, &repaint_ctx);
            *result.lock() = Some((generation, entries, Some(dir)));
            repaint_ctx.request_repaint();
        });
    }

    const MAX_HISTORY: usize = 100;

    fn push_history(&mut self) {
        if self.back_stack.last() != Some(&self.current_dir) {
            self.back_stack.push(self.current_dir.clone());
            if self.back_stack.len() > Self::MAX_HISTORY {
                self.back_stack.remove(0);
            }
        }
        self.forward_stack.clear();
    }

    pub fn go_back(&mut self, ctx: &egui::Context) -> bool {
        while let Some(dir) = self.back_stack.pop() {
            if dir.exists() {
                self.forward_stack.push(self.current_dir.clone());
                self.navigate_to_inner(dir, ctx);
                return true;
            }
            // Skip deleted directory
        }
        false
    }

    pub fn go_forward(&mut self, ctx: &egui::Context) -> bool {
        while let Some(dir) = self.forward_stack.pop() {
            if dir.exists() {
                self.back_stack.push(self.current_dir.clone());
                self.navigate_to_inner(dir, ctx);
                return true;
            }
            // Skip deleted directory
        }
        false
    }

    /// Navigate back to a specific index in the history entries list.
    /// `entries` is the back_stack reversed (most recent first) with existence flags.
    /// `index` is the position in that reversed list.
    pub fn go_back_to(&mut self, index: usize, ctx: &egui::Context) -> bool {
        let stack_idx = self.back_stack.len().checked_sub(1 + index);
        let Some(stack_idx) = stack_idx else {
            return false;
        };
        if !self.back_stack[stack_idx].exists() {
            return false;
        }
        // Move current dir and all entries above stack_idx to forward_stack
        self.forward_stack.push(self.current_dir.clone());
        let moved: Vec<PathBuf> = self.back_stack.drain((stack_idx + 1)..).collect();
        for dir in moved.into_iter().rev() {
            self.forward_stack.push(dir);
        }
        let dir = self.back_stack.remove(stack_idx);
        self.navigate_to_inner(dir, ctx);
        true
    }

    /// Poll for async directory loading completion. Returns true if loading just completed.
    pub fn check_loading_complete(&mut self) -> bool {
        if !self.is_loading {
            return false;
        }
        let data = self.loading_result.lock().take();
        if let Some((generation, entries, resolved_dir)) = data {
            if generation != self.loading_generation {
                return false; // stale result from a superseded navigation
            }
            // Update current_dir if the background thread resolved the actual path
            if let Some(dir) = resolved_dir {
                self.current_dir = dir;
            }
            self.entries = entries;
            // Restore sort state for this directory, or default to name ascending
            if let Some(&(key, order)) = self.sort_history.get(&self.current_dir) {
                self.sort_key = key;
                self.sort_order = order;
            } else {
                self.sort_key = SortKey::Name;
                self.sort_order = SortOrder::Ascending;
            }
            sort_entries(&mut self.entries, self.sort_key, self.sort_order);
            self.rebuild_filter();
            self.selected.clear();
            if self.cursor >= self.visible_count() {
                self.cursor = self.visible_count().saturating_sub(1);
            }
            // Restore cursor position:
            // 1. loading_old_name: going up → position on the directory we came from
            // 2. cursor_history: revisiting → restore last cursor position
            let restored = self
                .loading_old_name
                .take()
                .and_then(|name| self.find_visible_by_name(&name))
                .or_else(|| {
                    self.cursor_history
                        .get(&self.current_dir)
                        .and_then(|name| self.find_visible_by_name(name))
                });
            if let Some(idx) = restored {
                self.cursor = idx;
            }
            // Symlink targets the loader looked up while it waited
            self.apply_resolved_links();
            self.is_loading = false;
            self.update_dir_mtime();
            return true;
        }
        false
    }

    /// Record the current directory's modification time for auto-refresh.
    fn update_dir_mtime(&mut self) {
        self.last_dir_modified = std::fs::metadata(&self.current_dir)
            .and_then(|m| m.modified())
            .ok();
        self.last_dir_check = Instant::now();
    }

    /// Check if the directory has changed and auto-refresh if needed, and
    /// apply symlink targets looked up in the background.
    /// Preserves cursor position and selection by filename.
    /// Returns true if the listing changed.
    pub fn check_auto_refresh(&mut self) -> bool {
        if self.is_loading || self.recursive_filter {
            return false;
        }
        let links_applied = self.apply_resolved_links();
        if self.last_dir_check.elapsed() < std::time::Duration::from_secs(2) {
            return links_applied;
        }
        self.last_dir_check = Instant::now();

        let current_mtime = std::fs::metadata(&self.current_dir)
            .and_then(|m| m.modified())
            .ok();
        if current_mtime == self.last_dir_modified {
            // Directory mtime unchanged (no file add/remove).
            // Check if any file's on-disk size or attributes differ from our in-memory entries.
            if !any_entry_changed(&self.entries) {
                return links_applied;
            }
        }
        self.last_dir_modified = current_mtime;

        let dir = self.current_dir.clone();
        self.update_entries_keeping_cursor(|entries| {
            let old = std::mem::take(entries);
            *entries = read_directory(&dir);
            keep_link_targets(entries, &old);
        });
        self.look_up_link_targets();
        true
    }

    pub fn move_cursor(&mut self, delta: i32) {
        let count = self.visible_count();
        if count == 0 {
            return;
        }
        let new = (self.cursor as i32 + delta).rem_euclid(count as i32) as usize;
        self.cursor = new;
    }

    pub fn move_cursor_to_start(&mut self) {
        self.cursor = 0;
    }

    pub fn move_cursor_to_end(&mut self) {
        self.cursor = self.visible_count().saturating_sub(1);
    }

    pub fn page_up(&mut self, page_size: usize) {
        self.move_cursor(-(page_size as i32));
    }

    pub fn page_down(&mut self, page_size: usize) {
        self.move_cursor(page_size as i32);
    }

    pub fn toggle_select(&mut self) {
        if let Some(real_idx) = self.real_index(self.cursor) {
            if self.selected.contains(&real_idx) {
                self.selected.remove(&real_idx);
            } else {
                self.selected.insert(real_idx);
            }
        }
    }

    pub fn select_all(&mut self) {
        self.selected.clear();
        for &idx in &self.filtered_indices {
            self.selected.insert(idx);
        }
    }

    pub fn deselect_all(&mut self) {
        self.selected.clear();
    }

    pub fn is_selected(&self, visible_idx: usize) -> bool {
        self.real_index(visible_idx)
            .is_some_and(|r| self.selected.contains(&r))
    }

    /// Get selected files only (not cursor)
    pub fn get_operation_targets(&self) -> Vec<FileItem> {
        self.selected
            .iter()
            .filter_map(|&idx| self.entries.get(idx).cloned())
            .collect()
    }

    pub fn selected_total_size(&self) -> u64 {
        self.selected
            .iter()
            .filter_map(|&idx| self.entries.get(idx))
            .map(|e| e.size)
            .sum()
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        is_active: bool,
        id_salt: &str,
        attributes: Option<&AccountNames>,
    ) {
        let panel_id = egui::Id::new(id_salt);
        if self.repaint_ctx.is_none() {
            self.repaint_ctx = Some(ui.ctx().clone());
        }

        // Current path (truncated to available width)
        // In recursive mode, show selected file's full path instead
        ui.horizontal(|ui| {
            let path_str = if self.recursive_filter {
                self.current_entry()
                    .map(|e| e.path.to_string_lossy().to_string())
                    .unwrap_or_else(|| self.current_dir.to_string_lossy().to_string())
            } else {
                self.current_dir.to_string_lossy().to_string()
            };
            let font_id = egui::TextStyle::Body.resolve(ui.style());
            let available = ui.available_width();
            let display = truncate_middle_px(&path_str, available, |c| {
                ui.fonts_mut(|f| f.glyph_width(&font_id, c))
            });
            ui.strong(display);
        });

        // Filter input
        ui.horizontal(|ui| {
            if self.recursive_filter {
                let total = self.entries.len();
                let shown = self.filtered_indices.len();
                let searching = if self.is_searching { "..." } else { "" };
                if self.filter.is_empty() {
                    ui.label(format!("[R:{total}{searching}] Filter:"));
                } else {
                    ui.label(format!("[R:{shown}/{total}{searching}] Filter:"));
                }
            } else {
                ui.label("Filter:");
            }
            let filter_id = panel_id.with("filter");
            // Alt+key is a shortcut, not text: Alt+F pressed again in the input
            // would replace the selected text with "f". (AltGr is Ctrl+Alt on
            // Windows and not reported as Alt on Linux.)
            if ui.memory(|m| m.has_focus(filter_id)) {
                ui.input_mut(|i| {
                    if i.modifiers.alt && !i.modifiers.ctrl {
                        i.events.retain(|e| !matches!(e, egui::Event::Text(_)));
                    }
                });
            }
            let mut filter = self.filter.clone();
            let output = egui::TextEdit::singleline(&mut filter)
                .id(filter_id)
                .desired_width(ui.available_width())
                .show(ui);
            let response = &output.response;
            if self.focus_filter {
                response.request_focus();
                self.focus_filter = false;
                // Select all existing text
                if !filter.is_empty() {
                    let len = filter.chars().count();
                    let mut state = output.state;
                    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        egui::text::CCursor::new(len),
                    )));
                    state.store(ui.ctx(), response.id);
                }
            }
            self.filter_has_focus = response.has_focus();
            // singleline TextEdit auto-surrenders focus on Enter,
            // so use lost_focus() to detect Enter confirmation
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.filter_has_focus = false;
                if !self.filter.is_empty() && !self.filtered_indices.is_empty() {
                    self.cursor = 0;
                    self.preview_needs_update = true;
                }
            }
            if response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                response.surrender_focus();
                self.filter_has_focus = false;
            }
            if response.changed() {
                self.set_filter(filter);
            }
        });

        ui.separator();

        // Column headers — widths shared between headers and rows for alignment
        let mut sort_clicked: Option<SortKey> = None;
        let headers = self.header_labels();

        let font_id = egui::TextStyle::Monospace.resolve(ui.style());
        let char_w = ui.fonts_mut(|f| f.glyph_width(&font_id, 'W'));
        let text_w = |text: &str| {
            ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font_id.clone(), egui::Color32::WHITE).rect.width())
        };
        let w = ui.available_width();
        let cols = Columns::new(w, char_w, text_w("0000-00-00 00:00"), attributes.map(|_| text_w("drwxrwxrwx")));

        // Draw headers at same pixel positions as data rows (no ui.horizontal wrapper)
        let hdr_h = 22.0;
        let (hdr_rect, _) = ui.allocate_exact_size(egui::vec2(w, hdr_h), egui::Sense::hover());
        let x0 = hdr_rect.min.x;
        let y = hdr_rect.center().y;
        let strong_color = ui.visuals().strong_text_color();

        // Click regions for sorting
        let hdr_cell = |x: f32, w: f32| {
            egui::Rect::from_min_size(egui::pos2(x0 + x, hdr_rect.min.y), egui::vec2(w, hdr_h))
        };
        let sort_cells = [
            (SortKey::Name, "sort_name", Some(hdr_cell(0.0, cols.name_w + cols.pad))),
            (SortKey::Extension, "sort_ext", Some(hdr_cell(cols.ext_x, cols.ext_w))),
            (SortKey::Size, "sort_size", cols.size_right_x.map(|x| hdr_cell(x + cols.pad - cols.size_w, cols.size_w))),
            (SortKey::Date, "sort_date", cols.date_x.map(|x| hdr_cell(x, cols.date_w - cols.pad))),
        ];

        // Salted per panel: egui gives both `columns` children the same ui.id(),
        // and with shared ids a click on the right header sorted both panels
        // while the left header did nothing
        for (key, id, cell) in sort_cells {
            if cell.is_some_and(|rect| ui.interact(rect, panel_id.with(id), egui::Sense::click()).clicked()) {
                sort_clicked = Some(key);
            }
        }

        // Render header text at exact data column positions (cached, no per-frame alloc)
        let painter = ui.painter();
        let (left, right) = (egui::Align::LEFT, egui::Align::RIGHT);
        paint_row_text(painter, x0, left, y, &headers[0], &font_id, strong_color);
        paint_row_text(painter, x0 + cols.ext_x, left, y, &headers[1], &font_id, strong_color);
        for (x, align, text) in [
            (cols.size_right_x, right, headers[2].as_str()),
            (cols.date_x, left, headers[3].as_str()),
            (cols.mode_x, left, "Mode"),
            (cols.owner_x, left, "Owner"),
        ] {
            if let Some(x) = x {
                paint_row_text(painter, x0 + x, align, y, text, &font_id, strong_color);
            }
        }

        if let Some(key) = sort_clicked {
            self.set_sort(key);
            self.preview_needs_update = true;
        }

        ui.separator();

        // Loading indicator
        if self.is_loading {
            let remaining = ui.available_height();
            ui.add_space((remaining / 2.0 - 12.0).max(0.0));
            ui.vertical_centered(|ui| {
                ui.spinner();
            });
            return;
        }

        // Recursive search: drain streamed results
        self.drain_search_results();

        // File list
        let row_height = 17.0;
        let visible_count = self.visible_count();

        // Keep cursor centered in viewport when possible
        if is_active && visible_count > 0 && self.viewport_h > 0.0 {
            let cursor_center = self.cursor as f32 * row_height + row_height * 0.5;
            let total_h = visible_count as f32 * row_height;
            let max_offset = (total_h - self.viewport_h).max(0.0);
            let ideal_offset = cursor_center - self.viewport_h * 0.5;
            self.scroll_offset = ideal_offset.clamp(0.0, max_offset);
        }

        // Set item_spacing.y = 0 BEFORE show_rows so it uses correct row height
        ui.spacing_mut().item_spacing.y = 0.0;

        let mut cursor_full_name: Option<String> = None;

        let scroll_output = egui::ScrollArea::vertical()
            .id_salt(panel_id.with("scroll"))
            .auto_shrink([false; 2])
            .vertical_scroll_offset(self.scroll_offset)
            .show_rows(ui, row_height, visible_count, |ui, row_range| {
                for vis_idx in row_range {
                    if vis_idx >= visible_count {
                        break;
                    }

                    let is_cursor = vis_idx == self.cursor && is_active;
                    let is_sel = self.is_selected(vis_idx);

                    let entry = match self.visible_entry(vis_idx) {
                        Some(e) => e.clone(),
                        None => continue,
                    };

                    let bg_color = if is_cursor {
                        egui::Color32::from_rgb(50, 80, 140)
                    } else if is_sel {
                        egui::Color32::from_rgb(80, 60, 30)
                    } else {
                        egui::Color32::TRANSPARENT
                    };

                    let text_color = if is_sel {
                        egui::Color32::from_rgb(255, 200, 50)
                    } else if entry.is_dir {
                        egui::Color32::from_rgb(100, 180, 255)
                    } else {
                        egui::Color32::from_rgb(220, 220, 220)
                    };

                    let rect = ui.available_rect_before_wrap();
                    let row_rect = egui::Rect::from_min_size(
                        rect.min,
                        egui::vec2(ui.available_width(), row_height),
                    );

                    ui.painter().rect_filled(row_rect, 0.0, bg_color);

                    // Build display text (strip extension for files since Ext column shows it)
                    let name_display = if entry.is_dir {
                        format!("[{}]", entry.name)
                    } else if !entry.extension.is_empty() {
                        entry.name[..entry.name.len() - entry.extension.len() - 1].to_string()
                    } else {
                        entry.name.clone()
                    };
                    let mark = if is_sel { "*" } else { " " };
                    let full_name = format!("{}{}", mark, name_display);

                    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
                    let name_text = truncate_middle_px(&full_name, cols.name_w - cols.pad, |c| {
                        ui.fonts_mut(|f| f.glyph_width(&font_id, c))
                    });
                    let name_truncated = name_text.len() != full_name.len();

                    let x0 = row_rect.min.x;
                    let y_center = row_rect.center().y;

                    // Name column (left-aligned)
                    let (left, right) = (egui::Align::LEFT, egui::Align::RIGHT);
                    paint_row_text(ui.painter(), x0, left, y_center, &name_text, &font_id, text_color);

                    // Ext column (left-aligned, shows <DIR> for directories)
                    let (ext_text, ext_truncated) = truncate_end_px(entry.formatted_ext(), cols.ext_w - cols.pad, |c| {
                        ui.fonts_mut(|f| f.glyph_width(&font_id, c))
                    });
                    if is_cursor && (name_truncated || ext_truncated) {
                        cursor_full_name = Some(entry.name.clone());
                    }
                    paint_row_text(ui.painter(), x0 + cols.ext_x, left, y_center, &ext_text, &font_id, text_color);

                    // Size column (right-aligned)
                    if let Some(x) = cols.size_right_x {
                        paint_row_text(ui.painter(), x0 + x, right, y_center, entry.formatted_size(), &font_id, text_color);
                    }

                    // Date column (left-aligned)
                    if let Some(x) = cols.date_x {
                        paint_row_text(ui.painter(), x0 + x, left, y_center, entry.formatted_date(), &font_id, text_color);
                    }

                    // Permissions and owner columns (left-aligned)
                    if let (Some(names), Some(attrs), Some(mode_x), Some(owner_x)) =
                        (attributes, &entry.attrs, cols.mode_x, cols.owner_x)
                    {
                        let mode = mode_string(attrs.mode);
                        paint_row_text(ui.painter(), x0 + mode_x, left, y_center, &mode, &font_id, text_color);
                        let owner = truncate_middle_px(&names.owner_label(attrs), cols.owner_w - cols.pad, |c| {
                            ui.fonts_mut(|f| f.glyph_width(&font_id, c))
                        });
                        paint_row_text(ui.painter(), x0 + owner_x, left, y_center, &owner, &font_id, text_color);
                    }

                    // Advance layout (click to move cursor, drag for OLE drag-and-drop)
                    let response = ui.allocate_rect(row_rect, egui::Sense::click_and_drag());

                    // Click → move cursor to this row
                    if response.clicked() {
                        self.cursor = vis_idx;
                        self.clicked = true;
                    }

                    // Detect drag start → collect paths for OLE drag
                    if response.drag_started() {
                        let mut paths = Vec::new();
                        if !self.selected.is_empty() {
                            // Drag all selected files
                            for &idx in &self.selected {
                                if let Some(item) = self.entries.get(idx) {
                                    paths.push(item.path.clone());
                                }
                            }
                        } else if let Some(item) = self.visible_entry(vis_idx) {
                            // Drag file under cursor
                            paths.push(item.path.clone());
                        }
                        if !paths.is_empty() {
                            self.drag_request = Some(paths);
                        }
                    }

                }
            });

        // Track scroll state for next frame (also captures mouse wheel scrolling)
        self.scroll_offset = scroll_output.state.offset.y;
        self.viewport_h = scroll_output.inner_rect.height();
        self.cursor_full_name = cursor_full_name;

        // Drop highlight overlay
        if self.drop_highlight {
            let rect = ui.max_rect();
            ui.painter().rect_filled(
                rect,
                0.0,
                egui::Color32::from_rgba_premultiplied(50, 120, 200, 40),
            );
            ui.painter().rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(80, 150, 255)),
                egui::StrokeKind::Outside,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── helpers for recursive search tests ──

    fn make_item(name: &str, path: &str) -> FileItem {
        FileItem {
            name: name.to_string(),
            path: PathBuf::from(path),
            size: 100,
            modified: None,
            is_dir: false,
            is_symlink: false,
            is_special: false,
            resolved: true,
            is_hidden: false,
            extension: String::new(),
            cached_size: String::new(),
            cached_date: String::new(),
            attrs: None,
        }
    }

    fn make_hidden_item(name: &str, path: &str) -> FileItem {
        FileItem {
            name: name.to_string(),
            path: PathBuf::from(path),
            size: 100,
            modified: None,
            is_dir: false,
            is_symlink: false,
            is_special: false,
            resolved: true,
            is_hidden: true,
            extension: String::new(),
            cached_size: String::new(),
            cached_date: String::new(),
            attrs: None,
        }
    }

    /// Build a FilePanel in recursive search mode with given entries.
    /// No filesystem access — all fields set directly.
    fn make_recursive_panel(entries: Vec<FileItem>) -> FilePanel {
        let mut panel = FilePanel {
            current_dir: PathBuf::from("/test"),
            entries,
            cursor: 0,
            selected: HashSet::new(),
            sort_key: SortKey::Name,
            sort_order: SortOrder::Ascending,
            filter: String::new(),
            show_hidden: true,
            filtered_indices: Vec::new(),
            focus_filter: false,
            filter_has_focus: false,
            drag_request: None,
            drop_highlight: false,
            clicked: false,
            scroll_offset: 0.0,
            viewport_h: 0.0,
            is_loading: false,
            loading_result: Arc::new(Mutex::new(None)),
            loading_generation: 0,
            loading_old_name: None,
            last_dir_modified: None,
            last_dir_check: Instant::now(),
            cursor_history: HashMap::new(),
            cursor_dirty: HashSet::new(),
            sort_history: HashMap::new(),
            sort_dirty: HashSet::new(),
            recursive_filter: true,
            is_searching: false,
            search_sink: Arc::new(Mutex::new(Vec::new())),
            search_done: Arc::new(AtomicBool::new(false)),
            cached_headers: None,
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            cursor_full_name: None,
            preview_needs_update: false,
            link_lookups: LinkLookups::default(),
            repaint_ctx: None,
        };
        panel.rebuild_filter();
        panel
    }

    // ── remove_paths tests ──

    #[test]
    fn remove_paths_removes_matching_entries() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("sub/b.txt", "/root/sub/b.txt"),
            make_item("c.txt", "/root/c.txt"),
        ]);
        assert_eq!(panel.visible_count(), 3);

        panel.remove_paths(&[PathBuf::from("/root/sub/b.txt")]);

        assert_eq!(panel.visible_count(), 2);
        assert_eq!(panel.entries[0].name, "a.txt");
        assert_eq!(panel.entries[1].name, "c.txt");
    }

    #[test]
    fn remove_paths_multiple() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("b.txt", "/root/b.txt"),
            make_item("c.txt", "/root/c.txt"),
        ]);

        panel.remove_paths(&[
            PathBuf::from("/root/a.txt"),
            PathBuf::from("/root/c.txt"),
        ]);

        assert_eq!(panel.entries.len(), 1);
        assert_eq!(panel.entries[0].name, "b.txt");
    }

    #[test]
    fn remove_paths_empty_is_noop() {
        let mut panel = make_recursive_panel(vec![make_item("a.txt", "/root/a.txt")]);
        panel.remove_paths(&[]);
        assert_eq!(panel.visible_count(), 1);
    }

    #[test]
    fn remove_paths_nonexistent_is_noop() {
        let mut panel = make_recursive_panel(vec![make_item("a.txt", "/root/a.txt")]);
        panel.remove_paths(&[PathBuf::from("/nonexistent")]);
        assert_eq!(panel.visible_count(), 1);
    }

    #[test]
    fn remove_paths_clears_selection() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("b.txt", "/root/b.txt"),
        ]);
        panel.selected.insert(0);
        panel.selected.insert(1);

        panel.remove_paths(&[PathBuf::from("/root/a.txt")]);

        assert!(panel.selected.is_empty());
    }

    #[test]
    fn remove_paths_adjusts_cursor() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("b.txt", "/root/b.txt"),
        ]);
        panel.cursor = 1;

        panel.remove_paths(&[PathBuf::from("/root/b.txt")]);

        assert_eq!(panel.cursor, 0);
    }

    #[test]
    fn remove_paths_all_entries() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("b.txt", "/root/b.txt"),
        ]);
        panel.cursor = 1;

        panel.remove_paths(&[
            PathBuf::from("/root/a.txt"),
            PathBuf::from("/root/b.txt"),
        ]);

        assert_eq!(panel.visible_count(), 0);
        assert_eq!(panel.cursor, 0);
    }

    #[test]
    fn remove_paths_rebuilds_filter() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("b.rs", "/root/b.rs"),
            make_item("c.txt", "/root/c.txt"),
        ]);
        panel.filter = "txt".to_string();
        panel.rebuild_filter();
        assert_eq!(panel.visible_count(), 2); // a.txt, c.txt

        panel.remove_paths(&[PathBuf::from("/root/a.txt")]);

        // b.rs and c.txt remain; filter "txt" shows only c.txt
        assert_eq!(panel.entries.len(), 2);
        assert_eq!(panel.visible_count(), 1);
    }

    #[test]
    fn sorting_keeps_the_same_files_selected() {
        let items = (0..20).map(|i| make_item(&format!("{i:02}.txt"), &format!("/root/{i:02}.txt"))).collect();
        let mut panel = make_recursive_panel(items);
        panel.selected.extend([2, 5]);
        // One of them is hidden by the filter when the order changes
        panel.set_filter("02".to_string());
        for key in [SortKey::Name, SortKey::random(), SortKey::random(), SortKey::Date] {
            panel.set_sort(key);
            let mut names: Vec<String> = panel.get_operation_targets().into_iter().map(|e| e.name).collect();
            names.sort();
            assert_eq!(names, ["02.txt", "05.txt"], "{key:?}");
        }
    }

    #[test]
    fn shuffling_puts_the_cursor_on_the_first_file() {
        let mut dir = make_item("dir", "/root/dir");
        dir.is_dir = true;
        let mut items: Vec<FileItem> =
            (0..50).map(|i| make_item(&format!("{i:02}.wav"), &format!("/root/{i:02}.wav"))).collect();
        items.push(dir);
        let mut panel = make_recursive_panel(items);
        let firsts: HashSet<String> = (0..20)
            .map(|_| {
                panel.cursor = 30;
                panel.set_sort(SortKey::random());
                assert_eq!(panel.cursor, 1);
                panel.current_entry().unwrap().name.clone()
            })
            .collect();
        assert!(firsts.len() > 1, "always the same file first");
    }

    #[test]
    fn shuffled_search_mixes_in_later_results() {
        let item = |i: usize| make_item(&format!("{i:03}.wav"), &format!("/root/{i:03}.wav"));
        let mut panel = make_recursive_panel((0..100).map(item).collect());
        panel.set_sort(SortKey::random());
        let current = panel.current_entry().unwrap().name.clone();
        panel.toggle_select();

        panel.search_sink.lock().extend((100..200).map(item));
        panel.drain_search_results();

        assert_eq!(panel.entries.len(), 200);
        assert!(panel.entries[..100].iter().any(|e| e.name.as_str() >= "100"), "later results were only appended");
        assert_eq!(panel.current_entry().unwrap().name, current);
        assert_eq!(panel.get_operation_targets()[0].name, current);

        // Typing the filter: the first match, not the one found first
        panel.filter_has_focus = true;
        panel.cursor = 50;
        panel.search_sink.lock().push(item(200));
        panel.drain_search_results();
        assert_eq!(panel.cursor, 0);
    }

    #[test]
    fn reopening_recursive_search_keeps_filter_and_results() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("b.rs", "/root/sub/b.rs"),
        ]);
        panel.set_filter("txt".to_string());

        panel.open_recursive_search(&egui::Context::default());

        assert!(panel.recursive_filter);
        assert!(panel.focus_filter);
        assert_eq!(panel.filter, "txt");
        assert_eq!(panel.entries.len(), 2);
        assert_eq!(panel.visible_count(), 1);
    }

    // ── refresh in recursive mode tests ──

    #[test]
    fn refresh_recursive_preserves_entries() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_item("b.txt", "/root/b.txt"),
        ]);
        panel.selected.insert(0);

        panel.refresh();

        assert_eq!(panel.entries.len(), 2);
        assert!(panel.selected.is_empty());
        assert!(panel.recursive_filter);
    }

    #[test]
    fn refresh_recursive_adjusts_cursor() {
        let mut panel = make_recursive_panel(vec![make_item("a.txt", "/root/a.txt")]);
        panel.cursor = 5;

        panel.refresh();

        assert_eq!(panel.cursor, 0);
    }

    #[test]
    fn remove_paths_with_hidden_filter() {
        let mut panel = make_recursive_panel(vec![
            make_item("a.txt", "/root/a.txt"),
            make_hidden_item(".secret", "/root/.secret"),
            make_item("b.txt", "/root/b.txt"),
        ]);
        panel.show_hidden = false;
        panel.rebuild_filter();
        assert_eq!(panel.visible_count(), 2); // .secret hidden

        panel.remove_paths(&[PathBuf::from("/root/a.txt")]);

        // .secret and b.txt remain; .secret still hidden
        assert_eq!(panel.entries.len(), 2);
        assert_eq!(panel.visible_count(), 1);
    }

    // ── existing tests ──

    #[test]
    fn char_width_ascii() {
        assert_eq!(char_display_width('A'), 1);
        assert_eq!(char_display_width(' '), 1);
    }

    #[test]
    fn char_width_cjk() {
        assert_eq!(char_display_width('あ'), 2);
        assert_eq!(char_display_width('漢'), 2);
        assert_eq!(char_display_width('ア'), 2);
    }

    #[test]
    fn str_width() {
        assert_eq!(str_display_width("hello"), 5);
        assert_eq!(str_display_width("あいう"), 6);
        assert_eq!(str_display_width("aあb"), 4); // 1+2+1
    }

    #[test]
    fn truncate_middle_short_string() {
        assert_eq!(truncate_middle("hello", 10), "hello");
        assert_eq!(truncate_middle("hi", 2), "hi");
    }

    #[test]
    fn truncate_middle_exact_fit() {
        assert_eq!(truncate_middle("hello", 5), "hello");
    }

    #[test]
    fn truncate_middle_needs_truncation() {
        let result = truncate_middle("abcdefghij", 7);
        // keep=6, front=3, back=3 → "abc…hij"
        assert_eq!(result, "abc…hij");
    }

    #[test]
    fn truncate_middle_very_small_max() {
        assert_eq!(truncate_middle("hello", 1), "h");
        assert_eq!(truncate_middle("hello", 2), "he");
        assert_eq!(truncate_middle("hello", 3), "hel");
    }

    #[test]
    fn truncate_middle_japanese() {
        // "あいうえお" = width 10, max_width=7
        let result = truncate_middle("あいうえお", 7);
        // keep=6, front_budget=3 → "あ"(w=2), back_budget=3 → "お"(w=2)
        assert_eq!(result, "あ…お");
    }

    #[test]
    fn truncate_middle_japanese_wider() {
        // "あいうえおかきくけこ" = width 20, max_width=14
        let result = truncate_middle("あいうえおかきくけこ", 14);
        // keep=13, front_budget=7 → "あいう"(w=6), back_budget=6 → "くけこ"(w=6)
        assert_eq!(result, "あいう…くけこ");
    }

    #[test]
    fn truncate_middle_mixed() {
        // "abc漢字def" = 1+1+1+2+2+1+1+1 = 10, max_width=7
        let result = truncate_middle("abc漢字def", 7);
        // keep=6, front_budget=3 → "abc"(w=3), back_budget=3 → "def"(w=3)
        assert_eq!(result, "abc…def");
    }

    #[test]
    fn truncate_middle_japanese_no_truncate() {
        // "あいう" = width 6, max_width=6
        assert_eq!(truncate_middle("あいう", 6), "あいう");
    }

    #[test]
    fn truncate_middle_empty() {
        assert_eq!(truncate_middle("", 5), "");
    }

    #[test]
    fn any_entry_size_changed_detects_modification() {
        let dir = std::env::temp_dir().join("f2filer_size_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let file_path = dir.join("a.txt");
        std::fs::write(&file_path, "hello").unwrap();

        let entries = crate::file_item::read_directory(&dir);
        assert!(!any_entry_changed(&entries), "should not detect change before modification");

        std::fs::write(&file_path, "hello world - bigger").unwrap();
        assert!(any_entry_changed(&entries), "should detect size change");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── symlinks are never followed on the UI thread ──

    /// An empty scratch directory for one test.
    #[cfg(unix)]
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("f2filer-panel-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[cfg(unix)]
    fn entry<'a>(panel: &'a FilePanel, name: &str) -> &'a FileItem {
        panel.entries.iter().find(|e| e.name == name).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn size_poll_does_not_follow_links() {
        let dir = scratch_dir("size-poll-link");
        let target = dir.join("target.txt");
        std::fs::write(&target, "hello").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("link.txt")).unwrap();
        // The link as the listing shows it once resolved: with its target's size
        let link = FileItem::from_path(&dir.join("link.txt")).unwrap();
        assert_eq!(link.size, 5);

        // The target growing is only visible by stat()ing through the link,
        // which the UI-thread poll must never do
        std::fs::write(&target, "hello world - bigger").unwrap();
        assert!(!any_entry_changed(&[link]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn loaded_listing_has_link_targets() {
        let dir = scratch_dir("load-links");
        std::fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("dirlink")).unwrap();
        let ctx = egui::Context::default();
        let mut panel = FilePanel::new(std::env::temp_dir());
        panel.navigate_to(dir.clone(), &ctx);
        assert!(wait_until(|| panel.check_loading_complete()));

        let link = entry(&panel, "dirlink");
        assert!(link.is_symlink && link.is_dir, "a link to a directory lists as one");

        // A synchronous refresh re-lists with lstat only, keeping what is
        // already known about the link
        panel.refresh();
        let link = entry(&panel, "dirlink");
        assert!(link.is_symlink && link.is_dir);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn new_link_is_resolved_in_the_background_keeping_the_cursor() {
        let dir = scratch_dir("refresh-links");
        std::fs::create_dir(dir.join("real")).unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        std::fs::write(dir.join("z.txt"), "x").unwrap();
        let mut panel = FilePanel::new(dir.clone());
        // A link appears (e.g. copied in) and the panel refreshes
        std::os::unix::fs::symlink(dir.join("real"), dir.join("m-link")).unwrap();
        panel.refresh();
        assert!(!entry(&panel, "m-link").is_dir, "refresh() itself must not stat the link's target");
        panel.cursor = panel.find_visible_by_name("z.txt").unwrap();
        panel.selected.insert(panel.real_index(panel.find_visible_by_name("a.txt").unwrap()).unwrap());

        // Its target is described once the background lookup is applied
        assert!(wait_until(|| {
            panel.check_auto_refresh();
            entry(&panel, "m-link").is_dir
        }));
        // Now sorted among the directories, with cursor and selection on the same names
        assert_eq!(panel.current_entry().unwrap().name, "z.txt");
        let names: Vec<String> = panel.get_operation_targets().into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["a.txt"]);
        let order: Vec<&str> = (0..panel.visible_count()).map(|i| panel.visible_entry(i).unwrap().name.as_str()).collect();
        assert_eq!(order, ["m-link", "real", "a.txt", "z.txt"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reread_keeps_only_link_targets_that_were_looked_up() {
        let link = |name: &str, resolved: bool, size: u64| FileItem {
            is_symlink: true,
            is_dir: resolved,
            resolved,
            size,
            ..make_item(name, &format!("/d/{name}"))
        };
        let old = [link("known", true, 0), link("starved", false, 10)];
        let mut entries = vec![link("known", false, 20), link("starved", false, 20)];
        keep_link_targets(&mut entries, &old);
        assert!(entries[0].resolved && entries[0].is_dir);
        // A link whose lookup never got to run stays unknown (and is looked up again)
        assert!(!entries[1].resolved);
        assert_eq!(entries[1].size, 20, "the fresh lstat, not the old one");
    }

    #[cfg(unix)]
    #[test]
    fn a_refresh_looks_up_a_link_left_unresolved() {
        let dir = scratch_dir("refresh-unresolved");
        std::fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("dirlink")).unwrap();
        let mut panel = FilePanel::new(dir.clone());
        assert!(wait_until(|| {
            panel.check_auto_refresh();
            entry(&panel, "dirlink").is_dir
        }));
        // As a lookup that never ran (held up behind a stuck one) leaves it
        let idx = panel.entries.iter().position(|e| e.name == "dirlink").unwrap();
        panel.entries[idx] = FileItem::from_path_unresolved(&dir.join("dirlink")).unwrap();

        panel.refresh();
        assert!(!entry(&panel, "dirlink").resolved);
        assert!(wait_until(|| {
            panel.check_auto_refresh();
            entry(&panel, "dirlink").is_dir
        }), "the refresh did not look the link up again");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Experiment with a real unreachable mount (needs FUSE, so not run by
    /// default). With a directory D holding `a_dead -> MNT/x`,
    /// `b_ok -> D/real` and the directory `real`, where MNT is
    /// `bindfs --no-allow-other SRC MNT` whose daemon got `kill -STOP`:
    ///   F2FILER_HUNG_LINK_DIR=D cargo test hung_link -- --ignored --nocapture
    /// then `kill -CONT` the daemon and `fusermount3 -u MNT`.
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn hung_link_does_not_hold_up_the_others() {
        let Some(dir) = std::env::var_os("F2FILER_HUNG_LINK_DIR") else { return };
        let dir = PathBuf::from(dir);
        let ctx = egui::Context::default();
        let elsewhere = scratch_dir("hung-elsewhere");
        let mut panel = FilePanel::new(elsewhere.clone());
        panel.navigate_to(dir.clone(), &ctx);
        assert!(wait_until(|| panel.check_loading_complete()));
        assert!(wait_until(|| {
            panel.check_auto_refresh();
            entry(&panel, "b_ok").is_dir
        }), "the healthy link was held up by the stuck one");
        assert!(!entry(&panel, "a_dead").resolved);

        // Re-reads (the directory changing) keep it so, and do not start
        // another lookup of the stuck link each time
        for _ in 0..3 {
            panel.refresh();
            assert!(wait_until(|| {
                panel.check_auto_refresh();
                entry(&panel, "b_ok").is_dir
            }));
            assert!(!entry(&panel, "a_dead").resolved);
        }
        // One stuck lookup for each link into the mount (a_dead, maybe more)
        let stuck = panel.entries.iter().filter(|e| e.is_symlink && !e.resolved).count();
        assert!(wait_until(|| panel.link_lookups.in_flight() == stuck));
        // Leaving and coming back does not either
        panel.navigate_to(elsewhere.clone(), &ctx);
        assert!(wait_until(|| panel.check_loading_complete()));
        panel.navigate_to(dir.clone(), &ctx);
        assert!(wait_until(|| panel.check_loading_complete()));
        assert!(entry(&panel, "b_ok").is_dir && !entry(&panel, "a_dead").resolved);
        assert_eq!(panel.link_lookups.in_flight(), stuck);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn attribute_columns_fit_and_leave_room_for_the_name() {
        let (char_w, date_w, mode_w) = (12.0, 130.0, 90.0);
        // Hidden: the usual four columns
        let cols = Columns::new(590.0, char_w, date_w, None);
        assert!(cols.size_right_x.is_some() && cols.date_x.is_some());
        assert!(cols.mode_x.is_none() && cols.owner_x.is_none());
        // Shown: a wide panel has room for all of them, a narrow one gives up
        // the date, then the size
        for (width, size, date) in [(1200.0, true, true), (610.0, true, false), (520.0, false, false)] {
            let cols = Columns::new(width, char_w, date_w, Some(mode_w));
            assert_eq!((cols.size_right_x.is_some(), cols.date_x.is_some()), (size, date), "{width}");
            assert!(cols.name_w >= char_w * 12.0, "{width}: name is {}", cols.name_w);
            assert!(cols.owner_x.unwrap() + cols.owner_w - cols.pad <= width + 0.01, "{width}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_permission_change_is_noticed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("chmod");
        let file = dir.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let entries = read_directory(&dir);
        assert!(!any_entry_changed(&entries));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(any_entry_changed(&entries));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── column headers ──

    #[test]
    fn header_click_sorts_only_its_own_panel() {
        let ctx = egui::Context::default();
        let items = || vec![make_item("a", "/r/a"), make_item("b", "/r/b")];
        let mut left = make_recursive_panel(items());
        let mut right = make_recursive_panel(items());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 600.0));
        // Laid out like F2App: two columns, each panel inside a frame
        let frame = |events: Vec<egui::Event>, left: &mut FilePanel, right: &mut FilePanel| {
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.columns(2, |cols| {
                        egui::Frame::default().show(&mut cols[0], |ui| left.ui(ui, true, "left_panel", None));
                        egui::Frame::default().show(&mut cols[1], |ui| right.ui(ui, false, "right_panel", None));
                    });
                });
            });
        };
        frame(vec![], &mut left, &mut right);

        // Click down a panel's Name column until either panel's sort changes
        let click = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let click_name_header = |x: f32, left: &mut FilePanel, right: &mut FilePanel| {
            for y in (0..200).step_by(4) {
                let pos = egui::pos2(x, y as f32);
                frame(vec![egui::Event::PointerMoved(pos)], left, right);
                frame(vec![click(pos, true)], left, right);
                frame(vec![click(pos, false)], left, right);
                if left.sort_order == SortOrder::Descending || right.sort_order == SortOrder::Descending {
                    return;
                }
            }
        };

        click_name_header(640.0, &mut left, &mut right);
        assert_eq!(right.sort_order, SortOrder::Descending, "the right header did not sort");
        assert_eq!(left.sort_order, SortOrder::Ascending, "the right header sorted the left panel too");

        right.set_sort(SortKey::Name); // back to ascending
        click_name_header(40.0, &mut left, &mut right);
        assert_eq!(left.sort_order, SortOrder::Descending, "the left header did not sort");
        assert_eq!(right.sort_order, SortOrder::Ascending, "the left header sorted the right panel too");
    }
}

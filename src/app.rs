use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};
use parking_lot::Mutex;

use crate::archive_viewer;
use eframe::egui;

use crate::config::Config;
use crate::dialog::*;
use crate::file_item;
use crate::file_ops;
use crate::audio_viewer::{self, AudioPreview};
use crate::image_viewer::{self, ImageCache, ImagePreview};
use crate::keybind::KeyBindings;
use crate::video_viewer::{self, VideoPreview};
use crate::panel::FilePanel;
use crate::undo::UndoHistory;
use crate::viewer::TextPreview;

/// Outcome of background work, delivered to the UI thread (see `F2App::spawn_ui_task`).
/// Mostly the Linux shell integration (clipboard, editor, properties) runs
/// such work; the Windows shell calls are made directly.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) enum UiMessage {
    Status(String),
    Error(String),
    Message { title: String, message: String },
    /// Files read from the clipboard, to be pasted into `dest`.
    #[cfg(not(windows))]
    PasteFiles { sources: Vec<PathBuf>, is_cut: bool, dest: PathBuf },
    /// Enter on a symlink whose target was not known: whether `path`
    /// (listed in `dir`) is a directory (`keyboard::open_link`).
    OpenLink { dir: PathBuf, path: PathBuf, is_dir: bool },
    /// Names for the owner column.
    #[cfg(not(windows))]
    AccountNames(file_item::AccountNames),
}

#[derive(PartialEq)]
enum PreviewKind {
    None,
    Text,
    Archive,
    Image,
    Audio,
    Video,
}

/// The file a preview is of: its path and modification time.
type PreviewSource = (PathBuf, Option<SystemTime>);

/// After this long without the next file's preview, the previous file's
/// preview gives way to "Loading…". Until then it stays up, so that moving
/// between files does not flash an empty preview for the frame or two a
/// quick load takes.
const PREVIEW_STALE_AFTER: Duration = Duration::from_millis(300);

/// A text, archive, audio or video preview being read off the UI thread
/// (images have `ImageCache`). Reading a file blocks for as long as the
/// filesystem it is on, or a symlink points into, does not answer: forever
/// for a hung NFS mount.
struct PreviewLoad {
    source: PreviewSource,
    name: String,
    started: Instant,
    result: mpsc::Receiver<LoadedPreview>,
    /// Set once nobody waits for the result, so a long archive listing stops.
    cancel: Arc<AtomicBool>,
}

/// What a background preview load read: None if there is nothing to show.
enum LoadedPreview {
    Text(Option<TextPreview>),
    Archive(Option<archive_viewer::ArchivePreview>),
    Audio(Option<audio_viewer::AudioProbe>),
    Video(Option<video_viewer::VideoInfo>),
}

impl PreviewLoad {
    fn start(entry: &file_item::FileItem, ctx: &egui::Context) -> Self {
        let (tx, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let path = entry.path.clone();
        let (thread_cancel, ctx) = (Arc::clone(&cancel), ctx.clone());
        std::thread::spawn(move || {
            let loaded = if audio_viewer::is_audio_file(&path) {
                LoadedPreview::Audio(audio_viewer::probe(&path))
            } else if video_viewer::is_video_file(&path) {
                LoadedPreview::Video(video_viewer::probe_video(&path))
            } else if archive_viewer::is_archive_file(&path) {
                LoadedPreview::Archive(archive_viewer::ArchivePreview::load(&path, &thread_cancel))
            } else {
                LoadedPreview::Text(TextPreview::load(&path))
            };
            // Fails if the cursor has moved on meanwhile
            if tx.send(loaded).is_ok() {
                ctx.request_repaint();
            }
        });
        PreviewLoad {
            source: (entry.path.clone(), entry.modified),
            name: entry.name.clone(),
            started: Instant::now(),
            result,
            cancel,
        }
    }

    /// Taking long enough that what is shown gives way to "Loading…".
    fn is_slow(&self) -> bool {
        self.started.elapsed() >= PREVIEW_STALE_AFTER
    }
}

impl Drop for PreviewLoad {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(PartialEq, Clone, Copy)]
pub enum ActivePanel {
    Left,
    Right,
}

pub struct TabState {
    pub(crate) left_panel: FilePanel,
    pub(crate) right_panel: FilePanel,
    pub(crate) active: ActivePanel,
    pub(crate) text_preview: Option<TextPreview>,
    pub(crate) archive_preview: Option<archive_viewer::ArchivePreview>,
    pub(crate) image_preview: Option<ImagePreview>,
    pub(crate) image_cache: ImageCache,
    pub(crate) audio_preview: Option<AudioPreview>,
    pub(crate) video_preview: Option<VideoPreview>,
    pub(crate) preview_mode: bool,
    /// What the previews above show (None if nothing, or if not known).
    preview_source: Option<PreviewSource>,
    /// The preview of the file under the cursor, while it is being read.
    preview_load: Option<PreviewLoad>,
}

impl TabState {
    fn new(
        left_dir: PathBuf,
        right_dir: PathBuf,
        cursor_history: &std::collections::HashMap<PathBuf, String>,
        sort_history: &std::collections::HashMap<PathBuf, (crate::sort::SortKey, crate::sort::SortOrder)>,
    ) -> Self {
        let mut left_panel = FilePanel::new(left_dir);
        let mut right_panel = FilePanel::new(right_dir);
        left_panel.cursor_history = cursor_history.clone();
        right_panel.cursor_history = cursor_history.clone();
        left_panel.restore_cursor_from_history();
        right_panel.restore_cursor_from_history();
        left_panel.sort_history = sort_history.clone();
        right_panel.sort_history = sort_history.clone();
        left_panel.restore_sort_from_history();
        right_panel.restore_sort_from_history();
        TabState {
            left_panel,
            right_panel,
            active: ActivePanel::Left,
            text_preview: None,
            archive_preview: None,
            image_preview: None,
            image_cache: ImageCache::new(),
            audio_preview: None,
            video_preview: None,
            preview_mode: false,
            preview_source: None,
            preview_load: None,
        }
    }

    pub(crate) fn active_panel(&self) -> &FilePanel {
        match self.active {
            ActivePanel::Left => &self.left_panel,
            ActivePanel::Right => &self.right_panel,
        }
    }

    pub(crate) fn active_panel_mut(&mut self) -> &mut FilePanel {
        match self.active {
            ActivePanel::Left => &mut self.left_panel,
            ActivePanel::Right => &mut self.right_panel,
        }
    }

    pub(crate) fn inactive_panel(&self) -> &FilePanel {
        match self.active {
            ActivePanel::Left => &self.right_panel,
            ActivePanel::Right => &self.left_panel,
        }
    }

    pub(crate) fn inactive_panel_mut(&mut self) -> &mut FilePanel {
        match self.active {
            ActivePanel::Left => &mut self.right_panel,
            ActivePanel::Right => &mut self.left_panel,
        }
    }

    /// Preview the file under the cursor. Never reads it here: this runs on
    /// the UI thread, and the file can be on (or a symlink can point into) a
    /// filesystem that does not answer. Text, archive, audio and video
    /// previews are read by `PreviewLoad` and shown by `poll_preview_load`,
    /// images by `ImageCache`.
    pub(crate) fn update_preview(&mut self, ctx: &egui::Context) {
        if !self.preview_mode {
            return;
        }
        // Opening a FIFO blocks until a writer appears and reading a device
        // node can have side effects: preview regular files only. A symlink
        // whose target is not known yet waits until it is (its lookup may be
        // stuck on an unreachable mount); resolving changes the listing,
        // which calls this again.
        let entry = self.active_panel().current_entry()
            .filter(|e| !e.is_dir && !e.is_special && e.resolved)
            .cloned();
        let Some(entry) = entry else {
            self.clear_all_previews();
            return;
        };
        let source = (entry.path.clone(), entry.modified);

        if image_viewer::is_image_file(&entry.path) {
            self.preview_load = None;
            // Already shown (a refresh of the folder): keep an animation
            // playing instead of starting it over
            if self.image_preview.is_some() && self.preview_source.as_ref() == Some(&source) {
                return;
            }
            self.clear_previews_except(PreviewKind::Image);
            self.image_preview = self.image_cache.get_or_load(ctx, &entry.path, entry.modified);
            self.preview_source = Some(source);
            return;
        }
        if self.preview_source.as_ref() == Some(&source) {
            // Back on what is shown: forget a load started meanwhile
            self.preview_load = None;
            return;
        }
        if self.preview_load.as_ref().is_some_and(|load| load.source == source) {
            return;
        }
        // Leaving a file stops its playback now (coming back to it plays it
        // again, like any file the cursor lands on), and an image still
        // loading for it must not show up; what is shown stays until the
        // next preview is there (`PREVIEW_STALE_AFTER`)
        if self.audio_preview.is_some() {
            self.preview_source = None;
        }
        self.stop_media();
        self.image_cache.clear_wanted();
        self.preview_load = Some(PreviewLoad::start(&entry, ctx));
        ctx.request_repaint_after(PREVIEW_STALE_AFTER);
    }

    /// Show the preview `update_preview` started reading, once it is there.
    /// Called every frame.
    pub(crate) fn poll_preview_load(&mut self, ctx: &egui::Context) {
        let Some(load) = &self.preview_load else { return };
        let loaded = match load.result.try_recv() {
            Ok(loaded) => Some(loaded),
            Err(mpsc::TryRecvError::Empty) => {
                if !load.is_slow() {
                    ctx.request_repaint_after(PREVIEW_STALE_AFTER.saturating_sub(load.started.elapsed()));
                } else if self.shows_preview() {
                    // Do not leave another file's preview up for long
                    self.preview_source = None;
                    self.clear_previews_except(PreviewKind::None);
                }
                return;
            }
            // The loader panicked: nothing to show
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        let source = load.source.clone();
        self.preview_load = None;
        self.clear_previews_except(PreviewKind::None);
        match loaded {
            Some(LoadedPreview::Text(preview)) => self.text_preview = preview,
            Some(LoadedPreview::Archive(preview)) => self.archive_preview = preview,
            Some(LoadedPreview::Audio(probe)) => {
                self.audio_preview = probe.map(|probe| audio_viewer::start(&source.0, probe, ctx));
            }
            Some(LoadedPreview::Video(info)) => {
                self.video_preview = info.map(|info| video_viewer::start(&source.0, info, ctx));
            }
            None => {}
        }
        self.preview_source = Some(source);
    }

    fn shows_preview(&self) -> bool {
        self.text_preview.is_some() || self.archive_preview.is_some() || self.image_preview.is_some()
            || self.audio_preview.is_some() || self.video_preview.is_some()
    }

    /// Whether the inactive panel shows the preview instead of its file
    /// list: there is one, or the next is taking long enough to say
    /// "Loading…". A quick load (a frame or two) keeps up what is there,
    /// so a file without a preview does not flash the loading header.
    fn shows_preview_pane(&self) -> bool {
        self.shows_preview() || self.preview_load.as_ref().is_some_and(PreviewLoad::is_slow)
    }

    pub(crate) fn clear_all_previews(&mut self) {
        self.preview_load = None;
        self.preview_source = None;
        self.clear_previews_except(PreviewKind::None);
    }

    fn clear_previews_except(&mut self, keep: PreviewKind) {
        if keep != PreviewKind::Text {
            self.text_preview = None;
        }
        if keep != PreviewKind::Archive {
            self.archive_preview = None;
        }
        if keep != PreviewKind::Image {
            self.image_preview = None;
            self.image_cache.clear_wanted();
        }
        if keep != PreviewKind::Audio {
            if let Some(ap) = &mut self.audio_preview {
                ap.stop();
            }
            self.audio_preview = None;
        }
        if keep != PreviewKind::Video {
            self.stop_video_preview();
        }
    }

    fn stop_video_preview(&mut self) {
        if let Some(vp) = &mut self.video_preview {
            vp.stop();
        }
        self.video_preview = None;
    }

    /// Stop all media playback (for tab switching). An audio preview stays
    /// up, stopped; a video preview goes with its player, so coming back to
    /// the file starts a new one.
    pub(crate) fn stop_media(&mut self) {
        if let Some(ap) = &mut self.audio_preview {
            ap.stop();
        }
        if self.video_preview.is_some() {
            self.preview_source = None;
            self.stop_video_preview();
        }
    }
}

pub struct F2App {
    pub(crate) tabs: Vec<TabState>,
    pub(crate) active_tab: usize,
    pub(crate) dialog: DialogState,
    pub(crate) command_line: String,
    pub(crate) command_mode: bool,
    pub(crate) status_message: String,
    pub(crate) status_is_error: bool,
    pub(crate) drives: Arc<Mutex<Vec<String>>>,
    pub(crate) config: Config,
    window_pos: Option<egui::Pos2>,
    window_size: Option<egui::Vec2>,
    pub(crate) undo_history: UndoHistory,
    skip_next_drop: bool,
    /// Where the right (or lower) panel was last drawn, to tell which panel a
    /// drop is over.
    second_pane: egui::Rect,
    /// The permissions and owner columns are shown while this is Some, with
    /// these names for the ids (none until they have been read).
    attributes: Option<file_item::AccountNames>,
    pub(crate) sort_pending: bool,
    pub(crate) keybindings: KeyBindings,
    operation_log: VecDeque<String>,
    #[cfg_attr(windows, allow(dead_code))]
    ui_tx: std::sync::mpsc::Sender<UiMessage>,
    ui_rx: std::sync::mpsc::Receiver<UiMessage>,
    #[cfg(not(windows))]
    pub(crate) clipboard_keys: crate::keyboard::ClipboardKeys,
    /// Drags files out of the window on Wayland. Attached on the first frame;
    /// None on X11 or if attaching failed.
    #[cfg(target_os = "linux")]
    wayland_drag: Option<crate::wayland_drag::DragSource>,
    #[cfg(target_os = "linux")]
    wayland_drag_attached: bool,
    /// End egui's mouse press at the start of the next frame (see `raw_input_hook`).
    #[cfg(target_os = "linux")]
    release_pointer_next_frame: bool,
    #[cfg(windows)]
    foreground_hook_installed: bool,
}

impl F2App {
    /// Attach the Wayland drag source on the first frame, then act on what its
    /// dispatch thread reports.
    #[cfg(target_os = "linux")]
    fn poll_wayland_drag(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        use crate::wayland_drag::{DragEvent, DragSource};
        use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
        if !self.wayland_drag_attached {
            self.wayland_drag_attached = true;
            if let (Ok(display), Ok(window)) = (frame.display_handle(), frame.window_handle()) {
                let ctx = ctx.clone();
                match DragSource::new(display.as_raw(), window.as_raw(), move || ctx.request_repaint()) {
                    Some(Ok(source)) => self.wayland_drag = Some(source),
                    Some(Err(e)) => self.set_status_error(format!("Dragging files out is unavailable: {e}")),
                    None => {} // not a Wayland window
                }
            }
        }
        let Some(drag) = self.wayland_drag.as_ref() else {
            return;
        };
        for event in drag.take_events() {
            match event {
                DragEvent::ReleasePointer => {
                    self.release_pointer_next_frame = true;
                    ctx.request_repaint();
                }
                DragEvent::Rejected => {
                    self.set_status_error("The compositor did not start the drag".to_string());
                }
            }
        }
    }

    /// Start dragging `paths` out of the window (Linux).
    #[cfg(not(windows))]
    fn start_outbound_drag(&mut self, ctx: &egui::Context, paths: &[PathBuf]) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        if let Some(drag) = self.wayland_drag.as_ref() {
            let icon = crate::drag_icon::for_paths(ctx, paths);
            return drag.start(paths, icon.as_ref()).map_err(|e| format!("Could not start the drag: {e}"));
        }
        let _ = (ctx, paths);
        Err("Dragging files out needs a Wayland session: copy with Ctrl+C and paste instead".to_string())
    }

    pub fn new(cc: &eframe::CreationContext<'_>, config: Config) -> Self {
        setup_fonts(&cc.egui_ctx, config.font_path.as_deref(), config.font_size);

        let left_dir = restore_dir(&config.last_left_dir).unwrap_or_else(default_dir);
        let right_dir = restore_dir(&config.last_right_dir).unwrap_or_else(default_dir);

        let drives = Arc::new(Mutex::new(Vec::new()));
        {
            let drives_handle = Arc::clone(&drives);
            let repaint_ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                let result = file_ops::get_drives();
                *drives_handle.lock() = result;
                repaint_ctx.request_repaint();
            });
        }

        // Load cursor history from config
        let cursor_history: std::collections::HashMap<PathBuf, String> = config
            .cursor_dirs
            .iter()
            .map(|(k, v)| (PathBuf::from(k), v.clone()))
            .collect();

        // Load sort history from config
        let sort_history: std::collections::HashMap<PathBuf, (crate::sort::SortKey, crate::sort::SortOrder)> = config
            .sort_dirs
            .iter()
            .filter_map(|(k, v)| {
                crate::sort::sort_from_string(v).map(|sort| (PathBuf::from(k), sort))
            })
            .collect();

        // Build tab dir pairs: from saved tabs, or fallback to last_left_dir/last_right_dir
        let tab_dirs: Vec<(PathBuf, PathBuf)> = if config.tabs.is_empty() {
            vec![(left_dir, right_dir)]
        } else {
            config.tabs.iter().map(|tc| {
                let l = restore_dir(&Some(tc.left_dir.clone())).unwrap_or_else(default_dir);
                let r = restore_dir(&Some(tc.right_dir.clone())).unwrap_or_else(default_dir);
                (l, r)
            }).collect()
        };

        let tabs: Vec<TabState> = tab_dirs.into_iter().map(|(l, r)| {
            TabState::new(l, r, &cursor_history, &sort_history)
        }).collect();

        let active_tab = config.active_tab.min(tabs.len().saturating_sub(1));

        let (ui_tx, ui_rx) = std::sync::mpsc::channel();

        let keybindings = match &config.keybindings_override {
            Some(overrides) => KeyBindings::merge_with_defaults(overrides),
            None => KeyBindings::defaults(),
        };

        F2App {
            tabs,
            active_tab,
            dialog: DialogState::default(),
            command_line: String::new(),
            command_mode: false,
            status_message: String::new(),
            status_is_error: false,
            drives,
            window_pos: None,
            window_size: None,
            config,
            undo_history: UndoHistory::new(),
            skip_next_drop: false,
            second_pane: egui::Rect::NOTHING,
            attributes: None,
            sort_pending: false,
            keybindings,
            operation_log: VecDeque::new(),
            ui_tx,
            ui_rx,
            #[cfg(not(windows))]
            clipboard_keys: Default::default(),
            #[cfg(target_os = "linux")]
            wayland_drag: None,
            #[cfg(target_os = "linux")]
            wayland_drag_attached: false,
            #[cfg(target_os = "linux")]
            release_pointer_next_frame: false,
            #[cfg(windows)]
            foreground_hook_installed: false,
        }
    }

    /// Run `task` on a background thread and hand its message, if any, to the
    /// UI thread. For work that may block (file I/O, launching programs,
    /// clipboard reads), which must never run on the UI thread.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn spawn_ui_task(
        &self,
        ctx: &egui::Context,
        task: impl FnOnce() -> Option<UiMessage> + Send + 'static,
    ) {
        let tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(message) = task() {
                // The receiver only goes away when the app is closing
                let _ = tx.send(message);
                ctx.request_repaint();
            }
        });
    }

    /// Apply the messages background tasks have sent since the last frame.
    #[cfg_attr(windows, allow(unused_variables))]
    fn drain_ui_messages(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.ui_rx.try_recv() {
            match message {
                UiMessage::Status(text) => self.set_status(text),
                UiMessage::Error(text) => self.set_status_error(text),
                UiMessage::Message { title, message } => {
                    // Not on top of a dialog the user opened meanwhile
                    self.dialog.queue_message(MessageDialog { title, message });
                }
                #[cfg(not(windows))]
                UiMessage::PasteFiles { sources, is_cut, dest } => {
                    // The user may have opened a dialog while the clipboard was
                    // read; a paste must not replace a pending confirmation
                    if self.dialog.is_open() {
                        self.set_status_error("Paste skipped: a dialog is open");
                    } else {
                        crate::keyboard::start_transfer(self, ctx, sources, is_cut, dest);
                    }
                }
                UiMessage::OpenLink { dir, path, is_dir } => {
                    crate::keyboard::open_link(self, ctx, dir, path, is_dir);
                }
                #[cfg(not(windows))]
                UiMessage::AccountNames(names) => {
                    // Unless the columns were hidden again meanwhile
                    if let Some(shown) = &mut self.attributes {
                        *shown = names;
                    }
                }
            }
        }
        // Before this frame's key handling, which an open dialog then holds off
        self.dialog.open_queued_message();
    }

    /// Show or hide the permissions and owner columns of all panels.
    #[cfg(not(windows))]
    pub(crate) fn toggle_attributes(&mut self, ctx: &egui::Context) {
        if self.attributes.take().is_some() {
            return;
        }
        self.attributes = Some(file_item::AccountNames::default());
        self.spawn_ui_task(ctx, || Some(UiMessage::AccountNames(crate::shell::load_account_names())));
    }

    #[cfg(windows)]
    pub(crate) fn toggle_attributes(&mut self, _ctx: &egui::Context) {
        self.set_status("Permissions / owner columns are only available on Linux");
    }

    pub(crate) fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = msg.into();
        self.status_is_error = false;
    }

    pub(crate) fn set_status_error(&mut self, msg: impl Into<String>) {
        self.status_message = msg.into();
        self.status_is_error = true;
    }

    pub(crate) fn tab(&self) -> &TabState {
        &self.tabs[self.active_tab]
    }

    pub(crate) fn tab_mut(&mut self) -> &mut TabState {
        &mut self.tabs[self.active_tab]
    }

    pub(crate) fn active_panel(&self) -> &FilePanel {
        self.tab().active_panel()
    }

    pub(crate) fn active_panel_mut(&mut self) -> &mut FilePanel {
        self.tab_mut().active_panel_mut()
    }

    pub(crate) fn inactive_panel(&self) -> &FilePanel {
        self.tab().inactive_panel()
    }

    pub(crate) fn inactive_panel_mut(&mut self) -> &mut FilePanel {
        self.tab_mut().inactive_panel_mut()
    }

    pub(crate) fn update_preview(&mut self, ctx: &egui::Context) {
        self.tab_mut().update_preview(ctx);
    }

    pub(crate) fn clear_all_previews(&mut self) {
        self.tab_mut().clear_all_previews();
    }

    pub(crate) fn refresh_both_panels(&mut self) {
        let tab = &mut self.tabs[self.active_tab];
        tab.left_panel.refresh();
        tab.right_panel.refresh();
    }


    pub(crate) fn new_tab(&mut self, ctx: &egui::Context) {
        let current = &self.tabs[self.active_tab];
        let left_dir = current.left_panel.current_dir.clone();
        let right_dir = current.right_panel.current_dir.clone();

        let cursor_history: std::collections::HashMap<PathBuf, String> = self.config
            .cursor_dirs
            .iter()
            .map(|(k, v)| (PathBuf::from(k), v.clone()))
            .collect();
        let sort_history: std::collections::HashMap<PathBuf, (crate::sort::SortKey, crate::sort::SortOrder)> = self.config
            .sort_dirs
            .iter()
            .filter_map(|(k, v)| {
                crate::sort::sort_from_string(v).map(|sort| (PathBuf::from(k), sort))
            })
            .collect();

        self.tabs.push(TabState::new(left_dir, right_dir, &cursor_history, &sort_history));
        self.active_tab = self.tabs.len() - 1;
        self.set_status(format!("Tab {} created", self.tabs.len()));
        ctx.request_repaint();
    }

    pub(crate) fn close_tab_at(&mut self, idx: usize) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() {
            return;
        }
        self.tabs[idx].stop_media();
        self.tabs.remove(idx);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        } else if self.active_tab > idx {
            self.active_tab -= 1;
        }
        self.set_status(format!("Tab closed ({} remaining)", self.tabs.len()));
    }

    pub(crate) fn switch_to_tab(&mut self, index: usize, ctx: &egui::Context) {
        if index == self.active_tab || index >= self.tabs.len() {
            return;
        }
        self.tabs[self.active_tab].stop_media();
        self.active_tab = index;
        self.update_preview(ctx);
    }

    pub(crate) fn save_config(&mut self) {
        // Save state from all tabs
        for tab in &mut self.tabs {
            tab.left_panel.save_cursor_position();
            tab.right_panel.save_cursor_position();
        }

        // Use active tab for last_left_dir / last_right_dir (backward compat)
        let tab = &self.tabs[self.active_tab];
        self.config.last_left_dir =
            Some(tab.left_panel.current_dir.to_string_lossy().to_string());
        self.config.last_right_dir =
            Some(tab.right_panel.current_dir.to_string_lossy().to_string());

        // Save per-drive last directory from all tabs
        let drives = self.drives.lock().clone();
        for tab in &self.tabs {
            for panel_dir in [&tab.left_panel.current_dir, &tab.right_panel.current_dir] {
                if let Some(drive) = drive_of(panel_dir, &drives) {
                    self.config.drive_dirs.insert(
                        drive,
                        panel_dir.to_string_lossy().to_string(),
                    );
                }
            }
        }
        // Save per-directory cursor positions (only entries modified this session)
        for tab in &self.tabs {
            for panel in [&tab.left_panel, &tab.right_panel] {
                for dir in &panel.cursor_dirty {
                    let dir_str = dir.to_string_lossy().to_string();
                    if let Some(name) = panel.cursor_history.get(dir as &PathBuf) {
                        self.config.cursor_dirs.insert(dir_str.clone(), name.clone());
                    }
                    self.config.touch_dir(&dir_str);
                }
            }
        }
        // Save per-directory sort state (only entries modified this session)
        for tab in &self.tabs {
            for panel in [&tab.left_panel, &tab.right_panel] {
                for dir in &panel.sort_dirty {
                    let dir_str = dir.to_string_lossy().to_string();
                    if let Some(&(key, order)) = panel.sort_history.get(dir) {
                        self.config.sort_dirs.insert(
                            dir_str.clone(),
                            crate::sort::sort_to_string(key, order),
                        );
                    }
                    self.config.touch_dir(&dir_str);
                }
            }
        }
        // Save tab state
        self.config.tabs = self.tabs.iter().map(|tab| {
            crate::config::TabConfig {
                left_dir: tab.left_panel.current_dir.to_string_lossy().to_string(),
                right_dir: tab.right_panel.current_dir.to_string_lossy().to_string(),
            }
        }).collect();
        self.config.active_tab = self.active_tab;
        // Trim old directory history entries
        self.config.trim_dir_history();
        // Save window position and size
        if let Some(pos) = self.window_pos {
            self.config.window_x = Some(pos.x);
            self.config.window_y = Some(pos.y);
        }
        if let Some(size) = self.window_size {
            self.config.window_width = Some(size.x);
            self.config.window_height = Some(size.y);
        }
        self.config.save();
    }

    pub(crate) fn start_background_op(&mut self, ctx: &egui::Context, op_kind: OpKind) {
        /// Report an administrator operation. Which items succeeded is read
        /// back from the filesystem rather than assumed from the exit status
        /// (write-then-verify): the undo history is built from that list, and
        /// a partial failure, or `-n` skipping an existing name, would
        /// otherwise record items that never moved.
        fn finish_elevated(
            handle: &file_ops::ProgressHandle,
            verb: &str,
            sources: &[PathBuf],
            result: Result<(), String>,
            done: impl Fn(&PathBuf) -> bool,
        ) {
            let succeeded: Vec<PathBuf> = sources.iter().filter(|p| done(p)).cloned().collect();
            for src in &succeeded {
                let name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                handle.log(format!("{} {} (admin)", verb, name));
            }
            let missing = sources.len() - succeeded.len();
            let error = match result {
                Err(e) => Some(e),
                Ok(()) if missing > 0 => Some(format!("{} item(s) were not {}", missing, verb.to_lowercase())),
                Ok(()) => None,
            };
            match error {
                Some(e) => {
                    handle.log(format!("Error: {}", e));
                    handle.finish(e.clone(), succeeded, Some(e), None);
                }
                None => {
                    handle.finish(format!("{} {} item(s) (admin)", verb, succeeded.len()), succeeded, None, None);
                }
            }
        }

        fn elevated_op(
            sources: &[PathBuf],
            dest_dir: &std::path::Path,
            is_move: bool,
            overwrite: bool,
            handle: &file_ops::ProgressHandle,
        ) {
            let verb = if is_move { "Moved" } else { "Copied" };
            let dest_of = |src: &PathBuf| src.file_name().map(|name| dest_dir.join(name));
            let exists = |p: &std::path::Path| p.symlink_metadata().is_ok();
            // Which entry is at a path: on unix its (dev, ino). Windows can
            // keep a file's id when it is overwritten, so there it cannot tell.
            let entry_id = |p: &std::path::Path| -> Option<(u64, u64)> {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    p.symlink_metadata().ok().map(|m| (m.dev(), m.ino()))
                }
                #[cfg(not(unix))]
                {
                    let _ = p;
                    None
                }
            };
            // A name that was already there is evidence only if it was to be
            // overwritten. Counting an untouched one would let undo delete
            // the user's file.
            let preexisting: std::collections::HashMap<PathBuf, Option<(u64, u64)>> = sources
                .iter()
                .filter_map(dest_of)
                .filter(|d| exists(d))
                .map(|d| {
                    let id = entry_id(&d);
                    (d, id)
                })
                .collect();
            let result = crate::shell::elevated_copy_or_move(sources, dest_dir, is_move, overwrite);
            let succeeded = result.is_ok();
            finish_elevated(handle, verb, sources, result, |src| {
                let arrived = dest_of(src).is_some_and(|d| {
                    exists(&d)
                        && match preexisting.get(&d) {
                            None => true,
                            Some(_) if !overwrite => false,
                            // A move is told by its source being gone (below),
                            // not by the entry: across filesystems mv deletes
                            // the old one first, and ext4 or XFS may give the
                            // new one its inode number
                            Some(_) if is_move => true,
                            // The root copy builds the new entry while the old
                            // one still exists, so a replaced one has a new id
                            Some(Some(before)) => entry_id(&d) != Some(*before),
                            // No id (Windows keeps a file's id when it is
                            // overwritten): only a run that succeeded tells,
                            // a cancelled or failed one may have left it as it was
                            Some(None) => succeeded,
                        }
                });
                arrived && (!is_move || !exists(src))
            });
        }

        let total = match &op_kind {
            OpKind::Copy { sources, .. } => sources.len(),
            OpKind::Move { sources, .. } => sources.len(),
            OpKind::Delete { paths } => paths.len(),
            OpKind::DeletePermanent { paths } => paths.len(),
            OpKind::ZipCompress { sources, .. } => sources.len(),
            OpKind::ZipDecompress { .. } => 1,
            OpKind::TarDecompress { .. } => 1,
            OpKind::StreamDecompress { .. } => 1,
            OpKind::ElevatedCopy { sources, .. } => sources.len(),
            OpKind::ElevatedMove { sources, .. } => sources.len(),
            OpKind::ElevatedDelete { paths } => paths.len(),
        };

        let label = match &op_kind {
            OpKind::Copy { .. } => "Copying",
            OpKind::Move { .. } => "Moving",
            OpKind::Delete { .. } => "Deleting",
            OpKind::DeletePermanent { .. } => "Permanently Deleting",
            OpKind::ZipCompress { .. } => "Compressing",
            OpKind::ZipDecompress { .. } => "Decompressing",
            OpKind::TarDecompress { .. } => "Decompressing",
            OpKind::StreamDecompress { .. } => "Decompressing",
            OpKind::ElevatedCopy { .. } => "Copying (Admin)",
            OpKind::ElevatedMove { .. } => "Moving (Admin)",
            OpKind::ElevatedDelete { .. } => "Deleting (Admin)",
        };

        let progress = file_ops::ProgressHandle::new(label, total);
        let handle_clone = progress.clone();
        let op_kind_clone = op_kind.clone();
        let repaint_ctx = ctx.clone();

        std::thread::spawn(move || {
            match op_kind_clone {
                OpKind::Copy { sources, dest_dir, overwrite } => {
                    file_ops::copy_batch_with_progress(&sources, &dest_dir, overwrite, &handle_clone);
                }
                OpKind::Move { sources, dest_dir, overwrite } => {
                    file_ops::move_batch_with_progress(&sources, &dest_dir, overwrite, &handle_clone);
                }
                OpKind::Delete { paths } => {
                    file_ops::delete_batch_with_progress(&paths, &handle_clone);
                }
                OpKind::DeletePermanent { paths } => {
                    file_ops::delete_permanent_batch_with_progress(&paths, &handle_clone);
                }
                OpKind::ZipCompress { sources, dest_dir, zip_name } => {
                    file_ops::compress_to_zip_with_progress(&sources, &dest_dir, &zip_name, &handle_clone);
                }
                OpKind::ZipDecompress { zip_path, dest_dir } => {
                    file_ops::decompress_zip_with_progress(&zip_path, &dest_dir, &handle_clone);
                }
                OpKind::TarDecompress { tar_path, dest_dir } => {
                    file_ops::decompress_tar_with_progress(&tar_path, &dest_dir, &handle_clone);
                }
                OpKind::StreamDecompress { path, dest_dir } => {
                    file_ops::decompress_stream_with_progress(&path, &dest_dir, &handle_clone);
                }
                OpKind::ElevatedCopy { sources, dest_dir, overwrite } => {
                    let is_move = false;
                    elevated_op(&sources, &dest_dir, is_move, overwrite, &handle_clone);
                }
                OpKind::ElevatedMove { sources, dest_dir, overwrite } => {
                    let is_move = true;
                    elevated_op(&sources, &dest_dir, is_move, overwrite, &handle_clone);
                }
                OpKind::ElevatedDelete { paths } => {
                    let result = crate::shell::elevated_delete(&paths);
                    file_ops::remove_trash_records(&paths, &handle_clone);
                    finish_elevated(&handle_clone, "Deleted", &paths, result, |p| {
                        p.symlink_metadata().is_err()
                    });
                }
            }
            repaint_ctx.request_repaint();
        });

        self.dialog.progress.push(ProgressDialog {
            handle: progress,
            op_kind,
            source_tab: self.active_tab,
            log_synced: 0,
        });
    }

    fn handle_file_drop(&mut self, ctx: &egui::Context) {
        // Determine which panel the pointer is over
        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
        let is_first_pane = pointer_pos.is_none_or(|p| {
            if self.config.stacked_panels { p.y < self.second_pane.min.y } else { p.x < self.second_pane.min.x }
        });

        // Hover highlight
        let hovered_files = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let tab = &mut self.tabs[self.active_tab];
        tab.left_panel.drop_highlight = hovered_files && is_first_pane;
        tab.right_panel.drop_highlight = hovered_files && !is_first_pane;

        // Process dropped files
        let dropped_files: Vec<std::path::PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });

        if dropped_files.is_empty() {
            return;
        }

        if self.skip_next_drop {
            self.skip_next_drop = false;
            return;
        }

        let tab = &mut self.tabs[self.active_tab];
        let dest_panel = if is_first_pane {
            &mut tab.left_panel
        } else {
            &mut tab.right_panel
        };
        let dest = dest_panel.current_dir.clone();
        let is_cut = false;
        crate::keyboard::start_transfer(self, ctx, dropped_files, is_cut, dest);
    }
}

impl eframe::App for F2App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Track window position and size
        ctx.input(|i| {
            if let Some(rect) = i.viewport().outer_rect {
                self.window_pos = Some(rect.min);
            }
            if let Some(rect) = i.viewport().inner_rect {
                self.window_size = Some(rect.size());
            } else {
                // Wayland hides window geometry from clients, so inner_rect is
                // never reported there; the area egui draws in is the inner size
                self.window_size = Some(i.viewport_rect().size());
            }
        });

        #[cfg(target_os = "linux")]
        self.poll_wayland_drag(ctx, frame);

        // Force window to visual foreground on focus gain.
        // 外部プロセス（AutoHotkey等）が SetForegroundWindow を呼ぶと、OS上はフォアグラウンドに
        // なるが winit/egui が視覚的なZ順序を更新しないため、ウィンドウが裏に隠れたままになる。
        //
        // egui の ctx.input(|i| i.focused) は外部からのアクティベーションを反映しない。
        // GetForegroundWindow() のポーリングは、非フォーカス時に eframe が update() を
        // 呼ばないため検出が遅れる（200ms間隔のリペイント要求が必要になり無駄）。
        //
        // 解決策: SetWinEventHook(EVENT_SYSTEM_FOREGROUND) でOSレベルのイベントを監視。
        // フォアグラウンド変更の瞬間にコールバックが呼ばれ、AtomicBool フラグをセットし
        // InvalidateRect で eframe を起こす。ポーリング不要。
        //
        // HWND_TOPMOST → HWND_NOTOPMOST: SetForegroundWindow 単体ではZ順序が更新されない
        // ことがあるため、一時的に最前面にしてから解除することでZ順序の再計算を強制する。
        #[cfg(windows)]
        {
            if !self.foreground_hook_installed {
                self.foreground_hook_installed = true;
                crate::focus::install_foreground_hook();
            }

            // フォーカス追従（マウスホバー）で「ウィンドウを前面に移動しない」設定の場合は
            // Z 順序を持ち上げない。キーボードフォーカスは OS のホバー有効化に委ねる。
            if crate::focus::take_foreground_flag() && crate::focus::should_raise_on_foreground()
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);

                use windows::Win32::UI::WindowsAndMessaging::{
                    GetForegroundWindow, SetForegroundWindow,
                    SetWindowPos, HWND_TOPMOST, HWND_NOTOPMOST,
                    SWP_NOMOVE, SWP_NOSIZE,
                };
                let fg = unsafe { GetForegroundWindow() };
                if !fg.is_invalid() {
                    unsafe {
                        let _ = SetForegroundWindow(fg);
                        let flags = SWP_NOMOVE | SWP_NOSIZE;
                        let _ = SetWindowPos(fg, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
                        let _ = SetWindowPos(fg, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
                    }
                }
            }
        }

        // Apply dark mode
        ctx.set_visuals(egui::Visuals::dark());

        // Before anything consumes this frame's events
        #[cfg(not(windows))]
        self.clipboard_keys.observe(ctx);

        self.drain_ui_messages(ctx);

        // Handle keyboard input
        crate::keyboard::handle_keyboard(self, ctx);

        // Check for async directory loading completion
        {
            let tab = &mut self.tabs[self.active_tab];
            let left_loaded = tab.left_panel.check_loading_complete();
            let right_loaded = tab.right_panel.check_loading_complete();
            if left_loaded || right_loaded {
                self.save_config();
                self.update_preview(ctx);
            }
        }

        // Auto-refresh directories when filesystem changes
        {
            let tab = &mut self.tabs[self.active_tab];
            let left_refreshed = tab.left_panel.check_auto_refresh();
            let right_refreshed = tab.right_panel.check_auto_refresh();
            if left_refreshed || right_refreshed {
                self.update_preview(ctx);
            }
        }

        // Check deferred preview update requests from panel UI (sort click, filter Enter)
        if self.active_panel().preview_needs_update {
            self.active_panel_mut().preview_needs_update = false;
            self.update_preview(ctx);
        }

        // Poll background preview loading
        {
            let tab = &mut self.tabs[self.active_tab];
            if tab.preview_mode {
                if let Some(preview) = tab.image_cache.poll_loaded(ctx) {
                    tab.image_preview = Some(preview);
                }
                tab.poll_preview_load(ctx);
            }
        }

        // Snapshot whether Escape belongs to an open dialog / command mode / filter
        // BEFORE those states are dismissed this frame. egui's key_pressed() does not
        // consume the event, so without this the same Escape that closes a dialog would
        // also reach the progress-cancel handler below and abort an in-flight operation.
        let escape_claimed_by_ui = self.dialog.is_open()
            || self.command_mode
            || self.active_panel().filter_has_focus;

        // Handle dialog results
        let result = show_dialogs(ctx, &mut self.dialog);
        crate::dialog_handler::handle_dialog_result(self, ctx, result);

        // Sync log entries from all progress handles
        const MAX_LOG_ENTRIES: usize = 10_000;
        for prog in &mut self.dialog.progress {
            let s = prog.handle.state.lock();
            let sync_idx = prog.log_synced.min(s.log_entries.len());
            for entry in &s.log_entries[sync_idx..] {
                if self.operation_log.len() >= MAX_LOG_ENTRIES {
                    self.operation_log.pop_front();
                }
                self.operation_log.push_back(entry.clone());
            }
            prog.log_synced = s.log_entries.len();
        }

        // Handle finished progress operations (drain completed ones)
        while let Some(idx) = self
            .dialog
            .progress
            .iter()
            .position(|p| p.handle.state.lock().finished)
        {
            // Flush remaining log entries before removing
            {
                let s = self.dialog.progress[idx].handle.state.lock();
                let sync_idx = self.dialog.progress[idx].log_synced.min(s.log_entries.len());
                for entry in &s.log_entries[sync_idx..] {
                    if self.operation_log.len() >= MAX_LOG_ENTRIES {
                        self.operation_log.pop_front();
                    }
                    self.operation_log.push_back(entry.clone());
                }
            }
            let finished = self.dialog.progress.remove(idx);
            crate::dialog_handler::handle_progress_finished(self, ctx, finished);
        }

        // Bottom panel: status bar + command line (drawn first = bottommost)
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            // Command line
            if self.command_mode {
                ui.horizontal(|ui| {
                    ui.label(":");
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.command_line)
                            .desired_width(ui.available_width()),
                    );
                    response.request_focus();

                    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                        self.command_mode = false;
                        self.command_line.clear();
                    }
                    if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                        self.execute_command(ctx);
                        self.command_mode = false;
                    }
                });
            }

            // Status bar
            ui.horizontal(|ui| {
                let panel = self.active_panel();
                let total_files = panel.visible_count();
                let selected_count = panel.selected.len();
                let selected_size = panel.selected_total_size();

                let mut left_text = format!(
                    "{} items | {} selected | {}",
                    total_files,
                    selected_count,
                    file_item::format_size(selected_size),
                );
                if let Some(ref full) = panel.cursor_full_name {
                    left_text.push_str(&format!(" | {}", full));
                }
                ui.label(left_text);

                if !self.status_message.is_empty() {
                    ui.separator();
                    let reserved_for_time = 200.0;
                    let max_width = (ui.available_width() - reserved_for_time).max(50.0);
                    let text = if self.status_is_error {
                        egui::RichText::new(&self.status_message)
                            .color(egui::Color32::from_rgb(255, 80, 80))
                            .strong()
                    } else {
                        egui::RichText::new(&self.status_message)
                    };
                    let response = ui.add_sized(
                        [max_width, ui.spacing().interact_size.y],
                        egui::Label::new(text).truncate().sense(egui::Sense::click()),
                    );
                    if response.clicked() {
                        // egui's own clipboard: native on Wayland, and it outlives
                        // the call (a dropped arboard handle may take the text with it)
                        ctx.copy_text(self.status_message.clone());
                        self.set_status("Copied to clipboard");
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let now = chrono::Local::now();
                    let weekday_en = now.format("%a").to_string();
                    let weekday = match weekday_en.as_str() {
                        "Mon" => "月", "Tue" => "火", "Wed" => "水",
                        "Thu" => "木", "Fri" => "金", "Sat" => "土",
                        "Sun" => "日", other => other,
                    };
                    ui.label(format!("{}{}{}", now.format("%Y/%m/%d"), weekday, now.format("%H:%M:%S")));
                    ctx.request_repaint_after(std::time::Duration::from_secs(1));
                });
            });
        });

        // Operation log panel (above status bar, shown when log is non-empty or progress active)
        let show_log = !self.operation_log.is_empty() || !self.dialog.progress.is_empty();
        if show_log {
            let line_height = ctx.style().text_styles[&egui::TextStyle::Body].size + 4.0;
            egui::TopBottomPanel::bottom("operation_log")
                .resizable(true)
                .default_height(line_height * 5.0)
                .height_range(line_height * 2.0..=line_height * 30.0)
                .show(ctx, |ui| {
                    // Progress bars (fixed at top, outside scroll)
                    for progress in &self.dialog.progress {
                        let s = progress.handle.state.lock();
                        let fraction = if s.total_bytes > 0 {
                            s.completed_bytes as f32 / s.total_bytes as f32
                        } else if s.total > 0 {
                            s.completed as f32 / s.total as f32
                        } else {
                            0.0
                        };
                        let size_text = if s.total_bytes > 0 {
                            format!(
                                "{} / {}",
                                file_item::format_size(s.completed_bytes),
                                file_item::format_size(s.total_bytes),
                            )
                        } else {
                            format!("{} / {}", s.completed, s.total)
                        };
                        let op_label = s.op_label.as_str();
                        ui.horizontal(|ui| {
                            ui.label(op_label);
                            ui.add(
                                egui::ProgressBar::new(fraction)
                                    .desired_width(150.0)
                                    .show_percentage(),
                            );
                            ui.label(size_text);
                            if ui.small_button("Cancel").clicked() {
                                progress.handle.cancel();
                            }
                        });
                    }
                    if !self.dialog.progress.is_empty() {
                        ui.separator();
                        ctx.request_repaint();
                    }

                    // Scrollable log (virtualized)
                    let log_len = self.operation_log.len();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .show_rows(ui, line_height, log_len, |ui, row_range| {
                            for row in row_range {
                                if let Some(entry) = self.operation_log.get(row) {
                                    ui.label(entry.as_str());
                                }
                            }
                        });
                });

            // Escape key cancellation (cancel all active operations).
            // Skip when Escape was claimed by a dialog / command mode / filter so that,
            // e.g., closing the drive dialog (opened with `p`) mid-copy does not also
            // cancel the copy.
            if !self.dialog.progress.is_empty()
                && !escape_claimed_by_ui
                && ctx.input(|i| i.key_pressed(egui::Key::Escape))
            {
                for p in &self.dialog.progress {
                    p.handle.cancel();
                }
            }
        }

        // Handle external file drops
        self.handle_file_drop(ctx);

        // Tab bar (only shown when multiple tabs exist)
        if self.tabs.len() > 1 {
            egui::TopBottomPanel::top("tab_bar").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let mut switch_to = None;
                    let mut close_idx = None;
                    for i in 0..self.tabs.len() {
                        let is_active = i == self.active_tab;
                        let tab = &self.tabs[i];
                        let label = tab.active_panel()
                            .current_dir
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| tab.active_panel().current_dir.to_string_lossy().to_string());
                        let tab_text = format!(" {} ", label);

                        let response = ui.selectable_label(is_active, &tab_text);
                        if response.clicked() && !is_active {
                            switch_to = Some(i);
                        }
                        // Middle-click to close tab
                        if response.middle_clicked() {
                            close_idx = Some(i);
                        }
                        // Right-click close button via secondary click
                        response.context_menu(|ui| {
                            if ui.button("Close tab").clicked() {
                                close_idx = Some(i);
                                ui.close();
                            }
                        });
                    }

                    // "+" button for new tab
                    if ui.small_button("+").clicked() {
                        self.new_tab(ctx);
                    }

                    if let Some(idx) = switch_to {
                        self.switch_to_tab(idx, ctx);
                    }
                    if let Some(idx) = close_idx {
                        self.close_tab_at(idx);
                    }
                });
            });
        }

        // Central panel: two file panels, side by side or stacked
        #[cfg(windows)]
        let main_hwnd = crate::drag_drop::window_hwnd(frame);
        let mut drag_error: Option<String> = None;
        #[cfg(not(windows))]
        let mut outbound_drag: Option<Vec<PathBuf>> = None;
        egui::CentralPanel::default().show(ctx, |ui| {
            let tab = &mut self.tabs[self.active_tab];
            let active = tab.active;
            let has_preview = tab.shows_preview_pane();
            let attrs = self.attributes.as_ref();
            let left_panel = &mut tab.left_panel;
            let right_panel = &mut tab.right_panel;
            let text_preview = &tab.text_preview;
            let archive_preview = &tab.archive_preview;
            let image_preview = &mut tab.image_preview;
            let audio_preview = &mut tab.audio_preview;
            let video_preview = &mut tab.video_preview;
            let left_is_inactive = active == ActivePanel::Right;
            let right_is_inactive = active == ActivePanel::Left;
            let loading_preview = tab.preview_load.as_ref()
                .filter(|load| load.is_slow())
                .map(|load| load.name.as_str());

            let mut second_pane = egui::Rect::NOTHING;
            let draw_panes = |columns: &mut [egui::Ui]| {
                second_pane = columns[1].max_rect();
                // Left panel
                let is_active = active == ActivePanel::Left;
                egui::Frame::default()
                    .inner_margin(4.0)
                    .stroke(egui::Stroke::new(
                        if is_active { 2.0_f32 } else { 1.0_f32 },
                        if is_active {
                            egui::Color32::from_rgb(80, 120, 200)
                        } else {
                            egui::Color32::from_rgb(60, 60, 60)
                        },
                    ))
                    .show(&mut columns[0], |ui| {
                        if left_is_inactive && has_preview {
                            if let Some(vp) = video_preview.as_mut() {
                                vp.ui(ui);
                            } else if let Some(ap) = audio_preview.as_mut() {
                                ap.ui(ui);
                            } else if let Some(ip) = image_preview.as_mut() {
                                ip.ui(ui);
                            } else if let Some(arp) = archive_preview.as_ref() {
                                arp.ui(ui);
                            } else if let Some(tp) = text_preview.as_ref() {
                                tp.ui(ui);
                            } else if let Some(name) = loading_preview {
                                preview_loading_ui(ui, name);
                            }
                            // Drop highlight on preview panel
                            if left_panel.drop_highlight {
                                paint_drop_highlight(ui);
                            }
                        } else {
                            left_panel.ui(ui, is_active, "left_panel", attrs);
                        }
                    });

                // Right panel
                let is_active = active == ActivePanel::Right;
                egui::Frame::default()
                    .inner_margin(4.0)
                    .stroke(egui::Stroke::new(
                        if is_active { 2.0_f32 } else { 1.0_f32 },
                        if is_active {
                            egui::Color32::from_rgb(80, 120, 200)
                        } else {
                            egui::Color32::from_rgb(60, 60, 60)
                        },
                    ))
                    .show(&mut columns[1], |ui| {
                        if right_is_inactive && has_preview {
                            if let Some(vp) = video_preview.as_mut() {
                                vp.ui(ui);
                            } else if let Some(ap) = audio_preview.as_mut() {
                                ap.ui(ui);
                            } else if let Some(ip) = image_preview.as_mut() {
                                ip.ui(ui);
                            } else if let Some(arp) = archive_preview.as_ref() {
                                arp.ui(ui);
                            } else if let Some(tp) = text_preview.as_ref() {
                                tp.ui(ui);
                            } else if let Some(name) = loading_preview {
                                preview_loading_ui(ui, name);
                            }
                            // Drop highlight on preview panel
                            if right_panel.drop_highlight {
                                paint_drop_highlight(ui);
                            }
                        } else {
                            right_panel.ui(ui, is_active, "right_panel", attrs);
                        }
                    });
            };
            if self.config.stacked_panels {
                stacked_panes(ui, draw_panes);
            } else {
                ui.columns(2, draw_panes);
            }
            self.second_pane = second_pane;

            // Click on inactive panel → switch active panel
            let mut switch_to = None;
            if left_panel.clicked {
                left_panel.clicked = false;
                switch_to = Some(ActivePanel::Left);
            }
            if right_panel.clicked {
                right_panel.clicked = false;
                switch_to = Some(ActivePanel::Right);
            }

            // Handle outbound drag (App → External)
            #[cfg(windows)]
            {
                let drag_paths = left_panel
                    .drag_request
                    .take()
                    .or_else(|| right_panel.drag_request.take());
                if let Some(paths) = drag_paths {
                    // After OLE drag completes, ignore the next drop event
                    // (it may be the same files dropped back onto this window)
                    self.skip_next_drop = true;
                    match crate::drag_drop::start_drag(&paths, main_hwnd) {
                        Ok(true) => {
                            left_panel.refresh();
                            right_panel.refresh();
                        }
                        Ok(false) => {}
                        Err(e) => drag_error = Some(e),
                    }
                }
            }
            // Started after the panel closure, which holds the tab borrowed
            #[cfg(not(windows))]
            {
                outbound_drag = left_panel.drag_request.take().or_else(|| right_panel.drag_request.take());
            }

            if let Some(panel) = switch_to {
                self.tabs[self.active_tab].active = panel;
            }
        });
        #[cfg(not(windows))]
        if let Some(paths) = outbound_drag {
            drag_error = self.start_outbound_drag(ctx, &paths).err();
        }
        if let Some(e) = drag_error {
            self.set_status_error(e);
        }
    }

    /// Once the compositor has taken the pointer for an outbound drag, the
    /// window never sees the button go up: winit reports the pointer as gone,
    /// which egui does not treat as a release. End the press here, or egui
    /// keeps the button held and the next pointer motion over the window
    /// continues the old drag.
    #[cfg(target_os = "linux")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if std::mem::take(&mut self.release_pointer_next_frame) {
            let pos = ctx.input(|i| i.pointer.interact_pos()).unwrap_or(egui::Pos2::ZERO);
            raw_input.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: raw_input.modifiers,
            });
            raw_input.events.push(egui::Event::PointerGone);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for tab in &mut self.tabs {
            tab.stop_media();
        }
        self.save_config();
    }
}

impl F2App {
    fn execute_command(&mut self, ctx: &egui::Context) {
        let cmd = self.command_line.trim().to_string();
        match cmd.as_str() {
            "q" | "quit" => {
                self.save_config();
            }
            "refresh" | "r" => {
                self.active_panel_mut().refresh();
                self.set_status("Refreshed");
            }
            "hidden" => {
                let show = !self.active_panel().show_hidden;
                self.active_panel_mut().show_hidden = show;
                self.active_panel_mut().refresh();
                self.set_status(format!(
                    "Hidden files: {}",
                    if show { "shown" } else { "hidden" }
                ));
            }
            _ if cmd.starts_with("cd ") => {
                let target = cmd[3..].trim();
                let path = resolve_cd_target(target, &self.active_panel().current_dir);
                if path.is_dir() {
                    self.active_panel_mut().navigate_to(path, ctx);
                    self.save_config();
                } else {
                    self.set_status_error(format!("Directory not found: {}", target));
                }
            }
            _ => {
                self.set_status_error(format!("Unknown command: {}", cmd));
            }
        }
        self.command_line.clear();
    }
}

/// The directory a `cd` command names: `~` and `~/…` are the home directory
/// (on Linux), and a relative path is taken from the panel's directory, not
/// the process's working directory.
fn resolve_cd_target(target: &str, current_dir: &std::path::Path) -> PathBuf {
    #[cfg(not(windows))]
    if let Some(home) = crate::xdg::home_dir() {
        if target == "~" {
            return normalize_lexically(&home);
        }
        if let Some(rest) = target.strip_prefix("~/") {
            return normalize_lexically(&home.join(rest));
        }
    }
    normalize_lexically(&current_dir.join(target))
}

/// Drop `.` and resolve `..` against the preceding component, never above the
/// root (or a Windows drive or share). The panel stores its path as given, so
/// `/a/b/..` would stay that: its parent() is `/a/b`, the parent-directory key
/// would go back down, and history and config would keep the odd spelling.
/// Lexical like a shell's `cd ..`, and like the panel's own parent() when `b`
/// is a symlink.
fn normalize_lexically(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                // A relative path keeps its leading `..`
                _ => normalized.push(".."),
            },
            other => normalized.push(other),
        }
    }
    normalized
}

/// Resolve drive path in background thread (no UI blocking).
/// Extracted from F2App::resolve_drive_path for use in background threads.
pub(crate) fn resolve_drive_path_bg(saved_dir: Option<String>, drive: &str) -> PathBuf {
    if let Some(saved) = saved_dir {
        let path = PathBuf::from(&saved);
        if path.is_dir() {
            return path;
        }
    }
    #[cfg(not(windows))]
    return file_ops::drive_root(drive);
    #[cfg(windows)]
    resolve_windows_drive_root(drive)
}

#[cfg(windows)]
fn resolve_windows_drive_root(drive: &str) -> PathBuf {
    if let Some(distro) = drive.strip_prefix("WSL:") {
        for base in &[r"\\wsl$", r"\\wsl.localhost"] {
            let path = PathBuf::from(format!(r"{}\{}", base, distro));
            if path.exists() {
                return path;
            }
        }
        return PathBuf::from(format!(r"\\wsl$\{}", distro));
    }
    if drive.starts_with(r"\\") {
        return PathBuf::from(format!(r"{}\", drive));
    }
    PathBuf::from(format!("{}\\", drive))
}

fn default_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| {
        #[cfg(windows)]
        {
            PathBuf::from("C:\\")
        }
        #[cfg(not(windows))]
        {
            PathBuf::from("/")
        }
    })
}

/// Like `ui.columns(2, …)`, but one above the other: two equally tall panes
/// of the full width.
fn stacked_panes(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut [egui::Ui])) {
    let area = ui.available_rect_before_wrap();
    let spacing = ui.spacing().item_spacing.y;
    let height = ((area.height() - spacing) / 2.0).max(0.0);
    let mut panes = [0.0, height + spacing].map(|offset| {
        let rect = egui::Rect::from_min_size(area.min + egui::vec2(0.0, offset), egui::vec2(area.width(), height));
        let mut pane = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down_justified(egui::Align::LEFT)),
        );
        // In a very low window the upper panel must not draw over the lower one
        pane.shrink_clip_rect(rect);
        pane.set_width(rect.width());
        pane
    });
    add_contents(&mut panes);
    ui.advance_cursor_after_rect(area);
}

fn paint_drop_highlight(ui: &mut egui::Ui) {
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

/// The preview area while `name`'s preview is taking long to read (a quick
/// read keeps up what was there, see `TabState::shows_preview_pane`). No
/// spinner: it would repaint every frame for as long as an unreachable mount
/// holds the read, which can be forever.
fn preview_loading_ui(ui: &mut egui::Ui, name: &str) {
    ui.label(name);
    ui.separator();
    ui.label(egui::RichText::new("Loading…").weak());
    // The whole panel, like the other previews
    ui.allocate_space(ui.available_size());
}

/// The drive-dialog entry a directory belongs to, for remembering the last
/// directory per drive.
#[cfg(windows)]
fn drive_of(path: &std::path::Path, _drives: &[String]) -> Option<String> {
    drive_letter(path)
}

/// The drive-dialog entry a directory belongs to: the entry whose directory
/// (mount point, or home for "~") contains it most specifically.
#[cfg(not(windows))]
fn drive_of(path: &std::path::Path, drives: &[String]) -> Option<String> {
    drives
        .iter()
        .map(|drive| (drive, file_ops::drive_root(drive)))
        .filter(|(_, root)| path.starts_with(root))
        .max_by_key(|(_, root)| root.components().count())
        .map(|(drive, _)| drive.clone())
}

/// Extract drive identifier from a path.
#[cfg(windows)]
/// Returns "C:" for regular drives, "WSL:distro" for WSL UNC paths,
/// or "\\\\server\share" for other UNC paths.
fn drive_letter(path: &std::path::Path) -> Option<String> {
    use std::path::Component;
    for comp in path.components() {
        if let Component::Prefix(prefix) = comp {
            match prefix.kind() {
                std::path::Prefix::UNC(server, share) => {
                    let server = server.to_string_lossy();
                    let share = share.to_string_lossy();
                    // WSL paths: use "WSL:distro" as drive identifier
                    if server.eq_ignore_ascii_case("wsl.localhost")
                        || server.eq_ignore_ascii_case("wsl$")
                    {
                        return Some(format!("WSL:{}", share));
                    }
                    // Generic UNC: use "\\server\share" as drive identifier
                    return Some(format!(r"\\{}\{}", server, share));
                }
                std::path::Prefix::Disk(letter) => {
                    return Some(format!("{}:", (letter as char).to_ascii_uppercase()));
                }
                _ => return None,
            }
        }
    }
    None
}

fn restore_dir(saved: &Option<String>) -> Option<PathBuf> {
    saved.as_ref().and_then(|p| {
        let path = PathBuf::from(p);
        if path.exists() { Some(path) } else { None }
    })
}

pub(crate) fn first_char_upper(s: &str, fallback: char) -> String {
    s.chars()
        .next()
        .unwrap_or(fallback)
        .to_uppercase()
        .next()
        .unwrap_or(fallback)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn batch_op<F, E>(paths: &[PathBuf], verb: &str, op: F) -> (String, Vec<PathBuf>)
    where
        F: Fn(&Path) -> Result<(), E>,
        E: std::fmt::Display,
    {
        let mut succeeded = Vec::new();
        let mut errors = Vec::new();
        for p in paths {
            match op(p) {
                Ok(()) => succeeded.push(p.clone()),
                Err(e) => errors.push(e.to_string()),
            }
        }
        let msg = if errors.is_empty() {
            format!("{} {} item(s)", verb, paths.len())
        } else {
            format!("Errors: {}", errors.join(", "))
        };
        (msg, succeeded)
    }

    #[test]
    fn first_char_upper_normal() {
        assert_eq!(first_char_upper("hello", 'X'), "H");
        assert_eq!(first_char_upper("world", 'X'), "W");
    }

    #[test]
    fn first_char_upper_already_upper() {
        assert_eq!(first_char_upper("Hello", 'X'), "H");
    }

    #[test]
    fn first_char_upper_empty() {
        assert_eq!(first_char_upper("", 'X'), "X");
    }

    #[test]
    fn first_char_upper_japanese() {
        assert_eq!(first_char_upper("あいう", 'X'), "あ");
    }

    #[test]
    fn batch_op_all_success() {
        let paths = vec![PathBuf::from("a"), PathBuf::from("b")];
        let (msg, succeeded) = batch_op(&paths, "Processed", |_| Ok::<(), String>(()));
        assert_eq!(msg, "Processed 2 item(s)");
        assert_eq!(succeeded.len(), 2);
    }

    #[test]
    fn batch_op_with_errors() {
        let paths = vec![PathBuf::from("a"), PathBuf::from("b")];
        let (msg, succeeded) = batch_op(&paths, "Processed", |p| {
            if p == Path::new("a") {
                Err("fail".to_string())
            } else {
                Ok(())
            }
        });
        assert!(msg.starts_with("Errors:"));
        assert!(msg.contains("fail"));
        assert_eq!(succeeded.len(), 1);
        assert_eq!(succeeded[0], PathBuf::from("b"));
    }

    #[test]
    fn batch_op_empty() {
        let paths: Vec<PathBuf> = vec![];
        let (msg, succeeded) = batch_op(&paths, "Done", |_| Ok::<(), String>(()));
        assert_eq!(msg, "Done 0 item(s)");
        assert!(succeeded.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn drive_letter_windows_path() {
        assert_eq!(drive_letter(Path::new("C:\\Users\\foo")), Some("C:".to_string()));
        assert_eq!(drive_letter(Path::new("D:\\data")), Some("D:".to_string()));
    }

    #[cfg(windows)]
    #[test]
    fn drive_letter_no_drive() {
        assert_eq!(drive_letter(Path::new("/home/user")), None);
        assert_eq!(drive_letter(Path::new("")), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn drive_of_prefers_most_specific_root() {
        let drives: Vec<String> = ["/", "/home", "/mnt/hdd"].iter().map(|s| s.to_string()).collect();
        assert_eq!(drive_of(Path::new("/home/u/src"), &drives), Some("/home".to_string()));
        assert_eq!(drive_of(Path::new("/mnt/hdd"), &drives), Some("/mnt/hdd".to_string()));
        assert_eq!(drive_of(Path::new("/etc"), &drives), Some("/".to_string()));
        // Component-wise: /mnt/hdd2 is not inside /mnt/hdd
        assert_eq!(drive_of(Path::new("/mnt/hdd2/x"), &drives), Some("/".to_string()));
        assert_eq!(drive_of(Path::new("/etc"), &[]), None);
    }

    #[test]
    fn cd_target_relative_to_panel() {
        let base = std::env::temp_dir();
        assert_eq!(resolve_cd_target("sub", &base), base.join("sub"));
        // An absolute target replaces the panel directory (Path::join semantics)
        let abs = std::env::current_dir().unwrap();
        assert_eq!(resolve_cd_target(abs.to_str().unwrap(), &base), abs);
    }

    #[cfg(not(windows))]
    #[test]
    fn cd_target_expands_tilde() {
        let Some(home) = crate::xdg::home_dir() else { return };
        let base = Path::new("/tmp");
        assert_eq!(resolve_cd_target("~", base), home);
        assert_eq!(resolve_cd_target("~/src", base), home.join("src"));
        // "~user" is not expanded
        assert_eq!(resolve_cd_target("~x", base), base.join("~x"));
        // "~/…" is normalized like any other target
        assert_eq!(resolve_cd_target("~/src/../doc/.", base), home.join("doc"));
    }

    #[test]
    fn cd_target_is_normalized() {
        let a = std::env::temp_dir().join("a");
        let b = a.join("b");
        assert_eq!(resolve_cd_target("..", &b), a);
        assert_eq!(resolve_cd_target("../c", &b), a.join("c"));
        assert_eq!(resolve_cd_target("./x/../y/", &b), b.join("y"));
        assert_eq!(resolve_cd_target(".", &b), b);
        // Never above the root
        #[cfg(not(windows))]
        assert_eq!(resolve_cd_target("../../../../../../../..", Path::new("/tmp/a")), PathBuf::from("/"));
        #[cfg(windows)]
        {
            assert_eq!(resolve_cd_target(r"..\..\..", Path::new(r"C:\a")), PathBuf::from(r"C:\"));
            assert_eq!(
                resolve_cd_target(r"..\..", Path::new(r"\\server\share\dir")),
                PathBuf::from(r"\\server\share\")
            );
        }
    }

    /// `:cd ..` end to end: through `navigate_to` and the background loader
    /// to what the parent-directory key and the history see.
    #[test]
    fn cd_dotdot_lands_on_the_parent() {
        let root = std::env::temp_dir().join(format!("f2filer-cd-dotdot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let b = root.join("a").join("b");
        std::fs::create_dir_all(&b).unwrap();
        let ctx = egui::Context::default();
        let mut panel = FilePanel::new(b.clone());

        let path = resolve_cd_target("..", &panel.current_dir);
        assert!(path.is_dir());
        panel.navigate_to(path, &ctx);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !panel.check_loading_complete() {
            assert!(std::time::Instant::now() < deadline, "listing never arrived");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        assert_eq!(panel.current_dir, root.join("a"));
        // The cursor is on the directory just left, as for the parent-directory key
        assert_eq!(panel.current_entry().map(|e| e.name.as_str()), Some("b"));
        assert_eq!(panel.back_stack.last(), Some(&b));
        // and the parent-directory key goes further up, not back into b
        assert_eq!(panel.current_dir.parent(), Some(root.as_path()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_dir_none() {
        assert!(restore_dir(&None).is_none());
    }

    #[test]
    fn restore_dir_nonexistent() {
        let saved = Some("/nonexistent/path/12345".to_string());
        assert!(restore_dir(&saved).is_none());
    }

    #[test]
    fn restore_dir_exists() {
        let dir = std::env::current_dir().unwrap();
        let saved = Some(dir.to_string_lossy().to_string());
        assert_eq!(restore_dir(&saved), Some(dir));
    }
}

/// Previews are read off the UI thread (`PreviewLoad`).
#[cfg(test)]
mod preview_tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::Path;

    fn tab_in(dir: &Path) -> TabState {
        let mut tab = TabState::new(dir.to_path_buf(), dir.to_path_buf(), &HashMap::new(), &HashMap::new());
        tab.preview_mode = true;
        tab
    }

    fn put_cursor_on(tab: &mut TabState, name: &str) {
        let panel = &mut tab.left_panel;
        panel.cursor = (0..panel.visible_count())
            .find(|&i| panel.visible_entry(i).is_some_and(|e| e.name == name))
            .unwrap();
    }

    /// Run the frame loop's part (listing updates, preview polling) until `done`.
    fn run_until(tab: &mut TabState, ctx: &egui::Context, mut done: impl FnMut(&TabState) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if tab.left_panel.check_auto_refresh() {
                tab.update_preview(ctx);
            }
            tab.poll_preview_load(ctx);
            if done(tab) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn text(tab: &TabState) -> Option<&str> {
        tab.text_preview.as_ref().map(|p| p.content.as_str())
    }

    #[test]
    fn text_preview_is_read_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "first").unwrap();
        std::fs::write(dir.path().join("b.txt"), "second").unwrap();
        let ctx = egui::Context::default();
        let mut tab = tab_in(dir.path());
        put_cursor_on(&mut tab, "a.txt");

        tab.update_preview(&ctx);
        // Not read by update_preview (the UI thread) itself
        assert_eq!(text(&tab), None);
        assert_eq!(tab.preview_load.as_ref().map(|l| l.name.as_str()), Some("a.txt"));
        assert!(run_until(&mut tab, &ctx, |t| text(t) == Some("first")));
        assert!(tab.preview_load.is_none());

        // The next file's preview takes the place of this one when it is
        // there, without an empty preview in between
        put_cursor_on(&mut tab, "b.txt");
        tab.update_preview(&ctx);
        assert_eq!(text(&tab), Some("first"));
        assert!(run_until(&mut tab, &ctx, |t| text(t) == Some("second")));

        // Nothing is read again for what is shown already
        tab.update_preview(&ctx);
        assert!(tab.preview_load.is_none());
    }

    #[test]
    fn a_slow_preview_does_not_leave_the_previous_one_up() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut tab = tab_in(dir.path());
        std::fs::write(dir.path().join("prev.txt"), "previous").unwrap();
        tab.text_preview = TextPreview::load(&dir.path().join("prev.txt"));
        tab.preview_source = Some((dir.path().join("prev.txt"), None));
        // A read that does not return, as on a hung NFS mount
        let (_tx, result) = mpsc::channel();
        tab.preview_load = Some(PreviewLoad {
            source: (dir.path().join("slow.txt"), None),
            name: "slow.txt".to_string(),
            started: Instant::now(),
            result,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        tab.poll_preview_load(&ctx);
        assert!(tab.text_preview.is_some(), "kept while the next one is normally just a frame away");

        tab.preview_load.as_mut().unwrap().started -= PREVIEW_STALE_AFTER;
        tab.poll_preview_load(&ctx);
        assert!(tab.text_preview.is_none(), "another file's preview stays up");
        assert!(tab.preview_source.is_none());
        assert!(tab.preview_load.is_some(), "still waiting, shown as loading");
        // Leaving it gives up on the read
        let cancel = Arc::clone(&tab.preview_load.as_ref().unwrap().cancel);
        tab.clear_all_previews();
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_previewed_once_its_target_is_known() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("target.txt"), "through the link").unwrap();
        std::os::unix::fs::symlink(dir.path().join("target.txt"), dir.path().join("link.txt")).unwrap();
        let ctx = egui::Context::default();
        let mut tab = tab_in(dir.path());
        put_cursor_on(&mut tab, "link.txt");
        assert!(!tab.left_panel.current_entry().unwrap().resolved, "the listing is by lstat");

        // Its target may be on a mount that does not answer: no read yet
        tab.update_preview(&ctx);
        assert!(tab.preview_load.is_none());
        // Resolving it changes the listing, which updates the preview
        assert!(run_until(&mut tab, &ctx, |t| text(t) == Some("through the link")));
    }

    #[test]
    fn moving_between_files_without_a_preview_keeps_the_file_list() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 64 * 1024]).unwrap();
        std::fs::write(dir.path().join("b.bin"), vec![0u8; 64 * 1024]).unwrap();
        let ctx = egui::Context::default();
        let mut tab = tab_in(dir.path());
        for name in ["a.bin", "b.bin", "a.bin"] {
            put_cursor_on(&mut tab, name);
            // One frame: the key moves the cursor, then the preview is polled
            // and the panels are drawn
            tab.update_preview(&ctx);
            tab.poll_preview_load(&ctx);
            assert!(!tab.shows_preview_pane(), "{name}: the list gave way to a loading header");
            assert!(run_until(&mut tab, &ctx, |t| t.preview_load.is_none()));
            assert!(!tab.shows_preview_pane());
        }
        // Only a load that takes long says so
        let (_tx, result) = mpsc::channel();
        tab.preview_load = Some(PreviewLoad {
            source: (dir.path().join("slow.txt"), None),
            name: "slow.txt".to_string(),
            started: Instant::now() - PREVIEW_STALE_AFTER,
            result,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        assert!(tab.shows_preview_pane());
    }

    #[test]
    fn an_audio_preview_plays_afresh_after_leaving_it_but_not_after_a_tab_switch() {
        let dir = tempfile::tempdir().unwrap();
        crate::audio_viewer::tests::write_wav(&dir.path().join("a.wav"), 8000, 800, 8000);
        std::fs::write(dir.path().join("b.txt"), "text").unwrap();
        let ctx = egui::Context::default();
        let mut tab = tab_in(dir.path());
        put_cursor_on(&mut tab, "a.wav");
        tab.update_preview(&ctx);
        assert!(run_until(&mut tab, &ctx, |t| t.audio_preview.is_some()));
        let a_wav = Some(dir.path().join("a.wav"));
        let loading = |t: &TabState| t.preview_load.as_ref().map(|l| l.source.0.clone());

        // Switching tabs stops it; back on the tab it stays stopped, as before
        tab.stop_media();
        tab.update_preview(&ctx);
        assert!(tab.audio_preview.is_some() && tab.preview_load.is_none());

        // j then k before the next file's preview is there: leaving it
        // stopped it, so it is played again like any file the cursor lands on
        put_cursor_on(&mut tab, "b.txt");
        tab.update_preview(&ctx);
        assert!(tab.audio_preview.is_some(), "kept until the next preview is there");
        put_cursor_on(&mut tab, "a.wav");
        tab.update_preview(&ctx);
        assert_eq!(loading(&tab), a_wav, "left stopped");
    }

    /// A short video, or None without ffmpeg/ffprobe (the Nix build sandbox
    /// has neither).
    fn make_video(path: &Path) -> Option<()> {
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "quiet", "-f", "lavfi", "-i", "testsrc=duration=2:size=64x64:rate=10"])
            .args(["-c:v", "mpeg4", "-y"])
            .arg(path)
            .status()
            .ok()?
            .success();
        let ffprobe = std::process::Command::new("ffprobe").arg("-version").output().ok()?;
        (ok && ffprobe.status.success()).then_some(())
    }

    /// The video preview goes away with its player when it is stopped, so
    /// coming back to the file must start a new one.
    #[test]
    fn a_video_preview_comes_back_after_a_tab_switch_or_a_quick_back_and_forth() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("v.mp4");
        if make_video(&video).is_none() {
            eprintln!("no ffmpeg: skipped");
            return;
        }
        std::fs::write(dir.path().join("w.txt"), "text").unwrap();
        let ctx = egui::Context::default();
        let mut tab = tab_in(dir.path());
        let shown_or_loading = |t: &TabState| {
            t.video_preview.is_some() || t.preview_load.as_ref().is_some_and(|l| l.source.0 == video)
        };
        put_cursor_on(&mut tab, "v.mp4");
        tab.update_preview(&ctx);
        assert!(run_until(&mut tab, &ctx, |t| t.video_preview.is_some()), "no video preview at all");

        // switch_to_tab: stop_media() on the tab left, update_preview() back on it
        tab.stop_media();
        tab.update_preview(&ctx);
        assert!(shown_or_loading(&tab), "gone after switching tabs and back");
        assert!(run_until(&mut tab, &ctx, |t| t.video_preview.is_some()));

        // j then k before the next file's preview is there
        put_cursor_on(&mut tab, "w.txt");
        tab.update_preview(&ctx);
        put_cursor_on(&mut tab, "v.mp4");
        tab.update_preview(&ctx);
        assert!(shown_or_loading(&tab), "gone after a quick j/k");
        assert!(run_until(&mut tab, &ctx, |t| t.video_preview.is_some()));
        tab.stop_media();
    }

    /// Experiment with a real unreachable mount (needs FUSE, so not run by
    /// default); the fixture is described at
    /// `panel::tests::hung_link_does_not_hold_up_the_others`:
    ///   F2FILER_HUNG_LINK_DIR=D cargo test hung_link -- --ignored --nocapture
    #[test]
    #[ignore]
    fn hung_link_does_not_block_the_preview() {
        let Some(dir) = std::env::var_os("F2FILER_HUNG_LINK_DIR") else { return };
        let ctx = egui::Context::default();
        let mut tab = tab_in(Path::new(&dir));
        put_cursor_on(&mut tab, "a_dead");
        let started = Instant::now();
        tab.update_preview(&ctx);
        assert!(tab.preview_load.is_none(), "a link with an unknown target is not read");

        // As if it had resolved while its mount was still there
        let idx = tab.left_panel.entries.iter().position(|e| e.name == "a_dead").unwrap();
        tab.left_panel.entries[idx].resolved = true;
        tab.update_preview(&ctx);
        tab.poll_preview_load(&ctx);
        assert!(started.elapsed() < Duration::from_millis(100), "the UI thread waited for the mount");
        assert!(tab.preview_load.is_some());
        std::thread::sleep(PREVIEW_STALE_AFTER);
        tab.poll_preview_load(&ctx);
        assert!(tab.preview_load.is_some() && tab.preview_source.is_none());
        assert!(tab.shows_preview_pane(), "not shown as loading");
        eprintln!("update_preview returned after {:?}", started.elapsed());
    }
}

pub(crate) const DEFAULT_FONT_SIZE: f32 = 16.0;

pub(crate) fn setup_fonts(ctx: &egui::Context, font_path: Option<&str>, font_size: Option<f32>) {
    let mut fonts = egui::FontDefinitions::default();
    let mut needs_update = false;

    // Load custom font if specified
    if let Some(path) = font_path
        && let Some(font_data) = load_font(std::path::Path::new(path), 0)
    {
        fonts.font_data.insert("CustomFont".to_string(), font_data.into());
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().insert(0, "CustomFont".to_string());
        }
        needs_update = true;
    }

    // Load Japanese system font as primary (or after custom font).
    // When a custom font is set: CustomFont → JapaneseFont → built-in
    // When no custom font:       JapaneseFont → built-in
    // (path, face index in a .ttc collection)
    #[cfg(windows)]
    let jp_font_candidates: Vec<(std::path::PathBuf, u32)> = [
        r"C:\Windows\Fonts\meiryo.ttc",
        r"C:\Windows\Fonts\YuGothR.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
    ]
    .iter()
    .map(|p| (std::path::PathBuf::from(p), 0))
    .collect();
    // egui's built-in fonts have no CJK glyphs: without this, Japanese file
    // names and messages render as empty boxes
    #[cfg(not(windows))]
    let jp_font_candidates: Vec<(std::path::PathBuf, u32)> = crate::shell::japanese_fonts();
    if let Some(font_data) = first_static_font(&jp_font_candidates) {
        fonts.font_data.insert("JapaneseFont".to_string(), font_data.into());
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            let list = fonts.families.entry(family).or_default();
            let pos = list.iter().position(|n| n == "CustomFont").map_or(0, |i| i + 1);
            list.insert(pos, "JapaneseFont".to_string());
        }
        needs_update = true;
    }

    if needs_update {
        ctx.set_fonts(fonts);
    }

    apply_font_size(ctx, font_size);
}

/// The first of `candidates` (file, face index) egui can use, preferring a
/// static face: epaint cannot set a variable font's variation coordinates,
/// so it renders one at its default instance (Thin, for Noto Sans CJK VF).
/// A variable face is taken only when no static one loads. (On Linux,
/// `japanese_fonts` already puts the variable font fontconfig chose last;
/// this catches one fontconfig lists like a static font, as it does a
/// variable font without named instances.)
fn first_static_font(candidates: &[(std::path::PathBuf, u32)]) -> Option<egui::FontData> {
    let mut variable = None;
    for (path, index) in candidates {
        let Some(font_data) = load_font(path, *index) else { continue };
        if !is_variable_font(&font_data) {
            return Some(font_data);
        }
        variable.get_or_insert(font_data);
    }
    variable
}

fn is_variable_font(font_data: &egui::FontData) -> bool {
    use ab_glyph::VariableFont as _;
    ab_glyph::FontRef::try_from_slice_and_index(&font_data.font, font_data.index)
        .is_ok_and(|font| !font.variations().is_empty())
}

/// Read face `index` of a font file, if egui can use it. epaint panics on a
/// font it cannot parse when it builds the fonts for the next frame, so a
/// broken file (or a face index fontconfig reported for something else) must
/// be skipped here, or f2filer would crash at every start.
fn load_font(path: &std::path::Path, index: u32) -> Option<egui::FontData> {
    let data = std::fs::read(path).ok()?;
    // The parser epaint itself uses
    ab_glyph::FontRef::try_from_slice_and_index(&data, index).ok()?;
    Some(egui::FontData { index, ..egui::FontData::from_owned(data) })
}

#[cfg(test)]
mod font_tests {
    use super::*;

    #[test]
    fn load_font_rejects_what_epaint_cannot_parse() {
        let dir = tempfile::tempdir().unwrap();
        let fonts = egui::FontDefinitions::default();
        let builtin = fonts.font_data.values().next().unwrap();
        let ttf = dir.path().join("builtin.ttf");
        std::fs::write(&ttf, &*builtin.font).unwrap();
        assert!(load_font(&ttf, 0).is_some());
        // A face index fontconfig gives for a variable font's named instance
        assert!(load_font(&ttf, 262144).is_none());
        let bogus = dir.path().join("broken.ttf");
        std::fs::write(&bogus, b"not a font at all").unwrap();
        assert!(load_font(&bogus, 0).is_none());
        assert!(load_font(&dir.path().join("missing.ttf"), 0).is_none());
    }

    #[test]
    fn unparsable_custom_font_does_not_crash() {
        let dir = tempfile::tempdir().unwrap();
        let bogus = dir.path().join("broken.ttf");
        std::fs::write(&bogus, b"not a font at all").unwrap();
        let ctx = egui::Context::default();
        setup_fonts(&ctx, bogus.to_str(), None);
        // epaint parses the fonts when it builds them for the first frame
        let _ = ctx.run(egui::RawInput::default(), |_| {});
    }

    /// `ttf` with an `fvar` table declaring a weight axis: a variable font to
    /// ab_glyph (epaint would render it at its default instance).
    fn with_weight_axis(ttf: &[u8]) -> Vec<u8> {
        let tables = u16::from_be_bytes([ttf[4], ttf[5]]) as usize;
        let directory_end = 12 + 16 * tables;
        let mut records: Vec<Vec<u8>> = ttf[12..directory_end].chunks(16).map(<[u8]>::to_vec).collect();
        // The tables move down by the record added to the directory
        for record in &mut records {
            let offset = u32::from_be_bytes(record[8..12].try_into().unwrap()) + 16;
            record[8..12].copy_from_slice(&offset.to_be_bytes());
        }
        let mut body = ttf[directory_end..].to_vec();
        body.resize(body.len().next_multiple_of(4), 0);

        let mut fvar = Vec::new();
        // version 1.0, axes at 16, reserved 2, 1 axis of 20 bytes, no instances
        for value in [1u16, 0, 16, 2, 1, 20, 0, 8] {
            fvar.extend(value.to_be_bytes());
        }
        fvar.extend(b"wght");
        // min, default, max as 16.16 fixed point: a default of Thin
        for value in [100u32 << 16, 100 << 16, 900 << 16] {
            fvar.extend(value.to_be_bytes());
        }
        fvar.extend([0, 0, 1, 0]);
        let mut record = b"fvar".to_vec();
        record.extend(0u32.to_be_bytes());
        record.extend(((directory_end + 16 + body.len()) as u32).to_be_bytes());
        record.extend((fvar.len() as u32).to_be_bytes());
        records.push(record);
        records.sort();

        let mut out = ttf[..12].to_vec();
        out[4..6].copy_from_slice(&((tables + 1) as u16).to_be_bytes());
        out.extend(records.concat());
        out.extend(body);
        out.extend(fvar);
        out
    }

    #[test]
    fn variable_fonts_are_a_last_resort() {
        use std::path::PathBuf;
        let dir = tempfile::tempdir().unwrap();
        let fonts = egui::FontDefinitions::default();
        let builtin = fonts.font_data.values().next().unwrap();
        let fixed = dir.path().join("static.ttf");
        std::fs::write(&fixed, &*builtin.font).unwrap();
        let variable = dir.path().join("variable.ttf");
        std::fs::write(&variable, with_weight_axis(&builtin.font)).unwrap();
        let missing = dir.path().join("missing.ttf");

        assert!(is_variable_font(&load_font(&variable, 0).unwrap()));
        assert!(!is_variable_font(&load_font(&fixed, 0).unwrap()));
        let pick = |candidates: &[(PathBuf, u32)]| first_static_font(candidates).map(|f| is_variable_font(&f));
        assert_eq!(pick(&[(variable.clone(), 0), (missing.clone(), 0), (fixed, 0)]), Some(false));
        assert_eq!(pick(&[(missing, 0), (variable, 0)]), Some(true));
        assert_eq!(pick(&[]), None);
    }
}

pub(crate) fn apply_font_size(ctx: &egui::Context, font_size: Option<f32>) {
    let size = font_size.unwrap_or(DEFAULT_FONT_SIZE);
    let small = (size * 0.75).round();
    let heading = (size * 1.375).round();

    let mut style = (*ctx.style()).clone();
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new(small, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::new(size, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        egui::FontId::new(size, egui::FontFamily::Monospace),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::new(size, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Heading,
        egui::FontId::new(heading, egui::FontFamily::Proportional),
    );
    ctx.set_style(style);
}

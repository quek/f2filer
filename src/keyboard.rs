use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;

use crate::app::F2App;
use crate::app::ActivePanel;
use crate::app::UiMessage;
use crate::dialog::*;
use crate::file_ops;
use crate::keybind::Action;

const NAME_LIST_MAX_DISPLAY: usize = 20;

/// Format a list of names for display in dialogs (one per line, truncated).
pub fn format_name_list(names: &[String]) -> String {
    if names.len() <= NAME_LIST_MAX_DISPLAY {
        names.join("\n")
    } else {
        let shown: Vec<&str> = names[..NAME_LIST_MAX_DISPLAY].iter().map(|s| s.as_str()).collect();
        format!("{}\n...and {} more", shown.join("\n"), names.len() - NAME_LIST_MAX_DISPLAY)
    }
}

/// Detect Ctrl+C/V using Win32 GetAsyncKeyState, bypassing egui's event system.
#[cfg(windows)]
fn detect_ctrl_cv(_app: &F2App) -> (bool, bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    static PREV_C: AtomicBool = AtomicBool::new(false);
    static PREV_V: AtomicBool = AtomicBool::new(false);

    unsafe {
        let ctrl = GetAsyncKeyState(0x11) < 0; // VK_CONTROL
        let c_down = ctrl && GetAsyncKeyState(0x43) < 0;
        let v_down = ctrl && GetAsyncKeyState(0x56) < 0;

        let prev_c = PREV_C.load(Ordering::Relaxed);
        PREV_C.store(c_down, Ordering::Relaxed);
        let prev_v = PREV_V.load(Ordering::Relaxed);
        PREV_V.store(v_down, Ordering::Relaxed);

        (c_down && !prev_c, v_down && !prev_v)
    }
}

/// Ctrl+C / Ctrl+V edges of this frame, from `ClipboardKeys::observe`.
#[cfg(not(windows))]
fn detect_ctrl_cv(app: &F2App) -> (bool, bool) {
    (app.clipboard_keys.copy, app.clipboard_keys.paste)
}

/// Edge detection for Ctrl+C / Ctrl+V from egui events.
///
/// egui-winit turns the Ctrl+C / Ctrl+V *press* into `Event::Copy` /
/// `Event::Paste(text)` and emits no key event for it, and `Event::Paste` only
/// when the clipboard holds text. A clipboard holding only a file list (which
/// is what a file manager's copy, including f2filer's own, puts there) makes
/// Ctrl+V produce no press event at all. The V *release* is always delivered,
/// so a V release whose press never arrived was a swallowed Ctrl+V.
#[cfg(not(windows))]
#[derive(Default)]
pub(crate) struct ClipboardKeys {
    /// Ctrl+C / Ctrl+V was pressed this frame.
    pub copy: bool,
    pub paste: bool,
    /// A V press arrived as a key event since the last V release, so that
    /// press was not Ctrl+V.
    v_press_seen: bool,
    /// Copy / Paste already fired for the key currently held (key repeat
    /// sends more events; the Windows detection is edge-triggered too). Only
    /// the release of that key clears it.
    copy_latched: bool,
    paste_latched: bool,
    /// Ctrl was held at some point since the last V release, and not used for
    /// a copy since. Ctrl is often released before V, and other keys may be
    /// typed before the V release, so it cannot be checked at the release.
    command_recent: bool,
}

#[cfg(not(windows))]
impl ClipboardKeys {
    /// Must run every frame before anything consumes events, dialogs open or
    /// not, so the latches see every press and release.
    pub(crate) fn observe(&mut self, ctx: &egui::Context) {
        self.copy = false;
        self.paste = false;
        ctx.input(|i| {
            if i.modifiers.command {
                self.command_recent = true;
            }
            for event in &i.events {
                match event {
                    // The Ctrl held so far was for this shortcut: a V release
                    // with no press seen needs Ctrl again to count as Ctrl+V
                    egui::Event::Copy => {
                        self.copy |= !self.copy_latched;
                        self.copy_latched = true;
                        self.command_recent = false;
                    }
                    egui::Event::Cut => self.command_recent = false,
                    egui::Event::Paste(_) => {
                        self.paste |= !self.paste_latched;
                        self.paste_latched = true;
                    }
                    egui::Event::Key { key, pressed: true, modifiers, .. } => {
                        if *key == egui::Key::V {
                            self.v_press_seen = true;
                        }
                        if modifiers.command {
                            self.command_recent = true;
                        }
                    }
                    egui::Event::Key { key: egui::Key::V, pressed: false, modifiers, .. } => {
                        let swallowed = !self.v_press_seen && !self.paste_latched;
                        if swallowed && (modifiers.command || self.command_recent) {
                            self.paste = true;
                        }
                        self.v_press_seen = false;
                        self.paste_latched = false;
                        self.command_recent = modifiers.command;
                    }
                    egui::Event::Key { key: egui::Key::Paste, pressed: false, .. } => {
                        self.paste_latched = false;
                    }
                    egui::Event::Key { key: egui::Key::C | egui::Key::Copy, pressed: false, .. } => {
                        self.copy_latched = false;
                    }
                    // Keys held across a focus change were pressed, or will be
                    // released, in another window: a V release whose press
                    // went elsewhere must not read as a swallowed Ctrl+V
                    egui::Event::WindowFocused(_) => {
                        self.v_press_seen = false;
                        self.copy_latched = false;
                        self.paste_latched = false;
                        self.command_recent = false;
                    }
                    _ => {}
                }
            }
        });
    }
}

/// Copy or move `sources` into `dest` in the background, asking before
/// overwriting. Shared by copy/move to the other panel and clipboard paste.
pub(crate) fn start_transfer(
    app: &mut F2App,
    ctx: &egui::Context,
    sources: Vec<PathBuf>,
    is_cut: bool,
    dest: PathBuf,
) {
    // Copying into the folder an item already is in would ask to overwrite
    // the item with itself (Ctrl+C, Ctrl+V in the same folder, or both panels
    // showing it). The operation refuses that too, also for the same folder
    // reached by another path; this is the early, clearer message
    let (in_place, sources): (Vec<PathBuf>, Vec<PathBuf>) = sources
        .into_iter()
        .partition(|s| s.parent() == Some(dest.as_path()));
    if !in_place.is_empty() {
        app.set_status_error(format!(
            "Skipped {} item(s): source and destination are the same folder",
            in_place.len()
        ));
    }
    if sources.is_empty() {
        return;
    }
    // Same-named items from different folders (search results) would land on
    // one name, the later replacing the earlier. The operation refuses that
    // per item too; this refuses the whole selection before anything moves
    if let Some(name) = file_ops::duplicate_name(&sources) {
        app.set_status_error(format!(
            "Cannot {} these into one folder: more than one selected item is named {name}",
            if is_cut { "move" } else { "copy" }
        ));
        return;
    }
    let conflicts = file_ops::check_conflicts(&sources, &dest);

    if conflicts.is_empty() {
        let op = if is_cut {
            OpKind::Move { sources, dest_dir: dest, overwrite: false }
        } else {
            OpKind::Copy { sources, dest_dir: dest, overwrite: false }
        };
        app.start_background_op(ctx, op);
    } else {
        let action = if is_cut {
            ConfirmAction::MoveOverwrite { sources, dest }
        } else {
            ConfirmAction::CopyOverwrite { sources, dest }
        };
        app.dialog.confirm = Some(ConfirmDialog {
            title: "Overwrite?".to_string(),
            message: format!(
                "The following files already exist:\n{}\n\nOverwrite?",
                format_name_list(&conflicts)
            ),
            action,
        });
    }
}

pub(crate) fn handle_keyboard(app: &mut F2App, ctx: &egui::Context) {
    // Don't handle keys when dialog is open or command mode
    if app.dialog.is_open() {
        return;
    }
    if app.command_mode {
        return;
    }
    if app.active_panel().filter_has_focus {
        return;
    }

    let kb = &app.keybindings;

    // Sort chord: s then n/e/s/d
    if app.sort_pending {
        // Wait for a key press event (ignore mouse/pointer events)
        let any_key = ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(e, egui::Event::Key { pressed: true, .. } | egui::Event::Text(_))
            })
        });
        if !any_key {
            return; // No input yet, keep waiting
        }
        app.sort_pending = false;
        let sort_key = ctx.input(|i| {
            if kb.is_action_pressed(Action::SortByName, i) {
                Some(crate::sort::SortKey::Name)
            } else if kb.is_action_pressed(Action::SortByExtension, i) {
                Some(crate::sort::SortKey::Extension)
            } else if kb.is_action_pressed(Action::SortBySize, i) {
                Some(crate::sort::SortKey::Size)
            } else if kb.is_action_pressed(Action::SortByDate, i) {
                Some(crate::sort::SortKey::Date)
            } else {
                None // Unrecognized key cancels sort mode
            }
        });
        if let Some(key) = sort_key {
            app.active_panel_mut().set_sort(key);
        }
        return;
    }
    // SortMode: enter sort pending mode, skip all other handlers this frame
    if ctx.input(|i| kb.is_action_pressed(Action::SortMode, i)) {
        app.sort_pending = true;
        return;
    }

    // Read all actions for this frame in a single ctx.input() call
    let actions = ctx.input(|i| ActionFlags {
        switch_panel: kb.is_action_pressed(Action::SwitchPanel, i),
        cursor_down: kb.is_action_pressed(Action::CursorDown, i),
        cursor_up: kb.is_action_pressed(Action::CursorUp, i),
        cursor_to_top: kb.is_action_pressed(Action::CursorToTop, i),
        cursor_to_bottom: kb.is_action_pressed(Action::CursorToBottom, i),
        page_up: kb.is_action_pressed(Action::PageUp, i),
        page_down: kb.is_action_pressed(Action::PageDown, i),
        toggle_select: kb.is_action_pressed(Action::ToggleSelect, i),
        toggle_select_up: kb.is_action_pressed(Action::ToggleSelectUp, i),
        toggle_select_all: kb.is_action_pressed(Action::ToggleSelectAll, i),
        open: kb.is_action_pressed(Action::Open, i),
        open_text_editor: kb.is_action_pressed(Action::OpenTextEditor, i),
        parent_dir: kb.is_action_pressed(Action::ParentDir, i),
        copy: kb.is_action_pressed(Action::Copy, i),
        move_: kb.is_action_pressed(Action::Move, i),
        delete: kb.is_action_pressed(Action::Delete, i),
        delete_permanent: kb.is_action_pressed(Action::DeletePermanent, i),
        open_recycle_bin: kb.is_action_pressed(Action::OpenRecycleBin, i),
        file_properties: kb.is_action_pressed(Action::FileProperties, i),
        context_menu: kb.is_action_pressed(Action::ContextMenu, i),
        zip_compress: kb.is_action_pressed(Action::ZipCompress, i),
        decompress: kb.is_action_pressed(Action::Decompress, i),
        decompress_direct: kb.is_action_pressed(Action::DecompressDirect, i),
        rename: kb.is_action_pressed(Action::Rename, i),
        new_directory: kb.is_action_pressed(Action::NewDirectory, i),
        new_file: kb.is_action_pressed(Action::NewFile, i),
        refresh: kb.is_action_pressed(Action::Refresh, i),
        quit: kb.is_action_pressed(Action::Quit, i),
        toggle_hidden: kb.is_action_pressed(Action::ToggleHidden, i),
        toggle_attributes: kb.is_action_pressed(Action::ToggleAttributes, i),
        toggle_split: kb.is_action_pressed(Action::ToggleSplit, i),
        toggle_preview: kb.is_action_pressed(Action::TogglePreview, i),
        sync_opposite_panel: kb.is_action_pressed(Action::SyncOppositePanel, i),
        copy_path_clipboard: kb.is_action_pressed(Action::CopyPathClipboard, i),
        show_help: kb.is_action_pressed(Action::ShowHelp, i),
        focus_filter: kb.is_action_pressed(Action::FocusFilter, i),
        recursive_search: kb.is_action_pressed(Action::RecursiveSearch, i),
        exit_recursive_search: kb.is_action_pressed(Action::ExitRecursiveSearch, i),
        drive_select: kb.is_action_pressed(Action::DriveSelect, i),
        registered_dirs: kb.is_action_pressed(Action::RegisteredDirs, i),
        register_dir: kb.is_action_pressed(Action::RegisterDir, i),
        undo: kb.is_action_pressed(Action::Undo, i),
        redo: kb.is_action_pressed(Action::Redo, i),
        font_size_up: kb.is_action_pressed(Action::FontSizeUp, i),
        font_size_down: kb.is_action_pressed(Action::FontSizeDown, i),
        settings: kb.is_action_pressed(Action::Settings, i),
        command_mode: kb.is_action_pressed(Action::CommandMode, i),
        history_back: kb.is_action_pressed(Action::HistoryBack, i),
        history_forward: kb.is_action_pressed(Action::HistoryForward, i),
        history_list: kb.is_action_pressed(Action::HistoryList, i),
        new_tab: kb.is_action_pressed(Action::NewTab, i),
        close_tab: kb.is_action_pressed(Action::CloseTab, i),
        prev_tab: kb.is_action_pressed(Action::PrevTab, i),
        next_tab: kb.is_action_pressed(Action::NextTab, i),
    });

    handle_navigation(app, &actions);
    handle_file_operations(app, ctx, &actions);
    handle_edit_operations(app, &actions);
    handle_misc_keys(app, ctx, &actions);

    // Update preview on cursor move (including Space select which auto-advances cursor)
    if actions.cursor_down
        || actions.cursor_up
        || actions.page_up
        || actions.page_down
        || actions.cursor_to_top
        || actions.cursor_to_bottom
        || actions.toggle_select
        || actions.toggle_select_up
    {
        app.update_preview(ctx);
    }
}

struct ActionFlags {
    switch_panel: bool,
    cursor_down: bool,
    cursor_up: bool,
    cursor_to_top: bool,
    cursor_to_bottom: bool,
    page_up: bool,
    page_down: bool,
    toggle_select: bool,
    toggle_select_up: bool,
    toggle_select_all: bool,
    open: bool,
    open_text_editor: bool,
    parent_dir: bool,
    copy: bool,
    move_: bool,
    delete: bool,
    delete_permanent: bool,
    open_recycle_bin: bool,
    file_properties: bool,
    context_menu: bool,
    zip_compress: bool,
    decompress: bool,
    decompress_direct: bool,
    rename: bool,
    new_directory: bool,
    new_file: bool,
    refresh: bool,
    quit: bool,
    toggle_hidden: bool,
    toggle_attributes: bool,
    toggle_split: bool,
    toggle_preview: bool,
    sync_opposite_panel: bool,
    copy_path_clipboard: bool,
    show_help: bool,
    focus_filter: bool,
    recursive_search: bool,
    exit_recursive_search: bool,
    drive_select: bool,
    registered_dirs: bool,
    register_dir: bool,
    undo: bool,
    redo: bool,
    font_size_up: bool,
    font_size_down: bool,
    settings: bool,
    command_mode: bool,
    history_back: bool,
    history_forward: bool,
    history_list: bool,
    new_tab: bool,
    close_tab: bool,
    prev_tab: bool,
    next_tab: bool,
}

fn handle_navigation(app: &mut F2App, a: &ActionFlags) {
    // Switch panel
    if a.switch_panel {
        let tab = app.tab_mut();
        tab.active = match tab.active {
            ActivePanel::Left => ActivePanel::Right,
            ActivePanel::Right => ActivePanel::Left,
        };
    }

    // Navigation
    if a.cursor_down {
        app.active_panel_mut().move_cursor(1);
    }
    if a.cursor_up {
        app.active_panel_mut().move_cursor(-1);
    }
    if a.cursor_to_top {
        app.active_panel_mut().move_cursor_to_start();
    }
    if a.cursor_to_bottom {
        app.active_panel_mut().move_cursor_to_end();
    }
    if a.page_up {
        app.active_panel_mut().page_up(20);
    }
    if a.page_down {
        app.active_panel_mut().page_down(20);
    }

    // Toggle selection
    if a.toggle_select {
        app.active_panel_mut().toggle_select();
        app.active_panel_mut().move_cursor(1);
    }
    if a.toggle_select_up {
        app.active_panel_mut().toggle_select();
        app.active_panel_mut().move_cursor(-1);
    }

    // Toggle select all / deselect all
    if a.toggle_select_all {
        let panel = app.active_panel_mut();
        if panel.selected.is_empty() {
            panel.select_all();
        } else {
            panel.deselect_all();
        }
    }
}

/// Open a file with its default application.
#[cfg_attr(windows, allow(unused_variables))]
fn open_file(app: &mut F2App, path: &std::path::Path, name: &str) {
    #[cfg(windows)]
    open::that(path).ok();
    // `that` waits for xdg-open, which on desktops it does not know
    // (niri, sway, Hyprland) runs the application in the foreground:
    // the UI would freeze until the opened file is closed
    #[cfg(not(windows))]
    if let Err(e) = crate::shell::open_detached(path) {
        app.set_status_error(format!("Failed to open {name}: {e}"));
    }
}

fn opening_status(name: &str) -> String {
    format!("Opening {name}…")
}

/// Finish Enter on a symlink whose target was not known yet, once a
/// background stat() has found out whether `path` (listed in `dir`) is a
/// directory: enter or open it, unless the user has moved on meanwhile.
pub(crate) fn open_link(app: &mut F2App, ctx: &egui::Context, dir: PathBuf, path: PathBuf, is_dir: bool) {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if app.status_message == opening_status(&name) {
        app.set_status("");
    }
    let panel = app.active_panel();
    let still_on_it = !panel.is_loading
        && panel.current_dir == dir
        && panel.current_entry().is_some_and(|e| e.path == path);
    if !still_on_it {
        return;
    }
    // A dialog opened meanwhile acts on the folder it was opened in (New
    // File/New Directory read it when confirmed): do not move the panel away
    if app.dialog.is_open() {
        app.set_status_error(format!("{name} not opened: a dialog is open"));
        return;
    }
    if is_dir {
        app.active_panel_mut().navigate_to(path, ctx);
        app.save_config();
    } else {
        open_file(app, &path, &name);
    }
}

fn handle_file_operations(app: &mut F2App, ctx: &egui::Context, a: &ActionFlags) {
    // Open dir / execute file
    if a.open {
        if let Some(entry) = app.active_panel().current_entry().cloned() {
            if app.active_panel().recursive_filter {
                // In recursive search mode: navigate to file's parent directory
                if let Some(parent) = entry.path.parent() {
                    let parent = parent.to_path_buf();
                    let filename = entry
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string());
                    app.active_panel_mut().exit_recursive_search();
                    app.active_panel_mut().navigate_to(parent, ctx);
                    if let Some(name) = filename {
                        app.active_panel_mut().loading_old_name = Some(name);
                    }
                    app.save_config();
                }
            } else if entry.is_dir {
                let dir = entry.path.clone();
                app.active_panel_mut().navigate_to(dir, ctx);
                app.save_config();
            } else if !entry.resolved {
                // A symlink whose target has not been looked up yet (maybe
                // stuck on an unreachable mount): whether it is a directory
                // to enter is only known by stat()ing through it, which must
                // not happen on the UI thread
                app.set_status(opening_status(&entry.name));
                let dir = app.active_panel().current_dir.clone();
                app.spawn_ui_task(ctx, move || {
                    let is_dir = entry.path.is_dir();
                    Some(UiMessage::OpenLink { dir, path: entry.path, is_dir })
                });
            } else {
                open_file(app, &entry.path, &entry.name);
            }
        }
    }

    // Open with text editor
    if a.open_text_editor {
        if let Some(entry) = app.active_panel().current_entry() {
            if !entry.is_dir {
                #[cfg(windows)]
                crate::shell::open_with_text_editor(&entry.path);
                #[cfg(not(windows))]
                {
                    let path = entry.path.clone();
                    app.spawn_ui_task(ctx, move || {
                        crate::shell::open_with_text_editor(&path)
                            .err()
                            .map(|e| UiMessage::Error(format!("Open with text editor failed: {e}")))
                    });
                }
            }
        }
    }

    // Parent directory
    if a.parent_dir {
        if let Some(parent) = app.active_panel().current_dir.parent().map(|p| p.to_path_buf()) {
            app.active_panel_mut().navigate_to(parent, ctx);
            app.save_config();
        }
    }

    // History back/forward
    if a.history_back {
        app.active_panel_mut().go_back(ctx);
    }
    if a.history_forward {
        app.active_panel_mut().go_forward(ctx);
    }
    if a.history_list {
        let stack = &app.active_panel().back_stack;
        if !stack.is_empty() {
            // Don't call p.exists() here — it blocks the UI thread on network/WSL paths.
            // Navigation will handle non-existent paths gracefully.
            let entries: Vec<(std::path::PathBuf, bool)> = stack
                .iter()
                .rev()
                .map(|p| (p.clone(), true))
                .collect();
            app.dialog.history = Some(crate::dialog::HistoryDialog {
                entries,
                cursor: 0,
            });
        }
    }

    // Copy / move to opposite panel
    if a.copy {
        start_copy_or_move(app, ctx, false);
    }
    if a.move_ {
        start_copy_or_move(app, ctx, true);
    }

    // Ctrl+C / Ctrl+V: clipboard file operations
    let (evt_copy, evt_paste) = detect_ctrl_cv(app);

    // Consume egui clipboard events so they don't interfere
    ctx.input_mut(|i| {
        i.events.retain(|e| !matches!(e,
            egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_)
        ));
    });

    if evt_copy {
        let targets = app.active_panel().get_operation_targets();
        if !targets.is_empty() {
            let paths: Vec<PathBuf> = targets.iter().map(|t| t.path.clone()).collect();
            #[cfg(windows)]
            {
                crate::shell::copy_files_to_clipboard(&paths, false);
                app.set_status(format!("Copied {} item(s) to clipboard", paths.len()));
            }
            // Off the UI thread: publishing resolves every path (stat calls,
            // slow on network mounts) and talks to the display server
            #[cfg(not(windows))]
            {
                let has_symlink = targets.iter().any(|t| t.is_symlink);
                let total = paths.len();
                app.spawn_ui_task(ctx, move || {
                    Some(match crate::shell::copy_files_to_clipboard(&paths, false) {
                        Ok(n) if n < total => UiMessage::Error(format!(
                            "Copied {n} of {total} item(s) to clipboard: {} could not be resolved (broken symlinks?)",
                            total - n
                        )),
                        Ok(n) if has_symlink => UiMessage::Status(format!(
                            "Copied {n} item(s) to clipboard (other apps receive symlinks as their targets)"
                        )),
                        Ok(n) => UiMessage::Status(format!("Copied {n} item(s) to clipboard")),
                        Err(e) => UiMessage::Error(format!("Clipboard copy failed: {e}")),
                    })
                });
            }
        }
    }

    // Ctrl+V: paste files from clipboard
    if evt_paste {
        let dest = app.active_panel().current_dir.clone();
        #[cfg(windows)]
        if let Some((sources, is_cut)) = crate::shell::paste_files_from_clipboard() {
            start_transfer(app, ctx, sources, is_cut, dest);
        }
        // Off the UI thread: a clipboard read waits for the application that
        // owns the clipboard, up to seconds when it does not respond
        #[cfg(not(windows))]
        app.spawn_ui_task(ctx, move || {
            Some(match crate::shell::paste_files_from_clipboard() {
                Ok(Some((sources, is_cut))) => UiMessage::PasteFiles { sources, is_cut, dest },
                Ok(None) => UiMessage::Status("No files in clipboard".to_string()),
                Err(e) => UiMessage::Error(format!("Clipboard paste failed: {e}")),
            })
        });
    }

    // Delete (with confirmation)
    if a.delete {
        let targets = app.active_panel().get_operation_targets();
        // Items in the trash folder (open recycle bin) would be trashed again
        // under a new name, orphaning the record of their original location.
        // Compared lexically; `file_ops::delete_to_trash` checks exactly
        #[cfg(not(windows))]
        let in_trash = crate::shell::trash_files_dir()
            .is_some_and(|dir| targets.iter().any(|t| t.path.parent() == Some(dir.as_path())));
        #[cfg(windows)]
        let in_trash = false;
        if in_trash {
            app.set_status_error("Already in the trash: use Permanent delete to remove it");
        } else if !targets.is_empty() {
            let names: Vec<String> = targets.iter().map(|t| t.name.clone()).collect();
            let paths: Vec<PathBuf> = targets.iter().map(|t| t.path.clone()).collect();
            // Must match `file_ops::delete_to_trash`'s own branch, or the dialog
            // promises a recycle bin the delete will not use
            let is_network = paths.iter().any(|p| file_ops::is_network_path(p));
            let list = format_name_list(&names);
            let message = if is_network {
                format!(
                    "PERMANENTLY delete {} item(s)?\n{}\n\nNetwork path: recycle bin is not available.",
                    names.len(), list
                )
            } else {
                format!("Delete {} item(s)?\n{}", names.len(), list)
            };
            app.dialog.confirm = Some(ConfirmDialog {
                title: if is_network {
                    "Delete (permanent)".to_string()
                } else {
                    "Delete".to_string()
                },
                message,
                action: ConfirmAction::Delete(paths),
            });
        }
    }

    // Permanent delete (with confirmation)
    if a.delete_permanent {
        let targets = app.active_panel().get_operation_targets();
        if !targets.is_empty() {
            let names: Vec<String> = targets.iter().map(|t| t.name.clone()).collect();
            let paths: Vec<PathBuf> = targets.iter().map(|t| t.path.clone()).collect();
            let list = format_name_list(&names);
            app.dialog.confirm = Some(ConfirmDialog {
                title: "⚠ Permanent Delete".to_string(),
                message: format!(
                    "PERMANENTLY delete {} item(s)?\n{}\n\nThis cannot be undone!",
                    names.len(), list
                ),
                action: ConfirmAction::DeletePermanent(paths),
            });
        }
    }

    // Open recycle bin
    if a.open_recycle_bin {
        #[cfg(windows)]
        if std::process::Command::new("explorer.exe")
            .arg("shell:RecycleBinFolder")
            .spawn()
            .is_err()
        {
            app.set_status_error("Failed to open Recycle Bin");
        }
        // Browse the trash in the panel: its `files` directory holds the
        // trashed items under their original names
        #[cfg(not(windows))]
        match crate::shell::trash_files_dir() {
            Some(dir) => {
                app.active_panel_mut().navigate_to(dir, ctx);
                app.save_config();
            }
            None => app.set_status_error("Trash location unknown: $HOME is not set"),
        }
    }

    // File properties
    if a.file_properties {
        if let Some(entry) = app.active_panel().current_entry() {
            #[cfg(windows)]
            crate::shell::show_file_properties(&entry.path);
            #[cfg(not(windows))]
            {
                let path = entry.path.clone();
                app.spawn_ui_task(ctx, move || {
                    Some(UiMessage::Message {
                        title: "Properties".to_string(),
                        message: crate::shell::file_properties_text(&path),
                    })
                });
            }
        }
    }

    // Context menu
    if a.context_menu {
        #[cfg(windows)]
        if let Some(entry) = app.active_panel().current_entry().cloned() {
            crate::shell::show_context_menu(&entry.path);
            app.active_panel_mut().refresh();
        }
        // The Explorer context menu has no cross-desktop Linux counterpart
        #[cfg(not(windows))]
        app.set_status_error("Context menu is not available on Linux");
    }

    // Zip compress selected files
    if a.zip_compress {
        let targets = app.active_panel().get_operation_targets();
        if !targets.is_empty() {
            let sources: Vec<PathBuf> = targets.iter().map(|t| t.path.clone()).collect();
            let default_name = targets
                .first()
                .map(|t| {
                    PathBuf::from(&t.name)
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| t.name.clone())
                })
                .unwrap_or_else(|| "archive".to_string());
            app.dialog.input = Some(InputDialog {
                title: "Zip Compress".to_string(),
                value: default_name,
                action: InputAction::ZipCompress(sources),
                select_end: None,
            });
        }
    }

    // Decompress archive at cursor
    // u: .tar.gz/.tgz/.tar.xz/.txz → stream decompress (outer layer only → .tar)
    //    .zip/.tar → full extract
    // Alt+u: always full extract (tar+compression in one step)
    if a.decompress || a.decompress_direct {
        if let Some(entry) = app.active_panel().current_entry() {
            if !entry.is_dir {
                let name_lower = entry.name.to_lowercase();
                let ext_lower = entry
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_lowercase())
                    .unwrap_or_default();
                let dest = app.inactive_panel().current_dir.clone();
                let is_compressed_tar = name_lower.ends_with(".tar.gz")
                    || name_lower.ends_with(".tar.xz")
                    || ext_lower == "tgz"
                    || ext_lower == "txz";

                if ext_lower == "zip" {
                    let extract_name = entry.path.file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let extract_dir = dest.join(&extract_name);
                    if extract_dir.exists() {
                        app.dialog.confirm = Some(ConfirmDialog {
                            title: "Overwrite?".to_string(),
                            message: format!(
                                "\"{}\" already exists.\n\nOverwrite?",
                                extract_name
                            ),
                            action: ConfirmAction::ZipDecompressOverwrite {
                                zip_path: entry.path.clone(),
                                dest_dir: dest,
                            },
                        });
                    } else {
                        app.start_background_op(
                            ctx,
                            OpKind::ZipDecompress {
                                zip_path: entry.path.clone(),
                                dest_dir: dest,
                            },
                        );
                    }
                } else if is_compressed_tar && !a.decompress_direct {
                    // u on .tar.gz/.tgz/.tar.xz/.txz → decompress outer layer only → .tar
                    let output_name = crate::file_ops::stream_decompress_output_name(&entry.name);
                    let output_path = dest.join(&output_name);
                    if output_path.exists() {
                        app.dialog.confirm = Some(ConfirmDialog {
                            title: "Overwrite?".to_string(),
                            message: format!(
                                "\"{}\" already exists.\n\nOverwrite?",
                                output_name
                            ),
                            action: ConfirmAction::StreamDecompressOverwrite {
                                path: entry.path.clone(),
                                dest_dir: dest,
                            },
                        });
                    } else {
                        app.start_background_op(
                            ctx,
                            OpKind::StreamDecompress {
                                path: entry.path.clone(),
                                dest_dir: dest,
                            },
                        );
                    }
                } else if is_compressed_tar || ext_lower == "tar" {
                    // Alt+u on .tar.gz/.tgz/.tar.xz/.txz, or u on .tar → full tar extract
                    let extract_name = if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tar.xz") {
                        PathBuf::from(&entry.name)
                            .file_stem()
                            .and_then(|s| PathBuf::from(s).file_stem().map(|s2| s2.to_string_lossy().to_string()))
                            .unwrap_or_default()
                    } else {
                        entry.path.file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default()
                    };
                    let extract_dir = dest.join(&extract_name);
                    if extract_dir.exists() {
                        app.dialog.confirm = Some(ConfirmDialog {
                            title: "Overwrite?".to_string(),
                            message: format!(
                                "\"{}\" already exists.\n\nOverwrite?",
                                extract_name
                            ),
                            action: ConfirmAction::TarDecompressOverwrite {
                                tar_path: entry.path.clone(),
                                dest_dir: dest,
                            },
                        });
                    } else {
                        app.start_background_op(
                            ctx,
                            OpKind::TarDecompress {
                                tar_path: entry.path.clone(),
                                dest_dir: dest,
                            },
                        );
                    }
                }
            }
        }
    }
}

fn start_copy_or_move(app: &mut F2App, ctx: &egui::Context, is_move: bool) {
    let targets = app.active_panel().get_operation_targets();
    if targets.is_empty() {
        return;
    }
    let dest = app.inactive_panel().current_dir.clone();
    let sources: Vec<PathBuf> = targets.iter().map(|t| t.path.clone()).collect();
    start_transfer(app, ctx, sources, is_move, dest);
}

fn handle_edit_operations(app: &mut F2App, a: &ActionFlags) {
    // Rename
    if a.rename {
        if let Some(entry) = app.active_panel().current_entry() {
            let stem_len = if entry.is_dir {
                entry.name.chars().count()
            } else {
                std::path::Path::new(&entry.name)
                    .file_stem()
                    .map(|s| s.to_string_lossy().chars().count())
                    .unwrap_or(entry.name.chars().count())
            };
            app.dialog.input = Some(InputDialog {
                title: "Rename".to_string(),
                value: entry.name.clone(),
                action: InputAction::Rename(entry.path.clone()),
                select_end: Some(stem_len),
            });
        }
    }

    // New directory
    if a.new_directory {
        app.dialog.input = Some(InputDialog {
            title: "New Directory".to_string(),
            value: String::new(),
            action: InputAction::NewDirectory,
            select_end: None,
        });
    }

    // New file
    if a.new_file {
        app.dialog.input = Some(InputDialog {
            title: "New File".to_string(),
            value: String::new(),
            action: InputAction::NewFile,
            select_end: None,
        });
    }
}

fn handle_misc_keys(app: &mut F2App, ctx: &egui::Context, a: &ActionFlags) {
    // Refresh
    if a.refresh {
        app.active_panel_mut().refresh();
        app.set_status("Refreshed");
    }

    // Quit
    if a.quit {
        app.save_config();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    // Toggle hidden
    if a.toggle_hidden {
        let show = !app.active_panel().show_hidden;
        app.active_panel_mut().show_hidden = show;
        app.active_panel_mut().refresh();
    }

    // Toggle the permissions and owner columns
    if a.toggle_attributes {
        app.toggle_attributes(ctx);
    }

    // Panels side by side / one above the other
    if a.toggle_split {
        app.config.stacked_panels = !app.config.stacked_panels;
        app.config.save();
        // The lists scroll to their cursor by the height they were last drawn with
        ctx.request_repaint();
    }

    // Toggle preview mode
    if a.toggle_preview {
        if app.tab().preview_mode {
            app.tab_mut().preview_mode = false;
            app.clear_all_previews();
        } else {
            app.tab_mut().preview_mode = true;
            app.update_preview(ctx);
        }
    }

    // Sync opposite panel
    if a.sync_opposite_panel {
        let dir = app.active_panel().current_dir.clone();
        app.inactive_panel_mut().navigate_to(dir, ctx);
        app.set_status("Synced opposite panel");
        app.save_config();
    }

    // Copy file path to clipboard
    if a.copy_path_clipboard {
        if let Some(entry) = app.active_panel().current_entry() {
            let path_str = entry.path.to_string_lossy().to_string();
            // egui's own clipboard: native on Wayland (arboard needs XWayland
            // there), and it keeps serving the text after this call returns
            ctx.copy_text(path_str.clone());
            app.set_status(format!("Copied: {}", path_str));
        }
    }

    // Show help
    if a.show_help {
        app.dialog.message = Some(MessageDialog {
            title: "Keyboard Shortcuts".to_string(),
            message: app.keybindings.help_text(),
        });
    }

    // Focus filter
    if a.focus_filter {
        app.active_panel_mut().focus_filter = true;
    }

    // Recursive search toggle
    if a.recursive_search {
        let panel = app.active_panel_mut();
        if panel.recursive_filter {
            panel.exit_recursive_search();
            app.update_preview(ctx);
        } else {
            panel.recursive_filter = true;
            panel.focus_filter = true;
            panel.start_recursive_search(ctx);
        }
    }

    // Exit recursive search mode (when filter doesn't have focus)
    if a.exit_recursive_search && app.active_panel().recursive_filter {
        app.active_panel_mut().exit_recursive_search();
        app.update_preview(ctx);
    }

    // Drive selection
    if a.drive_select {
        // Show dialog immediately with cached drives, then refresh in background
        let cached_list = app.drives.lock().clone();
        let drives: Vec<(String, String)> = cached_list.iter().map(|name| {
            (name.clone(), String::new())
        }).collect();
        let drives_arc = Arc::new(parking_lot::Mutex::new(drives));
        app.dialog.drive = Some(DriveDialog { drives: Arc::clone(&drives_arc), cursor: 0 });
        // Re-enumerate drives and fetch space info in background
        let drives_cache = Arc::clone(&app.drives);
        let repaint_ctx = ctx.clone();
        std::thread::spawn(move || {
            use crate::file_ops::{get_drives, get_drive_space, format_size_human};
            let fresh_list = get_drives();
            // Update the app-level cache
            *drives_cache.lock() = fresh_list.clone();
            // Update dialog entries with fresh drive list
            {
                let mut dialog_drives = drives_arc.lock();
                *dialog_drives = fresh_list.iter().map(|name| (name.clone(), String::new())).collect();
            }
            repaint_ctx.request_repaint();
            // Fetch space info for each drive
            for (i, name) in fresh_list.iter().enumerate() {
                #[cfg(windows)]
                let root = if name.contains(':') && !name.starts_with("WSL:") {
                    format!("{}\\", name)
                } else {
                    continue;
                };
                #[cfg(not(windows))]
                let root = name.clone();
                if let Some((free, total)) = get_drive_space(&root) {
                    let used_pct = if total > 0 {
                        // FUSE and network filesystems may report more free than total
                        (total.saturating_sub(free) as f64 / total as f64 * 100.0) as u64
                    } else {
                        0
                    };
                    let space = format!("{} / {} ({}%)", format_size_human(free), format_size_human(total), used_pct);
                    drives_arc.lock()[i].1 = space;
                    repaint_ctx.request_repaint();
                }
            }
        });
    }

    // Registered directories
    if a.registered_dirs {
        app.dialog.registered_dir = Some(RegisteredDirDialog {
            dirs: app.config.registered_dirs.clone(),
            cursor: 0,
        });
    }

    // Register current directory
    if a.register_dir {
        let dir = app.active_panel().current_dir.clone();
        let default_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| dir.to_string_lossy().to_string());
        app.dialog.input = Some(InputDialog {
            title: "Register Directory".to_string(),
            value: default_name,
            action: InputAction::RegisterDirectory(dir),
            select_end: None,
        });
    }

    // Undo
    if a.undo {
        match app.undo_history.undo() {
            Ok(msg) => {
                app.set_status(msg);
                app.refresh_both_panels();
                app.update_preview(ctx);
            }
            Err(msg) => {
                app.set_status_error(msg);
            }
        }
    }

    // Redo
    if a.redo {
        match app.undo_history.redo() {
            Ok(msg) => {
                app.set_status(msg);
                app.refresh_both_panels();
                app.update_preview(ctx);
            }
            Err(msg) => {
                app.set_status_error(msg);
            }
        }
    }

    // Font size up/down
    if a.font_size_up || a.font_size_down {
        let current = app.config.font_size.unwrap_or(crate::app::DEFAULT_FONT_SIZE);
        let new_size = if a.font_size_up {
            (current + 1.0).min(40.0)
        } else {
            (current - 1.0).max(8.0)
        };
        app.config.font_size = Some(new_size);
        crate::app::apply_font_size(ctx, app.config.font_size);
        app.config.save();
        app.set_status(format!("Font size: {}", new_size));
    }

    // Settings
    if a.settings {
        let fonts = crate::dialog::enumerate_system_fonts();
        let current_font = app.config.font_path.as_ref()
            .and_then(|p| std::path::Path::new(p).file_stem().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "(Default)".to_string());
        app.dialog.settings = Some(SettingsDialog::new(fonts, current_font, &app.keybindings));
    }

    // Command mode
    if a.command_mode {
        app.command_mode = true;
        app.command_line.clear();
    }

    // Tab operations
    if a.new_tab {
        app.new_tab(ctx);
    }
    if a.close_tab {
        app.close_tab_at(app.active_tab);
    }
    if a.prev_tab {
        let new_idx = if app.active_tab == 0 {
            app.tabs.len() - 1
        } else {
            app.active_tab - 1
        };
        app.switch_to_tab(new_idx, ctx);
    }
    if a.next_tab {
        let new_idx = (app.active_tab + 1) % app.tabs.len();
        app.switch_to_tab(new_idx, ctx);
    }
}

#[cfg(all(test, not(windows)))]
mod clipboard_key_tests {
    use super::ClipboardKeys;
    use eframe::egui;

    fn key(key: egui::Key, pressed: bool, command: bool) -> egui::Event {
        let modifiers = if command { egui::Modifiers::COMMAND } else { egui::Modifiers::NONE };
        egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }
    }

    /// Feed one frame of events; returns (copy, paste) for that frame.
    fn frame(ctx: &egui::Context, keys: &mut ClipboardKeys, command: bool, events: Vec<egui::Event>) -> (bool, bool) {
        let modifiers = if command { egui::Modifiers::COMMAND } else { egui::Modifiers::NONE };
        let input = egui::RawInput { events, modifiers, ..Default::default() };
        let _ = ctx.run(input, |ctx| keys.observe(ctx));
        (keys.copy, keys.paste)
    }

    #[test]
    fn ctrl_v_without_text_fires_on_release() {
        // egui-winit swallows the press entirely when the clipboard has no text
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        assert_eq!(frame(&ctx, &mut keys, true, vec![]), (false, false));
        assert_eq!(frame(&ctx, &mut keys, true, vec![key(egui::Key::V, false, true)]), (false, true));
    }

    #[test]
    fn ctrl_released_before_v_still_pastes() {
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        frame(&ctx, &mut keys, true, vec![]); // Ctrl held, V press swallowed
        frame(&ctx, &mut keys, false, vec![]); // Ctrl released first
        assert_eq!(frame(&ctx, &mut keys, false, vec![key(egui::Key::V, false, false)]), (false, true));
    }

    #[test]
    fn paste_event_fires_once_despite_key_repeat() {
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        let paste = || egui::Event::Paste("text".into());
        assert_eq!(frame(&ctx, &mut keys, true, vec![paste()]), (false, true));
        assert_eq!(frame(&ctx, &mut keys, true, vec![paste()]), (false, false));
        // The release must not paste a second time
        assert_eq!(frame(&ctx, &mut keys, true, vec![key(egui::Key::V, false, true)]), (false, false));
        // The next Ctrl+V works again
        assert_eq!(frame(&ctx, &mut keys, true, vec![paste()]), (false, true));
    }

    #[test]
    fn plain_v_never_pastes() {
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        frame(&ctx, &mut keys, false, vec![key(egui::Key::V, true, false)]);
        assert_eq!(frame(&ctx, &mut keys, false, vec![key(egui::Key::V, false, false)]), (false, false));
        // Ctrl pressed while plain V is held: its press was seen, so no paste
        frame(&ctx, &mut keys, false, vec![key(egui::Key::V, true, false)]);
        assert_eq!(frame(&ctx, &mut keys, true, vec![key(egui::Key::V, false, true)]), (false, false));
    }

    #[test]
    fn stale_ctrl_does_not_turn_a_later_v_release_into_paste() {
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        frame(&ctx, &mut keys, true, vec![egui::Event::Copy]);
        frame(&ctx, &mut keys, false, vec![key(egui::Key::C, false, false)]);
        // Typing something without Ctrl clears the memory of Ctrl
        frame(&ctx, &mut keys, false, vec![key(egui::Key::J, true, false), key(egui::Key::J, false, false)]);
        assert_eq!(frame(&ctx, &mut keys, false, vec![key(egui::Key::V, false, false)]), (false, false));
    }

    #[test]
    fn release_of_another_key_does_not_paste_again() {
        // Rolling typing: J still held when Ctrl+V (with text on the clipboard) goes down
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        frame(&ctx, &mut keys, false, vec![key(egui::Key::J, true, false)]);
        assert_eq!(frame(&ctx, &mut keys, true, vec![egui::Event::Paste("text".into())]), (false, true));
        assert_eq!(frame(&ctx, &mut keys, true, vec![key(egui::Key::J, false, true)]), (false, false));
        assert_eq!(frame(&ctx, &mut keys, true, vec![key(egui::Key::V, false, true)]), (false, false));
    }

    #[test]
    fn key_pressed_before_v_release_does_not_lose_paste() {
        // Ctrl down, V down (swallowed), Ctrl up, J down, V up
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        frame(&ctx, &mut keys, true, vec![]);
        frame(&ctx, &mut keys, false, vec![]);
        frame(&ctx, &mut keys, false, vec![key(egui::Key::J, true, false)]);
        assert_eq!(frame(&ctx, &mut keys, false, vec![key(egui::Key::V, false, false)]), (false, true));
    }

    #[test]
    fn ctrl_used_for_copy_does_not_turn_a_stray_v_release_into_paste() {
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        frame(&ctx, &mut keys, true, vec![egui::Event::Copy]);
        frame(&ctx, &mut keys, false, vec![]);
        assert_eq!(frame(&ctx, &mut keys, false, vec![key(egui::Key::V, false, false)]), (false, false));
    }

    #[test]
    fn v_held_while_focus_changes_does_not_paste() {
        // Ctrl+V used in another window; focus comes back before V is released
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        frame(&ctx, &mut keys, true, vec![key(egui::Key::J, true, true)]);
        frame(&ctx, &mut keys, false, vec![egui::Event::WindowFocused(false)]);
        frame(&ctx, &mut keys, false, vec![egui::Event::WindowFocused(true)]);
        assert_eq!(frame(&ctx, &mut keys, false, vec![key(egui::Key::V, false, false)]), (false, false));
        // A Paste latched when focus went away does not block the next one
        assert_eq!(frame(&ctx, &mut keys, true, vec![egui::Event::Paste("t".into())]), (false, true));
        frame(&ctx, &mut keys, false, vec![egui::Event::WindowFocused(false)]);
        frame(&ctx, &mut keys, false, vec![egui::Event::WindowFocused(true)]);
        assert_eq!(frame(&ctx, &mut keys, true, vec![egui::Event::Paste("t".into())]), (false, true));
    }

    #[test]
    fn copy_fires_once_per_press() {
        let ctx = egui::Context::default();
        let mut keys = ClipboardKeys::default();
        assert_eq!(frame(&ctx, &mut keys, true, vec![egui::Event::Copy]), (true, false));
        assert_eq!(frame(&ctx, &mut keys, true, vec![egui::Event::Copy]), (false, false));
        frame(&ctx, &mut keys, true, vec![key(egui::Key::C, false, true)]);
        assert_eq!(frame(&ctx, &mut keys, true, vec![egui::Event::Copy]), (true, false));
    }
}

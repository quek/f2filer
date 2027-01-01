#![windows_subsystem = "windows"]

mod app;
mod config;
mod dialog;
mod dialog_handler;
#[cfg(windows)]
mod drag_drop;
#[cfg(windows)]
mod focus;
mod file_item;
mod file_ops;
mod keybind;
mod keyboard;
mod name_filter;
mod panel;
#[cfg(windows)]
mod shell;
// Same interface as the Windows shell integration, built on freedesktop conventions
#[cfg(not(windows))]
#[path = "shell_unix.rs"]
mod shell;
mod sort;
mod undo;
mod archive_viewer;
mod audio_viewer;
mod image_viewer;
mod video_viewer;
mod viewer;
#[cfg(not(windows))]
mod xdg;
#[cfg(target_os = "linux")]
mod drag_icon;
#[cfg(target_os = "linux")]
mod wayland_drag;

use app::F2App;
use config::Config;

fn load_icon() -> eframe::egui::IconData {
    let rgba = include_bytes!(concat!(env!("OUT_DIR"), "/f2filer_icon.rgba"));
    eframe::egui::IconData {
        rgba: rgba.to_vec(),
        width: 32,
        height: 32,
    }
}

fn main() -> eframe::Result<()> {
    let config = Config::load();

    let icon = load_icon();
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_min_inner_size([800.0, 400.0])
        .with_title("f2filer")
        // Wayland app_id / X11 WM_CLASS: lets the desktop match f2filer.desktop and its icon
        .with_app_id("f2filer")
        .with_icon(icon)
        .with_drag_and_drop(true);

    // Restore window size
    let width = config.window_width.unwrap_or(1200.0);
    let height = config.window_height.unwrap_or(700.0);
    viewport = viewport.with_inner_size([width, height]);

    // Restore window position
    if let (Some(x), Some(y)) = (config.window_x, config.window_y) {
        viewport = viewport.with_position([x, y]);
    }

    #[allow(unused_mut)] // only the Linux backend switch modifies it
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    // winit picks Wayland whenever WAYLAND_DISPLAY is set, and its Wayland
    // backend has no drag-and-drop: files dropped from other apps never
    // arrive. F2FILER_X11=1 runs through XWayland instead, where they do.
    // (Unsetting WAYLAND_DISPLAY would leak into every program f2filer opens.)
    #[cfg(target_os = "linux")]
    if std::env::var_os("F2FILER_X11").is_some_and(|v| v == "1") {
        options.event_loop_builder = Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            builder.with_x11();
        }));
    }

    eframe::run_native(
        "f2filer",
        options,
        Box::new(move |cc| Ok(Box::new(F2App::new(cc, config)))),
    )
}

//! Dragging files out of f2filer on Wayland.
//!
//! winit has no drag-source API, and a Wayland drag needs the serial of the
//! button press that began it, which winit receives but keeps to itself. So
//! this module is a second client of winit's own connection: it binds its own
//! `wl_seat` and `wl_pointer` on a separate event queue (the compositor sends
//! pointer events to every `wl_pointer` of the client, so it sees the same
//! presses, serials included) and starts the drag with its own data source on
//! winit's `wl_surface`.
//!
//! The queue is dispatched on its own thread, which reads the socket alongside
//! winit through libwayland's multi-reader protocol (prepare_read, poll, read).
//! The drop target asks for the data while the compositor holds the pointer,
//! often after f2filer's window has been hidden (another workspace); the UI
//! thread is then stalled in a buffer swap waiting for a frame callback that
//! will not come, so serving the data from UI frames would lose the drop.
//!
//! Only copying is offered: the receiving application copies the files itself,
//! and f2filer never deletes anything after a drop.
//!
//! A Wayland drag shows nothing by itself, so the drag carries an icon (a
//! label with the file's name, from `drag_icon`) that the compositor moves
//! with the cursor, and sets the cursor to copy while the window under it
//! takes the files, as the protocol asks of a source on
//! `wl_data_source.action`. Only compositors that let the source set the
//! cursor during its drag show that (smithay's: niri); others ignore the
//! request and draw their own.

use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;

use parking_lot::Mutex;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use rustix::event::{PollFd, PollFlags};
use wayland_client::backend::{Backend, ObjectId, WaylandError};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;

use crate::drag_icon::IconImage;

const URI_LIST: &str = "text/uri-list";
/// `BTN_LEFT` from linux/input-event-codes.h
const BTN_LEFT: u32 = 0x110;
/// Where the icon's top-left corner sits from the cursor's hotspot, in
/// logical pixels: below and right of the arrow, clear of the copy badge a
/// 24 px cursor draws there.
const ICON_OFFSET: (i32, i32) = (20, 20);

/// What the app must do about the drag, from [`DragSource::take_events`].
#[derive(Debug, PartialEq)]
pub enum DragEvent {
    /// The compositor has the pointer (or the drag ended without the window
    /// seeing the button go up): end egui's press, or egui keeps the button
    /// held and the next pointer motion over the window drags again.
    ReleasePointer,
    /// The compositor did not start the drag: the button went up over
    /// f2filer's own window.
    Rejected,
}

pub struct DragSource {
    /// Shared with the dispatch thread, which handles every event.
    state: Arc<Mutex<State>>,
    qh: QueueHandle<State>,
    conn: Connection,
    /// winit's window surface, the origin of every drag.
    surface: WlSurface,
    /// Closing this end wakes the dispatch thread to exit.
    stop: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    manager: Option<WlDataDeviceManager>,
    device: Option<WlDataDevice>,
    /// For the drag icon's surface and buffer.
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    /// For the drag's cursor; absent if the compositor lacks cursor-shape-v1.
    cursor_shape: Option<WpCursorShapeManagerV1>,
    cursor_device: Option<WpCursorShapeDeviceV1>,
    /// Serial of the latest pointer enter, which setting the cursor names
    /// (None until the pointer first enters after this client bound it).
    enter_serial: Option<u32>,
    /// Serial of the latest left-button press over the window.
    press_serial: Option<u32>,
    /// The left button is down, as far as the window has been told.
    button_down: bool,
    selection_offer: Option<WlDataOffer>,
    dnd_offer: Option<WlDataOffer>,
    drag: Option<ActiveDrag>,
    events: Vec<DragEvent>,
}

struct ActiveDrag {
    source: WlDataSource,
    icon: Option<DragIcon>,
    /// The compositor has taken the pointer for this drag.
    grabbed: bool,
    /// The window under the pointer takes the files (the compositor chose
    /// the copy action).
    accepted: bool,
}

impl ActiveDrag {
    fn destroy(self) {
        self.source.destroy();
        if let Some(icon) = self.icon {
            icon.surface.destroy();
            icon.buffer.destroy();
        }
    }
}

/// The surface the compositor moves with the cursor, and its one buffer.
struct DragIcon {
    surface: WlSurface,
    buffer: WlBuffer,
}

impl State {
    /// The drag from `source` is over (a superseded source's late events
    /// must not end the current drag).
    fn end_drag(&mut self, source: &WlDataSource, rejected: bool) {
        if self.drag.as_ref().is_none_or(|d| d.source != *source) {
            return;
        }
        let Some(drag) = self.drag.take() else { return };
        let grabbed = drag.grabbed;
        drag.destroy();
        if rejected {
            self.events.push(DragEvent::Rejected);
        } else if !grabbed {
            self.events.push(DragEvent::ReleasePointer);
        }
    }

    /// Set the cursor for the window under the drag: copy if it takes the
    /// files, the plain arrow if not. Not no-drop: the last cursor the drag
    /// set stays after it ends over no window (a gap between windows), since
    /// nothing enters to replace it and the source may no longer set it, so
    /// a cancelled drag would leave a no-drop cursor behind. Only once the
    /// compositor has the pointer (it resets the cursor as it takes it).
    fn show_drag_cursor(&self) {
        // The pointer sees no enter that came before it existed (the window
        // had the pointer when it was created): the press serial then, which
        // smithay does not check for the drag's own client
        let serial = self.enter_serial.or(self.press_serial);
        let (Some(device), Some(serial), Some(drag)) = (&self.cursor_device, serial, &self.drag) else {
            return;
        };
        if drag.grabbed {
            device.set_shape(serial, if drag.accepted { Shape::Copy } else { Shape::Default });
        }
    }

    /// Get the cursor-shape device for the pointer, once both exist.
    fn attach_cursor_device(&mut self, qh: &QueueHandle<Self>) {
        if let (Some(manager), Some(pointer), None) = (&self.cursor_shape, &self.pointer, &self.cursor_device) {
            self.cursor_device = Some(manager.get_pointer(pointer, qh, ()));
        }
    }

    /// The icon for `image`, ready to name in `start_drag`; None if the
    /// compositor cannot show it.
    fn create_icon(&self, qh: &QueueHandle<Self>, image: &IconImage) -> Option<DragIcon> {
        let (Some(compositor), Some(shm)) = (&self.compositor, &self.shm) else {
            return None;
        };
        // set_buffer_scale arrived in version 3
        if image.scale != 1 && compositor.version() < 3 {
            return None;
        }
        let buffer = shm_buffer(shm, qh, image).ok()?;
        Some(DragIcon { surface: compositor.create_surface(qh, ()), buffer })
    }
}

/// Show `image` on the icon. Called after `start_drag` has made the surface
/// the drag's icon: the compositor takes the offset from the icon's commits
/// (niri reads it only once the surface is its drag icon).
fn show_icon(icon: &DragIcon, image: &IconImage) {
    let surface = &icon.surface;
    if image.scale != 1 {
        surface.set_buffer_scale(image.scale);
    }
    let (dx, dy) = ICON_OFFSET;
    // Version 5 moved the offset from attach to its own request
    if surface.version() >= 5 {
        surface.offset(dx, dy);
        surface.attach(Some(&icon.buffer), 0, 0);
    } else {
        surface.attach(Some(&icon.buffer), dx, dy);
    }
    surface.damage(0, 0, image.width / image.scale, image.height / image.scale);
    surface.commit();
}

/// A `wl_shm` buffer holding `image`.
fn shm_buffer(shm: &WlShm, qh: &QueueHandle<State>, image: &IconImage) -> std::io::Result<WlBuffer> {
    let size = i32::try_from(image.pixels.len()).map_err(|_| std::io::Error::other("drag icon too large"))?;
    let fd = rustix::fs::memfd_create("f2filer-drag-icon", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = std::fs::File::from(fd);
    file.write_all(&image.pixels)?;
    // The compositor maps its own copy of the fd: ours can close
    let pool = shm.create_pool(file.as_fd(), size, qh, ());
    let buffer =
        pool.create_buffer(0, image.width, image.height, image.width * 4, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok(buffer)
}

impl DragSource {
    /// Attach to winit's Wayland connection. `wake_ui` is called (from the
    /// dispatch thread) when [`take_events`](Self::take_events) has something.
    /// `None` when the window is not a Wayland window (X11 session, or
    /// `F2FILER_X11=1`).
    pub fn new(
        display: RawDisplayHandle,
        window: RawWindowHandle,
        wake_ui: impl Fn() + Send + 'static,
    ) -> Option<Result<Self, String>> {
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(window)) = (display, window)
        else {
            return None;
        };
        // Safety: both pointers come from winit's live window. eframe drops the
        // app (and so this connection, after joining the dispatch thread) while
        // the event loop, which owns the display, still runs; the surface lives
        // as long as the window.
        let attached = unsafe {
            let backend = Backend::from_foreign_display(display.display.as_ptr().cast());
            let conn = Connection::from_backend(backend);
            ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast())
                .map_err(|_| "the window handle is not a wl_surface".to_string())
                .and_then(|id| {
                    WlSurface::from_id(&conn, id).map_err(|_| "the window surface is gone".to_string())
                })
                .map(|surface| (conn, surface))
        };
        Some(attached.and_then(|(conn, surface)| {
            let (stop, stopped) = UnixStream::pair().map_err(|e| e.to_string())?;
            let queue = conn.new_event_queue();
            let qh = queue.handle();
            // The globals arrive on the dispatch thread; nothing here waits on the compositor
            conn.display().get_registry(&qh, ());
            let _ = conn.flush();
            let state = Arc::new(Mutex::new(State::default()));
            let shared = Arc::clone(&state);
            let thread = std::thread::Builder::new()
                .name("wayland-drag".to_string())
                .spawn(move || dispatch_loop(queue, &shared, &stopped, &wake_ui))
                .map_err(|e| e.to_string())?;
            Ok(Self { state, qh, conn, surface, stop: Some(stop), thread: Some(thread) })
        }))
    }

    /// What happened since the last call; call once per frame.
    pub fn take_events(&self) -> Vec<DragEvent> {
        std::mem::take(&mut self.state.lock().events)
    }

    /// Start dragging `paths` (absolute) out of the window, with `icon`
    /// following the cursor. Must be called while the left button that began
    /// the drag is still held.
    pub fn start(&self, paths: &[PathBuf], icon: Option<&IconImage>) -> Result<(), String> {
        // Held throughout, so the dispatch thread cannot see this source's
        // events before the drag is recorded
        let mut state = self.state.lock();
        let (Some(manager), Some(device)) = (&state.manager, &state.device) else {
            return Err("the compositor offers no drag-and-drop".to_string());
        };
        // The left button is not down: released already (pressed, moved and
        // released within one frame), or the drag was begun with another
        // button or by touch. The compositor would ignore the request, and
        // nothing would ever end the drag.
        if !state.button_down {
            return Ok(());
        }
        let Some(serial) = state.press_serial else {
            return Ok(());
        };
        let payload: Arc<[u8]> = uri_list(paths).into();
        let source = manager.create_data_source(&self.qh, payload);
        source.offer(URI_LIST.to_string());
        // Version 3 added actions; without one a v3 drag offers nothing to accept
        if manager.version() >= 3 {
            source.set_actions(DndAction::Copy);
        }
        let icon = icon.and_then(|image| Some((state.create_icon(&self.qh, image)?, image)));
        device.start_drag(Some(&source), &self.surface, icon.as_ref().map(|(i, _)| &i.surface), serial);
        if let Some((icon, image)) = &icon {
            show_icon(icon, image);
        }
        let icon = icon.map(|(icon, _)| icon);
        // A drag the compositor never answered (it ignored the request):
        // forget it, the new press supersedes it
        if let Some(old) = state.drag.replace(ActiveDrag { source, icon, grabbed: false, accepted: false }) {
            old.destroy();
        }
        match self.conn.flush() {
            // The requests stay queued; the next flush (here or winit's) sends them
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(format!("Wayland connection error: {e}")),
            Ok(()) => Ok(()),
        }
    }
}

impl Drop for DragSource {
    fn drop(&mut self) {
        // Closing our end of the pair wakes the thread's poll
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Dispatch the drag source's queue until `stopped` signals or the connection
/// dies. Reads the socket with winit through libwayland's reader protocol:
/// while this thread holds a prepared read, other readers wait for it, so it
/// must poll right away and then read or cancel (drop the guard).
fn dispatch_loop(
    mut queue: EventQueue<State>,
    state: &Mutex<State>,
    stopped: &UnixStream,
    wake_ui: &dyn Fn(),
) {
    loop {
        {
            let mut state = state.lock();
            // An error is a dead connection (protocol errors are fatal to the
            // whole client), which ends winit's event loop too
            if queue.dispatch_pending(&mut state).is_err() {
                return;
            }
            if !state.events.is_empty() {
                wake_ui();
            }
        }
        let _ = queue.flush();
        // None: events arrived (read by winit) since dispatching; go again
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let (socket_ready, stop) = {
            let mut fds = [
                PollFd::from_borrowed_fd(guard.connection_fd(), PollFlags::IN),
                PollFd::new(stopped, PollFlags::IN),
            ];
            match rustix::event::poll(&mut fds, None) {
                Ok(_) => (!fds[0].revents().is_empty(), !fds[1].revents().is_empty()),
                Err(rustix::io::Errno::INTR) => (false, false),
                Err(_) => (false, true),
            }
        };
        if stop {
            return;
        }
        if socket_ready {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
        }
        // Not ready (interrupted): dropping the guard cancels the read
    }
}

/// Write the uri-list into the pipe the drop target gave us.
fn write_payload(fd: OwnedFd, payload: &[u8]) -> std::io::Result<()> {
    // The receiver creates the pipe, and some make the write end non-blocking
    // (wlroots' XWayland bridge): write_all would then stop at the first full
    // pipe (64 KiB) and the target would get a list cut short
    let flags = rustix::fs::fcntl_getfl(&fd)?;
    rustix::fs::fcntl_setfl(&fd, flags - rustix::fs::OFlags::NONBLOCK)?;
    std::fs::File::from(fd).write_all(payload)
}

/// `text/uri-list` for `paths`: `file://` URIs, percent-encoded byte by byte
/// (Linux paths need not be UTF-8), CRLF-terminated as RFC 2483 asks.
fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(b"file://");
        for &b in path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                out.push(b);
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, version } = event else {
            return;
        };
        match interface.as_str() {
            // The first seat: desktops have one
            "wl_seat" if state.seat.is_none() => {
                state.seat = Some(registry.bind(name, version.min(5), qh, ()));
            }
            "wl_data_device_manager" if state.manager.is_none() => {
                state.manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            "wl_compositor" if state.compositor.is_none() => {
                state.compositor = Some(registry.bind(name, version.min(5), qh, ()));
            }
            "wl_shm" if state.shm.is_none() => {
                state.shm = Some(registry.bind(name, 1, qh, ()));
            }
            "wp_cursor_shape_manager_v1" if state.cursor_shape.is_none() => {
                state.cursor_shape = Some(registry.bind(name, 1, qh, ()));
                state.attach_cursor_device(qh);
            }
            _ => return,
        }
        if let (Some(seat), Some(manager), None) = (&state.seat, &state.manager, &state.device) {
            state.device = Some(manager.get_data_device(seat, qh, ()));
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event else {
            return;
        };
        let has_pointer = caps.contains(wl_seat::Capability::Pointer);
        if has_pointer && state.pointer.is_none() {
            state.pointer = Some(seat.get_pointer(qh, ()));
            state.attach_cursor_device(qh);
        } else if !has_pointer && let Some(pointer) = state.pointer.take() {
            if let Some(device) = state.cursor_device.take() {
                device.destroy();
            }
            if pointer.version() >= 3 {
                pointer.release();
            }
            state.enter_serial = None;
            state.press_serial = None;
            state.button_down = false;
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button { serial, button: BTN_LEFT, state: WEnum::Value(pressed), .. } => {
                match pressed {
                    wl_pointer::ButtonState::Pressed => {
                        state.press_serial = Some(serial);
                        state.button_down = true;
                    }
                    wl_pointer::ButtonState::Released => {
                        state.button_down = false;
                        // Had the compositor started the drag, the release
                        // would have gone to it, not to the window
                        if let Some(drag) = state.drag.as_ref().filter(|d| !d.grabbed) {
                            let source = drag.source.clone();
                            state.end_drag(&source, true);
                        }
                    }
                    _ => {}
                }
            }
            // With the button held the pointer stays with the window (implicit
            // grab), so leaving it now means the compositor's drag took it.
            // Whatever is held, the window will not see it released: forget
            // it, or a later drag begun with another button or by touch would
            // reuse this press's serial.
            wl_pointer::Event::Leave { .. } => {
                state.button_down = false;
                if let Some(drag) = state.drag.as_mut().filter(|d| !d.grabbed) {
                    drag.grabbed = true;
                    state.events.push(DragEvent::ReleasePointer);
                    state.show_drag_cursor();
                }
            }
            wl_pointer::Event::Enter { serial, .. } => state.enter_serial = Some(serial),
            _ => {}
        }
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: <WlDataDeviceManager as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The device exists only to start drags, but the compositor also sends
        // it the clipboard and drags passing over the window, each with a new
        // offer object. Destroy them as soon as they are superseded so they do
        // not pile up for the life of the app.
        match event {
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.selection_offer, id) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Enter { id, .. } => {
                if let Some(old) = std::mem::replace(&mut state.dnd_offer, id) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
                if let Some(old) = state.dnd_offer.take() {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        _: <WlDataOffer as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataSource, Arc<[u8]>> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        payload: &Arc<[u8]>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                if mime_type == URI_LIST {
                    // A pipe the receiver reads at its own pace: do not block
                    // dispatching on it. A failure (the receiver closed the
                    // pipe early) is the receiver's to report.
                    let payload = Arc::clone(payload);
                    std::thread::spawn(move || {
                        let _ = write_payload(fd, &payload);
                    });
                }
                // Any other type was never offered; dropping fd closes it
            }
            // Dropped on an application that took the files, or cancelled
            // (Escape, or dropped where nothing accepted them). A copy
            // changes nothing here; folders on screen refresh on their own.
            wl_data_source::Event::DndFinished | wl_data_source::Event::Cancelled => {
                state.end_drag(source, false);
            }
            // The window under the pointer changed, or changed its mind
            wl_data_source::Event::Action { dnd_action } => {
                if let Some(drag) = state.drag.as_mut().filter(|d| d.source == *source) {
                    drag.accepted = matches!(dnd_action, WEnum::Value(a) if a.contains(DndAction::Copy));
                    state.show_drag_cursor();
                }
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: WlCompositor);
wayland_client::delegate_noop!(State: WlShmPool);
wayland_client::delegate_noop!(State: WpCursorShapeManagerV1);
wayland_client::delegate_noop!(State: WpCursorShapeDeviceV1);
// Formats (argb8888 is always there), buffer releases (the one buffer lives
// as long as the drag), the icon surface's outputs and scale
wayland_client::delegate_noop!(State: ignore WlShm);
wayland_client::delegate_noop!(State: ignore WlBuffer);
wayland_client::delegate_noop!(State: ignore WlSurface);

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn payload_survives_a_non_blocking_pipe() {
        // Bigger than a pipe buffer (64 KiB), so a non-blocking write end
        // fills up before the reader starts
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let (mut reader, writer) = std::io::pipe().unwrap();
        let writer = OwnedFd::from(writer);
        let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
        rustix::fs::fcntl_setfl(&writer, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
        let expected = payload.clone();
        let writing = std::thread::spawn(move || write_payload(writer, &payload));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut received = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut received).unwrap();
        writing.join().unwrap().unwrap();
        assert_eq!(received.len(), expected.len());
        assert!(received == expected);
    }

    #[test]
    fn uri_list_encodes_bytes_and_uses_crlf() {
        let paths = [
            PathBuf::from("/home/u/a b/日本.txt"),
            PathBuf::from("/tmp/100%#?.txt"),
            PathBuf::from(OsStr::from_bytes(b"/tmp/\xff\nx")),
        ];
        assert_eq!(
            String::from_utf8(uri_list(&paths)).unwrap(),
            "file:///home/u/a%20b/%E6%97%A5%E6%9C%AC.txt\r\n\
             file:///tmp/100%25%23%3F.txt\r\n\
             file:///tmp/%FF%0Ax\r\n"
        );
    }
}

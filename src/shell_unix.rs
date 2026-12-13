//! Linux (freedesktop) counterparts of the Windows shell integration in `shell.rs`.
//!
//! Windows-only concepts with no Linux equivalent (the Explorer context menu,
//! the shell properties sheet) are handled at the call sites instead.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use parking_lot::Mutex;

use crate::xdg;

// ---------------------------------------------------------------------------
// File clipboard
// ---------------------------------------------------------------------------

/// The MIME type f2filer publishes beside `text/uri-list` on Wayland: the
/// paths as they were selected (symlinks unresolved, names in any encoding),
/// as a `text/uri-list`. Its presence proves the clipboard holds an f2filer
/// copy; matching the contents of the uri-list could not.
#[cfg(target_os = "linux")]
const OWN_LIST_MIME: &str = "application/x-f2filer-file-list";

/// What f2filer itself last put on the clipboard through arboard (X11).
#[derive(Clone)]
struct Published {
    /// The paths as selected: symlinks unresolved, names in any encoding
    originals: Vec<PathBuf>,
    /// What arboard publishes for them: each path canonicalized
    canonical: Vec<PathBuf>,
}

impl Published {
    /// arboard publishes each path canonicalized and drops, without telling,
    /// any it cannot resolve (a dangling symlink, a file deleted meanwhile).
    fn resolve(paths: &[PathBuf]) -> Self {
        let (originals, canonical) = paths
            .iter()
            .filter_map(|p| Some((p.clone(), p.canonicalize().ok()?)))
            .unzip();
        Self { originals, canonical }
    }
}

struct SharedClipboard {
    handle: Option<arboard::Clipboard>,
    published: Option<Published>,
}

/// Run `f` with the process-wide clipboard handle and the record of what
/// f2filer published last.
///
/// arboard uses the Wayland data-control protocol where the compositor offers
/// it (niri, sway, KDE…) and X11 otherwise (GNOME through XWayland, X11
/// sessions). Its X11 backend serves the selection from a thread that lives
/// only as long as some `arboard::Clipboard` exists: dropping the last one hands
/// the data to a clipboard manager if one is running and otherwise discards it. A
/// handle created per copy would make the copied files vanish before anyone
/// could paste them, so one handle is kept for the lifetime of the process.
fn with_clipboard<T>(
    f: impl FnOnce(&mut arboard::Clipboard, &mut Option<Published>) -> Result<T, String>,
) -> Result<T, String> {
    static CLIPBOARD: Mutex<SharedClipboard> =
        Mutex::new(SharedClipboard { handle: None, published: None });
    let mut guard = CLIPBOARD.lock();
    let SharedClipboard { handle, published } = &mut *guard;
    let clipboard = match handle {
        Some(clipboard) => clipboard,
        slot @ None => slot.insert(
            arboard::Clipboard::new().map_err(|e| format!("Clipboard unavailable: {e}"))?,
        ),
    };
    f(clipboard, published)
}

/// Put file paths on the clipboard as `text/uri-list`, which file managers and
/// browsers accept for paste.
///
/// `text/uri-list` carries no cut flag (only GNOME's `x-special/gnome-copied-files`
/// does, and arboard cannot publish it), so receivers always treat it as a copy.
/// Other applications receive symlinks as their targets (the list holds every
/// path canonicalized, as arboard publishes it); f2filer's own paste gets the
/// paths as they were copied.
///
/// Returns how many paths were published (see `Published::resolve`).
pub fn copy_files_to_clipboard(paths: &[PathBuf], _is_cut: bool) -> Result<usize, String> {
    // Take the clipboard before resolving anything (slow on a network mount):
    // a Ctrl+V pressed meanwhile waits for this copy instead of reading the
    // previous clipboard
    with_clipboard(|clipboard, published| {
        let record = Published::resolve(paths);
        if record.canonical.is_empty() {
            return Err("none of the items can be resolved (broken symlinks?)".to_string());
        }
        let count = record.canonical.len();
        #[cfg(target_os = "linux")]
        if publish_wayland(&record) {
            // The clipboard itself carries the paths as copied
            *published = None;
            return Ok(count);
        }
        clipboard.set().file_list(&record.canonical).map_err(|e| e.to_string())?;
        *published = Some(record);
        Ok(count)
    })
}

/// Publish the files through the Wayland data-control protocol the way
/// arboard does (it uses wl-clipboard-rs too), plus f2filer's own list under
/// `OWN_LIST_MIME`, which arboard cannot offer. False where that does not
/// work (no Wayland, or no data-control as on GNOME): arboard goes through
/// X11 there.
#[cfg(target_os = "linux")]
fn publish_wayland(record: &Published) -> bool {
    use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return false;
    }
    let source = |paths: &[PathBuf], mime: &str| MimeSource {
        source: Source::Bytes(uri_list(paths).into()),
        mime_type: MimeType::Specific(mime.to_string()),
    };
    let sources = vec![
        source(&record.canonical, "text/uri-list"),
        source(&record.originals, OWN_LIST_MIME),
    ];
    // Served from a thread of its own until another copy replaces it
    Options::new().copy_multi(sources).is_ok()
}

/// A `text/uri-list` (RFC 2483) of `paths`. Every byte but the unreserved
/// ones and `/` is percent-encoded: a name need not be UTF-8.
#[cfg(target_os = "linux")]
fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(b"file://");
        for &b in path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                out.push(b);
            } else {
                out.extend_from_slice(format!("%{b:02X}").as_bytes());
            }
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// How long a paste waits for the application owning the clipboard to hand
/// the data over.
const CLIPBOARD_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Read file paths from the clipboard's `text/uri-list`. Returns
/// (paths, is_cut), or None when the clipboard holds no file list; a
/// uri-list cannot express "cut", so is_cut is always false.
pub fn paste_files_from_clipboard() -> Result<Option<(Vec<PathBuf>, bool)>, String> {
    // Waits for a copy still in progress, so a paste sees the copies made
    // before it
    with_clipboard(|_, _| Ok(()))?;
    // The read itself must not hold the lock: it waits for the application
    // owning the clipboard, which on Wayland may never answer (a stopped or
    // hung process), and later copies must still work
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_clipboard_file_list());
    });
    let read = rx
        .recv_timeout(CLIPBOARD_READ_TIMEOUT)
        .map_err(|_| "the application holding the clipboard does not respond".to_string())??;
    let Some(list) = read else {
        return Ok(None);
    };
    let published = with_clipboard(|_, published| Ok(published.clone()))?;
    paste_list(list, published.as_ref()).map(|paths| Some((paths, false)))
}

/// A file list as read from the clipboard.
#[derive(Debug)]
enum ClipboardList {
    /// f2filer's own list (`OWN_LIST_MIME`): the paths as they were copied
    Own(Vec<PathBuf>),
    /// Another application's `text/uri-list`, read as raw bytes (Wayland)
    Foreign(Vec<PathBuf>),
    /// `text/uri-list` through arboard (X11): without the names that are not
    /// UTF-8, and with the `\r` of CRLF lines left on. `ours`: f2filer owns
    /// the clipboard (see `owns_x11_clipboard`)
    Arboard { paths: Vec<PathBuf>, ours: bool },
}

/// The files to paste for the list read from the clipboard. `published`:
/// what f2filer last published through arboard.
fn paste_list(list: ClipboardList, published: Option<&Published>) -> Result<Vec<PathBuf>, String> {
    let (read, utf8_only) = match list {
        ClipboardList::Own(paths) | ClipboardList::Foreign(paths) => (paths, false),
        ClipboardList::Arboard { paths, ours } => {
            // f2filer's own copy comes back canonicalized, which would turn a
            // symlink into a copy of its target, and without the names that
            // are not UTF-8: use the paths as they were copied. Only when the
            // clipboard is still f2filer's: another application's list may
            // name the same files, or read as empty like a list of names
            // that are not UTF-8
            if ours && let Some(published) = published {
                return Ok(published.originals.clone());
            }
            // What arboard read still needs the cleanup it does not do
            // (`parse_uri_list` has done it)
            (paths.into_iter().map(strip_trailing_cr).collect(), true)
        }
    };
    let paths: Vec<PathBuf> = read
        .into_iter()
        // arboard only strips a bare `file://`; `file://host/path` would come
        // back relative, and must never be resolved against the current dir
        .filter(|p| p.is_absolute())
        .collect();
    if paths.is_empty() {
        return Err(if utf8_only {
            "the clipboard's file list has no local file f2filer can read (names that are not UTF-8 cannot be read through X11)"
        } else {
            "the clipboard's file list has no local file"
        }
        .to_string());
    }
    Ok(paths)
}

/// The clipboard's file list. None: the clipboard holds no file list.
fn read_clipboard_file_list() -> Result<Option<ClipboardList>, String> {
    #[cfg(target_os = "linux")]
    if let Some(read) = read_wayland_file_list() {
        return read;
    }
    // The list read is the one f2filer published if f2filer owned the
    // clipboard both before and after reading it (another application can
    // take it in between)
    let owned_before = owns_x11_clipboard();
    // A handle of its own, so the shared one stays free for copies. On X11 it
    // shares arboard's connection with the shared handle (which exists by
    // now), so dropping it does not end the selection
    let mut clipboard =
        arboard::Clipboard::new().map_err(|e| format!("Clipboard unavailable: {e}"))?;
    match clipboard.get().file_list() {
        Ok(paths) => {
            let ours = owned_before && owns_x11_clipboard();
            Ok(Some(ClipboardList::Arboard { paths, ours }))
        }
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether this process owns the X11 clipboard, which then holds what f2filer
/// published last: the client that created the selection owner's window has
/// f2filer's PID (X-Resource extension; arboard serves the selection from a
/// window of its own). False where that cannot be told, such as without
/// X-Resource: the clipboard is then pasted as read.
#[cfg(target_os = "linux")]
fn owns_x11_clipboard() -> bool {
    use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
    use x11rb::protocol::xproto::ConnectionExt as _;

    let owner_pid = || -> Option<u32> {
        let (conn, _) = x11rb::connect(None).ok()?;
        let clipboard = conn.intern_atom(true, b"CLIPBOARD").ok()?.reply().ok()?.atom;
        let owner = conn.get_selection_owner(clipboard).ok()?.reply().ok()?.owner;
        if owner == x11rb::NONE {
            return None;
        }
        let spec = ClientIdSpec { client: owner, mask: ClientIdMask::LOCAL_CLIENT_PID };
        let reply = conn.res_query_client_ids(&[spec]).ok()?.reply().ok()?;
        let id = reply.ids.into_iter().find(|id| id.spec.mask.contains(ClientIdMask::LOCAL_CLIENT_PID))?;
        id.value.first().copied()
    };
    owner_pid() == Some(std::process::id())
}

#[cfg(not(target_os = "linux"))]
fn owns_x11_clipboard() -> bool {
    false
}

/// The file list through the Wayland data-control protocol, as raw bytes:
/// f2filer's own list where the clipboard offers it, `text/uri-list`
/// otherwise. None where that does not work (no Wayland, or a compositor
/// without data-control such as GNOME): arboard goes through X11 there.
#[cfg(target_os = "linux")]
fn read_wayland_file_list() -> Option<Result<Option<ClipboardList>, String>> {
    std::env::var_os("WAYLAND_DISPLAY")?;
    match read_wayland_mime(OWN_LIST_MIME)? {
        Ok(Some(bytes)) => return Some(Ok(Some(ClipboardList::Own(parse_uri_list(&bytes))))),
        Ok(None) => {}
        Err(e) => return Some(Err(e)),
    }
    let read = read_wayland_mime("text/uri-list")?;
    Some(read.map(|bytes| bytes.map(|bytes| ClipboardList::Foreign(parse_uri_list(&bytes)))))
}

/// The clipboard's contents as `mime`: Ok(None) if the clipboard is empty or
/// does not offer that type.
#[cfg(target_os = "linux")]
fn read_wayland_mime(mime: &str) -> Option<Result<Option<Vec<u8>>, String>> {
    use std::io::Read;
    use wl_clipboard_rs::paste::{ClipboardType, Error, MimeType, Seat, get_contents};

    match get_contents(ClipboardType::Regular, Seat::Unspecified, MimeType::Specific(mime)) {
        Ok((mut pipe, _)) => {
            let mut bytes = Vec::new();
            Some(pipe.read_to_end(&mut bytes).map(|_| Some(bytes)).map_err(|e| e.to_string()))
        }
        Err(Error::ClipboardEmpty | Error::NoMimeType) => Some(Ok(None)),
        Err(_) => None,
    }
}

/// The local paths of a `text/uri-list` (RFC 2483), percent-decoded to raw
/// bytes: a file name need not be UTF-8.
fn parse_uri_list(list: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    list.split(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter_map(|line| line.strip_prefix(b"file://"))
        // An empty host or `localhost`; any other host is not a local file
        .filter_map(|rest| match rest.strip_prefix(b"localhost") {
            Some(path) if path.starts_with(b"/") => Some(path),
            _ => rest.starts_with(b"/").then_some(rest),
        })
        .map(percent_decode)
        .filter(|path| !path.contains(&0))
        .map(|path| PathBuf::from(OsString::from_vec(path)))
        .collect()
}

fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let hex = |b: Option<&u8>| b.and_then(|&b| (b as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// RFC 2483 terminates `text/uri-list` lines with CRLF (GTK and Qt both do),
/// but arboard splits on `\n` only and leaves the `\r` on every path.
fn strip_trailing_cr(path: PathBuf) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = path.into_os_string().into_vec();
    while bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    PathBuf::from(OsString::from_vec(bytes))
}

// ---------------------------------------------------------------------------
// Open with text editor
// ---------------------------------------------------------------------------

/// Open a file with the desktop's default application for `text/plain`,
/// whatever the file's own type is — the counterpart of the Windows `.txt`
/// association.
pub fn open_with_text_editor(path: &Path) -> Result<(), String> {
    // An entry whose Exec line cannot be used (see `expand_exec`) is passed
    // over for the next one, like an entry that is not installed
    let mut refused = None;
    let found = default_app_for_mime("text/plain", |desktop_file, entry| {
        expand_exec(&entry.exec, path)
            .map_err(|e| refused.get_or_insert_with(|| format!("{}: {e}", desktop_file.display())))
            .ok()
    });
    let Some((entry, argv)) = found else {
        return Err(refused
            .unwrap_or_else(|| "No installed application is set as the default for text/plain".to_string()));
    };
    let cwd = entry.working_dir.as_deref();
    if entry.terminal {
        spawn_in_terminal(&argv, cwd)
    } else {
        spawn_detached(&argv, cwd).map_err(|e| format!("{}: {e}", argv[0].to_string_lossy()))
    }
}

/// Resolve the default application for a MIME type per the XDG MIME
/// Applications spec: `[Default Applications]` in the mimeapps.list files
/// (desktop-specific ones first), then the `mimeinfo.cache` fallback. The
/// first installed entry `accept` takes wins, with what it returned.
fn default_app_for_mime<T>(
    mime: &str,
    accept: impl FnMut(&Path, &DesktopEntry) -> Option<T>,
) -> Option<(DesktopEntry, T)> {
    let desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(str::to_lowercase)
        .collect();

    let app_dirs: Vec<PathBuf> = application_dirs();
    let list_dirs: Vec<PathBuf> = xdg::config_home()
        .into_iter()
        .chain(xdg::config_dirs())
        .chain(app_dirs.iter().cloned())
        .collect();
    default_app_in(mime, &desktops, &list_dirs, &app_dirs, accept)
}

/// `default_app_for_mime` over explicit directories. The first ID in
/// precedence order whose entry is installed (see `installed_entry`) and
/// accepted wins.
fn default_app_in<T>(
    mime: &str,
    desktops: &[String],
    list_dirs: &[PathBuf],
    app_dirs: &[PathBuf],
    mut accept: impl FnMut(&Path, &DesktopEntry) -> Option<T>,
) -> Option<(DesktopEntry, T)> {
    let mut usable = |id: &String| {
        let (path, entry) = installed_entry(app_dirs, id)?;
        let accepted = accept(&path, &entry)?;
        Some((entry, accepted))
    };
    for dir in list_dirs {
        let names = desktops
            .iter()
            .map(|d| format!("{d}-mimeapps.list"))
            .chain(std::iter::once("mimeapps.list".to_string()));
        for name in names {
            let Ok(text) = fs::read_to_string(dir.join(name)) else {
                continue;
            };
            let ids = ini_list(&text, "Default Applications", mime);
            if let Some(found) = ids.iter().find_map(&mut usable) {
                return Some(found);
            }
        }
    }

    app_dirs.iter().find_map(|dir| {
        let text = fs::read_to_string(dir.join("mimeinfo.cache")).ok()?;
        ini_list(&text, "MIME Cache", mime).iter().find_map(&mut usable)
    })
}

/// The desktop entry for `id`, if it can be launched. Only the first file
/// found for an ID counts (a user's copy shadows the system one), and like
/// GLib this treats an entry as not installed when it is `Hidden` (deleted
/// by the user), has no `Exec`, or names a `TryExec` program that is missing.
fn installed_entry(app_dirs: &[PathBuf], id: &str) -> Option<(PathBuf, DesktopEntry)> {
    let path = find_desktop_file(app_dirs, id)?;
    let entry = DesktopEntry::parse(&fs::read_to_string(&path).ok()?)?;
    if entry.hidden {
        return None;
    }
    if let Some(program) = &entry.try_exec {
        let found = if Path::new(program).is_absolute() {
            is_executable_file(Path::new(program))
        } else {
            find_in_path(program).is_some()
        };
        if !found {
            return None;
        }
    }
    Some((path, entry))
}

/// `$XDG_DATA_HOME/applications` followed by each `$XDG_DATA_DIRS/applications`.
fn application_dirs() -> Vec<PathBuf> {
    xdg::data_home()
        .into_iter()
        .chain(xdg::data_dirs())
        .map(|d| d.join("applications"))
        .collect()
}

fn find_desktop_file(app_dirs: &[PathBuf], id: &str) -> Option<PathBuf> {
    // A desktop file ID is a file name, never a path
    if id.contains('/') || !id.ends_with(".desktop") {
        return None;
    }
    app_dirs.iter().map(|d| d.join(id)).find(|p| p.is_file())
}

/// Values of `key` in `[section]` of an INI-style file, split on `;`.
fn ini_list(text: &str, section: &str, key: &str) -> Vec<String> {
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_section = name == section;
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() == key {
            return v
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
    }
    Vec::new()
}

struct DesktopEntry {
    exec: String,
    terminal: bool,
    working_dir: Option<PathBuf>,
    hidden: bool,
    try_exec: Option<String>,
}

impl DesktopEntry {
    /// The `[Desktop Entry]` group of a .desktop file; None if it has no Exec.
    fn parse(text: &str) -> Option<Self> {
        let mut in_group = false;
        let mut exec = None;
        let mut terminal = false;
        let mut working_dir = None;
        let mut hidden = false;
        let mut try_exec = None;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_group = line == "[Desktop Entry]";
                continue;
            }
            if !in_group {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "Exec" => exec = Some(value.trim().to_string()),
                "Terminal" => terminal = value.trim() == "true",
                "Path" if !value.trim().is_empty() => {
                    working_dir = Some(PathBuf::from(value.trim()));
                }
                "Hidden" => hidden = value.trim() == "true",
                "TryExec" if !value.trim().is_empty() => {
                    try_exec = Some(unescape_string(value.trim()));
                }
                _ => {}
            }
        }
        Some(DesktopEntry {
            exec: exec?,
            terminal,
            working_dir,
            hidden,
            try_exec,
        })
    }
}

/// Turn a desktop entry `Exec` value into argv with `file` substituted for the
/// file field codes (`%f %F %u %U`). The error says why the line cannot be
/// used.
///
/// The spec wants each field code as an argument of its own, unquoted. A code
/// that is a whole argument, or the whole of a quoted part of one (`"%f"`,
/// `--file="%f"`), becomes the path as it is. In code a POSIX shell runs
/// (`sh -c "editor '%f'"`) the path never appears: the code refers to a
/// positional parameter that holds it (`shell_code`). Anywhere else a file
/// code inside quotes with other text (`xterm -e "vim %f"`) is typically code
/// for an interpreter f2filer cannot see, where no quoting of the path is
/// right whatever quotes the author wrote, so such a line is refused rather
/// than letting a file name run commands.
fn expand_exec(exec: &str, file: &Path) -> Result<Vec<OsString>, String> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let tokens = tokenize_exec(&unescape_string(exec)).ok_or("malformed Exec line")?;
    let code_at = shell_code_index(&tokens);
    let mut argv = Vec::new();
    let mut used_file = false;
    // Shell code that refers to the file, and its place in argv
    let mut shell = None;
    for (i, token) in tokens.iter().enumerate() {
        let text: String = token.iter().map(|(run, _)| run.as_str()).collect();
        if code_at == Some(i) && has_file_code(&text) {
            shell = Some((argv.len(), text));
            argv.push(OsString::new());
            continue;
        }
        // A field code standing alone, quoted or not
        match text.as_str() {
            "%f" | "%F" | "%u" | "%U" => {
                argv.push(file.as_os_str().to_owned());
                used_file = true;
                continue;
            }
            // Field codes that expand to nothing we can supply
            "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => continue,
            _ => {}
        }
        // Built as bytes: the path need not be UTF-8
        let mut arg = Vec::new();
        for (run, quoted) in token {
            if *quoted && has_file_code(run) && !matches!(run.as_str(), "%f" | "%F" | "%u" | "%U") {
                return Err(format!(
                    "the Exec line has a file field code inside quotes with other text ({run:?}), \
                     where a file name could run commands"
                ));
            }
            for piece in exec_pieces(run) {
                match piece {
                    ExecPiece::Char(c) => arg.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                    ExecPiece::FileCode => {
                        arg.extend_from_slice(file.as_os_str().as_bytes());
                        used_file = true;
                    }
                    // Any other field code expands to nothing
                    ExecPiece::OtherCode => {}
                }
            }
        }
        argv.push(OsString::from_vec(arg));
    }
    if argv.is_empty() {
        return Err("empty Exec line".to_string());
    }
    if let Some((at, code)) = shell {
        // The shell's arguments after the code are $0, $1, …; the path
        // follows them
        let mut n = argv.len() - at - 1;
        if n == 0 {
            argv.push("sh".into());
            n = 1;
        }
        argv[at] = shell_code(&code, n).into();
        argv.push(file.as_os_str().to_owned());
        used_file = true;
    }
    if !used_file {
        argv.push(file.as_os_str().to_owned());
    }
    Ok(argv)
}

/// A piece of Exec text: a character (`%%` is the character `%`), a file field
/// code, or another field code.
enum ExecPiece {
    Char(char),
    FileCode,
    OtherCode,
}

fn exec_pieces(text: &str) -> impl Iterator<Item = ExecPiece> + '_ {
    let mut chars = text.chars();
    std::iter::from_fn(move || {
        let c = chars.next()?;
        if c != '%' {
            return Some(ExecPiece::Char(c));
        }
        Some(match chars.next() {
            Some('%') => ExecPiece::Char('%'),
            Some('f' | 'F' | 'u' | 'U') => ExecPiece::FileCode,
            _ => ExecPiece::OtherCode,
        })
    })
}

fn has_file_code(text: &str) -> bool {
    exec_pieces(text).any(|p| matches!(p, ExecPiece::FileCode))
}

/// Which argument a POSIX shell runs as code: CODE in `sh -c CODE`,
/// `bash -lc CODE`, `foot sh -c CODE`. None where there is none, or where an
/// option that takes an argument (`-o pipefail`) makes it uncertain.
fn shell_code_index(tokens: &[ExecToken]) -> Option<usize> {
    const SHELLS: [&str; 8] = ["sh", "bash", "dash", "zsh", "ksh", "mksh", "ash", "yash"];
    let text = |token: &ExecToken| token.iter().map(|(run, _)| run.as_str()).collect::<String>();
    let shell = tokens.iter().position(|token| {
        let program = text(token);
        SHELLS.contains(&program.rsplit('/').next().unwrap_or_default())
    })?;
    let mut command = false;
    for (i, token) in tokens.iter().enumerate().skip(shell + 1) {
        let arg = text(token);
        let Some(flags) = arg.strip_prefix(['-', '+']).filter(|f| !f.is_empty()) else {
            return command.then_some(i);
        };
        if arg == "--" {
            return command.then_some(i + 1).filter(|&code| code < tokens.len());
        }
        if flags.starts_with('-') {
            // A long option such as --norc; these take an argument
            if matches!(flags, "-rcfile" | "-init-file" | "-emulate") {
                return None;
            }
        } else if !flags.chars().all(|c| c.is_ascii_alphabetic()) || flags.contains(['o', 'O']) {
            return None;
        } else {
            command |= arg.starts_with('-') && flags.contains('c');
        }
    }
    None
}

/// `code` for a POSIX shell, with each file field code replaced by positional
/// parameter `n`, quoted for where it stands: `"${n}"` outside quotes,
/// `${n}` inside double quotes, `'"${n}"'` inside single quotes. The path is
/// only ever the parameter's value, which the shell does not parse as code,
/// so a file name cannot run commands whatever quotes the code has (at worst
/// a misjudged context splits the name or passes the parameter's name).
fn shell_code(code: &str, n: usize) -> String {
    #[derive(Clone, Copy)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut quote = Quote::None;
    let mut escaped = false;
    let mut out = String::with_capacity(code.len());
    for piece in exec_pieces(code) {
        match piece {
            ExecPiece::Char(c) => {
                out.push(c);
                if std::mem::take(&mut escaped) {
                    continue;
                }
                quote = match (quote, c) {
                    (Quote::None, '\'') => Quote::Single,
                    (Quote::None, '"') => Quote::Double,
                    (Quote::Single, '\'') | (Quote::Double, '"') => Quote::None,
                    (Quote::None | Quote::Double, '\\') => {
                        escaped = true;
                        quote
                    }
                    _ => quote,
                };
            }
            ExecPiece::FileCode => {
                escaped = false;
                out.push_str(&match quote {
                    Quote::None => format!("\"${{{n}}}\""),
                    Quote::Double => format!("${{{n}}}"),
                    Quote::Single => format!("'\"${{{n}}}\"'"),
                });
            }
            ExecPiece::OtherCode => escaped = false,
        }
    }
    out
}

/// Undo the escapes of the desktop entry "string" value type.
fn unescape_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            // Not a string escape: leave it for the Exec quoting rules
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// One Exec argument as its runs of text, each flagged whether it was inside
/// double quotes (field codes expand differently there).
type ExecToken = Vec<(String, bool)>;

/// Split an Exec command line into arguments. Double quotes group an argument;
/// inside them a backslash escapes `"`, `` ` ``, `$` and `\`. None if a quote
/// is left open.
fn tokenize_exec(command: &str) -> Option<Vec<ExecToken>> {
    fn push(token: &mut ExecToken, c: char, quoted: bool) {
        match token.last_mut() {
            Some((text, q)) if *q == quoted => text.push(c),
            _ => token.push((c.to_string(), quoted)),
        }
    }

    let mut args = Vec::new();
    let mut current = ExecToken::new();
    let mut in_token = false;
    let mut in_quotes = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => in_quotes = false,
                '\\' if matches!(chars.peek(), Some('"' | '`' | '$' | '\\')) => {
                    if let Some(escaped) = chars.next() {
                        push(&mut current, escaped, true);
                    }
                }
                _ => push(&mut current, c, true),
            }
        } else {
            match c {
                ' ' | '\t' | '\n' => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '"' => {
                    in_quotes = true;
                    in_token = true;
                }
                _ => {
                    push(&mut current, c, false);
                    in_token = true;
                }
            }
        }
    }
    if in_quotes {
        return None;
    }
    if in_token {
        args.push(current);
    }
    Some(args)
}

/// Run a terminal program (`Terminal=true` entries such as vim or nano).
fn spawn_in_terminal(argv: &[OsString], cwd: Option<&Path>) -> Result<(), String> {
    let mut launchers: Vec<Vec<OsString>> = vec![vec!["xdg-terminal-exec".into()]];
    if let Some(terminal) = std::env::var_os("TERMINAL").filter(|t| !t.is_empty()) {
        launchers.push(vec![terminal, "-e".into()]);
    }
    launchers.push(vec!["x-terminal-emulator".into(), "-e".into()]);

    for launcher in launchers {
        let full: Vec<OsString> = launcher.into_iter().chain(argv.iter().cloned()).collect();
        match spawn_detached(&full, cwd) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", full[0].to_string_lossy())),
        }
    }
    Err("The text editor needs a terminal, but none was found (set $TERMINAL)".to_string())
}

/// Start a program without waiting for it. It gets its own process group so a
/// Ctrl+C aimed at the terminal f2filer was started from does not kill it.
fn spawn_detached(argv: &[OsString], cwd: Option<&Path>) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let Some((program, args)) = argv.split_first() else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty command"));
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn()?;
    // Reap it, or every closed editor lingers as a zombie until f2filer exits
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Open with the default application
// ---------------------------------------------------------------------------

/// Open a file with its default application (xdg-open, or the fallbacks the
/// `open` crate knows) without waiting: on desktops xdg-open does not know
/// (niri, sway, Hyprland) it runs the application in the foreground.
pub fn open_detached(path: &Path) -> std::io::Result<()> {
    spawn_first(open::commands(path))
}

/// Start the first of `commands` that can be started. Unlike
/// `open::that_detached`, which leaves a zombie behind on every call, the
/// process is reaped (see `spawn_detached`).
fn spawn_first(commands: Vec<Command>) -> std::io::Result<()> {
    let mut last_error = None;
    for command in commands {
        let argv: Vec<OsString> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(ToOwned::to_owned)
            .collect();
        match spawn_detached(&argv, None) {
            Ok(()) => return Ok(()),
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no program to open files with")
    }))
}

// ---------------------------------------------------------------------------
// File properties
// ---------------------------------------------------------------------------

/// Human-readable properties of a file. Does blocking I/O (stat, read_dir,
/// /etc/passwd): call it off the UI thread.
pub fn file_properties_text(path: &Path) -> String {
    use std::fmt::Write as _;
    use std::os::unix::fs::MetadataExt;

    let mut out = String::new();
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy());
    let _ = writeln!(out, "Name: {name}");
    if let Some(parent) = path.parent() {
        let _ = writeln!(out, "Location: {}", parent.display());
    }

    let link_meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            let _ = writeln!(out, "Error: {e}");
            return out;
        }
    };
    // A symlink is described by its target, the way file managers show it
    let meta = if link_meta.file_type().is_symlink() {
        let target = fs::read_link(path)
            .map_or_else(|e| format!("? ({e})"), |t| t.display().to_string());
        match fs::metadata(path) {
            Ok(target_meta) => {
                let _ = writeln!(out, "Link target: {target}");
                target_meta
            }
            Err(_) => {
                let _ = writeln!(out, "Link target: {target} (broken)");
                link_meta
            }
        }
    } else {
        link_meta
    };

    let _ = writeln!(out, "Type: {}", file_type_label(&meta));
    if meta.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            let _ = writeln!(out, "Contents: {} item(s)", entries.count());
        }
    } else if meta.is_file() {
        let _ = writeln!(
            out,
            "Size: {} ({} bytes)",
            crate::file_item::format_size(meta.len()),
            group_thousands(meta.len())
        );
    }

    let mode = meta.mode();
    let _ = writeln!(
        out,
        "Permissions: {} ({:04o})",
        mode_string(mode, meta.is_dir()),
        mode & 0o7777
    );
    let _ = writeln!(out, "Owner: {}", id_label(lookup_id_name("/etc/passwd", meta.uid()), meta.uid()));
    let _ = writeln!(out, "Group: {}", id_label(lookup_id_name("/etc/group", meta.gid()), meta.gid()));

    if let Ok(t) = meta.modified() {
        let _ = writeln!(out, "Modified: {}", format_time(t));
    }
    if let Ok(t) = meta.accessed() {
        let _ = writeln!(out, "Accessed: {}", format_time(t));
    }
    // Not every filesystem records a birth time
    if let Ok(t) = meta.created() {
        let _ = writeln!(out, "Created: {}", format_time(t));
    }
    let _ = writeln!(out, "Inode: {}  Links: {}", meta.ino(), meta.nlink());
    out
}

fn file_type_label(meta: &fs::Metadata) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    let ft = meta.file_type();
    if ft.is_dir() {
        "Directory"
    } else if ft.is_file() {
        "File"
    } else if ft.is_symlink() {
        "Symbolic link"
    } else if ft.is_fifo() {
        "Named pipe (FIFO)"
    } else if ft.is_socket() {
        "Socket"
    } else if ft.is_block_device() {
        "Block device"
    } else if ft.is_char_device() {
        "Character device"
    } else {
        "Unknown"
    }
}

/// `ls -l` style permission bits, including setuid/setgid/sticky.
fn mode_string(mode: u32, is_dir: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_dir { 'd' } else { '-' });
    let special = [(0o4000, 's', 'S'), (0o2000, 's', 'S'), (0o1000, 't', 'T')];
    for (i, shift) in [6u32, 3, 0].into_iter().enumerate() {
        let bits = (mode >> shift) & 0o7;
        s.push(if bits & 0o4 != 0 { 'r' } else { '-' });
        s.push(if bits & 0o2 != 0 { 'w' } else { '-' });
        let (flag, with_x, without_x) = special[i];
        let exec = bits & 0o1 != 0;
        s.push(match (mode & flag != 0, exec) {
            (true, true) => with_x,
            (true, false) => without_x,
            (false, true) => 'x',
            (false, false) => '-',
        });
    }
    s
}

/// Name for a uid/gid from a passwd/group style file (`name:x:id:...`).
/// Local files only: directory services are not consulted.
fn lookup_id_name(file: &str, id: u32) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    parse_id_name(&text, id)
}

fn parse_id_name(text: &str, id: u32) -> Option<String> {
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let entry_id: u32 = fields.nth(1)?.parse().ok()?;
        (entry_id == id && !name.is_empty()).then(|| name.to_string())
    })
}

fn id_label(name: Option<String>, id: u32) -> String {
    match name {
        Some(name) => format!("{name} ({id})"),
        None => id.to_string(),
    }
}

fn format_time(t: std::time::SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ---------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------

/// Fonts for Japanese, best first, as (file, face index within a .ttc
/// collection): the desktop's default sans-serif font for Japanese from
/// fontconfig, which knows every font directory (on NixOS they all live in
/// /nix/store), then the locations distributions install CJK fonts to. The
/// caller uses the first one that exists and parses.
///
/// This font renders the whole UI, Latin text included, so it stays the one
/// fontconfig chose, with one exception: egui renders a variable font at
/// its default instance, whatever named instance fontconfig chose (it cannot
/// set variation coordinates), and the default of Noto Sans CJK VF, the CJK
/// font of NixOS and Fedora, is Thin. In place of a variable font come a
/// static build of the same family (noto-fonts-cjk-sans-static), then the
/// static fonts at the known locations; the variable font itself is the
/// last resort, at its default weight. Another static font that merely
/// covers Japanese (Unifont, a monospace terminal font, a Mincho) does not
/// replace it.
pub fn japanese_fonts() -> Vec<(PathBuf, u32)> {
    order_japanese_faces(&fontconfig_faces())
}

/// The candidates for `japanese_fonts` from `fc-match -a`'s faces (best
/// first).
fn order_japanese_faces(faces: &[FcFace]) -> Vec<(PathBuf, u32)> {
    // Index 0 of the Noto Sans CJK collections is the Japanese face
    const KNOWN: [&str; 6] = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/fonts-japanese-gothic.ttf",
        "/usr/share/fonts/opentype/ipaexfont-gothic/ipaexg.ttf",
    ];
    let known = KNOWN.iter().map(|p| (PathBuf::from(p), 0));
    // fc-match always answers with *some* font, and one without Japanese
    // (no CJK font installed: DejaVu Sans) is useless here
    let Some(chosen) = faces.first().filter(|face| face.japanese) else {
        return known.collect();
    };
    // fontconfig's choice if static, and the static faces of its family, in
    // fontconfig's order (the weight closest to Regular first)
    let same_family = faces
        .iter()
        .enumerate()
        .filter(|(i, face)| {
            face.japanese
                && !face.variable
                && (*i == 0 || face.families.iter().any(|f| chosen.families.contains(f)))
        })
        .map(|(_, face)| (face.file.clone(), face.index));
    let mut fonts = Vec::new();
    for candidate in same_family.chain(known).chain([(chosen.file.clone(), chosen.index)]) {
        if !fonts.contains(&candidate) {
            fonts.push(candidate);
        }
    }
    fonts
}

/// A face fontconfig lists.
#[derive(Debug, PartialEq)]
struct FcFace {
    file: PathBuf,
    /// The face within a collection
    index: u32,
    /// In a variable font
    variable: bool,
    /// Covers Japanese
    japanese: bool,
    families: Vec<String>,
}

/// Every face fontconfig knows, best first for a Japanese sans-serif font:
/// `-a`, as `-s` drops the static faces whose characters a variable font
/// already covers.
fn fontconfig_faces() -> Vec<FcFace> {
    let output = Command::new("fc-match")
        .args(["-a", "-f", FC_MATCH_FORMAT, "sans-serif:lang=ja"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    output.map_or_else(|_| Vec::new(), |o| parse_fc_match(&String::from_utf8_lossy(&o.stdout)))
}

/// Five lines per face: file, index, variable, languages, and the family
/// names, each followed by a tab.
const FC_MATCH_FORMAT: &str = "%{file}\n%{index}\n%{variable}\n%{lang}\n%{[]family{%{family}\t}}\n";

/// Parse `fc-match -f FC_MATCH_FORMAT` (records with a relative path or no
/// index are dropped).
fn parse_fc_match(text: &str) -> Vec<FcFace> {
    let lines: Vec<&str> = text.split('\n').collect();
    let (records, _) = lines.as_chunks::<5>();
    // fontconfig lists a variable font's named instances with the instance
    // in bits 16 and up of the index (262144 = instance 4 of face 0), and
    // the font itself with `variable` set, but its default instance like a
    // static face (index below 65536, `variable` False): a file is variable
    // if any of its faces is
    let variable_files: std::collections::HashSet<&str> = records
        .iter()
        .filter(|[_, index, variable, ..]| {
            *variable == "True" || index.trim().parse::<u32>().is_ok_and(|i| i >> 16 != 0)
        })
        .map(|[file, ..]| *file)
        .collect();
    records
        .iter()
        .filter_map(|[file, index, _, langs, families]| {
            let index = index.trim().parse::<u32>().ok()?;
            Path::new(file).is_absolute().then(|| FcFace {
                file: PathBuf::from(file),
                // Only the low 16 bits are the face within the collection
                index: index & 0xFFFF,
                variable: variable_files.contains(file),
                japanese: langs.split('|').any(|lang| lang == "ja"),
                families: families.split('\t').filter(|f| !f.is_empty()).map(str::to_owned).collect(),
            })
        })
        .collect()
}

/// Font files installed on the system, from fontconfig, or by scanning the
/// XDG font directories where fontconfig is missing.
pub fn font_files() -> Vec<PathBuf> {
    let listed = Command::new("fc-list")
        .args(["-f", "%{file}\n"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(PathBuf::from)
                .filter(|p| is_font_file(p))
                .collect::<Vec<_>>()
        });
    if let Some(files) = listed.filter(|f| !f.is_empty()) {
        return files;
    }

    let mut dirs: Vec<PathBuf> = xdg::data_dirs().into_iter().map(|d| d.join("fonts")).collect();
    dirs.extend(xdg::data_home().map(|d| d.join("fonts")));
    dirs.extend(xdg::home_dir().map(|h| h.join(".fonts")));
    let mut files = Vec::new();
    for dir in dirs {
        collect_font_files(&dir, 0, &mut files);
    }
    files
}

fn is_font_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"))
}

/// Walk a font directory. Symlinked directories are not followed (a link to
/// an ancestor would recurse forever) and depth is bounded.
fn collect_font_files(dir: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    const MAX_DEPTH: usize = 8;
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else { continue };
        if file_type.is_dir() {
            if depth < MAX_DEPTH {
                collect_font_files(&path, depth + 1, files);
            }
        } else if is_font_file(&path) {
            files.push(path);
        }
    }
}

// ---------------------------------------------------------------------------
// Trash
// ---------------------------------------------------------------------------

/// The home trash's `files` directory (freedesktop Trash spec), where trashed
/// items can be browsed and moved back out.
pub fn trash_files_dir() -> Option<PathBuf> {
    xdg::data_home().map(|d| d.join("Trash").join("files"))
}

// ---------------------------------------------------------------------------
// Administrator operations (polkit)
// ---------------------------------------------------------------------------

/// Copy or move as root, authorised through polkit (the desktop's password
/// prompt). `sources` go into `dest_dir`. Without `overwrite`, existing
/// destination entries are left alone; with it they are replaced
/// (`ROOT_TRANSFER_SCRIPT`). The caller checks afterwards which items
/// actually arrived. Blocking I/O: call it from a background thread.
pub fn elevated_copy_or_move(
    sources: &[PathBuf],
    dest_dir: &Path,
    is_move: bool,
    overwrite: bool,
) -> Result<(), String> {
    let uid = rustix::process::getuid().as_raw();
    // Root goes by these paths: only along folders no other account can change
    let dest_dir = private_dir(dest_dir, uid)?;
    let sources = if is_move {
        // A move to another filesystem copies and then deletes, and mv does
        // not stop at a filesystem mounted at or inside the source: it would
        // empty it. (The user's own move refuses the same, but a permission
        // error can bring the move here before that check runs.)
        for src in sources {
            crate::file_ops::ensure_no_mounts_within(src).map_err(|e| e.to_string())?;
        }
        // A move renames or removes each source by its path too
        sources.iter().map(|src| private_entry(src, uid)).collect::<Result<Vec<_>, _>>()?
    } else {
        sources.to_vec()
    };
    let (program, args) = copy_or_move_command(&sources, &dest_dir, is_move, overwrite, uid)?;
    run_as_root(program, args)
}

/// Copy or move as root, for `sh -c SCRIPT sh CP MV RM MKTEMP STAT UID OP
/// REPLACE DIR [SRC NAME]...` (paths as arguments, never as shell code). OP
/// is `copy` or `move`; REPLACE is 1 to replace an existing entry and 0 to
/// leave it alone; each SRC goes into DIR as NAME.
///
/// Root works by name in DIR. The script goes into it once (renaming one of
/// its ancestors afterwards changes nothing; `private_dir` has checked the
/// way there) and refuses a folder that an account other than root and the
/// user (UID) can change: that account could swap root's temporary folder
/// for a link and have root write anywhere.
///
/// Each item is first made complete in a fresh root-only folder beside its
/// destination (copied there, or for a move moved there by `mv`: a rename,
/// or across filesystems a copy keeping what the destination can hold
/// followed by removal of the source, as before), then swapped in: the
/// existing entry is renamed into that folder, the new one renamed into
/// place, and only then is the old one removed. `cp` would write through an
/// existing link and merge into a folder, `mv` cannot replace a folder that
/// is not empty; a rename does neither, and fails for a mount point (EBUSY),
/// which is left alone. A failed step puts everything back (a moved source
/// is moved back). Whatever cannot be removed of the old entry (a
/// filesystem mounted inside it) stays in the temporary folder, and the
/// error says where.
const ROOT_TRANSFER_SCRIPT: &str = r#"cp=$1 mv=$2 rm=$3 mktemp=$4 stat=$5 uid=$6 op=$7 replace=$8 dir=$9
shift 9
cd -P -- "$dir" || exit 1
owner=$("$stat" -c %u .) && mode=$("$stat" -c %a .) || exit 1
if [ "$owner" != 0 ] && [ "$owner" != "$uid" ]; then
    echo "$PWD belongs to another account (uid $owner), which could redirect what root writes there" >&2
    exit 1
fi
if [ $((0$mode & 022)) != 0 ] && [ $((0$mode & 01000)) = 0 ]; then
    echo "other accounts can write to $PWD, and could redirect what root writes there" >&2
    exit 1
fi
exists() { [ -e "$1" ] || [ -L "$1" ]; }
# The temporary folder goes if empty; what is left in it must not be lost
finish() {
    "$rm" -d -- "$tmp" 2>/dev/null && return
    echo "$1; what is left is in $PWD/${tmp#./}" >&2
    status=1
}
# Undo the first step (a copy goes, a moved source goes back), then finish
drop_new() {
    status=1
    if [ "$op" = move ]; then
        "$mv" -n -T -- "$tmp/new" "$src"
    else
        "$rm" -rf --one-file-system -- "$tmp/new"
    fi
    finish "not everything could be put back"
}
status=0
while [ "$#" -ge 2 ]; do
    src=$1 name=./$2
    shift 2
    old=
    if exists "$name"; then
        [ "$replace" = 1 ] || continue
        old=1
    fi
    tmp=$("$mktemp" -d -- ./.f2filer-XXXXXX) || { status=1; continue; }
    if [ "$op" = move ]; then
        # Across filesystems mv copies, keeping the owner and mode where the
        # destination can hold them (cp -a would fail as root on vfat), and
        # then removes the source
        "$mv" -T -- "$src" "$tmp/new"
    else
        "$cp" -R -P --preserve=mode,timestamps -T -- "$src" "$tmp/new"
    fi
    if [ "$?" != 0 ]; then
        status=1
        # A move across filesystems may have removed part of the source
        # after copying it: keep what it copied
        [ "$op" = move ] && exists "$tmp/new" || "$rm" -rf --one-file-system -- "$tmp/new"
        finish "$src was not moved completely"
        continue
    fi
    if [ "$old" ] && ! "$mv" -T -- "$name" "$tmp/old"; then
        echo "$PWD/${name#./} cannot be replaced (a mount point?)" >&2
        drop_new
        continue
    fi
    "$mv" -n -T -- "$tmp/new" "$name"
    if exists "$tmp/new"; then
        echo "$PWD/${name#./} could not be put in place" >&2
        [ "$old" ] && "$mv" -n -T -- "$tmp/old" "$name"
        drop_new
        continue
    fi
    [ "$old" ] && "$rm" -rf --one-file-system -- "$tmp/old"
    finish "$PWD/${name#./} was replaced, but not all of the old one could be removed (a filesystem mounted in it?)"
done
exit "$status""#;

/// The command `elevated_copy_or_move` runs as root, for the user `uid`.
fn copy_or_move_command(
    sources: &[PathBuf],
    dest_dir: &Path,
    is_move: bool,
    overwrite: bool,
    uid: u32,
) -> Result<(&'static str, Vec<OsString>), String> {
    let mut args: Vec<OsString> = vec!["-c".into(), ROOT_TRANSFER_SCRIPT.into(), "sh".into()];
    // pkexec resets PATH (see run_as_root)
    for program in ["cp", "mv", "rm", "mktemp", "stat"] {
        let path = find_in_path(program).ok_or_else(|| format!("{program}: command not found"))?;
        args.push(path.into_os_string());
    }
    args.push(uid.to_string().into());
    args.push(if is_move { "move" } else { "copy" }.into());
    args.push(if overwrite { "1" } else { "0" }.into());
    args.push(dest_dir.as_os_str().to_owned());
    for src in sources {
        let Some(name) = src.file_name() else { continue };
        // The script works inside dest_dir
        if !src.is_absolute() {
            return Err(format!("{}: not an absolute path", src.display()));
        }
        args.push(src.as_os_str().to_owned());
        args.push(name.to_owned());
    }
    Ok(("sh", args))
}

/// Delete as root. Permanent: root's trash is not the user's, and the user
/// could not empty it afterwards. `--one-file-system` keeps `rm` from crossing
/// into a filesystem mounted somewhere below the deleted directory. Blocking
/// I/O: call it from a background thread.
pub fn elevated_delete(paths: &[PathBuf]) -> Result<(), String> {
    let uid = rustix::process::getuid().as_raw();
    let mut args: Vec<OsString> =
        vec!["-r".into(), "-f".into(), "--one-file-system".into(), "--".into()];
    for path in paths {
        // rm goes by the path: only along folders no other account can change
        args.push(private_entry(path, uid)?.into_os_string());
    }
    run_as_root("rm", args)
}

/// The physical path of the folder `dir` (no symlinks), provided no account
/// but root and `uid` can change any name on the way to it or in it. Root
/// goes by path: an account able to rename an entry on the way could swap it
/// for a link at the right moment and send root's writes, or `rm -rf`,
/// anywhere on the system. A shared folder with the sticky bit (/tmp) is
/// fine as long as the entry passed through belongs to root or `uid`.
/// Blocking I/O.
fn private_dir(dir: &Path, uid: u32) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    // Push the components of `path` so that they pop in order
    fn push_components(todo: &mut Vec<OsString>, path: &Path) {
        for component in path.components().rev() {
            match component {
                Component::Normal(name) => todo.push(name.to_owned()),
                Component::ParentDir => todo.push("..".into()),
                _ => {}
            }
        }
    }
    const MAX_LINKS: usize = 40;
    let trusted = |owner: u32| owner == 0 || owner == uid;
    let refuse = |path: &Path, why: String| {
        Err(format!(
            "{}: {why}, so another account could redirect what root does there. Not done as root; \
             use the account that owns it instead",
            path.display()
        ))
    };
    let io_error = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());

    if !dir.is_absolute() {
        return Err(format!("{}: not an absolute path", dir.display()));
    }
    let mut todo = Vec::new();
    push_components(&mut todo, dir);
    let mut current = PathBuf::from("/");
    let mut links = 0;
    loop {
        let meta = fs::symlink_metadata(&current).map_err(|e| io_error(&current, e))?;
        if !trusted(meta.uid()) {
            return refuse(&current, format!("it belongs to another account (uid {})", meta.uid()));
        }
        let shared = meta.mode() & 0o022 != 0;
        if shared && meta.mode() & 0o1000 == 0 {
            return refuse(&current, "other accounts can write to it".to_string());
        }
        let Some(name) = todo.pop() else {
            return Ok(current);
        };
        if name == ".." {
            current.pop();
            continue;
        }
        let next = current.join(&name);
        let entry = fs::symlink_metadata(&next).map_err(|e| io_error(&next, e))?;
        // In a sticky folder, an entry's owner can still rename it
        if shared && !trusted(entry.uid()) {
            return refuse(&next, format!("it belongs to another account (uid {}) in a shared folder", entry.uid()));
        }
        if entry.file_type().is_symlink() {
            links += 1;
            if links > MAX_LINKS {
                return Err(format!("{}: too many levels of symbolic links", dir.display()));
            }
            let target = fs::read_link(&next).map_err(|e| io_error(&next, e))?;
            if target.is_absolute() {
                current = PathBuf::from("/");
            }
            push_components(&mut todo, &target);
        } else if entry.is_dir() {
            current = next;
        } else {
            return Err(format!("{}: not a folder", next.display()));
        }
    }
}

/// `path` with its folder replaced by `private_dir` of it: root may rename or
/// remove the entry by this path.
fn private_entry(path: &Path, uid: u32) -> Result<PathBuf, String> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(format!("{}: not a file or folder in a folder", path.display()));
    };
    Ok(private_dir(parent, uid)?.join(name))
}

/// Run `program` as root through `pkexec`, falling back to systemd's `run0`
/// where pkexec is missing or unusable (on NixOS it is only setuid through
/// /run/wrappers when polkit is enabled). Blocks until done: call it from a
/// background thread.
fn run_as_root(program: &str, args: Vec<OsString>) -> Result<(), String> {
    // pkexec resets PATH to a fixed list that lacks NixOS's /run/current-system/sw/bin,
    // and run0 resolves the name in the service manager's environment: resolve it here
    let program = find_in_path(program).ok_or_else(|| format!("{program}: command not found"))?;

    let mut failures = Vec::new();
    for launcher in ["pkexec", "run0"] {
        let output = Command::new(launcher)
            .arg(&program)
            .args(&args)
            .stdin(Stdio::null())
            .output();
        let output = match output {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{launcher}: {e}")),
        };
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        match (launcher, output.status.code()) {
            // pkexec: 126 = the user dismissed the authentication dialog
            ("pkexec", Some(126)) => return Err("操作がキャンセルされました".to_string()),
            // pkexec: 127 = not authorised, no authentication agent, or not
            // setuid. run0 may still work
            ("pkexec", Some(127)) => {
                failures.push(format!("pkexec: {}", non_empty(&stderr, "not authorized")));
            }
            // Anything else is the command's own failure (e.g. a full disk):
            // retrying as another launcher would not help
            _ => {
                return Err(non_empty(&stderr, &format!("{launcher} failed ({})", output.status)).to_string());
            }
        }
    }
    if failures.is_empty() {
        return Err("Administrator operations need pkexec (polkit) or run0 (systemd)".to_string());
    }
    Err(format!(
        "{} — a polkit authentication agent must be running",
        failures.join("; ")
    ))
}

fn non_empty<'a>(text: &'a str, fallback: &'a str) -> &'a str {
    if text.is_empty() { fallback } else { text }
}

/// Absolute path of an executable on `$PATH`.
fn find_in_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|path| is_executable_file(path))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn expand_exec_substitutes_file_codes() {
        let file = Path::new("/tmp/a b.txt");
        assert_eq!(expand_exec("gedit %U", file), Ok(argv(&["gedit", "/tmp/a b.txt"])));
        assert_eq!(expand_exec("emacs %F", file), Ok(argv(&["emacs", "/tmp/a b.txt"])));
        assert_eq!(
            expand_exec("code --new-window %f", file),
            Ok(argv(&["code", "--new-window", "/tmp/a b.txt"]))
        );
    }

    #[test]
    fn expand_exec_appends_file_without_field_code() {
        let file = Path::new("/x");
        assert_eq!(expand_exec("mousepad", file), Ok(argv(&["mousepad", "/x"])));
    }

    #[test]
    fn expand_exec_drops_other_field_codes() {
        let file = Path::new("/x");
        assert_eq!(
            expand_exec("kate %i -b %u %c %k", file),
            Ok(argv(&["kate", "-b", "/x"]))
        );
        assert_eq!(expand_exec("app --pct=100%%", file), Ok(argv(&["app", "--pct=100%", "/x"])));
    }

    /// `fc-match -a -f FC_MATCH_FORMAT` for (file, index, languages, family).
    fn fc_output(faces: &[(&str, u32, &str, &str)]) -> String {
        faces
            .iter()
            .map(|(file, index, langs, family)| format!("{file}\n{index}\nFalse\n{langs}\n{family}\t\n"))
            .collect()
    }

    fn known_fonts() -> Vec<(PathBuf, u32)> {
        order_japanese_faces(&[])
    }

    #[test]
    fn fc_match_output_is_parsed() {
        let text = "/n/NotoSansCJK-Regular.ttc\n2\nFalse\nen|ja|ko\n\
                    Noto Sans CJK JP\tNoto Sans CJK JP Regular\t\n\
                    /d/DejaVuSans.ttf\n0\nFalse\nen|fr|jam\nDejaVu Sans\t\n\
                    relative.ttf\n0\nFalse\nja\nRelative\t\n\
                    /o/old.ttf\n0\n\nja\n\n";
        let face = |file: &str, index, japanese, families: &[&str]| FcFace {
            file: PathBuf::from(file),
            index,
            variable: false,
            japanese,
            families: families.iter().map(|f| f.to_string()).collect(),
        };
        assert_eq!(
            parse_fc_match(text),
            vec![
                face("/n/NotoSansCJK-Regular.ttc", 2, true, &[
                    "Noto Sans CJK JP",
                    "Noto Sans CJK JP Regular",
                ]),
                face("/d/DejaVuSans.ttf", 0, false, &["DejaVu Sans"]),
                // Older fontconfig has no `variable`: the field is empty
                face("/o/old.ttf", 0, true, &[]),
            ]
        );
        assert_eq!(parse_fc_match(""), vec![]);
        assert_eq!(known_fonts().len(), 6);
    }

    #[test]
    fn fc_match_marks_variable_fonts() {
        // NotoSansCJK-VF.otf.ttc's named instance 4 of face 0 is 4 << 16;
        // its default instance looks static, the font itself has `variable`
        let text = fc_output(&[
            ("/s/NotoSansCJK-VF.otf.ttc", 262144, "ja|ko", "Noto Sans CJK JP"),
            ("/s/NotoSansCJK-VF.otf.ttc", 1, "ja|ko", "Noto Sans CJK KR"),
            ("/s/IBMPlexSansJP-Regular.otf", 0, "en|ja", "IBM Plex Sans JP"),
        ]) + "/s/Other-VF.ttf\n0\nFalse\nen\nOther\t\n/s/Other-VF.ttf\n0\nTrue\nen\nOther\t\n";
        let faces = parse_fc_match(&text);
        let variable: Vec<(u32, bool)> = faces.iter().map(|f| (f.index, f.variable)).collect();
        assert_eq!(variable, [(0, true), (1, true), (0, false), (0, true), (0, true)]);
    }

    /// The UI font stays fontconfig's choice when it is static.
    #[test]
    fn japanese_font_is_fontconfigs_choice() {
        let faces = parse_fc_match(&fc_output(&[
            ("/s/IBMPlexSansJP-Regular.otf", 0, "en|ja", "IBM Plex Sans JP"),
            ("/s/IBMPlexSansJP-Text.otf", 0, "en|ja", "IBM Plex Sans JP"),
            ("/s/NotoSansCJK-VF.otf.ttc", 262144, "ja", "Noto Sans CJK JP"),
            ("/s/HackGen35ConsoleNF-Regular.ttf", 0, "en|ja", "HackGen35 Console NF"),
        ]));
        let mut expected = vec![
            (PathBuf::from("/s/IBMPlexSansJP-Regular.otf"), 0),
            (PathBuf::from("/s/IBMPlexSansJP-Text.otf"), 0),
        ];
        expected.extend(known_fonts());
        assert_eq!(order_japanese_faces(&faces), expected);

        // fc-match answers with a Latin font when nothing in the sans-serif
        // families covers Japanese; Unifont, which does, is not a UI font
        let faces = parse_fc_match(&fc_output(&[
            ("/s/DejaVuSans.ttf", 0, "en|fr", "DejaVu Sans"),
            ("/s/unifont.otf", 0, "en|ja", "Unifont"),
        ]));
        assert_eq!(order_japanese_faces(&faces), known_fonts());
    }

    /// A variable font gives way to a static build of its own family, or a
    /// known static CJK font, never to whatever else covers Japanese.
    #[test]
    fn variable_font_gives_way_only_to_its_own_family() {
        // As `fc-match -a` lists noto-fonts-cjk-sans beside a terminal font
        // and Unifont (NixOS's default fonts)
        let mut listed = vec![
            ("/s/NotoSansCJK-VF.otf.ttc", 262144, "ja|ko", "Noto Sans CJK JP"),
            ("/s/NotoSansCJK-VF.otf.ttc", 0, "ja|ko", "Noto Sans CJK JP"),
            ("/s/NotoSansCJK-VF.otf.ttc", 262145, "ja|ko", "Noto Sans CJK KR"),
            ("/s/HackGen35ConsoleNF-Regular.ttf", 0, "en|ja", "HackGen35 Console NF"),
            ("/s/NotoSansMonoCJK-VF.otf.ttc", 0, "ja|ko", "Noto Sans Mono CJK JP"),
            ("/s/NotoSansMonoCJK-VF.otf.ttc", 131072, "ja|ko", "Noto Sans Mono CJK JP"),
            ("/s/unifont.otf", 0, "en|ja", "Unifont"),
            ("/s/IPAmjMincho.ttf", 0, "ja", "IPAmj明朝"),
        ];
        let mut expected = known_fonts();
        expected.push((PathBuf::from("/s/NotoSansCJK-VF.otf.ttc"), 0));
        assert_eq!(order_japanese_faces(&parse_fc_match(&fc_output(&listed))), expected);

        // noto-fonts-cjk-sans-static as well: its faces, Regular first
        listed.insert(4, ("/s/NotoSansCJKjp-Regular.otf", 0, "ja", "Noto Sans CJK JP"));
        listed.push(("/s/NotoSansCJKjp-Thin.otf", 0, "ja", "Noto Sans CJK JP"));
        expected.insert(0, (PathBuf::from("/s/NotoSansCJKjp-Thin.otf"), 0));
        expected.insert(0, (PathBuf::from("/s/NotoSansCJKjp-Regular.otf"), 0));
        assert_eq!(order_japanese_faces(&parse_fc_match(&fc_output(&listed))), expected);
    }

    #[test]
    fn expand_exec_handles_quotes_and_escapes() {
        let file = Path::new("/x");
        assert_eq!(
            expand_exec(r#""/opt/My Editor/bin/edit" --title "a \"q\"" %f"#, file),
            Ok(argv(&["/opt/My Editor/bin/edit", "--title", "a \"q\"", "/x"]))
        );
        // `\s` is a string-level escape, applied before the quoting rules:
        // the resulting unquoted space separates arguments (as in GLib)
        assert_eq!(expand_exec(r"my\sedit %f", file), Ok(argv(&["my", "edit", "/x"])));
        assert_eq!(expand_exec(r#""my\sedit" %f"#, file), Ok(argv(&["my edit", "/x"])));
        assert_eq!(
            expand_exec(r#"sh -c "echo \\$HOME" %f"#, file),
            Ok(argv(&["sh", "-c", "echo $HOME", "/x"]))
        );
    }

    #[test]
    fn expand_exec_passes_shell_code_the_file_as_a_parameter() {
        let file = Path::new("/tmp/$(touch pwned)'x.txt");
        let path = file.to_str().unwrap();
        assert_eq!(
            expand_exec(r#"sh -c "nvim %f""#, file),
            Ok(argv(&["sh", "-c", r#"nvim "${1}""#, "sh", path]))
        );
        // Quoted by the author: the parameter goes in the same quotes
        assert_eq!(
            expand_exec(r#"sh -c "nvim '%f'""#, file),
            Ok(argv(&["sh", "-c", r#"nvim ''"${1}"''"#, "sh", path]))
        );
        assert_eq!(
            expand_exec(r#"bash -lc "nvim \"%f\"""#, file),
            Ok(argv(&["bash", "-lc", r#"nvim "${1}""#, "sh", path]))
        );
        // Arguments after the code are $0, $1…: the file comes after them
        assert_eq!(
            expand_exec(r#"foot /bin/sh -e -c "cat %f $1" x y"#, file),
            Ok(argv(&["foot", "/bin/sh", "-e", "-c", r#"cat "${2}" $1"#, "x", "y", path]))
        );
        // Unquoted, the path is passed verbatim, alone or embedded
        assert_eq!(
            expand_exec("edit --file=%f %%", file),
            Ok(argv(&["edit", &format!("--file={path}"), "%"]))
        );
    }

    #[test]
    fn expand_exec_passes_a_quoted_lone_code_verbatim() {
        let file = Path::new("/home/u/notes.txt");
        assert_eq!(expand_exec(r#"foot nvim "%f""#, file), Ok(argv(&["foot", "nvim", "/home/u/notes.txt"])));
        assert_eq!(expand_exec(r#"xed --file="%f""#, file), Ok(argv(&["xed", "--file=/home/u/notes.txt"])));
    }

    #[test]
    fn expand_exec_refuses_codes_quoted_with_other_text() {
        let file = Path::new("/x");
        // Code for something f2filer cannot see (xterm runs it with $SHELL)
        assert!(expand_exec(r#"xterm -e "vim %f""#, file).is_err());
        // A shell option that takes an argument: which argument is the code?
        assert!(expand_exec(r#"bash -o pipefail -c "cat %f""#, file).is_err());
        // fish is not a POSIX shell
        assert!(expand_exec(r#"fish -c "cat %f""#, file).is_err());
        // Quoted text without a file code is fine
        assert_eq!(expand_exec(r#"app "--title=a b" %f"#, file), Ok(argv(&["app", "--title=a b", "/x"])));
    }

    /// Whatever quotes the author put around the field code, a file name
    /// stays data.
    #[test]
    fn file_name_never_runs_as_shell_code() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("$(touch pwned) `touch pwned2` 'q\" $HOME.txt");
        fs::write(&file, "content").unwrap();
        for exec in [
            r#"sh -c "cat %f""#,
            r#"sh -c "cat '%f'""#,
            r#"sh -c "cat \"%f\"""#,
            r#"sh -c "cat %f" sh"#,
            r#"bash -c "cat -- %f""#,
            r#"sh -c "exec cat %F""#,
        ] {
            let argv = expand_exec(exec, &file).unwrap();
            let out = Command::new(&argv[0]).args(&argv[1..]).current_dir(tmp.path()).output().unwrap();
            assert_eq!(out.stdout, b"content", "{exec}: {argv:?}");
            assert!(!tmp.path().join("pwned").exists() && !tmp.path().join("pwned2").exists(), "{exec}");
        }
    }

    #[test]
    fn expand_exec_keeps_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;
        // Shift_JIS "テスト"
        let file = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\x83e\x83X\x83g.txt"));
        let argv = expand_exec("xed --file=%f", file).unwrap();
        assert_eq!(argv[1].as_bytes(), b"--file=/tmp/\x83e\x83X\x83g.txt");
        let argv = expand_exec(r#"sh -c "xed %f""#, file).unwrap();
        assert_eq!(argv[2].as_bytes(), br#"xed "${1}""#);
        assert_eq!(argv[4].as_bytes(), b"/tmp/\x83e\x83X\x83g.txt");
    }

    #[test]
    fn expand_exec_rejects_empty_or_unbalanced() {
        let file = Path::new("/x");
        assert!(expand_exec("", file).is_err());
        assert!(expand_exec("   ", file).is_err());
        assert!(expand_exec(r#"edit "unterminated %f"#, file).is_err());
    }

    #[test]
    fn tokenize_exec_keeps_empty_quoted_argument() {
        assert_eq!(
            tokenize_exec(r#"prog "" x"#),
            Some(vec![vec![("prog".to_string(), false)], vec![], vec![("x".to_string(), false)]])
        );
        assert_eq!(expand_exec(r#"prog "" %f"#, Path::new("/x")), Ok(argv(&["prog", "", "/x"])));
    }

    #[test]
    fn tokenize_exec_records_quoted_runs() {
        assert_eq!(
            tokenize_exec(r#"--a="b c"d"#),
            Some(vec![vec![
                ("--a=".to_string(), false),
                ("b c".to_string(), true),
                ("d".to_string(), false)
            ]])
        );
    }

    #[test]
    fn ini_list_reads_only_the_requested_section() {
        let text = "\
[Added Associations]
text/plain=wrong.desktop;

[Default Applications]
text/html=firefox.desktop
text/plain = org.gnome.TextEditor.desktop;emacs.desktop;
";
        assert_eq!(
            ini_list(text, "Default Applications", "text/plain"),
            vec!["org.gnome.TextEditor.desktop", "emacs.desktop"]
        );
        assert!(ini_list(text, "Default Applications", "image/png").is_empty());
    }

    #[test]
    fn desktop_entry_ignores_actions_group() {
        let text = "\
[Desktop Entry]
Name=Editor
Exec=editor %F
Terminal=false

[Desktop Action new-window]
Exec=editor --new-window
Terminal=true
";
        let entry = DesktopEntry::parse(text).unwrap();
        assert_eq!(entry.exec, "editor %F");
        assert!(!entry.terminal);
        assert!(DesktopEntry::parse("[Desktop Entry]\nName=x\n").is_none());
    }

    #[test]
    fn default_app_skips_entries_that_cannot_run() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let apps = tmp.path().join("apps");
        let user_apps = tmp.path().join("user-apps");
        let config = tmp.path().join("config");
        for dir in [&apps, &user_apps, &config] {
            fs::create_dir_all(dir).unwrap();
        }
        let app_dirs = vec![user_apps.clone(), apps.clone()];
        let pick = || {
            default_app_in("text/plain", &[], std::slice::from_ref(&config), &app_dirs, |p, _| {
                Some(p.to_path_buf())
            })
            .map(|(_, p)| p)
        };

        // nixpkgs' vim ships gvim.desktop but no gvim binary
        fs::write(
            apps.join("gvim.desktop"),
            "[Desktop Entry]\nTryExec=f2filer-test-no-such-gvim\nExec=gvim -f %F\n",
        )
        .unwrap();
        fs::write(apps.join("vim.desktop"), "[Desktop Entry]\nExec=vim %F\nTerminal=true\n").unwrap();
        fs::write(apps.join("mimeinfo.cache"), "[MIME Cache]\ntext/plain=gvim.desktop;vim.desktop;\n")
            .unwrap();
        assert_eq!(pick(), Some(apps.join("vim.desktop")));

        // A TryExec given as an absolute path must exist and be executable
        let editor = tmp.path().join("myedit");
        fs::write(&editor, "#!/bin/sh\n").unwrap();
        fs::write(
            apps.join("myedit.desktop"),
            format!("[Desktop Entry]\nTryExec={}\nExec=myedit %f\n", editor.display()),
        )
        .unwrap();
        fs::write(
            config.join("mimeapps.list"),
            "[Default Applications]\ntext/plain=gvim.desktop;myedit.desktop;\n",
        )
        .unwrap();
        assert_eq!(pick(), Some(apps.join("vim.desktop")), "not executable yet");
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(pick(), Some(apps.join("myedit.desktop")));

        // A user's Hidden=true copy deletes the entry, though the system one exists
        fs::remove_file(config.join("mimeapps.list")).unwrap();
        fs::write(user_apps.join("vim.desktop"), "[Desktop Entry]\nHidden=true\nExec=vim %F\n").unwrap();
        assert_eq!(pick(), None);

        // An entry whose Exec line cannot be used gives way to the next one
        fs::write(apps.join("vim.desktop"), "[Desktop Entry]\nExec=xterm -e \"vim %f\"\n").unwrap();
        fs::write(apps.join("ed.desktop"), "[Desktop Entry]\nExec=ed %f\n").unwrap();
        fs::write(apps.join("mimeinfo.cache"), "[MIME Cache]\ntext/plain=vim.desktop;ed.desktop;\n").unwrap();
        let mut refused = Vec::new();
        let found = default_app_in("text/plain", &[], &[], std::slice::from_ref(&apps), |p, entry| {
            expand_exec(&entry.exec, Path::new("/x")).map_err(|_| refused.push(p.to_path_buf())).ok()
        });
        assert_eq!(found.map(|(_, argv)| argv), Some(argv(&["ed", "/x"])));
        assert_eq!(refused, vec![apps.join("vim.desktop")]);
    }

    /// Run what `elevated_copy_or_move` would run as root, as the current
    /// user; `tools` replaces programs the script runs. Returns whether it
    /// succeeded, and its error output.
    fn run_transfer_with(
        sources: &[PathBuf],
        dest_dir: &Path,
        is_move: bool,
        overwrite: bool,
        tools: &[(&str, &Path)],
    ) -> (bool, String) {
        let uid = rustix::process::getuid().as_raw();
        let (program, mut args) = copy_or_move_command(sources, dest_dir, is_move, overwrite, uid).unwrap();
        for (name, replacement) in tools {
            let real = find_in_path(name).unwrap().into_os_string();
            let arg = args.iter_mut().find(|a| **a == real).unwrap();
            *arg = replacement.as_os_str().to_owned();
        }
        let out = Command::new(find_in_path(program).unwrap()).args(args).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    }

    fn run_transfer(sources: &[PathBuf], dest_dir: &Path, is_move: bool, overwrite: bool) -> (bool, String) {
        run_transfer_with(sources, dest_dir, is_move, overwrite, &[])
    }

    fn run_copy_command(sources: &[PathBuf], dest_dir: &Path, overwrite: bool) -> bool {
        run_transfer(sources, dest_dir, false, overwrite).0
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".f2filer"))
            .collect()
    }

    /// A program for `run_transfer_with`: a shell script.
    fn fake_tool(dir: &Path, name: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!{}\n{script}", find_in_path("sh").unwrap().display())).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn elevated_overwrite_replaces_links_instead_of_writing_through() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, "VICTIM").unwrap();
        // Shell metacharacters in the name must stay data
        let name = "-a'$(touch pwned)\" b.txt";
        fs::write(src.join(name), "NEW").unwrap();
        std::os::unix::fs::symlink(&victim, dest.join(name)).unwrap();

        assert!(run_copy_command(&[src.join(name)], &dest, true));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "VICTIM");
        assert!(!fs::symlink_metadata(dest.join(name)).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(dest.join(name)).unwrap(), "NEW");
        assert!(!tmp.path().join("pwned").exists() && !dest.join("pwned").exists());
        assert!(leftovers(&dest).is_empty());
    }

    #[test]
    fn elevated_overwrite_replaces_folders_and_keeps_dest_on_failure() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::create_dir_all(dest.join("dir")).unwrap();
        fs::write(src.join("dir/new.txt"), "NEW").unwrap();
        fs::write(dest.join("dir/old.txt"), "OLD").unwrap();
        // A file replacing a folder, and a folder replacing a file
        fs::write(src.join("was_dir"), "FILE").unwrap();
        fs::create_dir_all(dest.join("was_dir/sub")).unwrap();
        fs::create_dir_all(src.join("was_file")).unwrap();
        fs::write(dest.join("was_file"), "OLD").unwrap();

        let sources = [src.join("dir"), src.join("was_dir"), src.join("was_file")];
        assert!(run_copy_command(&sources, &dest, true));
        // Replaced like the non-elevated overwrite does, not merged
        assert!(!dest.join("dir/old.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("dir/new.txt")).unwrap(), "NEW");
        assert_eq!(fs::read_to_string(dest.join("was_dir")).unwrap(), "FILE");
        assert!(dest.join("was_file").is_dir());

        // A source that cannot be read must not cost the existing destination
        fs::write(src.join("locked.txt"), "NEW").unwrap();
        fs::set_permissions(src.join("locked.txt"), fs::Permissions::from_mode(0o000)).unwrap();
        fs::write(dest.join("locked.txt"), "OLD").unwrap();
        assert!(!run_copy_command(&[src.join("locked.txt")], &dest, true));
        assert_eq!(fs::read_to_string(dest.join("locked.txt")).unwrap(), "OLD");
        assert!(leftovers(&dest).is_empty());
    }

    /// A mount point cannot be renamed (EBUSY), so it cannot be moved aside:
    /// it stays as it is, and so does the source of a move. (For a real
    /// mount, see the experiment in the commit that added this.)
    #[test]
    fn elevated_overwrite_leaves_what_cannot_be_moved_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(src.join("data")).unwrap();
        fs::create_dir_all(dest.join("data")).unwrap();
        fs::write(src.join("data/new.txt"), "NEW").unwrap();
        fs::write(dest.join("data/old.txt"), "OLD").unwrap();
        let real_mv = find_in_path("mv").unwrap();
        let busy_mv = fake_tool(
            tmp.path(),
            "mv",
            &format!(
                "for last; do :; done\ncase $last in */old) echo busy >&2; exit 1 ;; esac\nexec '{}' \"$@\"\n",
                real_mv.display()
            ),
        );
        for is_move in [false, true] {
            let (ok, stderr) = run_transfer_with(&[src.join("data")], &dest, is_move, true, &[("mv", &busy_mv)]);
            assert!(!ok);
            let data = dest.canonicalize().unwrap().join("data");
            assert!(stderr.contains(&format!("{} cannot be replaced", data.display())), "{stderr}");
            assert_eq!(fs::read_to_string(dest.join("data/old.txt")).unwrap(), "OLD");
            assert!(!dest.join("data/new.txt").exists());
            assert_eq!(fs::read_to_string(src.join("data/new.txt")).unwrap(), "NEW", "source kept");
            assert!(leftovers(&dest).is_empty());
        }
    }

    /// The old entry is removed only once the new one is in place; what
    /// cannot be removed of it (a nested mount, an immutable file) stays in
    /// the temporary folder and is reported.
    #[test]
    fn elevated_overwrite_keeps_what_cannot_be_removed() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(src.join("proj")).unwrap();
        fs::write(src.join("proj/new.txt"), "NEW").unwrap();
        fs::create_dir_all(dest.join("proj/a")).unwrap();
        fs::write(dest.join("proj/a/keep.txt"), "OLD").unwrap();
        fs::create_dir_all(dest.join("proj/locked")).unwrap();
        fs::write(dest.join("proj/locked/x.txt"), "OLD").unwrap();
        fs::set_permissions(dest.join("proj/locked"), fs::Permissions::from_mode(0o555)).unwrap();

        let (ok, stderr) = run_transfer(&[src.join("proj")], &dest, false, true);
        assert!(!ok);
        assert_eq!(fs::read_to_string(dest.join("proj/new.txt")).unwrap(), "NEW");
        assert!(!dest.join("proj/locked").exists());
        let left = leftovers(&dest);
        assert_eq!(left.len(), 1);
        assert!(stderr.contains(&left[0]), "{stderr}");
        let proj = dest.canonicalize().unwrap().join("proj");
        assert!(stderr.contains(&format!("{} was replaced", proj.display())), "{stderr}");
        let kept = dest.join(&left[0]).join("old/locked");
        assert_eq!(fs::read_to_string(kept.join("x.txt")).unwrap(), "OLD");
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Real mount points: one that is the destination entry is left alone
    /// (renaming it fails with EBUSY), and one inside the replaced entry is
    /// neither emptied nor lost. Needs mounts of its own: `unshare
    /// --map-root-user --mount target/debug/deps/f2filer-<hash> --ignored
    /// elevated_overwrite_with_real_mount_points` (the mounts go away with
    /// the namespace).
    #[test]
    #[ignore = "needs root in a mount namespace"]
    fn elevated_overwrite_with_real_mount_points() {
        let mount = |dir: &Path| {
            let ok = Command::new("mount").args(["-t", "tmpfs", "tmpfs"]).arg(dir).status().unwrap().success();
            assert!(ok, "mount needs root in a mount namespace");
        };
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(src.join("data")).unwrap();
        fs::create_dir_all(src.join("proj")).unwrap();
        fs::write(src.join("data/new.txt"), "NEW").unwrap();
        fs::write(src.join("proj/new.txt"), "NEW").unwrap();
        fs::create_dir_all(dest.join("data")).unwrap();
        fs::create_dir_all(dest.join("proj/cache")).unwrap();
        mount(&dest.join("data"));
        mount(&dest.join("proj/cache"));
        fs::write(dest.join("data/old.txt"), "OLD").unwrap();
        fs::write(dest.join("proj/cache/kept.txt"), "KEPT").unwrap();

        for is_move in [false, true] {
            let (ok, stderr) = run_transfer(&[src.join("data")], &dest, is_move, true);
            assert!(!ok);
            assert!(stderr.contains("cannot be replaced"), "{stderr}");
            assert_eq!(fs::read_to_string(dest.join("data/old.txt")).unwrap(), "OLD");
            assert_eq!(fs::read_to_string(src.join("data/new.txt")).unwrap(), "NEW");
            assert!(leftovers(&dest).is_empty());
        }

        let (ok, stderr) = run_transfer(&[src.join("proj")], &dest, true, true);
        assert!(!ok, "the old entry could not be removed completely");
        assert_eq!(fs::read_to_string(dest.join("proj/new.txt")).unwrap(), "NEW");
        assert!(!src.join("proj").exists());
        let left = leftovers(&dest);
        assert_eq!(left.len(), 1);
        assert!(stderr.contains(&left[0]), "{stderr}");
        let kept = dest.join(&left[0]).join("old/cache/kept.txt");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "KEPT");
        // So that the temporary directory can go
        for dir in [dest.join("data"), kept.parent().unwrap().to_path_buf()] {
            assert!(Command::new("umount").arg(dir).status().unwrap().success());
        }
    }

    #[test]
    fn elevated_move_replaces_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(src.join("conf")).unwrap();
        fs::write(src.join("conf/new.txt"), "NEW").unwrap();
        fs::create_dir_all(dest.join("conf/sub")).unwrap();
        fs::write(dest.join("conf/old.txt"), "OLD").unwrap();
        fs::write(src.join("file.txt"), "NEW").unwrap();
        fs::create_dir_all(dest.join("file.txt")).unwrap();
        fs::write(src.join("plain.txt"), "NEW").unwrap();

        let sources = [src.join("conf"), src.join("file.txt"), src.join("plain.txt")];
        let (ok, stderr) = run_transfer(&sources, &dest, true, true);
        assert!(ok, "{stderr}");
        assert_eq!(fs::read_to_string(dest.join("conf/new.txt")).unwrap(), "NEW");
        assert!(!dest.join("conf/old.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("file.txt")).unwrap(), "NEW");
        assert_eq!(fs::read_to_string(dest.join("plain.txt")).unwrap(), "NEW");
        assert!(sources.iter().all(|s| !s.exists()));
        assert!(leftovers(&dest).is_empty());

        // Without overwrite an existing entry stays, and so does its source
        fs::write(src.join("a.txt"), "NEW").unwrap();
        fs::write(src.join("b.txt"), "NEW").unwrap();
        fs::write(dest.join("a.txt"), "OLD").unwrap();
        let (ok, stderr) = run_transfer(&[src.join("a.txt"), src.join("b.txt")], &dest, true, false);
        assert!(ok, "{stderr}");
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "OLD");
        assert!(src.join("a.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("b.txt")).unwrap(), "NEW");
        assert!(!src.join("b.txt").exists());
    }

    /// A temporary directory, and one on another filesystem (/dev/shm), where
    /// there is one.
    fn two_filesystems() -> Option<(tempfile::TempDir, tempfile::TempDir)> {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir_in("/dev/shm").ok()?;
        let dev = |dir: &tempfile::TempDir| fs::metadata(dir.path()).unwrap().dev();
        (dev(&other) != dev(&tmp)).then_some((tmp, other))
    }

    /// Across filesystems a move is a copy, swapped in, after which the
    /// source goes. It keeps what the destination can hold, but does not fail
    /// for what it cannot: as root, `cp -a` fails outright where it cannot
    /// keep the owner (vfat and exFAT USB sticks refuse a chown to root),
    /// while `mv` only warns. A `cp` that fails whenever asked to keep the
    /// owner stands in for that. Needs /dev/shm on another filesystem than
    /// the temporary directory; skipped otherwise.
    #[test]
    fn elevated_move_across_filesystems() {
        use std::os::unix::fs::PermissionsExt;
        let Some((tmp, other)) = two_filesystems() else {
            eprintln!("skipped: no /dev/shm on another filesystem");
            return;
        };
        let dest = tmp.path().join("dest");
        fs::create_dir_all(dest.join("conf/sub")).unwrap();
        fs::write(dest.join("conf/old.txt"), "OLD").unwrap();
        let src = other.path().join("conf");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("bin/run"), "NEW").unwrap();
        fs::set_permissions(src.join("bin/run"), fs::Permissions::from_mode(0o751)).unwrap();
        std::os::unix::fs::symlink("bin/run", src.join("link")).unwrap();
        let strict_cp = fake_tool(
            tmp.path(),
            "cp",
            &format!(
                "for arg; do case $arg in -a|--archive|-p|--preserve=all|--preserve=*ownership*)\n\
                 echo 'cp: failed to preserve ownership' >&2; exit 1 ;; esac; done\nexec '{}' \"$@\"\n",
                find_in_path("cp").unwrap().display()
            ),
        );

        let sources = std::slice::from_ref(&src);
        let (ok, stderr) = run_transfer_with(sources, &dest, true, true, &[("cp", &strict_cp)]);
        assert!(ok, "{stderr}");
        assert!(!src.exists());
        assert!(!dest.join("conf/old.txt").exists());
        let run = dest.join("conf/bin/run");
        assert_eq!(fs::read_to_string(&run).unwrap(), "NEW");
        assert_eq!(fs::metadata(&run).unwrap().permissions().mode() & 0o7777, 0o751);
        assert_eq!(fs::read_link(dest.join("conf/link")).unwrap(), Path::new("bin/run"));
        assert!(leftovers(&dest).is_empty());

        // An entry that cannot be moved aside (a mount point) sends the
        // source back to its own filesystem
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("bin/run"), "NEWER").unwrap();
        let busy_mv = fake_tool(
            tmp.path(),
            "mv",
            &format!(
                "for last; do :; done\ncase $last in */old) echo busy >&2; exit 1 ;; esac\nexec '{}' \"$@\"\n",
                find_in_path("mv").unwrap().display()
            ),
        );
        let (ok, stderr) = run_transfer_with(sources, &dest, true, true, &[("mv", &busy_mv)]);
        assert!(!ok);
        assert!(stderr.contains("cannot be replaced"), "{stderr}");
        assert_eq!(fs::read_to_string(src.join("bin/run")).unwrap(), "NEWER");
        assert_eq!(fs::read_to_string(&run).unwrap(), "NEW");
        assert!(leftovers(&dest).is_empty());
    }

    /// The real case behind `elevated_move_across_filesystems`: a root that
    /// cannot give a file its owner. Inside `unshare --map-auto
    /// --map-root-user`, a file of uid 1000 is moved by the root of a nested
    /// `unshare --map-root-user`, which has no uid 1000 (its chown fails with
    /// EINVAL, as a chown to root on vfat fails with EPERM). Run:
    /// `unshare --map-auto --map-root-user target/debug/deps/f2filer-<hash>
    /// --ignored elevated_move_where_owners_cannot_be_kept`
    #[test]
    #[ignore = "needs root in a user namespace with other ids mapped"]
    fn elevated_move_where_owners_cannot_be_kept() {
        let (tmp, other) = two_filesystems().expect("needs /dev/shm on another filesystem");
        let dest = tmp.path().join("dest");
        fs::create_dir_all(dest.join("conf")).unwrap();
        fs::write(dest.join("conf/old.txt"), "OLD").unwrap();
        let src = other.path().join("conf");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("new.txt"), "NEW").unwrap();
        std::os::unix::fs::chown(src.join("new.txt"), Some(1000), Some(1000)).expect("uid 1000 must be mapped");

        let (program, args) = copy_or_move_command(std::slice::from_ref(&src), &dest, true, true, 0).unwrap();
        let out = Command::new("unshare")
            .arg("--map-root-user")
            .arg(find_in_path(program).unwrap())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(fs::read_to_string(dest.join("conf/new.txt")).unwrap(), "NEW");
        assert!(!dest.join("conf/old.txt").exists());
        assert!(!src.exists());
        assert!(leftovers(&dest).is_empty());
    }

    #[test]
    fn elevated_transfer_refuses_a_folder_others_can_change() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("a.txt"), "NEW").unwrap();
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o777)).unwrap();
        let (ok, stderr) = run_transfer(&[src.join("a.txt")], &dest, false, true);
        assert!(!ok);
        assert!(stderr.contains("other accounts can write"), "{stderr}");
        assert!(!dest.join("a.txt").exists());
        assert!(leftovers(&dest).is_empty());
        // Shared but sticky (like /tmp): others cannot rename root's entries
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(run_copy_command(&[src.join("a.txt")], &dest, true));
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "NEW");
    }

    #[test]
    fn private_dir_follows_only_folders_others_cannot_change() {
        use std::os::unix::fs::PermissionsExt;
        let uid = rustix::process::getuid().as_raw();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        if let Err(e) = private_dir(&base, uid) {
            eprintln!("skipped: the temporary directory itself is not private here ({e})");
            return;
        }
        let dest = base.join("dest");
        fs::create_dir_all(dest.join("sub")).unwrap();
        // Links and `..` resolve to the physical folder
        std::os::unix::fs::symlink("dest/sub", base.join("link")).unwrap();
        assert_eq!(private_dir(&base.join("link"), uid), Ok(dest.join("sub")));
        assert_eq!(private_dir(&base.join("link/.."), uid), Ok(dest.clone()));
        assert_eq!(private_entry(&base.join("link/x.txt"), uid), Ok(dest.join("sub/x.txt")));

        // Any folder on the way that others can write to is refused…
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(private_dir(&base.join("link"), uid).is_err());
        assert!(private_dir(&dest, uid).is_err());
        assert!(private_entry(&dest.join("x.txt"), uid).is_err());
        // …unless it is sticky and what is passed through belongs to the user
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(private_dir(&base.join("link"), uid), Ok(dest.join("sub")));

        fs::write(base.join("file"), "").unwrap();
        assert!(private_dir(&base.join("file"), uid).is_err());
        std::os::unix::fs::symlink("loop2", base.join("loop1")).unwrap();
        std::os::unix::fs::symlink("loop1", base.join("loop2")).unwrap();
        assert!(private_dir(&base.join("loop1"), uid).is_err());
        assert!(private_dir(Path::new("relative"), uid).is_err());
    }

    /// The folder of another account, on the way or as the destination, is
    /// refused: its owner could swap a name in it for a link before root
    /// gets there. Needs root in a user namespace with other ids mapped:
    /// `unshare --map-auto --map-root-user target/debug/deps/f2filer-<hash>
    /// --ignored private_dir_refuses_folders_of_other_accounts`. The host's
    /// root shows as 65534 there, so that stands in for the user.
    #[test]
    #[ignore = "needs root in a user namespace with other ids mapped"]
    fn private_dir_refuses_folders_of_other_accounts() {
        use std::os::unix::fs::{PermissionsExt, chown};
        let user = 65534;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        private_dir(&base, user).expect("the temporary directory must be reachable");
        let www = base.join("www");
        fs::create_dir_all(www.join("site")).unwrap();
        chown(&www, Some(33), Some(33)).unwrap();
        assert!(private_dir(&www, user).is_err());
        assert!(private_dir(&www.join("site"), user).is_err(), "site is root's, but www's owner can swap it");
        assert!(private_entry(&www.join("index.html"), user).is_err());
        // Root's own folder is fine
        chown(&www, Some(0), Some(0)).unwrap();
        assert_eq!(private_dir(&www.join("site"), user), Ok(www.join("site")));
        // In a shared sticky folder, an entry of another account is not
        fs::set_permissions(&www, fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(private_dir(&www.join("site"), user), Ok(www.join("site")));
        chown(www.join("site"), Some(33), Some(33)).unwrap();
        assert!(private_dir(&www.join("site"), user).is_err());
    }

    #[test]
    fn elevated_copy_without_overwrite_keeps_existing() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest) = (tmp.path().join("src"), tmp.path().join("dest"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(src.join("a.txt"), "NEW").unwrap();
        fs::write(src.join("b.txt"), "NEW").unwrap();
        fs::write(dest.join("a.txt"), "OLD").unwrap();
        run_copy_command(&[src.join("a.txt"), src.join("b.txt")], &dest, false);
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "OLD");
        assert_eq!(fs::read_to_string(dest.join("b.txt")).unwrap(), "NEW");
        assert!(leftovers(&dest).is_empty());
    }

    #[test]
    fn opened_program_is_reaped() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let opener = tmp.path().join("opener");
        fs::write(&opener, "#!/bin/sh\necho $$ > \"$1.pid\"\n").unwrap();
        fs::set_permissions(&opener, fs::Permissions::from_mode(0o755)).unwrap();
        let file = tmp.path().join("x.txt");
        let mut command = Command::new(&opener);
        command.arg(&file);
        // Falls through a launcher that is not installed
        spawn_first(vec![Command::new(tmp.path().join("missing")), command]).unwrap();

        let wait_for = |done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !done() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            done()
        };
        let pid_file = tmp.path().join("x.txt.pid");
        assert!(wait_for(&|| fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n'))));
        let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        // A child nobody waits for stays in /proc as a zombie
        assert!(wait_for(&|| !Path::new(&format!("/proc/{pid}")).exists()), "pid {pid} not reaped");

        assert!(spawn_first(vec![Command::new(tmp.path().join("missing"))]).is_err());
        assert!(spawn_first(vec![]).is_err());
    }

    #[test]
    fn find_desktop_file_rejects_paths() {
        let dirs = vec![PathBuf::from("/usr/share/applications")];
        assert_eq!(find_desktop_file(&dirs, "../../../etc/passwd"), None);
        assert_eq!(find_desktop_file(&dirs, "sub/x.desktop"), None);
        assert_eq!(find_desktop_file(&dirs, "not-a-desktop-file"), None);
    }

    #[test]
    fn uri_list_decodes_to_raw_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let list = b"# comment\r\n\
            file:///home/u/a%20b.txt\r\n\
            file://localhost/tmp/%83e%83X%83g\r\n\
            file://otherhost/x\r\n\
            https://example.com/\r\n\
            file:///tmp/100%25%zz\n\
            \n\
            file:///nul%00x\n";
        assert_eq!(
            parse_uri_list(list),
            vec![
                PathBuf::from("/home/u/a b.txt"),
                PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\x83e\x83X\x83g")),
                PathBuf::from("/tmp/100%%zz"),
            ]
        );
    }

    #[test]
    fn own_copy_pastes_links_and_non_utf8_names_as_copied() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let release = tmp.path().join("releases/v2.3");
        fs::create_dir_all(&release).unwrap();
        let link = tmp.path().join("current");
        std::os::unix::fs::symlink("releases/v2.3", &link).unwrap();
        let sjis = tmp.path().join(std::ffi::OsStr::from_bytes(b"\x83e\x83X\x83g.txt"));
        fs::write(&sjis, "x").unwrap();
        let dangling = tmp.path().join("dangling");
        std::os::unix::fs::symlink("nowhere", &dangling).unwrap();
        let plain = tmp.path().join("plain.txt");
        fs::write(&plain, "x").unwrap();

        let record = Published::resolve(&[link.clone(), sjis.clone(), dangling, plain.clone()]);
        // arboard drops what does not resolve
        assert_eq!(record.originals, vec![link.clone(), sjis.clone(), plain.clone()]);
        assert_eq!(record.canonical[0], release.canonicalize().unwrap());

        // X11 through arboard, which drops the name that is not UTF-8
        let read: Vec<PathBuf> = record.canonical.iter().filter(|p| p.to_str().is_some()).cloned().collect();
        assert_eq!(read.len(), 2);
        let pasted = paste_list(ClipboardList::Arboard { paths: read.clone(), ours: true }, Some(&record));
        assert_eq!(pasted, Ok(record.originals.clone()));
        // Only a name that is not UTF-8 was copied: arboard reads it as empty
        let record = Published::resolve(std::slice::from_ref(&sjis));
        let pasted = paste_list(ClipboardList::Arboard { paths: vec![], ours: true }, Some(&record));
        assert_eq!(pasted, Ok(vec![sjis.clone()]));
    }

    /// The record of f2filer's last copy must not stand in for what another
    /// application put on the clipboard since, even when that reads the same.
    #[test]
    fn record_is_not_used_for_another_applications_list() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let sjis = tmp.path().join(std::ffi::OsStr::from_bytes(b"\x83e\x83X\x83g.txt"));
        fs::write(&sjis, "x").unwrap();
        // arboard reads a list of names that are not UTF-8 as empty, and so
        // `smb://server/share/report.pdf` copied in a file manager later
        let record = Published::resolve(std::slice::from_ref(&sjis));
        let foreign = ClipboardList::Arboard { paths: vec![], ours: false };
        assert!(paste_list(foreign, Some(&record)).is_err());
        assert!(paste_list(ClipboardList::Foreign(vec![]), Some(&record)).is_err());
        // Another application's list naming what f2filer copied (a link's
        // target, say) is pasted as it is
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        let record = Published::resolve(std::slice::from_ref(&link));
        let foreign = ClipboardList::Arboard { paths: record.canonical.clone(), ours: false };
        assert_eq!(paste_list(foreign, Some(&record)), Ok(record.canonical.clone()));
        let other = vec![PathBuf::from("/elsewhere/x")];
        let foreign = ClipboardList::Arboard { paths: other.clone(), ours: false };
        assert_eq!(paste_list(foreign, Some(&record)), Ok(other));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_list_round_trips_any_name() {
        use std::os::unix::ffi::OsStrExt;
        let paths = vec![
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\x83e\x83X\x83g.txt")),
            PathBuf::from("/tmp/a b%20#?;\r\nc.txt"),
            PathBuf::from("/tmp/日本語/ä"),
        ];
        let list = uri_list(&paths);
        assert!(list.is_ascii());
        assert_eq!(parse_uri_list(&list), paths);

        // On Wayland f2filer's own list is pasted as copied; another
        // application's list as read, even when it names the same files
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        let record = Published::resolve(std::slice::from_ref(&link));
        let own = ClipboardList::Own(parse_uri_list(&uri_list(&record.originals)));
        assert_eq!(paste_list(own, None), Ok(vec![link]));
        let foreign = ClipboardList::Foreign(parse_uri_list(&uri_list(&record.canonical)));
        assert_eq!(paste_list(foreign, Some(&record)), Ok(record.canonical.clone()));
    }

    /// f2filer's own copy pastes as copied; what another application copies
    /// afterwards pastes as it is. Needs a display server of its own, never
    /// the user's: Wayland `WLR_BACKENDS=headless WLR_RENDERER=pixman sway`
    /// (own XDG_RUNTIME_DIR, `xwayland disable`) with `wl-copy` on PATH, or
    /// X11 `Xvfb :97` with `xclip`; then `cargo test -- --ignored
    /// clipboard_round_trip` with only that display in the environment.
    #[test]
    #[ignore = "needs an isolated display server"]
    fn clipboard_round_trip() {
        use std::io::Write;
        use std::os::unix::ffi::OsStrExt;
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        fs::create_dir(&target).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink("target", &link).unwrap();
        let sjis = tmp.path().join(std::ffi::OsStr::from_bytes(b"\x83e\x83X\x83g.txt"));
        fs::write(&sjis, "x").unwrap();
        let paste = || paste_files_from_clipboard().map(|read| read.map(|(paths, _)| paths));
        let foreign_copy = |list: &[u8]| {
            let mut command = if wayland {
                Command::new("wl-copy")
            } else {
                let mut xclip = Command::new("xclip");
                xclip.args(["-selection", "clipboard"]);
                xclip
            };
            let mut child = command
                .args(["-t", "text/uri-list"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(list).unwrap();
            // Both go on serving the clipboard in the background
            child.wait().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
        };
        // What other applications read
        let read_as_other_app = |mime: &str| {
            let output = if wayland {
                Command::new("wl-paste").args(["-n", "-t", mime]).output()
            } else {
                Command::new("xclip").args(["-o", "-selection", "clipboard", "-t", mime]).output()
            };
            output.unwrap().stdout
        };

        // f2filer's own copy: a link and a name that is not UTF-8, as copied
        assert_eq!(copy_files_to_clipboard(&[link.clone(), sjis.clone()], false), Ok(2));
        let uri_list = String::from_utf8(read_as_other_app("text/uri-list")).unwrap();
        let expected: Vec<PathBuf> = [&target, &sjis].iter().map(|p| p.canonicalize().unwrap()).collect();
        assert_eq!(parse_uri_list(uri_list.as_bytes()), expected, "{uri_list}");
        assert_eq!(paste(), Ok(Some(vec![link.clone(), sjis.clone()])));
        assert_eq!(copy_files_to_clipboard(std::slice::from_ref(&sjis), false), Ok(1));
        assert_eq!(paste(), Ok(Some(vec![sjis.clone()])));
        // Another application's list without a local file
        foreign_copy(b"smb://server/share/report.pdf\r\n");
        assert!(paste().is_err());
        // Another application's list naming the link's target, after f2filer
        // copied the link: the target is pasted
        let canonical = target.canonicalize().unwrap();
        assert_eq!(copy_files_to_clipboard(std::slice::from_ref(&link), false), Ok(1));
        foreign_copy(format!("file://{}\r\n", canonical.display()).as_bytes());
        assert_eq!(paste(), Ok(Some(vec![canonical])));
    }

    #[test]
    fn foreign_list_keeps_only_local_absolute_paths() {
        let read = vec![PathBuf::from("/a.txt\r"), PathBuf::from("host/x")];
        let foreign = ClipboardList::Arboard { paths: read, ours: false };
        assert_eq!(paste_list(foreign, None), Ok(vec![PathBuf::from("/a.txt")]));
        let foreign = ClipboardList::Arboard { paths: vec![PathBuf::from("host/x")], ours: false };
        assert!(paste_list(foreign, None).is_err());
        assert!(paste_list(ClipboardList::Foreign(vec![]), None).is_err());
    }

    #[test]
    fn strip_trailing_cr_removes_crlf_residue() {
        assert_eq!(strip_trailing_cr(PathBuf::from("/a/b.txt\r")), PathBuf::from("/a/b.txt"));
        assert_eq!(strip_trailing_cr(PathBuf::from("/a/b.txt")), PathBuf::from("/a/b.txt"));
    }

    #[test]
    fn mode_string_matches_ls() {
        assert_eq!(mode_string(0o100644, false), "-rw-r--r--");
        assert_eq!(mode_string(0o40755, true), "drwxr-xr-x");
        assert_eq!(mode_string(0o104755, false), "-rwsr-xr-x");
        assert_eq!(mode_string(0o41777, true), "drwxrwxrwt");
        assert_eq!(mode_string(0o102640, false), "-rw-r-S---");
    }

    #[test]
    fn parse_id_name_finds_third_field() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\nalice:x:1000:100::/home/alice:/bin/zsh\n";
        assert_eq!(parse_id_name(passwd, 1000), Some("alice".to_string()));
        assert_eq!(parse_id_name(passwd, 0), Some("root".to_string()));
        assert_eq!(parse_id_name(passwd, 42), None);
        assert_eq!(parse_id_name("broken line\n", 0), None);
    }

    #[test]
    fn group_thousands_inserts_commas() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1000), "1,000");
        assert_eq!(group_thousands(1234567), "1,234,567");
    }
}

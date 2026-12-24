use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use parking_lot::Mutex;
use std::time::{Duration, SystemTime};

use eframe::egui;

/// Unix permissions and ownership of an entry.
#[cfg_attr(windows, allow(dead_code))] // never constructed there
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnixAttrs {
    /// st_mode: file type and permission bits.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

impl UnixAttrs {
    /// None on Windows, which has no such attributes.
    #[cfg(unix)]
    pub fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(UnixAttrs { mode: metadata.mode(), uid: metadata.uid(), gid: metadata.gid() })
    }

    #[cfg(not(unix))]
    pub fn of(_metadata: &std::fs::Metadata) -> Option<Self> {
        None
    }
}

/// User and group names by id, for the owner column.
#[derive(Default)]
pub struct AccountNames {
    pub users: HashMap<u32, String>,
    pub groups: HashMap<u32, String>,
}

impl AccountNames {
    /// "user:group", with the number of an id that has no name.
    pub fn owner_label(&self, attrs: &UnixAttrs) -> String {
        let label = |names: &HashMap<u32, String>, id: u32| {
            names.get(&id).cloned().unwrap_or_else(|| id.to_string())
        };
        format!("{}:{}", label(&self.users, attrs.uid), label(&self.groups, attrs.gid))
    }
}

/// `ls -l` style file type and permission bits, including setuid/setgid/sticky.
pub fn mode_string(mode: u32) -> String {
    let mut s = String::with_capacity(10);
    s.push(match mode & 0o170000 {
        0o040000 => 'd',
        0o120000 => 'l',
        0o010000 => 'p',
        0o140000 => 's',
        0o060000 => 'b',
        0o020000 => 'c',
        _ => '-',
    });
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

#[derive(Clone, Debug)]
pub struct FileItem {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// True for directories and for symlinks to directories (both can be entered).
    pub is_dir: bool,
    /// The entry itself is a symlink. Recursive walks must not descend through it.
    pub is_symlink: bool,
    /// FIFO, socket or device node: opening one can block forever or touch
    /// hardware, so it is never previewed.
    pub is_special: bool,
    /// False for a symlink listed by itself (`from_path_unresolved`) whose
    /// target has not been looked up yet: until then `is_dir`, `size` and
    /// `is_special` describe the link, not what it points to, and finding out
    /// means stat()ing into a filesystem that may not answer.
    pub resolved: bool,
    pub is_hidden: bool,
    pub extension: String,
    pub cached_size: String,
    pub cached_date: String,
    /// Like `size`, a resolved symlink's are its target's.
    pub attrs: Option<UnixAttrs>,
}

impl FileItem {
    /// Describe the entry at `path`, a symlink by its target
    /// (`display_metadata`). That stat()s into whatever filesystem the link
    /// points to, which blocks for as long as an unreachable mount does:
    /// never call this on the UI thread.
    pub fn from_path(path: &Path) -> Option<Self> {
        let (metadata, is_symlink) = display_metadata(path).ok()?;
        Self::from_metadata(path, &metadata, is_symlink, true)
    }

    /// Describe the entry at `path` by itself (lstat): a symlink shows its own
    /// data, and its target is never touched (`resolved` is false for it).
    pub fn from_path_unresolved(path: &Path) -> Option<Self> {
        let metadata = path.symlink_metadata().ok()?;
        let is_symlink = metadata.file_type().is_symlink();
        Self::from_metadata(path, &metadata, is_symlink, !is_symlink)
    }

    fn from_metadata(path: &Path, metadata: &std::fs::Metadata, is_symlink: bool, resolved: bool) -> Option<Self> {
        let name = path.file_name()?.to_string_lossy().to_string();
        let is_dir = metadata.is_dir();
        // A dangling symlink keeps its own (symlink) type and is not special
        let is_special = !is_dir && !metadata.is_file() && !metadata.file_type().is_symlink();
        let size = if is_dir { 0 } else { metadata.len() };
        let modified = metadata.modified().ok();
        let extension = if is_dir {
            String::new()
        } else {
            path.extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_default()
        };

        let is_hidden = is_hidden_file(metadata, &name);

        let cached_size = if is_dir {
            String::new()
        } else {
            format_size(size)
        };
        let cached_date = match modified {
            Some(time) => {
                let datetime: chrono::DateTime<chrono::Local> = time.into();
                datetime.format("%Y-%m-%d %H:%M").to_string()
            }
            None => String::new(),
        };

        Some(FileItem {
            name,
            path: path.to_path_buf(),
            size,
            modified,
            is_dir,
            is_symlink,
            is_special,
            resolved,
            is_hidden,
            extension,
            cached_size,
            cached_date,
            attrs: UnixAttrs::of(metadata),
        })
    }

    pub fn formatted_ext(&self) -> &str {
        if self.is_dir {
            "<DIR>"
        } else {
            &self.extension
        }
    }

    pub fn formatted_size(&self) -> &str {
        &self.cached_size
    }

    pub fn formatted_date(&self) -> &str {
        &self.cached_date
    }
}

/// Metadata that describes what an entry is, for listing it: a symlink is
/// described by its target, so a link to a directory shows and opens as one,
/// while a dangling link falls back to its own data. Also returns whether the
/// entry itself is a symlink.
pub fn display_metadata(path: &Path) -> std::io::Result<(std::fs::Metadata, bool)> {
    let link_meta = path.symlink_metadata()?;
    if link_meta.file_type().is_symlink() {
        Ok((std::fs::metadata(path).unwrap_or(link_meta), true))
    } else {
        Ok((link_meta, false))
    }
}

pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;

    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Hidden by name or, on Windows, by the attributes in `metadata` (the
/// entry's own, or a resolved symlink's target's): reading them again from the
/// path would follow a link, on the UI thread for an unresolved listing.
#[cfg(windows)]
fn is_hidden_file(metadata: &std::fs::Metadata, name: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    name.starts_with('.') || metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(windows))]
fn is_hidden_file(_metadata: &std::fs::Metadata, name: &str) -> bool {
    name.starts_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_label_falls_back_to_the_id() {
        let names = AccountNames {
            users: HashMap::from([(1000, "alice".to_string())]),
            groups: HashMap::from([(100, "users".to_string())]),
        };
        assert_eq!(names.owner_label(&UnixAttrs { mode: 0, uid: 1000, gid: 100 }), "alice:users");
        assert_eq!(names.owner_label(&UnixAttrs { mode: 0, uid: 7, gid: 8 }), "7:8");
    }

    #[test]
    fn mode_string_matches_ls() {
        assert_eq!(mode_string(0o100644), "-rw-r--r--");
        assert_eq!(mode_string(0o40755), "drwxr-xr-x");
        assert_eq!(mode_string(0o104755), "-rwsr-xr-x");
        assert_eq!(mode_string(0o41777), "drwxrwxrwt");
        assert_eq!(mode_string(0o102640), "-rw-r-S---");
        assert_eq!(mode_string(0o120777), "lrwxrwxrwx");
        assert_eq!(mode_string(0o010600), "prw-------");
    }

    #[test]
    fn format_size_bytes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1), "1 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn format_size_kilobytes() {
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1023), "1023.0 KB");
    }

    #[test]
    fn format_size_megabytes() {
        assert_eq!(format_size(1024 * 1024), "1.0 MB");
        assert_eq!(format_size(1024 * 1024 * 500), "500.0 MB");
    }

    #[test]
    fn format_size_gigabytes() {
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0 GB");
        assert_eq!(format_size(1024 * 1024 * 1024 * 2), "2.0 GB");
    }

    fn make_dir(name: &str) -> FileItem {
        FileItem {
            name: name.to_string(),
            path: PathBuf::from(name),
            size: 0,
            modified: None,
            is_dir: true,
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

    #[test]
    fn file_item_formatted_ext_dir() {
        let item = make_dir("testdir");
        assert_eq!(item.formatted_ext(), "<DIR>");
    }

    #[test]
    fn file_item_formatted_size_dir() {
        let item = make_dir("testdir");
        assert_eq!(item.formatted_size(), "");
    }

    #[test]
    fn read_directory_no_dotdot() {
        let dir = std::env::current_dir().unwrap();
        let entries = read_directory(&dir);
        // ".." should not be included in directory listing
        assert!(entries.iter().all(|e| e.name != ".."));
    }

    #[cfg(unix)]
    #[test]
    fn read_directory_does_not_follow_links() {
        let dir = std::env::temp_dir().join(format!("f2filer-read-dir-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("file.txt"), "hello world").unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(dir.join("file.txt"), dir.join("filelink")).unwrap();

        // Listed by the links themselves (lstat): stat() through a link would
        // block for as long as the filesystem it points into does
        let entries = read_directory(&dir);
        let get = |name: &str| entries.iter().find(|e| e.name == name).unwrap();
        let own_len = |name: &str| dir.join(name).symlink_metadata().unwrap().len();
        assert!(get("dirlink").is_symlink && !get("dirlink").is_dir);
        assert_eq!(get("filelink").size, own_len("filelink"));
        assert!(!get("filelink").is_special);
        // Marked as not known yet; everything else is fully described by lstat
        assert!(!get("dirlink").resolved && !get("filelink").resolved);
        assert!(get("real").resolved && get("file.txt").resolved);

        // Described by their targets once resolved (off the UI thread)
        let dirlink = FileItem::from_path(&dir.join("dirlink")).unwrap();
        assert!(dirlink.is_symlink && dirlink.is_dir && dirlink.resolved);
        assert_eq!(FileItem::from_path(&dir.join("filelink")).unwrap().size, 11);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── symlink target lookups ──

    /// Holds back lookups until opened, the way stat() through a link into an
    /// unreachable mount does.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        cond: parking_lot::Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let mut open = self.open.lock();
            while !*open {
                self.cond.wait(&mut open);
            }
        }

        fn open(&self) {
            *self.open.lock() = true;
            self.cond.notify_all();
        }
    }

    /// A lookup that never returns for links named "dead…" until `gate`
    /// opens, counting the calls for each link.
    fn gated_lookup(
        gate: &Arc<Gate>,
        calls: &Arc<Mutex<Vec<PathBuf>>>,
    ) -> impl Fn(&Path) -> Option<FileItem> + Send + Sync + 'static {
        let (gate, calls) = (Arc::clone(gate), Arc::clone(calls));
        move |path: &Path| {
            calls.lock().push(path.to_path_buf());
            let name = path.file_name()?.to_string_lossy().into_owned();
            if name.starts_with("dead") {
                gate.wait();
            }
            Some(FileItem { path: path.to_path_buf(), ..make_dir(&name) })
        }
    }

    fn wait_for_result(lookups: &LinkLookups, found: &mut Vec<FileItem>, name: &str) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            found.extend(lookups.take_results());
            if found.iter().any(|e| e.name == name) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn stuck_links_do_not_hold_up_the_others() {
        let (gate, calls) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
        let lookups = LinkLookups::default();
        // More stuck links than lookups run at once, listed before a healthy one
        let mut links: Vec<PathBuf> =
            (0..LINK_LOOKUP_THREADS + 2).map(|i| PathBuf::from(format!("/d/dead{i}"))).collect();
        links.push(PathBuf::from("/d/ok"));
        let done = lookups.start_with(links, None, gated_lookup(&gate, &calls));

        let mut found = Vec::new();
        assert!(wait_for_result(&lookups, &mut found, "ok"), "the healthy link was never looked up");
        assert_eq!(found.len(), 1, "only the healthy link can have been looked up");
        assert!(matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty)), "the stuck lookups are still running");

        gate.open();
        assert_eq!(done.recv_timeout(Duration::from_secs(10)), Err(mpsc::RecvTimeoutError::Disconnected));
        found.extend(lookups.take_results());
        assert_eq!(found.len(), LINK_LOOKUP_THREADS + 3);
        assert!(lookups.in_flight.lock().is_empty());
    }

    #[test]
    fn a_link_being_looked_up_is_not_looked_up_again() {
        let (gate, calls) = (Arc::new(Gate::default()), Arc::new(Mutex::new(Vec::new())));
        let lookups = LinkLookups::default();
        let dead = PathBuf::from("/d/dead");
        let _first = lookups.start_with(vec![dead.clone()], None, gated_lookup(&gate, &calls));
        // Until its lookup has started, a second one could not be told apart
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !calls.lock().contains(&dead) {
            assert!(std::time::Instant::now() < deadline, "the lookup never started");
            std::thread::sleep(Duration::from_millis(5));
        }

        // A refresh asks for every link again while the dead one is stuck
        let mut found = Vec::new();
        let _second = lookups.start_with(vec![dead.clone(), PathBuf::from("/d/ok")], None, gated_lookup(&gate, &calls));
        assert!(wait_for_result(&lookups, &mut found, "ok"));
        assert_eq!(calls.lock().iter().filter(|p| **p == dead).count(), 1);

        // Once its lookup has returned, the link can be looked up again
        gate.open();
        assert!(wait_for_result(&lookups, &mut found, "dead"));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while lookups.in_flight.lock().contains(&dead) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let third = lookups.start_with(vec![dead.clone()], None, gated_lookup(&gate, &calls));
        assert_eq!(third.recv_timeout(Duration::from_secs(10)), Err(mpsc::RecvTimeoutError::Disconnected));
        assert_eq!(calls.lock().iter().filter(|p| **p == dead).count(), 2);
    }
}

/// List `dir` with each entry described by itself (lstat), never following a
/// symlink into the filesystem it points to. `LinkLookups` describes the
/// links by their targets afterwards.
pub fn read_directory(dir: &Path) -> Vec<FileItem> {
    let mut entries = Vec::new();

    if let Ok(read_dir) = std::fs::read_dir(dir) {
        for entry in read_dir.flatten() {
            if let Some(item) = FileItem::from_path_unresolved(&entry.path()) {
                entries.push(item);
            }
        }
    }

    entries
}

/// How many symlink target lookups run at once.
const LINK_LOOKUP_THREADS: usize = 8;
/// A lookup that has not returned after this long is taken to be stuck on an
/// unreachable mount: it keeps its thread, but stops holding up the others.
const LINK_LOOKUP_STALL: Duration = Duration::from_millis(250);

/// Looks up what symlinks point to (`FileItem::from_path`) off the UI thread.
/// stat() through a link blocks for as long as the filesystem it points into
/// does (minutes, or for good, for an unreachable NFS server), so the lookups
/// must neither run on the UI thread nor hold up the listing, and each link
/// is looked up on its own: one stuck link must not keep the others (a
/// healthy link to a directory) shown as the links' own data.
#[derive(Clone, Default)]
pub struct LinkLookups {
    /// Finished lookups, for the panel to apply (`take_results`).
    results: Arc<Mutex<Vec<FileItem>>>,
    /// Links being looked up right now, some maybe stuck for good: not
    /// looked up a second time, which would only add another stuck thread.
    in_flight: Arc<Mutex<HashSet<PathBuf>>>,
}

impl LinkLookups {
    /// Look up `links` (those not being looked up already), each result
    /// pushed as it comes, with a frame requested from `repaint` to show it.
    /// The returned receiver disconnects once all of them have been looked up.
    pub fn start(&self, links: Vec<PathBuf>, repaint: Option<egui::Context>) -> mpsc::Receiver<()> {
        self.start_with(links, repaint, FileItem::from_path)
    }

    fn start_with(
        &self,
        links: Vec<PathBuf>,
        repaint: Option<egui::Context>,
        lookup: impl Fn(&Path) -> Option<FileItem> + Send + Sync + 'static,
    ) -> mpsc::Receiver<()> {
        let (done_tx, done_rx) = mpsc::channel();
        let links: Vec<PathBuf> = {
            let mut in_flight = self.in_flight.lock();
            links.into_iter().filter(|path| in_flight.insert(path.clone())).collect()
        };
        if links.is_empty() {
            return done_rx;
        }
        let lookups = self.clone();
        let lookup = Arc::new(lookup);
        std::thread::spawn(move || {
            let (free_tx, free_rx) = mpsc::channel();
            let mut running = 0;
            for path in links {
                if running == LINK_LOOKUP_THREADS {
                    // A thread frees up when its lookup returns, or when it
                    // has been stuck long enough to no longer count
                    let _ = free_rx.recv_timeout(LINK_LOOKUP_STALL);
                    running -= 1;
                }
                running += 1;
                let (lookups, lookup, repaint) = (lookups.clone(), Arc::clone(&lookup), repaint.clone());
                let (done_tx, free_tx) = (done_tx.clone(), free_tx.clone());
                std::thread::spawn(move || {
                    let _done = done_tx;
                    let item = lookup(&path);
                    // Before the result is pushed: whoever sees the result
                    // can also look the link up again
                    lookups.in_flight.lock().remove(&path);
                    if let Some(item) = item {
                        lookups.results.lock().push(item);
                        if let Some(ctx) = &repaint {
                            ctx.request_repaint();
                        }
                    }
                    let _ = free_tx.send(());
                });
            }
        });
        done_rx
    }

    /// The lookups finished since the last call.
    pub fn take_results(&self) -> Vec<FileItem> {
        std::mem::take(&mut *self.results.lock())
    }

    /// How many lookups are running (or stuck), for the experiment in panel.rs.
    #[cfg(all(test, unix))]
    pub fn in_flight(&self) -> usize {
        self.in_flight.lock().len()
    }
}

/// Kernel pseudo filesystems: thousands of generated entries, some of them
/// unreadable or slow. A recursive search skips them unless it started inside one.
#[cfg(not(windows))]
fn is_pseudo_fs_root(dir: &Path, search_root: &Path) -> bool {
    const PSEUDO_ROOTS: [&str; 4] = ["/proc", "/sys", "/dev", "/run"];
    PSEUDO_ROOTS
        .iter()
        .any(|r| dir == Path::new(r) && !search_root.starts_with(r))
}

#[cfg(windows)]
fn is_pseudo_fs_root(_dir: &Path, _search_root: &Path) -> bool {
    false
}

const RECURSIVE_SEARCH_LIMIT: usize = 100_000;
const RECURSIVE_BATCH_SIZE: usize = 500;

/// Recursively collect files under `root` in BFS order, streaming batches
/// into `sink`. Sets `done` to true when finished. Respects `show_hidden`.
pub fn read_directory_recursive_streaming(
    root: &Path,
    show_hidden: bool,
    sink: &Mutex<Vec<FileItem>>,
    done: &std::sync::atomic::AtomicBool,
    repaint: &egui::Context,
) {
    let mut batch = Vec::with_capacity(RECURSIVE_BATCH_SIZE);
    let mut total = 0usize;
    let mut queue = VecDeque::new();
    queue.push_back(root.to_path_buf());

    while let Some(dir) = queue.pop_front() {
        let Ok(read_dir) = std::fs::read_dir(&dir) else { continue };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Some(mut item) = FileItem::from_path(&path) else {
                continue;
            };
            if !show_hidden && item.is_hidden {
                continue;
            }
            if item.is_dir {
                // Never descend through a symlink: links to an ancestor
                // (e.g. /proc/self/root -> /) would loop until the result cap
                if !item.is_symlink && !is_pseudo_fs_root(&path, root) {
                    queue.push_back(path);
                }
                continue;
            }
            // Set name to relative path from root
            if let Ok(rel) = path.strip_prefix(root) {
                #[cfg(windows)]
                {
                    item.name = rel.to_string_lossy().replace('\\', "/");
                }
                // '\' is an ordinary file name character on Unix
                #[cfg(not(windows))]
                {
                    item.name = rel.to_string_lossy().into_owned();
                }
            }
            batch.push(item);
            total += 1;
            if batch.len() >= RECURSIVE_BATCH_SIZE {
                sink.lock().append(&mut batch);
                repaint.request_repaint();
            }
            if total >= RECURSIVE_SEARCH_LIMIT {
                if !batch.is_empty() {
                    sink.lock().append(&mut batch);
                }
                done.store(true, std::sync::atomic::Ordering::Release);
                repaint.request_repaint();
                return;
            }
        }
    }

    if !batch.is_empty() {
        sink.lock().append(&mut batch);
    }
    done.store(true, std::sync::atomic::Ordering::Release);
    repaint.request_repaint();
}

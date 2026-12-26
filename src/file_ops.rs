use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use parking_lot::Mutex;

#[derive(Debug)]
pub enum FileOpError {
    IoError(std::io::Error),
    TrashError(String),
    AlreadyExists(PathBuf),
}

impl std::fmt::Display for FileOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileOpError::IoError(e) => write!(f, "IO error: {}", e),
            FileOpError::TrashError(e) => write!(f, "Trash error: {}", e),
            FileOpError::AlreadyExists(p) => write!(f, "Already exists: {}", p.display()),
        }
    }
}

impl FileOpError {
    pub(crate) fn is_permission_denied(&self) -> bool {
        match self {
            FileOpError::IoError(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
            // The Windows shell reports these failures only as text. (On Linux
            // "os error 5" is EIO, an I/O error, not a permission problem.)
            #[cfg(windows)]
            FileOpError::TrashError(msg) => {
                msg.contains("Access is denied")
                    || msg.contains("アクセスが拒否されました")
                    || msg.contains("os error 5")
                    || msg.contains("Some operations were aborted")
            }
            _ => false,
        }
    }
}

impl From<std::io::Error> for FileOpError {
    fn from(e: std::io::Error) -> Self {
        FileOpError::IoError(e)
    }
}

fn invalid_input(message: String) -> FileOpError {
    FileOpError::IoError(std::io::Error::new(std::io::ErrorKind::InvalidInput, message))
}

/// What a recursive copy, size count or archive walk does with an entry.
#[derive(Clone, Copy, PartialEq, Debug)]
#[cfg_attr(windows, allow(dead_code))] // Windows only ever sees Dir and File
enum WalkKind {
    Dir,
    File,
    /// Reproduced as a link, never followed.
    Symlink,
    /// FIFO, socket or device node: reading one blocks forever (a FIFO with
    /// no writer) or never ends (/dev/zero), so walks skip it.
    Special,
}

/// Classify `path` for a recursive walk. On Unix nothing is followed: a
/// symlink to an ancestor would recurse until the disk fills, and a link to
/// `/` would copy the whole system. Windows keeps following links and
/// junctions, as it always has.
fn walk_kind(path: &Path) -> std::io::Result<WalkKind> {
    #[cfg(not(windows))]
    {
        let file_type = fs::symlink_metadata(path)?.file_type();
        Ok(if file_type.is_symlink() {
            WalkKind::Symlink
        } else if file_type.is_dir() {
            WalkKind::Dir
        } else if file_type.is_file() {
            WalkKind::File
        } else {
            WalkKind::Special
        })
    }
    #[cfg(windows)]
    Ok(if path.is_dir() { WalkKind::Dir } else { WalkKind::File })
}

/// Recreate the symlink `src` at `dest` with the same, possibly relative,
/// target (like `cp -P`).
#[cfg(not(windows))]
fn copy_symlink(src: &Path, dest: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(src)?, dest).map_err(|e| symlink_error(e, dest))
}

/// FAT and exFAT have no symlinks, and Linux reports that as EPERM, which
/// reads as a permission problem and would offer an administrator retry that
/// cannot help either. Report it as unsupported instead.
#[cfg(not(windows))]
fn symlink_error(e: std::io::Error, dest: &Path) -> std::io::Error {
    use rustix::io::Errno;
    let raw = e.raw_os_error();
    if raw == Some(Errno::PERM.raw_os_error()) || raw == Some(Errno::OPNOTSUPP.raw_os_error()) {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("Destination filesystem does not support symbolic links: {}", dest.display()),
        )
    } else {
        e
    }
}

#[cfg(windows)]
fn copy_symlink(src: &Path, _dest: &Path) -> std::io::Result<()> {
    // `walk_kind` never reports links on Windows
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("Cannot copy symlink: {}", src.display()),
    ))
}

fn special_file_error(path: &Path) -> FileOpError {
    invalid_input(format!("Not a regular file (FIFO, socket or device): {}", path.display()))
}

/// Give a copied directory its source's permission bits. Done after the
/// contents are in, so a read-only source directory does not block filling
/// the copy. Best effort, like `cp -R --preserve=mode`.
fn copy_dir_permissions(src: &Path, dest: &Path) {
    #[cfg(not(windows))]
    if let Ok(meta) = fs::metadata(src) {
        let _ = fs::set_permissions(dest, meta.permissions());
    }
    #[cfg(windows)]
    let _ = (src, dest);
}

/// True if anything, a dangling symlink included, occupies `path`.
/// `Path::exists` follows links and calls a dangling one absent, and writing
/// to that "absent" path creates the link's target, wherever it points.
pub fn entry_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Whether `a` and `b` are the same directory entry (or hard links to one file).
#[cfg(not(windows))]
fn same_entry(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(windows)]
fn same_entry(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Refuse a copy or move onto the source itself (same directory, or the same
/// file reached by another path), into the source's own subtree, or over a
/// folder that holds the source. Replacing such a destination deletes the
/// source, and copying a directory into itself never ends.
fn ensure_distinct(src: &Path, dest_path: &Path) -> Result<(), FileOpError> {
    if entry_exists(dest_path) && same_entry(src, dest_path) {
        return Err(invalid_input(format!(
            "Source and destination are the same: {}",
            src.display()
        )));
    }
    let (src, dest_path) = (std::path::absolute(src)?, std::path::absolute(dest_path)?);
    let (Some(src_dir), Some(dest_dir)) = (src.parent(), dest_path.parent()) else {
        return Ok(());
    };
    // Replacing a/x with a/x/x would delete the source along with a/x. Only a
    // real folder: replacing a symlink removes just the link
    if fs::symlink_metadata(&dest_path).is_ok_and(|meta| meta.is_dir())
        && is_within(src_dir, &dest_path)?
    {
        return Err(invalid_input(format!(
            "Destination contains the source: {}",
            dest_path.display()
        )));
    }
    if walk_kind(&src)? == WalkKind::Dir && is_within(dest_dir, &src)? {
        return Err(invalid_input(format!(
            "Cannot copy or move a folder into itself: {}",
            src.display()
        )));
    }
    Ok(())
}

/// Whether the absolute path `inner` is `outer` or lies below it, comparing
/// real paths (symlinks resolved). Windows cannot resolve real paths on some
/// volumes (ImDisk RAM disks fail with "Incorrect function"); there the paths
/// are compared as written (`lexically_within`). Unix keeps the strict
/// check: a symlink in a path is exactly what can hide the overlap.
fn is_within(inner: &Path, outer: &Path) -> std::io::Result<bool> {
    match (inner.canonicalize(), outer.canonicalize()) {
        (Ok(inner), Ok(outer)) => Ok(inner.starts_with(outer)),
        #[cfg(windows)]
        _ => Ok(lexically_within(inner, outer)),
        #[cfg(not(windows))]
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

/// `inner.starts_with(outer)` as Windows compares paths: names ignoring
/// case (`Path` compares them exactly, so a folder typed as `r:\WORK\proj`
/// would not be found inside `R:\work\proj`), and `\\?\C:\` the same as
/// `C:\` and `\\?\UNC\server\share` as `\\server\share`.
#[cfg(windows)]
fn lexically_within(inner: &Path, outer: &Path) -> bool {
    use std::path::{Component, Prefix};
    fn key(component: Component) -> String {
        let text = match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => format!("{}:", letter as char),
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(
                    r"\\{}\{}",
                    server.to_string_lossy(),
                    share.to_string_lossy()
                ),
                _ => prefix.as_os_str().to_string_lossy().into_owned(),
            },
            other => other.as_os_str().to_string_lossy().into_owned(),
        };
        text.to_lowercase()
    }
    let mut inner = inner.components();
    outer
        .components()
        .all(|component| inner.next().is_some_and(|i| key(i) == key(component)))
}

/// Check that `src` may go to `dest_path` (see `ensure_distinct`), and
/// whether an entry there has to be replaced. An existing entry is an error
/// unless overwriting, and so is a folder to be replaced that holds a mount.
fn check_destination(src: &Path, dest_path: &Path, overwrite: bool) -> Result<bool, FileOpError> {
    ensure_distinct(src, dest_path)?;
    let occupied = entry_exists(dest_path);
    if occupied && !overwrite {
        return Err(FileOpError::AlreadyExists(dest_path.to_path_buf()));
    }
    if occupied {
        ensure_no_mounts_within(dest_path)?;
    }
    Ok(occupied)
}

/// Put a new entry at the occupied `dest_path` with `put`, which creates it
/// there and leaves nothing behind when it fails. The old entry is renamed
/// aside first, renamed back if `put` fails, and deleted only once `put` has
/// succeeded, so a failed or cancelled overwrite keeps it. Renaming moves a
/// symlink itself: the new entry never goes through an existing link.
fn replace_entry(
    dest_path: &Path,
    put: impl FnOnce() -> Result<(), FileOpError>,
) -> Result<(), FileOpError> {
    let old = unused_sibling(dest_path);
    fs::rename(dest_path, &old)?;
    if let Err(e) = put() {
        if let Err(back) = fs::rename(&old, dest_path) {
            return Err(std::io::Error::other(format!(
                "{e}; the entry it was to replace could not be put back and is at {}: {back}",
                old.display()
            ))
            .into());
        }
        return Err(e);
    }
    remove_owned(&old).map_err(|e| {
        std::io::Error::other(format!(
            "Replaced {}, but the old version could not be removed and is left at {}: {e}",
            dest_path.display(),
            old.display()
        ))
        .into()
    })
}

/// Copy to `dest_path` with `copy`, which creates its entry exclusively at the
/// path it is given and leaves nothing behind when it fails. An entry to
/// `replace` stays untouched until the copy is complete: the copy is made
/// under an unused name next to it and then swapped in by `replace_entry`.
/// So both have to fit on the volume at once, which a failure for lack of
/// space then explains.
fn copy_into_place(
    dest_path: &Path,
    replace: bool,
    copy: impl FnOnce(&Path) -> Result<(), FileOpError>,
) -> Result<(), FileOpError> {
    if !replace {
        return copy(dest_path);
    }
    let tmp = unused_sibling(dest_path);
    copy(&tmp).map_err(|e| match e {
        FileOpError::IoError(e)
            if matches!(e.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded) =>
        {
            std::io::Error::new(
                e.kind(),
                format!(
                    "{e}. Overwriting needs room for both the old and the new version of {} \
                     until the new one is complete: delete the old one first to make room",
                    dest_path.display()
                ),
            )
            .into()
        }
        e => e,
    })?;
    replace_entry(dest_path, || Ok(fs::rename(&tmp, dest_path)?)).inspect_err(|_| {
        // Still there if the swap failed before renaming it
        let _ = remove_owned(&tmp);
    })
}

/// An unused name next to `path`, for a copy being made or an entry being
/// replaced. Hidden, and marked as f2filer's should one ever be left behind.
fn unused_sibling(path: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = path.parent().unwrap_or(Path::new(""));
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".f2filer-{}-{n}.tmp", std::process::id()));
        if !entry_exists(&candidate) {
            return candidate;
        }
    }
}

/// Remove an entry this operation created or is replacing, like
/// `remove_entry`. Its folders may be read-only (a copy gets the mode of its
/// source, see `copy_dir_permissions`), which blocks deleting what is inside
/// them, so if that fails they are made writable and the removal retried.
fn remove_owned(path: &Path) -> std::io::Result<()> {
    remove_entry(path).or_else(|_| {
        #[cfg(not(windows))]
        allow_writes(path);
        remove_entry(path)
    })
}

/// Give the owner full access to every folder of the tree at `path`, without
/// following symlinks.
#[cfg(not(windows))]
fn allow_writes(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    if !meta.is_dir() {
        return;
    }
    let mut permissions = meta.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    let _ = fs::set_permissions(path, permissions);
    let Ok(entries) = fs::read_dir(path) else { return };
    for entry in entries.flatten() {
        allow_writes(&entry.path());
    }
}

/// Remove a file, a directory tree or a symlink, never following symlinks.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        remove_symlink(path, &meta)
    } else if meta.is_dir() {
        // Does not follow symlinks inside the tree either
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Remove a symlink itself, never its target. On Windows, links to
/// directories and junctions are directories and need `remove_dir`.
fn remove_symlink(path: &Path, meta: &fs::Metadata) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if meta.file_type().is_symlink_dir() {
            return fs::remove_dir(path);
        }
    }
    #[cfg(not(windows))]
    let _ = meta;
    fs::remove_file(path)
}

/// Copy a file or directory without overwrite (without progress tracking).
/// Returns `AlreadyExists` if the destination already exists. Used by redo.
pub fn copy_file_or_dir(src: &Path, dest_dir: &Path) -> Result<(), FileOpError> {
    copy_file_or_dir_inner_simple(src, dest_dir, false)
}

/// Copy a file or directory with overwrite (without progress tracking).
#[cfg(test)]
pub fn copy_file_or_dir_overwrite(src: &Path, dest_dir: &Path) -> Result<(), FileOpError> {
    copy_file_or_dir_inner_simple(src, dest_dir, true)
}

fn copy_file_or_dir_inner_simple(src: &Path, dest_dir: &Path, overwrite: bool) -> Result<(), FileOpError> {
    let file_name = src
        .file_name()
        .ok_or_else(|| invalid_input("No file name".to_string()))?;
    let dest_path = dest_dir.join(file_name);
    let replace = check_destination(src, &dest_path, overwrite)?;
    copy_into_place(&dest_path, replace, |to| copy_entry(src, to, true))
}

/// Copy `src` to the unoccupied path `dest` without progress reporting
/// (undo/redo, and a move to another filesystem). See `CopyRun::lenient`.
fn copy_entry(src: &Path, dest: &Path, lenient: bool) -> Result<(), FileOpError> {
    let mut run = CopyRun { progress: None, completed_bytes: 0, lenient, skipped_links: 0 };
    copy_entry_with_progress(src, dest, &mut run)
}

/// Copy a file without progress reporting. `fs::copy` keeps what the platform
/// copy keeps (timestamps and attributes on Windows), but it would write
/// through a link planted at `dest`, so `dest` is created exclusively first.
/// A failed copy is removed.
fn copy_file_simple(src: &Path, dest: &Path) -> Result<(), FileOpError> {
    fs::OpenOptions::new().write(true).create_new(true).open(dest)?;
    if let Err(e) = fs::copy(src, dest) {
        let _ = fs::remove_file(dest);
        return Err(e.into());
    }
    Ok(())
}

/// Check which sources already exist at dest
pub fn check_conflicts(sources: &[PathBuf], dest_dir: &Path) -> Vec<String> {
    sources
        .iter()
        .filter_map(|src| {
            src.file_name().and_then(|name| {
                let dest = dest_dir.join(name);
                if entry_exists(&dest) {
                    Some(name.to_string_lossy().to_string())
                } else {
                    None
                }
            })
        })
        .collect()
}

/// A file name that more than one of `sources` has (e.g. search results
/// from different folders), compared as Windows compares names there. Copied
/// or moved into one folder, the later item would replace the earlier one.
pub fn duplicate_name(sources: &[PathBuf]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    sources
        .iter()
        .filter_map(|src| src.file_name())
        .find(|name| !seen.insert(name_key(name)))
        .map(|name| name.to_string_lossy().into_owned())
}

/// `name` as the platform compares file names: Windows ignores case.
fn name_key(name: &std::ffi::OsStr) -> std::ffi::OsString {
    if cfg!(windows) {
        name.to_string_lossy().to_lowercase().into()
    } else {
        name.to_os_string()
    }
}

pub fn move_file_or_dir(src: &Path, dest_dir: &Path) -> Result<(), FileOpError> {
    move_file_or_dir_inner(src, dest_dir, false)
}

#[cfg(test)]
pub fn move_file_or_dir_overwrite(src: &Path, dest_dir: &Path) -> Result<(), FileOpError> {
    move_file_or_dir_inner(src, dest_dir, true)
}

fn move_file_or_dir_inner(src: &Path, dest_dir: &Path, overwrite: bool) -> Result<(), FileOpError> {
    let file_name = src
        .file_name()
        .ok_or_else(|| invalid_input("No file name".to_string()))?;
    let dest_path = dest_dir.join(file_name);
    let replace = check_destination(src, &dest_path, overwrite)?;

    // Same filesystem: a rename
    let mut crosses_filesystems = false;
    let mut rename = || match fs::rename(src, &dest_path) {
        Err(e) if rename_needs_copy(&e) => {
            crosses_filesystems = true;
            Err(e.into())
        }
        result => Ok(result?),
    };
    let renamed = if replace { replace_entry(&dest_path, rename) } else { rename() };
    // Unless the rename failed for crossing filesystems and left everything
    // as it was (`replace_entry` put the old entry back; if it could not,
    // its error tells where the old entry is), that is the result
    if !crosses_filesystems || (replace && !entry_exists(&dest_path)) {
        return renamed;
    }
    // Different filesystem: copy, and delete the source only once the copy
    // is in place. Like a copy, it is made beside an entry it replaces, which
    // keeps its name until the copy is complete (an interrupted move must not
    // leave a partial copy under the real name and the old version hidden).
    // Nothing may be left out: it would be deleted with the source, and so
    // would the files of a filesystem mounted inside it.
    ensure_no_mounts_within(src)?;
    // A permission problem must show while nothing has changed: found when
    // removing the source after the copy, it would leave the source
    // half-deleted, and the administrator retry it offers would then replace
    // the complete copy with the leftovers
    #[cfg(target_os = "linux")]
    ensure_tree_removable(src)?;
    let lenient = false;
    copy_into_place(&dest_path, replace, |to| copy_entry(src, to, lenient))?;
    // Not a permission error, for the same reason: the copy is complete, and
    // nothing may run this move again
    remove_entry(src).map_err(|e| {
        std::io::Error::other(format!(
            "{} was copied to {}, but the original could not be removed completely: {e}",
            src.display(),
            dest_path.display()
        ))
    })?;
    Ok(())
}

/// Fail with `PermissionDenied` unless `src` can be deleted as a whole:
/// removable from its folder (`ensure_removable`), and write and search
/// permission on every folder in it that has entries to delete.
#[cfg(target_os = "linux")]
fn ensure_tree_removable(src: &Path) -> std::io::Result<()> {
    fn contents_removable(dir: &Path) -> std::io::Result<()> {
        use rustix::fs::Access;
        if !matches!(walk_kind(dir)?, WalkKind::Dir) {
            return Ok(());
        }
        let mut entries = fs::read_dir(dir)?.peekable();
        if entries.peek().is_some() {
            rustix::fs::access(dir, Access::WRITE_OK | Access::EXEC_OK)?;
        }
        for entry in entries {
            contents_removable(&entry?.path())?;
        }
        Ok(())
    }
    let parent = src.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    ensure_removable(parent, src)?;
    contents_removable(src)
}

/// Whether a failed rename means "different filesystem", where a move has to
/// copy and delete instead. Any other failure (a busy mount point, a
/// permission problem) must be reported: copying and then deleting the
/// source could delete data the copy never got (e.g. the contents of a mount).
fn rename_needs_copy(e: &std::io::Error) -> bool {
    #[cfg(not(windows))]
    {
        e.kind() == std::io::ErrorKind::CrossesDevices
    }
    // Windows reports a cross-volume move under several error codes; keep
    // falling back on any of them, as before
    #[cfg(windows)]
    {
        let _ = e;
        true
    }
}

/// What `delete_to_trash` did with an item.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Trashed {
    /// Moved into a trash on its own filesystem, from where undo can move it back
    Restorable,
    /// Deleted permanently (a network path has no recycle bin), or copied into
    /// a trash on another filesystem, from where `trash::os_limited::restore_all`
    /// cannot move it back. Undo must not record it.
    Unrestorable,
}

pub fn delete_to_trash(path: &Path) -> Result<Trashed, FileOpError> {
    // Network locations have no recycle bin; fall back to permanent deletion.
    // `trash::delete` cannot handle them at all: it canonicalizes first, which
    // turns both UNC paths and mapped network drives into `\\?\UNC\server\share\…`,
    // then strips only the 4-char `\\?\` prefix and hands the shell the leftover
    // relative string `UNC\server\share\…`, failing with 0x80070002.
    if is_network_path(path) {
        delete_permanently_simple(path)?;
        return Ok(Trashed::Unrestorable);
    }
    #[cfg(target_os = "linux")]
    let trashed = check_trash_route(path)?;
    #[cfg(not(target_os = "linux"))]
    let trashed = Trashed::Restorable;
    trash::delete(path).map_err(trash_error)?;
    Ok(trashed)
}

fn trash_error(e: trash::Error) -> FileOpError {
    // A file the user may not remove (e.g. in a root-owned directory) is a
    // permission problem: offer the administrator retry
    let permission_denied = match &e {
        #[cfg(target_os = "linux")]
        trash::Error::FileSystem { source, .. } => {
            source.kind() == std::io::ErrorKind::PermissionDenied
        }
        // The shell's reason for an item it refused (trash 5.3+):
        // COPYENGINE_E_REQUIRES_ELEVATION, COPYENGINE_E_ACCESS_DENIED_SRC,
        // COPYENGINE_E_ACCESSDENIED_READONLY and E_ACCESSDENIED
        #[cfg(windows)]
        trash::Error::Os { code, .. } => matches!(
            *code as u32,
            0x8027_0002 | 0x8027_0021 | 0x8027_003F | 0x8007_0005
        ),
        _ => false,
    };
    if permission_denied {
        return FileOpError::IoError(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            e.to_string(),
        ));
    }
    FileOpError::TrashError(e.to_string())
}

/// Sticky bit of a folder's mode (`S_ISVTX`).
#[cfg(target_os = "linux")]
const STICKY_BIT: u32 = 0o1000;

/// Check `path` before `trash::delete` (trash 5.4, freedesktop) moves it, and
/// tell whether undo will be able to move it back.
///
/// trash puts an item in the trash of its mount (`$topdir/.Trash/$uid`, or
/// `$topdir/.Trash-$uid`, created if missing), or in the home trash when the
/// item is on the home trash's mount or that fails for lack of permission
/// (a root-owned mount point such as `/`). When that trash is on another
/// filesystem it copies the item and deletes the original, and the copy
/// follows a symlink it is handed and opens special files: a link to a
/// folder makes it loop forever, adding an empty file to the trash each
/// round, and a FIFO blocks it forever. Such items are refused here, and so
/// are items the copy cannot read or the removal after it cannot delete,
/// which would leave a copy in the trash with no record of where it came
/// from. Other items are copied correctly, but restoring is a plain rename,
/// which fails across filesystems after leaving an empty placeholder at the
/// original path.
///
/// A folder holding a mount point is refused on every route: the copy, and
/// emptying the trash later, would go into the mounted filesystem.
#[cfg(target_os = "linux")]
fn check_trash_route(path: &Path) -> Result<Trashed, FileOpError> {
    use std::os::unix::fs::MetadataExt;

    // Like trash: the parent is resolved, the item's own name is kept
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(Trashed::Restorable); // `trash::delete` reports the bad path
    };
    let parent = parent.canonicalize()?;
    let item = parent.join(name);
    // Without a mount table, the device comparison below still tells
    let mounts = read_mount_dirs().unwrap_or_default();
    if let Some(mount) = mount_inside(&item, &mounts) {
        return Err(FileOpError::TrashError(format!(
            "Cannot move {} to the trash: another filesystem is mounted at {}. Unmount it first",
            item.display(),
            mount.display()
        )));
    }
    let Some(home_trash) = home_trash_dir() else {
        return Ok(Trashed::Restorable); // `trash::delete` reports the missing $HOME
    };
    let home_trash = canonicalize_existing_prefix(&home_trash)?;
    let topdir = mount_topdir(&item, &mounts);
    let trash_dir = if topdir == mount_topdir(&home_trash, &mounts) {
        home_trash
    } else {
        volume_trash(topdir).unwrap_or(home_trash)
    };
    if parent == trash_dir.join("files") {
        // trash would move it to a new name in the same trash and orphan the
        // record of where it came from
        return Err(FileOpError::TrashError(format!(
            "Already in the trash: {} (use Permanent delete to remove it)",
            item.display()
        )));
    }
    // When its rename fails for lack of permission, trash retries with the
    // home trash, and on another filesystem copies the item there (or loops
    // on a link, or blocks on a FIFO) before failing to remove the original
    ensure_removable(&parent, &item)?;
    let parent_dev = fs::metadata(&parent)?.dev();
    let same_filesystem = mount_topdir(&trash_dir, &mounts) == topdir
        && trash_dir
            .ancestors()
            .find_map(|dir| fs::metadata(dir).ok())
            .is_some_and(|meta| meta.dev() == parent_dev);
    if same_filesystem {
        return Ok(Trashed::Restorable);
    }
    if !trash_copies_correctly(&item, true)? {
        return Err(FileOpError::TrashError(format!(
            "Cannot move {} to the trash: the trash is on another filesystem, and \
             symlinks and special files (FIFO, socket, device) cannot be copied there. \
             Use Permanent delete instead",
            item.display()
        )));
    }
    Ok(Trashed::Unrestorable)
}

/// The home trash where trash 5.4 looks for it: `$XDG_DATA_HOME/Trash` for
/// any non-empty value (`xdg::data_home` ignores relative ones), else
/// `~/.local/share/Trash`.
#[cfg(target_os = "linux")]
fn home_trash_dir() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("XDG_DATA_HOME")
        .map(|data| data.join("Trash"))
        .or_else(|| var("HOME").map(|home| home.join(".local/share/Trash")))
}

/// `path` with its longest existing prefix resolved, the way trash resolves a
/// home trash that does not exist yet.
#[cfg(target_os = "linux")]
fn canonicalize_existing_prefix(path: &Path) -> std::io::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match existing.canonicalize() {
            Ok(real) => return Ok(missing.iter().rev().fold(real, |acc, name| acc.join(name))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let (Some(name), Some(up)) = (existing.file_name(), existing.parent()) else {
                    return Err(e);
                };
                missing.push(name);
                existing = up;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The mount points listed in /proc/self/mounts, longest first (see `mount_dirs`).
#[cfg(target_os = "linux")]
fn read_mount_dirs() -> std::io::Result<Vec<PathBuf>> {
    fs::read("/proc/self/mounts").map(mount_dirs)
}

/// The mount points of a /proc/self/mounts table, longest first, so that the
/// first one containing a path is its mount (see `mount_topdir`). The kernel
/// writes mount points as raw bytes (it escapes only space, tab, newline and
/// backslash), so the table is parsed as bytes: a mount point that is not
/// UTF-8 must neither hide the others nor be mangled.
#[cfg(target_os = "linux")]
fn mount_dirs(table: impl AsRef<[u8]>) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut dirs: Vec<PathBuf> = table
        .as_ref()
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(u8::is_ascii_whitespace).filter(|f| !f.is_empty()).nth(1))
        .map(|field| PathBuf::from(std::ffi::OsStr::from_bytes(&unescape_mount_bytes(field))))
        .collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.as_os_str().len()));
    dirs
}

/// The mount point `path` is on, as trash determines it: the longest mount
/// point that is a prefix of the path.
#[cfg(target_os = "linux")]
fn mount_topdir<'a>(path: &Path, mounts: &'a [PathBuf]) -> &'a Path {
    mounts
        .iter()
        .map(PathBuf::as_path)
        .find(|dir| path.starts_with(dir))
        .unwrap_or(Path::new("/"))
}

/// Refuse to delete or replace the folder `path` while a filesystem is
/// mounted at or below it. Removing the tree (`remove_dir_all`, or the walk
/// of `delete_permanently`) descends into the mount and empties it, for
/// sshfs or rclone on the server, before failing on the busy mount point.
/// The administrator paths keep to one filesystem the same way
/// (`rm --one-file-system`). The mount table also lists bind mounts of the
/// same filesystem, which a device comparison would miss.
pub(crate) fn ensure_no_mounts_within(path: &Path) -> Result<(), FileOpError> {
    #[cfg(target_os = "linux")]
    if fs::symlink_metadata(path)?.is_dir() {
        let mounts = read_mount_dirs().map_err(|e| {
            std::io::Error::new(e.kind(), format!("Cannot check {} for mount points: {e}", path.display()))
        })?;
        if let Some(mount) = mount_inside(&path.canonicalize()?, &mounts) {
            return Err(FileOpError::IoError(std::io::Error::new(
                std::io::ErrorKind::ResourceBusy,
                format!(
                    "{} contains a mount point ({}): unmount it first",
                    path.display(),
                    mount.display()
                ),
            )));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
    Ok(())
}

/// A mount point at or inside the folder `path`, if any.
#[cfg(target_os = "linux")]
fn mount_inside<'a>(path: &Path, mounts: &'a [PathBuf]) -> Option<&'a Path> {
    mounts.iter().map(PathBuf::as_path).find(|dir| dir.starts_with(path))
}

/// The trash trash 5.4 uses on the mount at `topdir`, creating
/// `.Trash-$uid` as trash itself would; `None` when the user may not create
/// it, which makes trash use the home trash.
#[cfg(target_os = "linux")]
fn volume_trash(topdir: &Path) -> Option<PathBuf> {
    if let Some(existing) = existing_volume_trashes(topdir).into_iter().next() {
        return Some(existing);
    }
    let own = topdir.join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
    match fs::create_dir(&own) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => None,
        // Created, or trash fails the same way before moving anything
        _ => Some(own),
    }
}

/// The user's trashes on the mount at `topdir`, in the order trash prefers them.
#[cfg(target_os = "linux")]
fn existing_volume_trashes(topdir: &Path) -> Vec<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let uid = rustix::process::getuid().as_raw().to_string();
    // A shared `.Trash` counts only as a real (not symlinked), sticky folder
    let shared = topdir.join(".Trash");
    let shared_valid = fs::symlink_metadata(&shared).is_ok_and(|meta| {
        meta.is_dir() && meta.permissions().mode() & STICKY_BIT != 0
    });
    let own = topdir.join(format!(".Trash-{uid}"));
    shared_valid
        .then(|| shared.join(&uid))
        .into_iter()
        .chain([own])
        .filter(|dir| dir.is_dir())
        .collect()
}

/// The items in the trashes that can hold `paths`, deleted from there.
///
/// Not `trash::os_limited::list`: that looks for a trash on every mount, and
/// blocks for as long as any of them does not answer (an autofs mount of a
/// server that is switched off).
#[cfg(target_os = "linux")]
pub fn list_trash_holding(paths: &[PathBuf]) -> Result<Vec<trash::TrashItem>, String> {
    let mounts = read_mount_dirs().map_err(|e| format!("Cannot read the mount table: {e}"))?;
    Ok(trashes_holding(paths, &mounts)
        .iter()
        .flat_map(|(trash, topdir)| read_trash_records(trash, topdir))
        .collect())
}

#[cfg(not(target_os = "linux"))]
pub fn list_trash_holding(_paths: &[PathBuf]) -> Result<Vec<trash::TrashItem>, String> {
    trash::os_limited::list().map_err(|e| e.to_string())
}

/// The trashes `paths` can have been moved to: the home trash and those of the
/// mounts they were on. Each comes with the folder its relative records are
/// relative to.
#[cfg(target_os = "linux")]
fn trashes_holding(paths: &[PathBuf], mounts: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let mut topdirs: Vec<&Path> = Vec::new();
    for path in paths {
        // trash resolved the parent folder, which may be gone by now
        let resolved = path.parent().and_then(|dir| canonicalize_existing_prefix(dir).ok());
        for dir in [Some(path.as_path()), resolved.as_deref()].into_iter().flatten() {
            let topdir = mount_topdir(dir, mounts);
            if !topdirs.contains(&topdir) {
                topdirs.push(topdir);
            }
        }
    }
    let home = home_trash_dir().and_then(|dir| Some((dir.clone(), dir.parent()?.to_path_buf())));
    home.into_iter()
        .chain(topdirs.into_iter().flat_map(|topdir| {
            existing_volume_trashes(topdir).into_iter().map(|trash| (trash, topdir.to_path_buf()))
        }))
        .collect()
}

/// The items recorded in `trash`. A record that cannot be read is skipped.
#[cfg(target_os = "linux")]
fn read_trash_records(trash: &Path, topdir: &Path) -> Vec<trash::TrashItem> {
    let Ok(records) = fs::read_dir(trash.join("info")) else {
        return Vec::new(); // nothing was ever trashed there
    };
    records
        .flatten()
        // Opening a FIFO would block
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|entry| {
            let (path, time_deleted) = parse_trash_record(&fs::read(entry.path()).ok()?)?;
            let path = topdir.join(path); // an absolute path stays as it is
            Some(trash::TrashItem {
                id: entry.path().into(),
                name: path.file_name()?.to_owned(),
                original_parent: path.parent()?.to_path_buf(),
                time_deleted,
            })
        })
        .collect()
}

/// The original path and the deletion time (-1 if unknown) in a `.trashinfo`
/// file. The first of repeated keys counts, as the specification says.
#[cfg(target_os = "linux")]
fn parse_trash_record(record: &[u8]) -> Option<(PathBuf, i64)> {
    use std::os::unix::ffi::OsStringExt;

    let mut lines = record.split(|&b| b == b'\n').map(<[u8]>::trim_ascii);
    if lines.next()? != b"[Trash Info]" {
        return None;
    }
    let (mut path, mut date) = (None, None);
    for line in lines {
        let Some(eq) = line.iter().position(|&b| b == b'=') else { continue };
        let (key, value) = (line[..eq].trim_ascii(), line[eq + 1..].trim_ascii());
        match key {
            b"Path" => path = path.or(Some(value)),
            b"DeletionDate" => date = date.or(Some(value)),
            _ => {}
        }
    }
    let path = PathBuf::from(std::ffi::OsString::from_vec(urlencoding::decode_binary(path?).into_owned()));
    // A relative path must not lead out of the trash's mount
    if path.is_relative() && path.components().any(|c| c == std::path::Component::ParentDir) {
        return None;
    }
    let time_deleted = date
        .and_then(|date| std::str::from_utf8(date).ok())
        .and_then(|date| chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M:%S").ok())
        .and_then(|date| date.and_local_timezone(chrono::Local).earliest())
        .map_or(-1, |date| date.timestamp());
    Some((path, time_deleted))
}

/// Fail with `PermissionDenied` unless the user may move `item` out of
/// `parent` into a trash, decided as the kernel decides for unlink and
/// rename: write and search permission on the folder; in a sticky folder such
/// as /tmp, owning the item or the folder; and for a folder, write permission
/// on it, since moving it to another parent rewrites its `..` entry.
#[cfg(target_os = "linux")]
fn ensure_removable(parent: &Path, item: &Path) -> std::io::Result<()> {
    use rustix::fs::Access;
    use std::os::unix::fs::MetadataExt;

    rustix::fs::access(parent, Access::WRITE_OK | Access::EXEC_OK)?;
    let uid = rustix::process::getuid().as_raw();
    let folder = fs::metadata(parent)?;
    let meta = fs::symlink_metadata(item)?;
    if uid != 0
        && folder.mode() & STICKY_BIT != 0
        && folder.uid() != uid
        && meta.uid() != uid
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", item.display()),
        ));
    }
    if meta.is_dir() {
        // Granted to root by `access` itself
        rustix::fs::access(item, Access::WRITE_OK)?;
    }
    Ok(())
}

/// Whether trash's copy to another filesystem handles `path` correctly. It
/// follows a symlink it is handed (`top`) and opens FIFOs, sockets and
/// devices as if they were files; links inside a folder it copies as links.
/// Fails with `PermissionDenied` where the copy cannot read, or the removal
/// of the original after it cannot delete: either leaves a copy in the trash
/// that no record points to.
#[cfg(target_os = "linux")]
fn trash_copies_correctly(path: &Path, top: bool) -> std::io::Result<bool> {
    use rustix::fs::Access;
    Ok(match walk_kind(path)? {
        WalkKind::File => {
            rustix::fs::access(path, Access::READ_OK)?;
            true
        }
        WalkKind::Symlink => !top,
        WalkKind::Special => false,
        WalkKind::Dir => {
            // Listing it needs read permission; deleting what is in it,
            // write and search permission
            let mut entries = fs::read_dir(path)?.peekable();
            if entries.peek().is_some() {
                rustix::fs::access(path, Access::WRITE_OK | Access::EXEC_OK)?;
            }
            for entry in entries {
                if !trash_copies_correctly(&entry?.path(), false)? {
                    return Ok(false);
                }
            }
            true
        }
    })
}

/// Simple permanent deletion without shredding (for network paths)
fn delete_permanently_simple(path: &Path) -> Result<(), FileOpError> {
    // Read-only files are common on shares and block `remove_file`
    #[cfg(windows)]
    clear_readonly(path);
    remove_entry(path)?;
    Ok(())
}

/// Best-effort clearing of the read-only attribute. Failures are ignored so the
/// delete itself reports the real error.
#[cfg(windows)]
fn clear_readonly(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.permissions().readonly() {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
}

/// Returns true if `path` lives on a network location: a UNC share (including
/// WSL) or a drive letter mapped to a remote share. Such locations have no
/// recycle bin.
///
/// Single source of truth for the whole app — the delete confirmation wording
/// and the undo bookkeeping must agree with what `delete_to_trash` actually does.
#[cfg(windows)]
pub fn is_network_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};

    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false; // relative path: resolved against the CWD, treat as local
    };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => is_remote_drive(letter),
        // Device namespace (`\\.\PhysicalDrive0`) and verbatim non-disk paths are
        // never network shares. Note `\\?\C:\…` lands in VerbatimDisk above, so a
        // canonicalized local path is correctly classified as local.
        Prefix::DeviceNS(_) | Prefix::Verbatim(_) => false,
    }
}

/// True if the drive letter is mapped to a remote share.
///
/// Only ever called with a bare drive-letter root: `GetDriveTypeW` answers that
/// form from the cached mount table in microseconds even while the share is
/// disconnected, whereas handing it a UNC path can block for over a second —
/// unacceptable on the UI thread.
#[cfg(windows)]
fn is_remote_drive(letter: u8) -> bool {
    const DRIVE_REMOTE: u32 = 4;
    unsafe extern "system" {
        fn GetDriveTypeW(lpRootPathName: *const u16) -> u32;
    }
    // `GetDriveTypeW` requires the trailing backslash: "X:\" plus NUL terminator
    let root: [u16; 4] = [letter as u16, u16::from(b':'), u16::from(b'\\'), 0];
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

#[cfg(not(windows))]
pub fn is_network_path(_path: &Path) -> bool {
    false
}

/// Delete without the trash. Symlinks are removed as links: what they point
/// to is never touched, and neither is a filesystem mounted inside a folder
/// (refused). On Windows file contents are overwritten first.
pub fn delete_permanently(path: &Path) -> Result<(), FileOpError> {
    ensure_no_mounts_within(path)?;
    delete_permanently_checked(path)
}

/// `delete_permanently` once `path` is known to hold no mount.
fn delete_permanently_checked(path: &Path) -> Result<(), FileOpError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        remove_symlink(path, &meta)?;
    } else if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            delete_permanently_checked(&entry?.path())?;
        }
        fs::remove_dir(path)?;
    } else {
        // Not on Linux: copy-on-write and journaling filesystems (btrfs, ZFS,
        // ext4 data journaling) and SSDs write the new data elsewhere, so the
        // overwrite protects nothing, needs free space a full disk lacks (so
        // the delete would fail), and through a hard link it would destroy
        // the data of every other name for the file
        #[cfg(windows)]
        overwrite_file_contents(path, &meta)?;
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Overwrite a regular file's content three times before it is deleted.
#[cfg(windows)]
fn overwrite_file_contents(path: &Path, metadata: &fs::Metadata) -> Result<(), FileOpError> {
    use std::io::{Seek, SeekFrom};

    // Remove read-only attribute if set
    if metadata.permissions().readonly() {
        let mut perms = metadata.permissions();
        perms.set_readonly(false);
        fs::set_permissions(path, perms)?;
    }

    let len = metadata.len();
    if len > 0 {
        let mut file = fs::OpenOptions::new().write(true).open(path)?;
        let mut buf = vec![0u8; len.min(64 * 1024) as usize];

        for pass in 0u8..3 {
            file.seek(SeekFrom::Start(0))?;
            let fill: u8 = match pass {
                0 => 0xFF,
                1 => 0x00,
                2 => 0xAA,
                _ => 0,
            };
            buf.iter_mut().for_each(|b| *b = fill);
            let mut remaining = len;
            while remaining > 0 {
                let chunk = remaining.min(buf.len() as u64) as usize;
                std::io::Write::write_all(&mut file, &buf[..chunk])?;
                remaining -= chunk as u64;
            }
            file.sync_all()?;
        }
    }
    Ok(())
}

pub fn rename_file(old_path: &Path, new_name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(new_name)?;

    let parent = old_path.parent().ok_or_else(|| {
        FileOpError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "No parent directory",
        ))
    })?;

    let new_path = parent.join(new_name);

    if entry_exists(&new_path) {
        return Err(FileOpError::AlreadyExists(new_path));
    }

    fs::rename(old_path, &new_path)?;
    Ok(new_path)
}

pub fn create_directory(parent: &Path, name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(name)?;

    let new_path = parent.join(name);

    if entry_exists(&new_path) {
        return Err(FileOpError::AlreadyExists(new_path));
    }

    fs::create_dir(&new_path)?;
    Ok(new_path)
}

pub fn create_file(parent: &Path, name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(name)?;

    let new_path = parent.join(name);

    // create_new: atomic, and never follows a (dangling) symlink to create
    // its target somewhere else
    match fs::OpenOptions::new().write(true).create_new(true).open(&new_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(FileOpError::AlreadyExists(new_path));
        }
        Err(e) => return Err(e.into()),
    }
    Ok(new_path)
}

/// Reject names containing path separators, traversal components, or (on
/// Windows) reserved device names. On Linux `\` and names like `aux.c` are
/// ordinary.
fn validate_name(name: &str) -> Result<(), FileOpError> {
    if name.is_empty()
        || name.contains('/')
        || (cfg!(windows) && name.contains('\\'))
        || name.contains('\0')
        || name == ".."
        || name == "."
    {
        return Err(FileOpError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Invalid name: {}", name),
        )));
    }

    // Reject Windows reserved device names (CON, PRN, AUX, NUL, COM1-9, LPT1-9)
    #[cfg(windows)]
    {
        let stem = name.split('.').next().unwrap_or(name);
        let upper = stem.to_uppercase();
        if matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL"
                | "COM1" | "COM2" | "COM3" | "COM4" | "COM5"
                | "COM6" | "COM7" | "COM8" | "COM9"
                | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5"
                | "LPT6" | "LPT7" | "LPT8" | "LPT9"
        ) {
            return Err(FileOpError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Reserved name: {}", name),
            )));
        }
    }

    Ok(())
}

// --- Progress tracking for background file operations ---

#[derive(Clone)]
pub struct ProgressHandle {
    pub state: Arc<Mutex<ProgressState>>,
    pub cancel_flag: Arc<AtomicBool>,
}

pub struct ProgressState {
    pub op_label: String,
    pub current_file: String,
    pub completed: usize,
    pub total: usize,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub finished: bool,
    pub cancelled: bool,
    pub error: Option<String>,
    pub result_message: String,
    pub succeeded_paths: Vec<PathBuf>,
    pub result_path: Option<PathBuf>,
    pub log_entries: Vec<String>,
    /// Sources that failed due to PermissionDenied (candidates for elevated retry)
    pub elevation_sources: Vec<PathBuf>,
    /// Deleted items undo cannot bring back (see `Trashed::Unrestorable`)
    pub unrestorable_paths: Vec<PathBuf>,
}

impl ProgressHandle {
    pub fn new(op_label: &str, total: usize) -> Self {
        ProgressHandle {
            state: Arc::new(Mutex::new(ProgressState {
                op_label: op_label.to_string(),
                current_file: String::new(),
                completed: 0,
                total,
                completed_bytes: 0,
                total_bytes: 0,
                finished: false,
                cancelled: false,
                error: None,
                result_message: String::new(),
                succeeded_paths: Vec::new(),
                result_path: None,
                log_entries: Vec::new(),
                elevation_sources: Vec::new(),
                unrestorable_paths: Vec::new(),
            })),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
    }

    pub(crate) fn log(&self, entry: String) {
        self.state.lock().log_entries.push(entry);
    }

    fn update(&self, current_file: &str, completed: usize) {
        let mut s = self.state.lock();
        s.current_file = current_file.to_string();
        s.completed = completed;
    }

    fn update_bytes(&self, current_file: &str, completed_bytes: u64) {
        let mut s = self.state.lock();
        s.current_file = current_file.to_string();
        s.completed_bytes = completed_bytes;
    }

    fn set_total_bytes(&self, total_bytes: u64) {
        self.state.lock().total_bytes = total_bytes;
    }

    fn add_elevation_source(&self, path: PathBuf) {
        self.state.lock().elevation_sources.push(path);
    }

    pub(crate) fn finish(&self, message: String, succeeded: Vec<PathBuf>, error: Option<String>, result_path: Option<PathBuf>) {
        let mut s = self.state.lock();
        // Add summary log unless it's a single-item batch op (which already has its own per-file log entry)
        let skip_summary = s.total == 1 && error.is_none() && !s.log_entries.is_empty();
        if !skip_summary {
            s.log_entries.push(message.clone());
        }
        s.finished = true;
        s.cancelled = self.is_cancelled();
        s.result_message = message;
        s.succeeded_paths = succeeded;
        s.error = error;
        s.result_path = result_path;
    }
}

fn run_batch_with_progress<F>(
    paths: &[PathBuf],
    progress: &ProgressHandle,
    verb: &str,
    mut op: F,
) where
    F: FnMut(&Path) -> Result<(), FileOpError>,
{
    let mut succeeded = Vec::new();
    let mut errors = Vec::new();

    for (i, path) in paths.iter().enumerate() {
        if progress.is_cancelled() {
            break;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        progress.update(&name, i);

        match op(path) {
            Ok(()) => {
                succeeded.push(path.clone());
                progress.log(format!("{} {}", verb, name));
            }
            Err(e) => {
                if e.is_permission_denied() {
                    progress.add_elevation_source(path.clone());
                    progress.log(format!("Access denied: {}", name));
                } else {
                    progress.log(format!("Error: {} - {}", name, e));
                    errors.push(e.to_string());
                }
            }
        }
        progress.update(&name, i + 1);
    }

    let elevation_count = progress.state.lock().elevation_sources.len();
    let count = succeeded.len();
    let total = paths.len();
    let msg = if progress.is_cancelled() {
        format!("Cancelled ({}/{})", count, total)
    } else if elevation_count > 0 && errors.is_empty() && count == 0 {
        "管理者権限が必要です".to_string()
    } else if errors.is_empty() && elevation_count == 0 {
        format!("{} {} item(s)", verb, total)
    } else {
        let mut parts = errors.clone();
        if elevation_count > 0 {
            parts.push(format!("Access denied: {} item(s)", elevation_count));
        }
        format!("Errors: {}", parts.join(", "))
    };
    progress.finish(msg, succeeded, errors.first().cloned(), None);
}

/// Calculate total size of files (recursing into directories).
fn calculate_total_size(paths: &[PathBuf]) -> u64 {
    paths.iter().map(|path| entry_size(path)).sum()
}

/// Bytes a copy of `path` will read, following the rules of `walk_kind`.
fn entry_size(path: &Path) -> u64 {
    match walk_kind(path) {
        Ok(WalkKind::Dir) => {
            let Ok(entries) = fs::read_dir(path) else { return 0 };
            entries.flatten().map(|entry| entry_size(&entry.path())).sum()
        }
        Ok(WalkKind::File) => fs::metadata(path).map_or(0, |meta| meta.len()),
        Ok(WalkKind::Symlink | WalkKind::Special) | Err(_) => 0,
    }
}

const COPY_CHUNK_SIZE: usize = 256 * 1024; // 256KB

fn cancelled_error() -> FileOpError {
    FileOpError::IoError(std::io::Error::new(std::io::ErrorKind::Interrupted, "Cancelled"))
}

/// Copy a single file in chunks to the unoccupied path `dest`, updating byte
/// progress and checking cancel. On cancel or error the partial destination
/// file is removed: a truncated copy must never pass for a complete one.
fn copy_file_chunked(
    src: &Path,
    dest: &Path,
    progress: &ProgressHandle,
    completed_bytes: &mut u64,
) -> Result<(), FileOpError> {
    let reader = fs::File::open(src)?;
    // create_new: never follows a symlink planted at `dest`, and fails rather
    // than truncating something that appeared there since the checks
    let writer = fs::OpenOptions::new().write(true).create_new(true).open(dest)?;
    let result = copy_file_contents(src, reader, writer, progress, completed_bytes);
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

fn copy_file_contents(
    src: &Path,
    reader: fs::File,
    writer: fs::File,
    progress: &ProgressHandle,
    completed_bytes: &mut u64,
) -> Result<(), FileOpError> {
    let permissions = reader.metadata()?.permissions();
    let mut reader = std::io::BufReader::with_capacity(COPY_CHUNK_SIZE, reader);
    let mut writer = std::io::BufWriter::with_capacity(COPY_CHUNK_SIZE, writer);

    let file_name = src.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut buf = vec![0u8; COPY_CHUNK_SIZE];
    loop {
        if progress.is_cancelled() {
            return Err(cancelled_error());
        }

        let n = std::io::Read::read(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        std::io::Write::write_all(&mut writer, &buf[..n])?;
        *completed_bytes += n as u64;
        progress.update_bytes(&file_name, *completed_bytes);
    }

    // Flush explicitly: BufWriter's Drop discards the error of its final
    // write (e.g. a full disk), which would report a short file as copied
    let file = writer.into_inner().map_err(|e| e.into_error())?;
    // Copy file permissions
    let _ = file.set_permissions(permissions);
    Ok(())
}

/// One copy through `copy_entry_with_progress`.
struct CopyRun<'a> {
    /// Byte progress and cancel. Without it files are copied with `fs::copy`.
    progress: Option<&'a ProgressHandle>,
    /// Bytes copied so far in the whole batch
    completed_bytes: u64,
    /// Leave out what the destination cannot hold instead of failing: FIFOs,
    /// sockets and devices inside a folder, and symlinks inside a folder on a
    /// filesystem without them (FAT, exFAT). Only for a copy: a move deletes
    /// the source afterwards, and with it whatever was left out.
    lenient: bool,
    /// Symlinks left out because the destination filesystem has none
    skipped_links: usize,
}

impl CopyRun<'_> {
    fn is_cancelled(&self) -> bool {
        self.progress.is_some_and(ProgressHandle::is_cancelled)
    }

    fn log(&self, entry: String) {
        if let Some(progress) = self.progress {
            progress.log(entry);
        }
    }
}

/// Copy `src` to the unoccupied path `dest`, recursing into directories (see
/// `walk_kind` for links and special files). Every entry is created
/// exclusively, and a failed or cancelled copy removes what it created.
fn copy_entry_with_progress(src: &Path, dest: &Path, run: &mut CopyRun) -> Result<(), FileOpError> {
    match walk_kind(src)? {
        WalkKind::Dir => copy_dir_recursive_with_progress(src, dest, run),
        WalkKind::File => match run.progress {
            Some(progress) => copy_file_chunked(src, dest, progress, &mut run.completed_bytes),
            None => copy_file_simple(src, dest),
        },
        WalkKind::Symlink => Ok(copy_symlink(src, dest)?),
        WalkKind::Special => Err(special_file_error(src)),
    }
}

/// Recursively copy a directory. On failure or cancel the partial copy is
/// removed: it must not pass for a complete one, and an administrator retry
/// has to find the destination as it was.
fn copy_dir_recursive_with_progress(src: &Path, dest: &Path, run: &mut CopyRun) -> Result<(), FileOpError> {
    fs::create_dir(dest)?;
    if let Err(e) = copy_dir_contents(src, dest, run) {
        // Created just above, so the partial tree is this copy's own
        let _ = remove_owned(dest);
        return Err(e);
    }
    copy_dir_permissions(src, dest);
    Ok(())
}

fn copy_dir_contents(src: &Path, dest: &Path, run: &mut CopyRun) -> Result<(), FileOpError> {
    for entry in fs::read_dir(src)? {
        if run.is_cancelled() {
            return Err(cancelled_error());
        }
        let entry = entry?;
        let src_path = entry.path();
        let kind = walk_kind(&src_path)?;
        if run.lenient && kind == WalkKind::Special {
            run.log(format!("Skipped special file: {}", src_path.display()));
            continue;
        }
        match copy_entry_with_progress(&src_path, &dest.join(entry.file_name()), run) {
            Err(FileOpError::IoError(e))
                if run.lenient
                    && kind == WalkKind::Symlink
                    && e.kind() == std::io::ErrorKind::Unsupported =>
            {
                run.log(format!("Skipped symlink: {e}"));
                run.skipped_links += 1;
            }
            result => result?,
        }
    }
    Ok(())
}

/// What a copy or move batch has put into its destination folder. A later
/// item with the same name (selected files from different folders, such as
/// search results) must not replace one of those: the overwrite the user
/// confirmed was for what was there before, and a moved item would be lost.
#[derive(Default)]
struct BatchOutputs {
    /// Their names, compared as the platform compares names (`name_key`)
    names: std::collections::HashSet<std::ffi::OsString>,
    /// Their `id`s, which also tell a name that differs only in case on a
    /// case-insensitive filesystem (FAT on Linux) reaching one of them
    ids: std::collections::HashSet<(u64, u64)>,
}

impl BatchOutputs {
    /// Fail if `src` would go onto an entry this batch put into `dest_dir`.
    fn check(&self, src: &Path, dest_dir: &Path, verb: &str) -> Result<(), FileOpError> {
        let Some(name) = src.file_name() else { return Ok(()) };
        let reached = Self::id(&dest_dir.join(name)).is_some_and(|id| self.ids.contains(&id));
        if reached || self.names.contains(&name_key(name)) {
            return Err(invalid_input(format!(
                "{}: another selected item of this name was already {verb} here",
                name.to_string_lossy()
            )));
        }
        Ok(())
    }

    /// Note that `src` has been put into `dest_dir`.
    fn record(&mut self, src: &Path, dest_dir: &Path) {
        let Some(name) = src.file_name() else { return };
        self.ids.extend(Self::id(&dest_dir.join(name)));
        self.names.insert(name_key(name));
    }

    /// Which entry is at `path`: its (dev, ino) on unix. None on Windows,
    /// where names are compared ignoring case instead.
    fn id(path: &Path) -> Option<(u64, u64)> {
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::MetadataExt;
            fs::symlink_metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
        }
        #[cfg(windows)]
        {
            let _ = path;
            None
        }
    }
}

pub fn copy_batch_with_progress(
    sources: &[PathBuf],
    dest_dir: &Path,
    overwrite: bool,
    progress: &ProgressHandle,
) {
    // Pre-calculate total bytes
    let total_bytes = calculate_total_size(sources);
    progress.set_total_bytes(total_bytes);

    let mut succeeded = Vec::new();
    let mut errors = Vec::new();
    let mut outputs = BatchOutputs::default();
    let mut run = CopyRun { progress: Some(progress), completed_bytes: 0, lenient: true, skipped_links: 0 };

    for (i, src) in sources.iter().enumerate() {
        if progress.is_cancelled() {
            break;
        }

        let file_name = src.file_name()
            .ok_or_else(|| FileOpError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "No file name",
            )));
        let file_name = match file_name {
            Ok(n) => n,
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };

        let dest_path = dest_dir.join(file_name);

        run.skipped_links = 0;
        let result = outputs
            .check(src, dest_dir, "copied")
            .and_then(|()| check_destination(src, &dest_path, overwrite))
            .and_then(|replace| {
                copy_into_place(&dest_path, replace, |to| copy_entry_with_progress(src, to, &mut run))
            });

        match result {
            Ok(()) => {
                outputs.record(src, dest_dir);
                succeeded.push(src.clone());
                if run.skipped_links > 0 {
                    // Copied, but not completely: say so rather than "Copied"
                    let e = format!(
                        "{}: {} symbolic link(s) not copied, the destination filesystem does not support them",
                        file_name.to_string_lossy(),
                        run.skipped_links
                    );
                    progress.log(format!("Error: {e}"));
                    errors.push(e);
                } else {
                    progress.log(format!("Copied {}", file_name.to_string_lossy()));
                }
                progress.update(&file_name.to_string_lossy(), i + 1);
            }
            Err(e) => {
                if progress.is_cancelled() {
                    break;
                }
                if e.is_permission_denied() {
                    progress.add_elevation_source(src.clone());
                    progress.log(format!("Access denied: {}", file_name.to_string_lossy()));
                } else {
                    progress.log(format!("Error: {} - {}", file_name.to_string_lossy(), e));
                    errors.push(e.to_string());
                }
            }
        }
    }

    let elevation_count = progress.state.lock().elevation_sources.len();
    let count = succeeded.len();
    let total = sources.len();
    let msg = if progress.is_cancelled() {
        format!("Cancelled ({}/{})", count, total)
    } else if elevation_count > 0 && errors.is_empty() && count == 0 {
        "管理者権限が必要です".to_string()
    } else if errors.is_empty() && elevation_count == 0 {
        format!("Copied {} item(s)", total)
    } else {
        let mut parts = errors.clone();
        if elevation_count > 0 {
            parts.push(format!("Access denied: {} item(s)", elevation_count));
        }
        format!("Errors: {}", parts.join(", "))
    };
    progress.finish(msg, succeeded, errors.first().cloned(), None);
}

pub fn move_batch_with_progress(
    sources: &[PathBuf],
    dest_dir: &Path,
    overwrite: bool,
    progress: &ProgressHandle,
) {
    let mut outputs = BatchOutputs::default();
    run_batch_with_progress(sources, progress, "Moved", |src| {
        outputs.check(src, dest_dir, "moved")?;
        move_file_or_dir_inner(src, dest_dir, overwrite)?;
        outputs.record(src, dest_dir);
        Ok(())
    });
}

pub fn delete_batch_with_progress(
    paths: &[PathBuf],
    progress: &ProgressHandle,
) {
    run_batch_with_progress(paths, progress, "Deleted", |p| {
        if delete_to_trash(p)? == Trashed::Unrestorable {
            // Undo skips it and acts on an older operation instead. (On
            // Windows the confirmation already said the delete is permanent.)
            #[cfg(target_os = "linux")]
            progress.log(format!(
                "{} went to the trash on another filesystem, where Undo cannot bring it back \
                 (restore it from the trash)",
                p.file_name().unwrap_or(p.as_os_str()).to_string_lossy()
            ));
            progress.state.lock().unrestorable_paths.push(p.to_path_buf());
        }
        Ok(())
    });
}

pub fn delete_permanent_batch_with_progress(
    paths: &[PathBuf],
    progress: &ProgressHandle,
) {
    run_batch_with_progress(paths, progress, "Permanently deleted", |p| {
        delete_permanently(p)?;
        #[cfg(target_os = "linux")]
        remove_trash_record(p, progress);
        Ok(())
    });
}

/// After the administrator delete: `remove_trash_record` for each of `paths`
/// it removed (`rm` as root knows nothing of trash records, and the records
/// are the user's own).
pub fn remove_trash_records(paths: &[PathBuf], progress: &ProgressHandle) {
    #[cfg(target_os = "linux")]
    for path in paths.iter().filter(|p| !entry_exists(p)) {
        remove_trash_record(path, progress);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (paths, progress);
}

/// After `path` is deleted for good: when it was an item in a trash's
/// `files` folder, remove its record too, which other trash tools would
/// still list.
#[cfg(target_os = "linux")]
fn remove_trash_record(path: &Path, progress: &ProgressHandle) {
    if let Some(info) = trash_info_file(path)
        && let Err(e) = fs::remove_file(&info)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        progress.log(format!("Could not remove the trash record {}: {e}", info.display()));
    }
}

/// The `.trashinfo` record of `path` when it is an item of a trash's `files`
/// folder: the home trash, or a trash of the mount it is on.
#[cfg(target_os = "linux")]
fn trash_info_file(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    let files = path.parent()?.canonicalize().ok()?;
    if files.file_name()? != "files" {
        return None;
    }
    let trash = files.parent()?;
    let mounts = read_mount_dirs().unwrap_or_default();
    let topdir = mount_topdir(trash, &mounts);
    let uid = rustix::process::getuid().as_raw().to_string();
    let home_trash = home_trash_dir().and_then(|dir| canonicalize_existing_prefix(&dir).ok());
    let is_trash = home_trash.as_deref() == Some(trash)
        || trash == topdir.join(".Trash").join(&uid)
        || trash == topdir.join(format!(".Trash-{uid}"));
    if !is_trash {
        return None;
    }
    let mut info_name = name.to_os_string();
    info_name.push(".trashinfo");
    Some(trash.join("info").join(info_name))
}

pub fn compress_to_zip_with_progress(
    sources: &[PathBuf],
    dest_dir: &Path,
    zip_name: &str,
    progress: &ProgressHandle,
) {
    let name = if zip_name.ends_with(".zip") {
        zip_name.to_string()
    } else {
        format!("{}.zip", zip_name)
    };
    if let Err(e) = validate_name(&name) {
        progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
        return;
    }
    let zip_path = dest_dir.join(&name);

    // Pre-calculate total bytes
    let total_bytes = calculate_total_size(sources);
    progress.set_total_bytes(total_bytes);

    let file = match fs::File::create(&zip_path) {
        Ok(f) => f,
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);

    let mut errors = Vec::new();
    let mut completed_bytes: u64 = 0;
    for src in sources.iter() {
        if progress.is_cancelled() {
            break;
        }

        let Some(fname) = src.file_name() else {
            errors.push(format!("No file name: {}", src.display()));
            continue;
        };
        let result = add_entry_to_zip_with_progress(
            &mut zip, src, Path::new(fname), options, progress, &mut completed_bytes,
        );
        if let Err(e) = result {
            if progress.is_cancelled() {
                break;
            }
            errors.push(e.to_string());
        }
    }

    if progress.is_cancelled() {
        let _ = zip.finish();
        let _ = fs::remove_file(&zip_path);
        progress.finish("Cancelled".to_string(), Vec::new(), None, None);
        return;
    }

    match zip.finish() {
        Ok(_) => {
            // Verify the archive integrity: reopen and check entry count
            match verify_zip_archive(&zip_path, sources) {
                Ok(()) => {
                    let msg = if errors.is_empty() {
                        format!("Compressed {} file(s) to {}", sources.len(), name)
                    } else {
                        format!("Errors: {}", errors.join(", "))
                    };
                    progress.finish(msg, sources.to_vec(), errors.first().cloned(), Some(zip_path));
                }
                Err(e) => {
                    let _ = fs::remove_file(&zip_path);
                    progress.finish(
                        format!("Error: archive verification failed: {}", e),
                        Vec::new(),
                        Some(e.clone()),
                        None,
                    );
                }
            }
        }
        Err(e) => {
            let _ = fs::remove_file(&zip_path);
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
        }
    }
}

/// Decode a ZIP entry name, falling back to Shift_JIS if not valid UTF-8.
pub fn decode_zip_entry_name(entry: &zip::read::ZipFile<'_, impl std::io::Read>) -> String {
    let raw = entry.name_raw();
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (decoded, _, _) = encoding_rs::SHIFT_JIS.decode(raw);
            decoded.into_owned()
        }
    }
}

/// Create a safe PathBuf from a decoded ZIP entry name, rejecting path traversal.
/// This replaces `enclosed_name()` for use with manually decoded names.
fn safe_zip_entry_path(name: &str) -> Option<PathBuf> {
    // Some Windows archivers write '\' separators, which the ZIP format does
    // not allow. Windows treats them as separators anyway; on Linux they would
    // become part of one long file name, and "..\x" would slip past the
    // traversal check below as an innocent-looking name
    #[cfg(not(windows))]
    let name = &name.replace('\\', "/");
    let path = PathBuf::from(name);
    // Reject absolute paths
    if path.is_absolute() {
        return None;
    }
    // Reject paths containing parent directory references
    for component in path.components() {
        if matches!(component, std::path::Component::ParentDir) {
            return None;
        }
    }
    // Reject empty paths
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(path)
}

/// Create the file for an extracted archive entry. The extraction directory
/// may already hold symlinks (from an earlier extraction or put there by
/// someone else): the parent is checked to really be inside it, and an
/// existing entry is replaced rather than written through.
fn create_extracted_file(extract_dir: &Path, out_path: &Path) -> std::io::Result<fs::File> {
    let parent = out_path.parent().unwrap_or(extract_dir);
    fs::create_dir_all(parent)?;
    let inside = match (parent.canonicalize(), extract_dir.canonicalize()) {
        (Ok(parent), Ok(dir)) => parent.starts_with(dir),
        (Err(e), _) | (_, Err(e)) if !cfg!(windows) => return Err(e),
        // Windows volumes whose driver cannot report final paths (ImDisk RAM
        // disks, rust-lang/rust#48249) fail canonicalize: links cannot be
        // resolved there, so none may be on the way
        _ => parent.strip_prefix(extract_dir).is_ok_and(|rel| !through_link(extract_dir, rel)),
    };
    if !inside {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "entry would be written outside the extraction folder (through a symlink)",
        ));
    }
    if fs::symlink_metadata(out_path).is_ok_and(|m| !m.is_dir()) {
        fs::remove_file(out_path)?;
    }
    fs::OpenOptions::new().write(true).create_new(true).open(out_path)
}

/// The permission bits a new file does not get, from the mode `create_new`
/// gave `created` (0666 minus the umask, or what a default ACL allows): the
/// umask, each execute bit masked along with its read bit. umask(2) cannot be
/// read without setting it, which is process-wide.
#[cfg(not(windows))]
fn creation_mask(created: &fs::File) -> std::io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    let mask = 0o666 & !created.metadata()?.permissions().mode();
    Ok(mask | ((mask & 0o444) >> 2))
}

/// The permission bits new entries in `dir` do not get (the umask, or what a
/// default ACL withholds), from a folder created there and removed again. A
/// folder's 0777 shows the execute bits too, which a file's 0666 cannot: the
/// mask is exact, as GNU tar applies it for users other than root.
#[cfg(not(windows))]
fn creation_mask_in(dir: &Path) -> std::io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    let probe = unused_sibling(&dir.join("probe")); // a name inside `dir`
    fs::create_dir(&probe)?;
    let created = fs::symlink_metadata(&probe).map(|m| m.permissions().mode());
    fs::remove_dir(&probe)?;
    Ok(0o777 & !created?)
}

/// Whether going down `rel` from `base` passes through an existing symlink or
/// junction: the stand-in for canonicalize where that is unsupported.
fn through_link(base: &Path, rel: &Path) -> bool {
    let mut path = base.to_path_buf();
    rel.components().any(|c| {
        path.push(c);
        fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
    })
}

pub fn decompress_zip_with_progress(
    zip_path: &Path,
    dest_dir: &Path,
    progress: &ProgressHandle,
) {
    let zip_stem = match zip_path.file_stem() {
        Some(s) => s.to_owned(),
        None => {
            progress.finish("Error: No file name".to_string(), Vec::new(), Some("No file name".to_string()), None);
            return;
        }
    };
    let extract_dir = dest_dir.join(&zip_stem);
    if let Err(e) = fs::create_dir_all(&extract_dir) {
        progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
        return;
    }

    let file = match fs::File::open(zip_path) {
        Ok(f) => f,
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(a) => a,
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };

    // Pre-calculate total uncompressed bytes
    let mut total_bytes: u64 = 0;
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            total_bytes += entry.size();
        }
    }
    progress.set_total_bytes(total_bytes);

    let mut errors = Vec::new();
    let mut completed_bytes: u64 = 0;
    for i in 0..archive.len() {
        if progress.is_cancelled() {
            break;
        }

        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };

        let decoded_name = decode_zip_entry_name(&entry);
        let enclosed = match safe_zip_entry_path(&decoded_name) {
            Some(name) => name,
            None => {
                errors.push("Invalid zip entry name".to_string());
                continue;
            }
        };

        let out_path = extract_dir.join(&enclosed);
        // Security: reject paths that escape the extraction directory
        if !out_path.starts_with(&extract_dir) {
            errors.push(format!("Skipped unsafe path: {}", enclosed.display()));
            continue;
        }

        let entry_name = enclosed.to_string_lossy().to_string();

        if entry.is_dir() {
            if let Err(e) = fs::create_dir_all(&out_path) {
                errors.push(e.to_string());
            }
        } else {
            match create_extracted_file(&extract_dir, &out_path) {
                Ok(mut outfile) => {
                    if let Err(e) = copy_stream_with_progress(
                        &mut entry, &mut outfile, progress, &entry_name, &mut completed_bytes,
                    ) {
                        if progress.is_cancelled() {
                            break;
                        }
                        errors.push(e.to_string());
                    }
                    // Restore Unix permission bits (the executable bit in
                    // particular); setuid/setgid/sticky are never restored.
                    // Only for regular files: other types (a symlink's 0777)
                    // are written as plain files and keep the default mode.
                    // Never more than the umask allows: fchmod ignores it,
                    // and zip makes up 0664 for entries zipped on Windows
                    #[cfg(not(windows))]
                    if let Some(mode) = entry.unix_mode()
                        && matches!(mode & 0o170000, 0 | 0o100000)
                        && let Ok(mask) = creation_mask(&outfile)
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = outfile.set_permissions(fs::Permissions::from_mode(mode & 0o777 & !mask));
                    }
                }
                Err(e) => errors.push(format!("{}: {}", entry_name, e)),
            }
        }
    }

    let msg = if progress.is_cancelled() {
        "Cancelled".to_string()
    } else if errors.is_empty() {
        format!("Extracted to: {}", extract_dir.display())
    } else {
        format!("Errors: {}", errors.join(", "))
    };
    progress.finish(msg, vec![zip_path.to_path_buf()], errors.first().cloned(), Some(extract_dir));
}

/// An archive entry path made relative to the extraction folder: only plain
/// names (and `.`) are allowed, no root, drive prefix or `..`. On Windows
/// "\x" is not `is_absolute` yet joins onto the drive root.
fn archive_relative_path(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        .then(|| path.components().filter(|c| matches!(c, Component::Normal(_))).collect())
}

/// Whether tar unpacks the entry as a directory: besides the directory type,
/// an old-style (non-ustar, GNU included) header whose name ends with '/'.
fn is_tar_directory<R: Read>(entry: &tar::Entry<'_, R>) -> bool {
    let header = entry.header();
    let kind = header.entry_type();
    kind.is_dir()
        || (!kind.is_hard_link()
            && !kind.is_symlink()
            && header.as_ustar().is_none()
            && entry.path_bytes().ends_with(b"/"))
}

/// Extract one tar entry inside `extract_dir`, at `rel_path` (from
/// `archive_relative_path`). `unpack_in` refuses entries that would land
/// outside it, also through symlinks the archive itself created earlier
/// (`unpack` with a joined path follows them anywhere), and creates missing
/// parent directories. `canonical` is false where canonicalize, which
/// `unpack_in` needs, is unsupported.
fn unpack_tar_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    extract_dir: &Path,
    rel_path: &Path,
    canonical: bool,
    entry_name: &str,
    errors: &mut Vec<String>,
) {
    let result = if canonical {
        entry.unpack_in(extract_dir)
    } else {
        unpack_tar_entry_lexically(entry, extract_dir, rel_path)
    };
    match result {
        Ok(true) => {}
        Ok(false) => errors.push(format!("Skipped unsafe path: {}", entry_name)),
        Err(e) => errors.push(format!("{}: {}", entry_name, e)),
    }
}

/// `unpack_in` for Windows volumes whose driver cannot report final paths
/// (ImDisk RAM disks, rust-lang/rust#48249), where canonicalize and with it
/// every `unpack_in` fails. Links cannot be resolved there, so an entry that
/// would go through one is refused (`Ok(false)`).
fn unpack_tar_entry_lexically<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    extract_dir: &Path,
    rel_path: &Path,
) -> std::io::Result<bool> {
    let Some(parent) = rel_path.parent() else {
        return Ok(true); // "." is the extraction folder itself
    };
    if through_link(extract_dir, parent) {
        return Ok(false);
    }
    fs::create_dir_all(extract_dir.join(parent))?;
    let out_path = extract_dir.join(rel_path);
    if entry.header().entry_type().is_hard_link() {
        // `unpack` would take the link target relative to the current directory
        let target = entry.link_name()?.and_then(|t| archive_relative_path(&t));
        let Some(target) = target.filter(|t| !t.as_os_str().is_empty() && !through_link(extract_dir, t)) else {
            return Ok(false);
        };
        fs::hard_link(extract_dir.join(target), &out_path)?;
    } else {
        entry.unpack(&out_path)?;
    }
    Ok(true)
}

/// gzip decoder for files that may hold several concatenated members
/// (`cat a.gz b.gz`, pigz, bgzip): a single-member decoder stops silently
/// after the first one and the output is truncated.
fn gzip_decoder<R: Read + std::io::Seek>(reader: R) -> GzipMembers<R> {
    let input = std::io::BufReader::new(reader);
    GzipMembers { decoder: Some(flate2::bufread::GzDecoder::new(input)) }
}

/// Decodes gzip members one after another. After a complete member only zero
/// padding (tape blocking, `dd conv=sync`) may end the stream, as in GNU gzip;
/// flate2's `MultiGzDecoder` fails on it as an invalid header. Anything else
/// is an error, a later member with a damaged magic included: ending the
/// stream there would report a truncated output as complete.
struct GzipMembers<R> {
    decoder: Option<flate2::bufread::GzDecoder<std::io::BufReader<R>>>,
}

impl<R: Read + std::io::Seek> Read for GzipMembers<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // An error drops the decoder: the stream ends there
        while let Some(mut decoder) = self.decoder.take() {
            let n = decoder.read(buf)?;
            if n > 0 {
                self.decoder = Some(decoder);
                return Ok(n);
            }
            // The member ended and its CRC matched
            let mut input = decoder.into_inner();
            if starts_gzip_member(&mut input)? {
                self.decoder = Some(flate2::bufread::GzDecoder::new(input));
            } else if !only_zeros_remain(&mut input)? {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "trailing garbage after gzip data",
                ));
            }
        }
        Ok(0)
    }
}

/// Whether the next bytes are the gzip magic. Nothing is consumed, also not
/// when fewer than two bytes are left.
fn starts_gzip_member<R: Read + std::io::Seek>(input: &mut std::io::BufReader<R>) -> std::io::Result<bool> {
    const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
    let mut magic = Vec::with_capacity(GZIP_MAGIC.len());
    input.by_ref().take(GZIP_MAGIC.len() as u64).read_to_end(&mut magic)?;
    // The buffer may hold only part of the magic: seek, not peek
    input.seek_relative(-(magic.len() as i64))?;
    Ok(magic == GZIP_MAGIC)
}

/// Whether nothing but zero bytes is left in `input`, reading up to the
/// first other byte.
fn only_zeros_remain(input: &mut impl std::io::BufRead) -> std::io::Result<bool> {
    loop {
        let buf = match input.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(true);
        }
        if buf.iter().any(|&b| b != 0) {
            return Ok(false);
        }
        let len = buf.len();
        input.consume(len);
    }
}

/// xz decoder for files that may hold several concatenated streams.
fn xz_decoder<R: Read>(reader: R) -> xz2::read::XzDecoder<R> {
    xz2::read::XzDecoder::new_multi_decoder(reader)
}

/// The tar stream inside `file`, named `name`. The compression is told by the
/// content: a browser that undoes a `Content-Encoding: gzip` saves a plain tar
/// under the name `.tar.gz`. The extension decides only for unknown content,
/// so that a damaged archive fails in its decoder instead of passing as a tar.
pub fn open_tar_stream(mut file: fs::File, name: &str) -> std::io::Result<Box<dyn Read + Send>> {
    const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
    const XZ_MAGIC: &[u8] = b"\xfd7zXZ\0";
    const TAR_MAGIC: &[u8] = b"ustar";
    const TAR_MAGIC_OFFSET: usize = 257;

    let mut head = Vec::new();
    Read::by_ref(&mut file)
        .take((TAR_MAGIC_OFFSET + TAR_MAGIC.len()) as u64)
        .read_to_end(&mut head)?;
    std::io::Seek::rewind(&mut file)?;

    let lower = name.to_lowercase();
    let is_tar = head.get(TAR_MAGIC_OFFSET..) == Some(TAR_MAGIC);
    Ok(if head.starts_with(GZIP_MAGIC) {
        Box::new(gzip_decoder(file))
    } else if head.starts_with(XZ_MAGIC) {
        Box::new(xz_decoder(file))
    } else if is_tar {
        Box::new(file)
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Box::new(gzip_decoder(file))
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        Box::new(xz_decoder(file))
    } else {
        Box::new(file)
    })
}

pub fn decompress_tar_with_progress(
    tar_path: &Path,
    dest_dir: &Path,
    progress: &ProgressHandle,
) {
    // Determine archive stem: strip .tar.gz / .tar.xz / .tgz / .txz / .tar
    let file_name = tar_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let lower = file_name.to_lowercase();
    let stem = if lower.ends_with(".tar.gz") {
        &file_name[..file_name.len() - 7]
    } else if lower.ends_with(".tar.xz") {
        &file_name[..file_name.len() - 7]
    } else if lower.ends_with(".tgz") || lower.ends_with(".txz") || lower.ends_with(".tar") {
        &file_name[..file_name.len() - 4]
    } else {
        file_name
    };

    if stem.is_empty() {
        progress.finish("Error: No file name".to_string(), Vec::new(), Some("No file name".to_string()), None);
        return;
    }

    let extract_dir = dest_dir.join(stem);
    if let Err(e) = fs::create_dir_all(&extract_dir) {
        progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
        return;
    }

    let file = match fs::File::open(tar_path) {
        Ok(f) => f,
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };

    let mut archive = match open_tar_stream(file, file_name) {
        Ok(stream) => tar::Archive::new(stream),
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };
    // tar applies each entry's mode as it is (fchmod ignores the umask), and
    // an archive's 0777 would leave folders writable by everyone: mask it with
    // the umask as GNU tar does for users other than root
    #[cfg(not(windows))]
    match creation_mask_in(&extract_dir) {
        Ok(mask) => archive.set_mask(mask),
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    }

    let entries = match archive.entries() {
        Ok(e) => e,
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };

    let mut errors = Vec::new();
    let mut count: usize = 0;
    // Windows volumes whose driver cannot report final paths fail
    // canonicalize, and with it every `unpack_in`
    let canonical = cfg!(not(windows)) || extract_dir.canonicalize().is_ok();
    // Directory entries are applied last, deepest first (as tar's own
    // `Archive::unpack` does): a read-only directory created early would
    // block extracting its contents
    let mut directories = Vec::new();

    for entry_result in entries {
        if progress.is_cancelled() {
            break;
        }

        let mut entry = match entry_result {
            Ok(e) => e,
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };

        let entry_path = match entry.path() {
            Ok(p) => p.to_path_buf(),
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };

        // Security: reject absolute paths and path traversal
        let Some(rel_path) = archive_relative_path(&entry_path) else {
            errors.push(format!("Skipped unsafe path: {}", entry_path.display()));
            continue;
        };

        let entry_name = entry_path.to_string_lossy().to_string();
        progress.update(&entry_name, count);

        if is_tar_directory(&entry) {
            directories.push((entry, rel_path, entry_name));
        } else {
            unpack_tar_entry(&mut entry, &extract_dir, &rel_path, canonical, &entry_name, &mut errors);
        }

        count += 1;
        {
            let mut s = progress.state.lock();
            s.total = count + 1; // tar doesn't know total upfront
            s.completed = count;
        }
    }

    if !progress.is_cancelled() {
        directories.sort_by(|a, b| b.1.cmp(&a.1));
        for (mut dir, rel_path, name) in directories {
            // tar takes an existing path for the directory if it leads to
            // one, then chmods it: through a symlink the archive put there,
            // that would be a directory outside the extraction folder
            if fs::symlink_metadata(extract_dir.join(&rel_path)).is_ok_and(|m| !m.is_dir()) {
                errors.push(format!("Skipped unsafe path: {}", name));
                continue;
            }
            unpack_tar_entry(&mut dir, &extract_dir, &rel_path, canonical, &name, &mut errors);
        }
    }

    {
        let mut s = progress.state.lock();
        s.total = count;
        s.completed = count;
    }

    let msg = if progress.is_cancelled() {
        let completed = progress.state.lock().completed;
        format!("Cancelled ({}/{})", completed, count)
    } else if errors.is_empty() {
        format!("Extracted to: {}", extract_dir.display())
    } else {
        format!("Errors: {}", errors.join(", "))
    };
    progress.finish(msg, vec![tar_path.to_path_buf()], errors.first().cloned(), Some(extract_dir));
}

/// Compute output filename for stream decompression (strip outer compression extension).
/// e.g. "foo.tar.gz" → "foo.tar", "bar.tgz" → "bar.tar", "baz.tar.xz" → "baz.tar"
/// Returns the input unchanged if the extension is not recognized.
pub fn stream_decompress_output_name(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.ends_with(".tar.gz") {
        name[..name.len() - 3].to_string() // strip ".gz", keep ".tar"
    } else if lower.ends_with(".tar.xz") {
        name[..name.len() - 3].to_string() // strip ".xz", keep ".tar"
    } else if lower.ends_with(".tgz") {
        format!("{}.tar", &name[..name.len() - 4])
    } else if lower.ends_with(".txz") {
        format!("{}.tar", &name[..name.len() - 4])
    } else {
        name.to_string()
    }
}

/// Decompress a single compressed file (gz/xz) to produce the inner file (e.g. .tar).
/// Only strips the outer compression layer; does NOT extract tar contents.
pub fn decompress_stream_with_progress(
    path: &Path,
    dest_dir: &Path,
    progress: &ProgressHandle,
) {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let output_name = stream_decompress_output_name(file_name);
    if output_name == file_name {
        progress.finish("Error: unsupported format".to_string(), Vec::new(), Some("Unsupported format".to_string()), None);
        return;
    }
    let output_path = dest_dir.join(&output_name);

    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };

    let file_size = file.metadata().ok().map(|m| m.len()).unwrap_or(0);
    {
        let mut s = progress.state.lock();
        s.total = if file_size > 0 { (file_size / 8192) as usize } else { 0 };
    }

    let mut reader = match open_tar_stream(file, file_name) {
        Ok(stream) => stream,
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };

    let mut out = match fs::File::create(&output_path) {
        Ok(f) => std::io::BufWriter::new(f),
        Err(e) => {
            progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
            return;
        }
    };

    let mut buf = [0u8; 8192];
    let mut blocks: usize = 0;

    loop {
        if progress.is_cancelled() {
            break;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = out.write_all(&buf[..n]) {
                    // Clean up partial file on error
                    drop(out);
                    let _ = fs::remove_file(&output_path);
                    progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
                    return;
                }
                blocks += 1;
                progress.update(&output_name, blocks);
                {
                    let mut s = progress.state.lock();
                    s.completed = blocks;
                }
            }
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(&output_path);
                progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
                return;
            }
        }
    }

    if progress.is_cancelled() {
        drop(out);
        let _ = fs::remove_file(&output_path);
        progress.finish("Cancelled".to_string(), Vec::new(), None, None);
        return;
    }

    // Flush explicitly: BufWriter's Drop discards the error of its final write
    if let Err(e) = out.flush() {
        drop(out);
        let _ = fs::remove_file(&output_path);
        progress.finish(format!("Error: {}", e), Vec::new(), Some(e.to_string()), None);
        return;
    }

    let msg = format!("Decompressed: {}", output_name);
    progress.finish(msg, vec![path.to_path_buf()], None, Some(output_path));
}

#[cfg(windows)]
pub fn get_drives() -> Vec<String> {
    let mut drives = Vec::new();
    // Use GetLogicalDrives() to get available drives instantly without I/O
    // (path.exists() can block for minutes on slow/disconnected network drives)
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
    }
    let bitmask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if bitmask & (1 << i) != 0 {
            let letter = (b'A' + i as u8) as char;
            drives.push(format!("{}:", letter));
        }
    }
    // Detect WSL distributions via wsl.exe (read_dir on UNC server root is unsupported)
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    if let Ok(output) = std::process::Command::new("wsl.exe")
        .args(["--list", "--quiet"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if output.status.success() {
            // wsl.exe outputs UTF-16LE
            let u16_data: Vec<u16> = output
                .stdout
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let decoded = String::from_utf16_lossy(&u16_data);
            for line in decoded.lines() {
                let name = line.trim();
                if !name.is_empty() {
                    drives.push(format!("WSL:{}", name));
                }
            }
        }
    }
    drives
}

/// Mount points to offer in the drive dialog: "/" first, then "~" (the home
/// directory), then real filesystems (block devices, network and FUSE mounts)
/// from the kernel's mount table. Reading /proc never blocks, even with a hung
/// network mount, unlike stat()ing the mount points.
#[cfg(not(windows))]
pub fn get_drives() -> Vec<String> {
    let mut drives = vec!["/".to_string()];
    let home = crate::xdg::home_dir();
    if home.is_some() {
        drives.push("~".to_string());
    }
    // Lossy: one mount point that is not UTF-8 must not hide all the others
    let mounts = String::from_utf8_lossy(&fs::read("/proc/self/mounts").unwrap_or_default()).into_owned();
    let mut points: Vec<String> = parse_mount_table(&mounts)
        .into_iter()
        .filter(|point| home.as_deref() != Some(Path::new(point)))
        .collect();
    points.sort();
    points.dedup();
    drives.extend(points);
    drives
}

/// User-facing mount points from a /proc/self/mounts table, in table order,
/// excluding "/" (always listed first by `get_drives`).
#[cfg(not(windows))]
fn parse_mount_table(table: &str) -> Vec<String> {
    // Kernel and system areas: never where a user keeps files
    const SYSTEM_PREFIXES: [&str; 7] = ["/proc", "/sys", "/dev", "/run", "/nix", "/snap", "/var/lib"];
    // Removable media udisks mounts under /run/media/$USER
    const ALLOWED_UNDER_SYSTEM: &str = "/run/media";
    const NETWORK_TYPES: [&str; 9] =
        ["nfs", "nfs4", "cifs", "smb3", "smbfs", "9p", "virtiofs", "afs", "ceph"];
    // Local storage recognised by type, as the device field need not be a
    // path: ZFS shows the dataset ("tank/media"), bcachefs a ':'-joined
    // member list
    const LOCAL_TYPES: [&str; 2] = ["zfs", "bcachefs"];
    // FUSE filesystems that are plumbing, not storage
    const FUSE_PLUMBING: [&str; 4] = ["fuse.portal", "fuse.gvfsd-fuse", "fuse.lxcfs", "fuse.snapfuse"];

    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let device = fields.next()?;
            let point = unescape_mount_field(fields.next()?);
            let fstype = fields.next()?;
            let is_storage = device.starts_with('/')
                || LOCAL_TYPES.contains(&fstype)
                || NETWORK_TYPES.contains(&fstype)
                || (fstype.starts_with("fuse.") && !FUSE_PLUMBING.contains(&fstype));
            let is_system = SYSTEM_PREFIXES
                .iter()
                .any(|p| Path::new(&point).starts_with(p))
                && !Path::new(&point).starts_with(ALLOWED_UNDER_SYSTEM);
            // Mounts inside dot directories are application internals
            // (AppImage, container stores, caches)
            let is_hidden = point.split('/').any(|c| c.starts_with('.'));
            let wanted = is_storage
                && point != "/"
                && !is_system
                && !is_hidden
                && !matches!(fstype, "squashfs" | "overlay" | "autofs");
            wanted.then_some(point)
        })
        .collect()
}

/// Decode the octal escapes (`\040` for space etc.) the kernel uses in mount table fields.
#[cfg(not(windows))]
fn unescape_mount_field(field: &str) -> String {
    String::from_utf8_lossy(&unescape_mount_bytes(field.as_bytes())).into_owned()
}

/// `unescape_mount_field` on raw bytes.
#[cfg(not(windows))]
fn unescape_mount_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let digits = bytes.get(i + 1..i + 4);
        if bytes[i] == b'\\'
            && let Some(d) = digits.filter(|d| d.iter().all(|b| (b'0'..=b'7').contains(b)))
        {
            let value = d.iter().fold(0u32, |acc, b| acc * 8 + u32::from(b - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// The directory a drive-dialog entry stands for: "~" is the home directory,
/// anything else is a mount point.
#[cfg(not(windows))]
pub fn drive_root(drive: &str) -> PathBuf {
    if drive == "~" {
        return crate::xdg::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    }
    PathBuf::from(drive)
}

/// Returns (free_bytes, total_bytes) for a drive path, or None on failure.
#[cfg(windows)]
pub fn get_drive_space(root: &str) -> Option<(u64, u64)> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = OsStr::new(root).encode_wide().chain(std::iter::once(0)).collect();
    let mut free_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut _free_total: u64 = 0;

    let ret = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_caller, &mut total, &mut _free_total)
    };
    if ret != 0 {
        Some((free_caller, total))
    } else {
        None
    }
}

/// Returns (free_bytes, total_bytes) for the filesystem holding `root`, or
/// None on failure. Blocks on a hung network mount: background threads only.
#[cfg(not(windows))]
pub fn get_drive_space(root: &str) -> Option<(u64, u64)> {
    let stats = rustix::fs::statvfs(drive_root(root)).ok()?;
    // Space available to unprivileged users, like Windows' "free to caller"
    let free = stats.f_bavail.saturating_mul(stats.f_frsize);
    let total = stats.f_blocks.saturating_mul(stats.f_frsize);
    Some((free, total))
}

pub fn format_size_human(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;
    if bytes >= TB {
        format!("{:.1}T", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1}G", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.0}M", bytes as f64 / MB as f64)
    } else {
        format!("{:.0}K", bytes as f64 / KB as f64)
    }
}

pub fn compress_to_zip(
    sources: &[PathBuf],
    dest_dir: &Path,
    zip_name: &str,
) -> Result<PathBuf, FileOpError> {
    let progress = ProgressHandle::new("Compressing", sources.len());
    compress_to_zip_with_progress(sources, dest_dir, zip_name, &progress);
    finished_result_path(&progress)
}

/// The result path of a finished progress operation, or its error.
fn finished_result_path(progress: &ProgressHandle) -> Result<PathBuf, FileOpError> {
    let state = progress.state.lock();
    match (&state.error, &state.result_path) {
        (None, Some(path)) => Ok(path.clone()),
        (Some(e), _) => Err(FileOpError::IoError(std::io::Error::other(e.clone()))),
        (None, None) => Err(FileOpError::IoError(std::io::Error::other(state.result_message.clone()))),
    }
}

/// Verify a zip archive after creation: reopen it and check it has entries.
fn verify_zip_archive(zip_path: &Path, sources: &[PathBuf]) -> Result<(), String> {
    let file = fs::File::open(zip_path)
        .map_err(|e| format!("cannot reopen archive: {}", e))?;
    let archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("cannot read archive: {}", e))?;

    if archive.len() == 0 && !sources.is_empty() {
        return Err("archive contains 0 entries".to_string());
    }
    Ok(())
}

/// Copy from a reader to a writer in chunks, tracking byte progress and checking cancel.
fn copy_stream_with_progress(
    reader: &mut dyn std::io::Read,
    writer: &mut dyn std::io::Write,
    progress: &ProgressHandle,
    file_name: &str,
    completed_bytes: &mut u64,
) -> Result<(), FileOpError> {
    let mut buf = vec![0u8; COPY_CHUNK_SIZE];
    loop {
        if progress.is_cancelled() {
            return Err(FileOpError::IoError(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Cancelled",
            )));
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        *completed_bytes += n as u64;
        progress.update_bytes(file_name, *completed_bytes);
    }
    Ok(())
}

fn add_file_to_zip_with_progress(
    zip: &mut zip::ZipWriter<fs::File>,
    file_path: &Path,
    name_in_zip: &str,
    options: zip::write::SimpleFileOptions,
    progress: &ProgressHandle,
    completed_bytes: &mut u64,
) -> Result<(), FileOpError> {
    // Open first: a file that cannot be read must not leave an empty entry
    let mut f = fs::File::open(file_path)?;
    // Keep Unix permission bits (the executable bit in particular)
    #[cfg(not(windows))]
    let options = {
        use std::os::unix::fs::PermissionsExt;
        options.unix_permissions(f.metadata()?.permissions().mode() & 0o777)
    };
    zip.start_file(name_in_zip, options)
        .map_err(|e| FileOpError::IoError(std::io::Error::other(e)))?;
    let file_name = file_path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut buf = vec![0u8; COPY_CHUNK_SIZE];
    loop {
        if progress.is_cancelled() {
            return Err(cancelled_error());
        }
        let n = std::io::Read::read(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        zip.write_all(&buf[..n])?;
        *completed_bytes += n as u64;
        progress.update_bytes(&file_name, *completed_bytes);
    }
    Ok(())
}

/// Add `path` to the archive as `name` (relative path inside the archive),
/// recursing into directories. A symlink to a regular file is stored as that
/// file's content (as `zip -r` does); links to directories are skipped, since
/// following them can loop, and so are dangling links and special files.
fn add_entry_to_zip_with_progress(
    zip: &mut zip::ZipWriter<fs::File>,
    path: &Path,
    name: &Path,
    options: zip::write::SimpleFileOptions,
    progress: &ProgressHandle,
    completed_bytes: &mut u64,
) -> Result<(), FileOpError> {
    match walk_kind(path)? {
        WalkKind::Dir => {
            for entry in fs::read_dir(path)? {
                if progress.is_cancelled() {
                    return Err(cancelled_error());
                }
                let entry = entry?;
                add_entry_to_zip_with_progress(
                    zip,
                    &entry.path(),
                    &name.join(entry.file_name()),
                    options,
                    progress,
                    completed_bytes,
                )?;
            }
            Ok(())
        }
        WalkKind::Symlink if fs::metadata(path).is_ok_and(|m| m.is_file()) => {
            add_file_to_zip_with_progress(zip, path, &zip_entry_name(name), options, progress, completed_bytes)
        }
        WalkKind::Symlink | WalkKind::Special => {
            progress.log(format!("Skipped (not a regular file): {}", path.display()));
            Ok(())
        }
        WalkKind::File => {
            add_file_to_zip_with_progress(zip, path, &zip_entry_name(name), options, progress, completed_bytes)
        }
    }
}

/// ZIP entry names always use '/'. On Linux '\' is an ordinary file name
/// character and must stay as it is.
fn zip_entry_name(name: &Path) -> String {
    #[cfg(windows)]
    {
        name.to_string_lossy().replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        name.to_string_lossy().into_owned()
    }
}

pub fn decompress_zip(zip_path: &Path, dest_dir: &Path) -> Result<PathBuf, FileOpError> {
    let progress = ProgressHandle::new("Decompressing", 1);
    decompress_zip_with_progress(zip_path, dest_dir, &progress);
    finished_result_path(&progress)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn copy_file() {
        let tmp = tempfile::tempdir().unwrap();
        let src_file = tmp.path().join("src.txt");
        fs::write(&src_file, "hello").unwrap();

        let dest_dir = tmp.path().join("dest");
        fs::create_dir(&dest_dir).unwrap();

        copy_file_or_dir(&src_file, &dest_dir).unwrap();
        let copied = dest_dir.join("src.txt");
        assert!(copied.exists());
        assert_eq!(fs::read_to_string(copied).unwrap(), "hello");
    }

    #[test]
    fn copy_file_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("file.txt");
        fs::write(&src, "src").unwrap();

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("file.txt"), "existing").unwrap();

        let result = copy_file_or_dir(&src, &dest);
        assert!(matches!(result, Err(FileOpError::AlreadyExists(_))));
    }

    #[test]
    fn copy_file_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("file.txt");
        fs::write(&src, "new content").unwrap();

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("file.txt"), "old content").unwrap();

        copy_file_or_dir_overwrite(&src, &dest).unwrap();
        assert_eq!(fs::read_to_string(dest.join("file.txt")).unwrap(), "new content");
    }

    #[test]
    fn copy_directory_recursive() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("mydir");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a.txt"), "aaa").unwrap();
        let sub = src.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("b.txt"), "bbb").unwrap();

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();

        copy_file_or_dir(&src, &dest).unwrap();
        assert!(dest.join("mydir").join("a.txt").exists());
        assert!(dest.join("mydir").join("sub").join("b.txt").exists());
    }

    #[test]
    fn move_file_same_fs() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("file.txt");
        fs::write(&src, "data").unwrap();

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();

        move_file_or_dir(&src, &dest).unwrap();
        assert!(!src.exists());
        assert!(dest.join("file.txt").exists());
    }

    #[test]
    fn move_file_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("file.txt");
        fs::write(&src, "src").unwrap();

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("file.txt"), "existing").unwrap();

        let result = move_file_or_dir(&src, &dest);
        assert!(matches!(result, Err(FileOpError::AlreadyExists(_))));
        assert!(src.exists()); // source not deleted
    }

    #[test]
    fn rename_file_success() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("old.txt");
        fs::write(&src, "data").unwrap();

        let new_path = rename_file(&src, "new.txt").unwrap();
        assert!(!src.exists());
        assert!(new_path.exists());
        assert_eq!(new_path.file_name().unwrap().to_str().unwrap(), "new.txt");
    }

    #[test]
    fn rename_file_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        fs::write(&src, "a").unwrap();
        fs::write(tmp.path().join("b.txt"), "b").unwrap();

        let result = rename_file(&src, "b.txt");
        assert!(matches!(result, Err(FileOpError::AlreadyExists(_))));
    }

    #[test]
    fn create_directory_success() {
        let tmp = tempfile::tempdir().unwrap();
        let path = create_directory(tmp.path(), "newdir").unwrap();
        assert!(path.exists());
        assert!(path.is_dir());
    }

    #[test]
    fn create_directory_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("existing")).unwrap();

        let result = create_directory(tmp.path(), "existing");
        assert!(matches!(result, Err(FileOpError::AlreadyExists(_))));
    }

    #[test]
    fn check_conflicts_none() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("file.txt");
        fs::write(&src, "data").unwrap();

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();

        let conflicts = check_conflicts(&[src], &dest);
        assert!(conflicts.is_empty());
    }

    #[test]
    fn check_conflicts_found() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("file.txt");
        fs::write(&src, "data").unwrap();

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("file.txt"), "existing").unwrap();

        let conflicts = check_conflicts(&[src], &dest);
        assert_eq!(conflicts, vec!["file.txt"]);
    }

    #[test]
    fn compress_and_decompress_zip() {
        let tmp = tempfile::tempdir().unwrap();
        // Create source files
        let src = tmp.path().join("file.txt");
        fs::write(&src, "hello zip").unwrap();

        let zip_dest = tmp.path().join("zips");
        fs::create_dir(&zip_dest).unwrap();

        // Compress
        let zip_path = compress_to_zip(&[src], &zip_dest, "test").unwrap();
        assert!(zip_path.exists());
        assert_eq!(zip_path.file_name().unwrap().to_str().unwrap(), "test.zip");

        // Decompress
        let extract_dest = tmp.path().join("extracted");
        fs::create_dir(&extract_dest).unwrap();
        let extract_dir = decompress_zip(&zip_path, &extract_dest).unwrap();
        assert!(extract_dir.join("file.txt").exists());
        assert_eq!(fs::read_to_string(extract_dir.join("file.txt")).unwrap(), "hello zip");
    }

    #[test]
    fn compress_zip_auto_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        fs::write(&src, "a").unwrap();

        // With .zip extension already
        let zip_path = compress_to_zip(&[src], tmp.path(), "archive.zip").unwrap();
        assert_eq!(zip_path.file_name().unwrap().to_str().unwrap(), "archive.zip");
    }

    #[test]
    fn validate_name_rejects_traversal() {
        assert!(validate_name("..").is_err());
        assert!(validate_name(".").is_err());
        assert!(validate_name("foo/bar").is_err());
        // A path separator on Windows; an ordinary name character on Linux
        assert_eq!(validate_name("foo\\bar").is_err(), cfg!(windows));
        assert!(validate_name("").is_err());
        assert!(validate_name("foo\0bar").is_err());
    }

    #[test]
    fn validate_name_accepts_normal() {
        assert!(validate_name("hello.txt").is_ok());
        assert!(validate_name("日本語.txt").is_ok());
        assert!(validate_name(".hidden").is_ok());
        assert!(validate_name("file with spaces").is_ok());
        // Non-reserved names that look similar
        assert!(validate_name("CONN").is_ok());
        assert!(validate_name("console.log").is_ok());
        assert!(validate_name("nully").is_ok());
        assert!(validate_name("com10").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn validate_name_rejects_reserved_windows_names() {
        assert!(validate_name("CON").is_err());
        assert!(validate_name("con").is_err());
        assert!(validate_name("PRN").is_err());
        assert!(validate_name("AUX").is_err());
        assert!(validate_name("NUL").is_err());
        assert!(validate_name("COM1").is_err());
        assert!(validate_name("LPT1").is_err());
        assert!(validate_name("con.txt").is_err());
        assert!(validate_name("NUL.tar.gz").is_err());
    }

    #[test]
    fn stream_decompress_output_name_cases() {
        assert_eq!(stream_decompress_output_name("archive.tar.gz"), "archive.tar");
        assert_eq!(stream_decompress_output_name("archive.tar.xz"), "archive.tar");
        assert_eq!(stream_decompress_output_name("archive.tgz"), "archive.tar");
        assert_eq!(stream_decompress_output_name("archive.txz"), "archive.tar");
        assert_eq!(stream_decompress_output_name("Archive.TAR.GZ"), "Archive.TAR");
        assert_eq!(stream_decompress_output_name("Archive.TAR.XZ"), "Archive.TAR");
        assert_eq!(stream_decompress_output_name("other.bin"), "other.bin");
    }

    #[test]
    fn rename_rejects_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        fs::write(&src, "data").unwrap();

        #[cfg(windows)]
        assert!(rename_file(&src, "..\\escape.txt").is_err());
        assert!(rename_file(&src, "../escape.txt").is_err());
        assert!(rename_file(&src, "..").is_err());
        assert!(src.exists()); // source unchanged

        // On Linux "..\escape.txt" is one ordinary name: it stays in the folder
        #[cfg(not(windows))]
        {
            let renamed = rename_file(&src, "..\\escape.txt").unwrap();
            assert_eq!(renamed.parent(), Some(tmp.path()));
        }
    }

    #[test]
    fn create_dir_rejects_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        assert!(create_directory(tmp.path(), "..\\escape").is_err());
        #[cfg(not(windows))]
        assert_eq!(
            create_directory(tmp.path(), "..\\escape").unwrap().parent(),
            Some(tmp.path())
        );
        assert!(create_directory(tmp.path(), "../escape").is_err());
        assert!(create_directory(tmp.path(), "..").is_err());
    }

    #[test]
    fn shred_file_removes_content() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("secret.txt");
        fs::write(&path, "sensitive data here").unwrap();

        delete_permanently(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn shred_readonly_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("readonly.txt");
        fs::write(&path, "readonly content").unwrap();

        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms).unwrap();

        delete_permanently(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn shred_directory_recursive() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mydir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.txt"), "aaa").unwrap();
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("b.txt"), "bbb").unwrap();

        delete_permanently(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[cfg(windows)]
    #[test]
    fn network_path_classification() {
        // UNC shares (including WSL) have no recycle bin
        assert!(is_network_path(Path::new(r"\\server\share\file.txt")));
        assert!(is_network_path(Path::new(r"\\?\UNC\server\share\file.txt")));
        assert!(is_network_path(Path::new(r"\\wsl$\Ubuntu\home\user\file.txt")));

        // Verbatim local paths start with two backslashes but are NOT network
        // paths. `std::fs::canonicalize` hands back exactly this form, so the
        // old `starts_with(r"\\")` check would have permanently deleted a local
        // file with no recycle bin and no warning.
        assert_eq!(
            is_network_path(Path::new(r"\\?\C:\Windows\file.txt")),
            is_network_path(Path::new(r"C:\Windows\file.txt"))
        );

        // Device namespace is not a share
        assert!(!is_network_path(Path::new(r"\\.\PhysicalDrive0")));

        // Relative paths resolve against the CWD; treat as local
        assert!(!is_network_path(Path::new("file.txt")));
        assert!(!is_network_path(Path::new(r"sub\file.txt")));
    }

    #[cfg(windows)]
    #[test]
    fn lexical_within_compares_like_windows() {
        // Used where a volume cannot resolve real paths (ImDisk): a typed
        // path's case must not hide copying a folder into itself
        let within = |inner: &str, outer: &str| lexically_within(Path::new(inner), Path::new(outer));
        assert!(within(r"r:\work\PROJ\sub", r"R:\work\proj"));
        assert!(within(r"R:\work\proj", r"r:\WORK\PROJ"));
        assert!(within(r"\\?\R:\work\proj\sub", r"R:\work\proj"));
        assert!(within(r"R:\work\proj\sub", r"\\?\r:\work\proj"));
        assert!(within(r"\\?\UNC\Server\Share\a\b", r"\\server\share\A"));
        assert!(!within(r"R:\work\project", r"R:\work\proj"));
        assert!(!within(r"R:\work", r"R:\work\proj"));
        assert!(!within(r"S:\work\proj\sub", r"R:\work\proj"));
    }

    #[cfg(windows)]
    #[test]
    fn unmapped_drive_letter_is_not_network() {
        // An unused letter reports DRIVE_NO_ROOT_DIR, not DRIVE_REMOTE
        assert!(!is_remote_drive(b'Q'));
    }

    #[test]
    fn delete_permanently_simple_clears_readonly() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("ro.txt");
        fs::write(&file, "data").unwrap();
        let mut perms = fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&file, perms).unwrap();

        delete_permanently_simple(&file).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn delete_permanently_simple_removes_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.txt"), "a").unwrap();

        delete_permanently_simple(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[cfg(windows)]
    #[test]
    fn recycle_bin_refusals_offer_elevation() {
        // trash 5.4 reports an item the shell refused by its HRESULT, with an
        // English reason that matches none of the message fallbacks
        let refused = |code: u32| {
            trash_error(trash::Error::Os {
                code: code as i32,
                description: format!("windows error: C:\\x: refused ({code:#010x})"),
            })
        };
        for code in [0x8027_0002, 0x8027_0021, 0x8027_003F, 0x8007_0005] {
            assert!(refused(code).is_permission_denied(), "{code:#010x}");
        }
        // COPYENGINE_E_SHARING_VIOLATION_SRC: elevation does not help
        assert!(!refused(0x8027_0027).is_permission_denied());
    }

    // ── Trash on another filesystem (trash 5.4's copy fallback) ──
    //
    // trash finds the home trash through XDG_DATA_HOME, which a test cannot
    // change for the whole multi-threaded test process, so every test that
    // trashes or restores runs in a child process of the test binary with its
    // own environment. The user's trash stays untouched even when `cargo test`
    // itself runs without XDG_DATA_HOME pointed elsewhere.

    /// Hands the scratch directory to a child test. A child run without it
    /// (`cargo test -- --ignored`) does nothing, so it never touches the real
    /// trash.
    #[cfg(target_os = "linux")]
    pub(crate) const TRASH_TEST_WORK_VAR: &str = "F2FILER_TEST_TRASH_WORK";

    /// Run `body` on a scratch directory with the trash kept away from the
    /// user's. On Linux the calling test, `test` (its full path, such as
    /// `undo::tests::undo_redo_copy`), runs again in a child process whose
    /// home trash is inside the scratch directory, and `body` runs there.
    pub(crate) fn with_isolated_trash(test: &str, body: impl FnOnce(&Path)) {
        #[cfg(target_os = "linux")]
        {
            if let Some(work) = std::env::var_os(TRASH_TEST_WORK_VAR) {
                return body(Path::new(&work));
            }
            let work = tempfile::tempdir().unwrap();
            run_trash_child(test, work.path(), &work.path().join("data")).unwrap();
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = test;
            body(tempfile::tempdir().unwrap().path());
        }
    }

    /// Run the test `test` (its full path) in a child process with the home
    /// trash in `data_home`. Kills it if it hangs (a FIFO) or floods the trash
    /// (a looping copy) instead of hanging the test suite.
    #[cfg(target_os = "linux")]
    fn run_trash_child(test: &str, work: &Path, data_home: &Path) -> Result<(), String> {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        const TIMEOUT: Duration = Duration::from_secs(20);
        const FLOOD: usize = 100;

        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg(test)
            .args(["--exact", "--include-ignored", "--nocapture", "--test-threads=1"])
            .env("XDG_DATA_HOME", data_home)
            .env(TRASH_TEST_WORK_VAR, work)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let trash_files = data_home.join("Trash/files");
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            let flooded = fs::read_dir(&trash_files).is_ok_and(|d| d.count() > FLOOD);
            if flooded || start.elapsed() > TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut log = String::new();
        let _ = child.stdout.take().unwrap().read_to_string(&mut log);
        let _ = child.stderr.take().unwrap().read_to_string(&mut log);
        match status {
            // A renamed test would otherwise pass without running
            Some(status) if status.success() && log.contains("running 1 test\n") => Ok(()),
            Some(status) if status.success() => Err(format!("no test {test}:\n{log}")),
            Some(_) => Err(format!("{test} failed:\n{log}")),
            None => Err(format!(
                "{test} hung or flooded the trash ({} entries), killed after {:?}:\n{log}",
                fs::read_dir(&trash_files).map_or(0, |d| d.count()),
                start.elapsed()
            )),
        }
    }

    /// Items trash's copy fallback mishandles, and ones it copies correctly.
    #[cfg(target_os = "linux")]
    fn trash_fixture(work: &Path) {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let fifo = |path: PathBuf| mkfifoat(CWD, path, Mode::from_raw_mode(0o600)).unwrap();
        fs::create_dir(work.join("realdir")).unwrap();
        fs::write(work.join("realdir/x.txt"), "x").unwrap();
        std::os::unix::fs::symlink("realdir", work.join("linkdir")).unwrap();
        fs::create_dir(work.join("withfifo")).unwrap();
        fifo(work.join("withfifo/fifo"));
        fifo(work.join("fifo"));
        fs::write(work.join("plain.txt"), "precious").unwrap();
        fs::create_dir(work.join("tree")).unwrap();
        fs::write(work.join("tree/a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("a.txt", work.join("tree/link")).unwrap();
        fs::create_dir(work.join("locked")).unwrap();
        fs::write(work.join("locked/f.txt"), "f").unwrap();
        for dir in ["rodir", "rodir_empty", "nested/ro", "secret"] {
            fs::create_dir_all(work.join(dir)).unwrap();
        }
        fs::write(work.join("rodir/a.txt"), "a").unwrap();
        fs::write(work.join("nested/ro/a.txt"), "a").unwrap();
        fs::write(work.join("secret/s.txt"), "s").unwrap();
    }

    /// The fixture's folders the user may not write and file the user may not
    /// read, with their locked modes.
    #[cfg(target_os = "linux")]
    const LOCKED_ITEMS: [(&str, u32); 4] =
        [("rodir", 0o555), ("rodir_empty", 0o555), ("nested/ro", 0o555), ("secret/s.txt", 0)];

    /// Apply (`lock`) or undo the modes of `LOCKED_ITEMS`. Undone before the
    /// temp dir is removed, which the locked folders would block.
    #[cfg(target_os = "linux")]
    fn lock_fixture(work: &Path, lock: bool) {
        use std::os::unix::fs::PermissionsExt;
        for (name, locked) in LOCKED_ITEMS {
            let path = work.join(name);
            let mode = if lock { locked } else if path.is_dir() { 0o755 } else { 0o644 };
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        }
    }

    /// Whether permissions stop this process (not root).
    #[cfg(target_os = "linux")]
    fn permissions_apply(work: &Path) -> bool {
        rustix::fs::access(work.join("rodir"), rustix::fs::Access::WRITE_OK).is_err()
    }

    #[cfg(target_os = "linux")]
    fn trash_entries(data_home: &Path, folder: &str) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = fs::read_dir(data_home.join("Trash").join(folder))
            .map(|d| d.map(|e| e.unwrap().file_name()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Undo must not look at mounts the deleted items were not on: one that
    /// does not answer would block it.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_trashes_of_the_deleted_items_are_read() {
        let work = tempfile::tempdir().unwrap();
        let work = work.path().canonicalize().unwrap();
        let (drive, other) = (work.join("drive"), work.join("other"));
        let own = format!(".Trash-{}", rustix::process::getuid().as_raw());
        for dir in [&drive, &other] {
            fs::create_dir_all(dir.join(&own)).unwrap();
        }
        std::os::unix::fs::symlink(&drive, work.join("link")).unwrap();
        let mounts = [drive.clone(), other.clone(), PathBuf::from("/")];
        // Also through a symlink, and when the item's folder is gone
        for path in [drive.join("a.txt"), work.join("link/a.txt"), drive.join("gone/deeper/a.txt")] {
            let trashes = trashes_holding(&[path.clone()], &mounts);
            assert!(trashes.contains(&(drive.join(&own), drive.clone())), "{path:?}: {trashes:?}");
            assert!(!trashes.iter().any(|(trash, _)| trash.starts_with(&other)), "{path:?}: {trashes:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trash_records_are_parsed() {
        use std::os::unix::ffi::OsStrExt;
        let path = |record: &str| parse_trash_record(record.as_bytes()).map(|(path, _)| path);
        // Escaped bytes need not be UTF-8, '=' may occur in a name, the first key counts
        let parsed = path("[Trash Info]\nPath=/d/a%20b=%FF\nDeletionDate=2026-12-24T11:00:00\nPath=/x\n");
        assert_eq!(parsed.unwrap().as_os_str().as_bytes(), b"/d/a b=\xff");
        let time = |date: &str| {
            parse_trash_record(format!("[Trash Info]\nPath=/a\nDeletionDate={date}\n").as_bytes()).unwrap().1
        };
        assert_eq!(time("2026-12-24T11:00:05") - time("2026-12-24T11:00:00"), 5);
        assert_eq!(time("yesterday"), -1);
        // Relative to the trash's mount, never out of it
        assert_eq!(path("[Trash Info]\nPath=dir/a\n"), Some("dir/a".into()));
        assert_eq!(path("[Trash Info]\nPath=../a\n"), None);
        assert_eq!(path("Path=/a\n"), None);
        assert_eq!(path("[Trash Info]\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trash_on_same_filesystem_is_restorable() {
        let work = tempfile::tempdir().unwrap();
        trash_fixture(work.path());
        lock_fixture(work.path(), true);
        let result = run_trash_child(
            "file_ops::tests::trash_child_same_filesystem",
            work.path(),
            &work.path().join("data"),
        );
        lock_fixture(work.path(), false);
        result.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a child process by trash_on_same_filesystem_is_restorable"]
    fn trash_child_same_filesystem() {
        let Some(work) = std::env::var_os(TRASH_TEST_WORK_VAR).map(PathBuf::from) else {
            return;
        };
        let data = work.join("data");
        for name in ["plain.txt", "linkdir", "withfifo"] {
            assert_eq!(delete_to_trash(&work.join(name)).unwrap(), Trashed::Restorable, "{name}");
        }
        assert!(work.join("realdir/x.txt").is_file());
        let mut history = crate::undo::UndoHistory::new();
        history.push(crate::undo::FileOperation::Delete { paths: vec![work.join("plain.txt")] });
        history.undo().unwrap();
        assert_eq!(fs::read_to_string(work.join("plain.txt")).unwrap(), "precious");

        // Already in the trash: refused, not moved to a new name in it
        let info_before = trash_entries(&data, "info");
        let in_trash = data.join("Trash/files/linkdir");
        let err = delete_to_trash(&in_trash).unwrap_err();
        assert!(err.to_string().contains("Already in the trash"), "{err}");
        assert!(fs::symlink_metadata(&in_trash).is_ok());
        assert_eq!(trash_entries(&data, "files"), ["linkdir", "withfifo"]);
        assert_eq!(trash_entries(&data, "info"), info_before);

        // Undo of a copy removes a copied link, even one that dangles
        let copies = work.join("copies");
        fs::create_dir(&copies).unwrap();
        std::os::unix::fs::symlink("missing", work.join("dangling")).unwrap();
        copy_file_or_dir(&work.join("dangling"), &copies).unwrap();
        history.push(crate::undo::FileOperation::Copy {
            sources: vec![work.join("dangling")],
            dest_dir: copies.clone(),
            created: vec![copies.join("dangling")],
        });
        history.undo().unwrap();
        assert!(!entry_exists(&copies.join("dangling")));
        // Removed as a link: it holds no data, and redo makes it again
        assert!(!trash_entries(&data, "files").contains(&"dangling".into()));

        // Moving a folder to another parent rewrites its `..`, which needs
        // write permission on the folder: refused before trash runs, which
        // would leave a placeholder in the trash (and, on a mount with its own
        // trash, fall back to copying it into the home trash on another
        // filesystem)
        if permissions_apply(&work) {
            for name in ["rodir", "rodir_empty"] {
                let Err(err) = delete_to_trash(&work.join(name)) else { panic!("{name} accepted") };
                assert!(err.is_permission_denied(), "{name}: {err}");
                assert!(work.join(name).is_dir(), "{name}");
            }
            assert_eq!(trash_entries(&data, "files"), ["linkdir", "withfifo"]);
            // What is inside does not matter to a rename
            let paths = vec![work.join("nested"), work.join("secret")];
            for path in &paths {
                assert_eq!(delete_to_trash(path).unwrap(), Trashed::Restorable);
            }
            history.push(crate::undo::FileOperation::Delete { paths });
            history.undo().unwrap();
            assert!(work.join("nested/ro/a.txt").is_file());
            assert!(work.join("secret/s.txt").is_file());
        } else {
            eprintln!("skipped read-only folders: permissions do not apply (root)");
        }

        // A permanent delete in the trash folder takes the item's record along
        fs::write(work.join("again.txt"), "x").unwrap();
        assert_eq!(delete_to_trash(&work.join("again.txt")).unwrap(), Trashed::Restorable);
        let p = progress();
        delete_permanent_batch_with_progress(&[data.join("Trash/files/again.txt")], &p);
        assert_eq!(state_error(&p), None);
        assert!(!trash_entries(&data, "files").contains(&"again.txt".into()));
        assert!(!trash_entries(&data, "info").contains(&"again.txt.trashinfo".into()));
        // ...but only from a trash
        let fake = work.join("fake");
        fs::create_dir_all(fake.join("files")).unwrap();
        fs::create_dir_all(fake.join("info")).unwrap();
        fs::write(fake.join("files/x"), "x").unwrap();
        fs::write(fake.join("info/x.trashinfo"), "keep").unwrap();
        delete_permanent_batch_with_progress(&[fake.join("files/x")], &progress());
        assert!(!entry_exists(&fake.join("files/x")));
        assert!(fake.join("info/x.trashinfo").is_file());
        // The administrator delete (`rm` as root) leaves the records: removed
        // afterwards for the items it deleted, and only for those
        let names = ["byroot.txt", "survived.txt"];
        for name in names {
            fs::write(work.join(name), "x").unwrap();
            assert_eq!(delete_to_trash(&work.join(name)).unwrap(), Trashed::Restorable);
        }
        let in_trash = names.map(|name| data.join("Trash/files").join(name));
        fs::remove_file(&in_trash[0]).unwrap();
        remove_trash_records(&in_trash, &progress());
        let info = trash_entries(&data, "info");
        assert!(!info.contains(&"byroot.txt.trashinfo".into()), "{info:?}");
        assert!(info.contains(&"survived.txt.trashinfo".into()), "{info:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trash_on_other_filesystem_never_loops_and_is_not_restorable() {
        use rustix::fs::Access;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let work = tempfile::tempdir().unwrap();
        let Ok(data) = tempfile::Builder::new().prefix("f2filer-test").tempdir_in("/dev/shm")
        else {
            eprintln!("skipped: no /dev/shm");
            return;
        };
        let dev = |p: &Path| fs::metadata(p).unwrap().dev();
        if dev(work.path()) == dev(data.path()) {
            eprintln!("skipped: /dev/shm is on the temp dir's filesystem");
            return;
        }
        // trash takes the copy path only when it cannot use a trash on the
        // temp dir's own mount
        let mounts = read_mount_dirs().unwrap();
        let real_work = work.path().canonicalize().unwrap();
        let topdir = mount_topdir(&real_work, &mounts);
        let uid = rustix::process::getuid().as_raw();
        if rustix::fs::access(topdir, Access::WRITE_OK).is_ok()
            || topdir.join(".Trash").exists()
            || topdir.join(format!(".Trash-{uid}")).exists()
        {
            eprintln!("skipped: {} can hold a trash", topdir.display());
            return;
        }
        trash_fixture(work.path());
        let locked = work.path().join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        lock_fixture(work.path(), true);
        let result = run_trash_child(
            "file_ops::tests::trash_child_other_filesystem",
            work.path(),
            data.path(),
        );
        // Let the temp dir be removed
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        lock_fixture(work.path(), false);
        result.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a child process by trash_on_other_filesystem_never_loops_and_is_not_restorable"]
    fn trash_child_other_filesystem() {
        let Some(work) = std::env::var_os(TRASH_TEST_WORK_VAR).map(PathBuf::from) else {
            return;
        };
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());

        // trash would loop on the link and block on the FIFOs: refused, untouched
        for name in ["linkdir", "withfifo", "fifo"] {
            let err = delete_to_trash(&work.join(name)).unwrap_err();
            assert!(err.to_string().contains("another filesystem"), "{name}: {err}");
            assert!(fs::symlink_metadata(work.join(name)).is_ok(), "{name}");
        }
        assert!(fs::symlink_metadata(work.join("withfifo/fifo")).is_ok());
        // Not removable: refused before trash copies it and then fails
        let err = delete_to_trash(&work.join("locked/f.txt")).unwrap_err();
        assert!(err.is_permission_denied(), "{err}");
        assert!(work.join("locked/f.txt").is_file());
        // A folder the copy cannot read or the removal of the original cannot
        // empty: refused, instead of leaving a whole or partial copy in the
        // trash
        if permissions_apply(&work) {
            for name in ["rodir", "rodir_empty", "nested", "secret"] {
                let Err(err) = delete_to_trash(&work.join(name)) else { panic!("{name} accepted") };
                assert!(err.is_permission_denied(), "{name}: {err}");
                assert!(work.join(name).is_dir(), "{name}");
            }
            assert!(work.join("nested/ro/a.txt").is_file());
        } else {
            eprintln!("skipped read-only folders: permissions do not apply (root)");
        }
        assert_eq!(trash_entries(&data, "files"), Vec::<std::ffi::OsString>::new());

        // Undo of a copy unlinks a copied link, which trash would refuse here
        // and so block every older undo
        let copies = work.join("copies");
        let older = work.join("older");
        fs::create_dir(&copies).unwrap();
        fs::create_dir(&older).unwrap();
        std::os::unix::fs::symlink("plain.txt", work.join("flink")).unwrap();
        copy_file_or_dir(&work.join("flink"), &copies).unwrap();
        let mut history = crate::undo::UndoHistory::new();
        history.push(crate::undo::FileOperation::CreateDir { path: older.clone() });
        history.push(crate::undo::FileOperation::Copy {
            sources: vec![work.join("flink")],
            dest_dir: copies.clone(),
            created: vec![copies.join("flink")],
        });
        history.undo().unwrap();
        assert!(!entry_exists(&copies.join("flink")));
        assert_eq!(fs::read_to_string(work.join("plain.txt")).unwrap(), "precious");
        history.undo().unwrap();
        assert!(!entry_exists(&older));

        // Copied correctly (a link inside a folder stays a link), but undo
        // could not move them back, which the log says
        let p = progress();
        let paths = [work.join("plain.txt"), work.join("tree")];
        delete_batch_with_progress(&paths, &p);
        let state = p.state.lock();
        assert_eq!(state.error, None);
        assert_eq!(state.succeeded_paths, paths);
        assert_eq!(state.unrestorable_paths, paths);
        assert!(!entry_exists(&work.join("plain.txt")));
        let link = data.join("Trash/files/tree/link");
        assert_eq!(fs::read_link(link).unwrap(), Path::new("a.txt"));
        let notes = state.log_entries.iter().filter(|e| e.contains("Undo cannot")).count();
        assert_eq!(notes, paths.len(), "{:?}", state.log_entries);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_topdir_is_the_longest_containing_mount() {
        let mounts = mount_dirs(
            "/dev/sda1 / btrfs rw 0 0\n\
             /dev/sda1 /home btrfs rw 0 0\n\
             /dev/sdb1 /home/u/USB\\040STICK vfat rw 0 0\n\
             tmpfs /home/user tmpfs rw 0 0\n",
        );
        let topdir = |p: &str| mount_topdir(Path::new(p), &mounts).to_path_buf();
        assert_eq!(topdir("/home/u/USB STICK/a"), Path::new("/home/u/USB STICK"));
        assert_eq!(topdir("/home/u/x"), Path::new("/home"));
        // Whole components only: /home/user is not inside /home/u
        assert_eq!(topdir("/home/username/x"), Path::new("/home"));
        assert_eq!(topdir("/home/user/x"), Path::new("/home/user"));
        assert_eq!(topdir("/tmp/x"), Path::new("/"));
        assert_eq!(mount_topdir(Path::new("/x"), &[]), Path::new("/"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_inside_finds_filesystems_mounted_in_a_folder() {
        let mounts = mount_dirs(
            "/dev/sda1 / btrfs rw 0 0\n\
             /dev/sda1 /home btrfs rw 0 0\n\
             /dev/sdb1 /home/u/data/USB\\040STICK vfat rw 0 0\n",
        );
        let inside = |p: &str| mount_inside(Path::new(p), &mounts).map(Path::to_path_buf);
        let usb = Some(PathBuf::from("/home/u/data/USB STICK"));
        assert_eq!(inside("/home/u/data"), usb);
        assert_eq!(inside("/home/u"), usb);
        // A mount point itself
        assert_eq!(inside("/home/u/data/USB STICK"), usb);
        // Whole components only, and what is on the mount
        assert_eq!(inside("/home/u/dat"), None);
        assert_eq!(inside("/home/u/data/USB STICK/x"), None);
        assert_eq!(inside("/home/v"), None);
    }

    /// A mount point that is not UTF-8 is kept byte for byte and does not
    /// hide the other mounts.
    #[cfg(target_os = "linux")]
    #[test]
    fn mount_table_is_parsed_as_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let mounts = mount_dirs(b"/dev/sda1 / btrfs rw 0 0\n/dev/sdb1 /media/\xfe\\040x vfat rw 0 0\n");
        let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/media/\xfe x"));
        assert_eq!(mounts, [odd.clone(), PathBuf::from("/")]);
        assert_eq!(mount_inside(Path::new("/media"), &mounts), Some(odd.as_path()));
    }

    /// Run the test `test` (its full path) as root of a new user and mount
    /// namespace (`unshare -rm`), after `mount` with `mount_args` there, with
    /// the home trash in `work/data`. Panics if it fails; `false` (skipped)
    /// where there is no `unshare` or namespaces are not allowed (the Nix
    /// build sandbox).
    #[cfg(target_os = "linux")]
    pub(crate) fn run_in_mount_namespace(
        mount_args: &[&std::ffi::OsStr],
        test: &str,
        work: &Path,
    ) -> bool {
        use std::process::Command;
        let script = r#"exe=$1 test=$2; shift 2; mount "$@" && echo mounted && exec "$exe" \
            "$test" --exact --include-ignored --nocapture --test-threads=1"#;
        let Ok(output) = Command::new("unshare")
            .args(["-rm", "sh", "-c", script, "sh"])
            .arg(std::env::current_exe().unwrap())
            .arg(test)
            .args(mount_args)
            .env("XDG_DATA_HOME", work.join("data"))
            .env(TRASH_TEST_WORK_VAR, work)
            .output()
        else {
            eprintln!("skipped: no unshare");
            return false;
        };
        let log = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        if !log.starts_with("mounted\n") {
            eprintln!("skipped: cannot mount in a namespace: {log}");
            return false;
        }
        assert!(output.status.success() && log.contains("running 1 test\n"), "{log}");
        true
    }

    /// A folder holding a mount point, mounted in a user and mount namespace.
    #[cfg(target_os = "linux")]
    #[test]
    fn trash_refuses_folders_holding_a_mount() {
        let work = tempfile::tempdir().unwrap();
        let mount_point = work.path().join("holder/mnt");
        fs::create_dir_all(&mount_point).unwrap();
        let args = ["-t".as_ref(), "tmpfs".as_ref(), "tmpfs".as_ref(), mount_point.as_os_str()];
        run_in_mount_namespace(&args, "file_ops::tests::trash_child_mount", work.path());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a mount namespace by trash_refuses_folders_holding_a_mount"]
    fn trash_child_mount() {
        let Some(work) = std::env::var_os(TRASH_TEST_WORK_VAR).map(PathBuf::from) else {
            return;
        };
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        fs::write(work.join("holder/mnt/on-tmpfs.txt"), "x").unwrap();
        for item in ["holder", "holder/mnt"] {
            let Err(err) = delete_to_trash(&work.join(item)) else { panic!("{item} accepted") };
            assert!(err.to_string().contains("mounted at"), "{item}: {err}");
        }
        assert!(work.join("holder/mnt/on-tmpfs.txt").is_file());
        assert_eq!(trash_entries(&data, "files"), Vec::<std::ffi::OsString>::new());
    }

    /// A read-only folder on a mount with its own trash while the home trash
    /// is on another filesystem (a USB disk, or a tmpfs /tmp). trash's rename
    /// into the volume trash fails for lack of permission and it falls back
    /// to copying into the home trash: a hang on a FIFO, an orphan copy, or an
    /// unrestorable item recorded for undo. Experiment, not in the suite: it
    /// uses, and creates when missing (then removes again), the volume trash
    /// `/dev/shm/.Trash-$uid`. Run it with
    /// `cargo test volume_trash -- --ignored` (XDG_DATA_HOME isolated as always).
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "experiment: uses the volume trash /dev/shm/.Trash-$uid"]
    fn volume_trash_refuses_read_only_folders() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let Ok(work) = tempfile::Builder::new().prefix("f2filer-test").tempdir_in("/dev/shm")
        else {
            eprintln!("skipped: no /dev/shm");
            return;
        };
        let data = tempfile::tempdir().unwrap();
        let dev = |p: &Path| fs::metadata(p).unwrap().dev();
        if dev(work.path()) == dev(data.path()) {
            eprintln!("skipped: /dev/shm is on the temp dir's filesystem");
            return;
        }
        let mounts = read_mount_dirs().unwrap();
        let real_work = work.path().canonicalize().unwrap();
        let uid = rustix::process::getuid().as_raw();
        let volume_trash = mount_topdir(&real_work, &mounts).join(format!(".Trash-{uid}"));
        let existed = volume_trash.exists();
        trash_fixture(work.path());
        let rofifo = work.path().join("rofifo");
        fs::create_dir(&rofifo).unwrap();
        mkfifoat(CWD, rofifo.join("fifo"), Mode::from_raw_mode(0o600)).unwrap();
        fs::set_permissions(&rofifo, fs::Permissions::from_mode(0o555)).unwrap();
        lock_fixture(work.path(), true);
        let result = run_trash_child(
            "file_ops::tests::trash_child_volume_trash",
            work.path(),
            data.path(),
        );
        fs::set_permissions(&rofifo, fs::Permissions::from_mode(0o755)).unwrap();
        lock_fixture(work.path(), false);
        if !existed {
            let _ = fs::remove_dir_all(&volume_trash);
        }
        result.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a child process by volume_trash_refuses_read_only_folders"]
    fn trash_child_volume_trash() {
        let Some(work) = std::env::var_os(TRASH_TEST_WORK_VAR).map(PathBuf::from) else {
            return;
        };
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        if !permissions_apply(&work) {
            eprintln!("skipped: permissions do not apply (root)");
            return;
        }
        for name in ["rodir", "rodir_empty", "rofifo"] {
            let Err(err) = delete_to_trash(&work.join(name)) else { panic!("{name} accepted") };
            assert!(err.is_permission_denied(), "{name}: {err}");
            assert!(work.join(name).is_dir(), "{name}");
        }
        assert_eq!(trash_entries(&data, "files"), Vec::<std::ffi::OsString>::new());
        // The volume trash still takes what it can, and gives it back
        let plain = work.join("plain.txt");
        assert_eq!(delete_to_trash(&plain).unwrap(), Trashed::Restorable);
        let mut history = crate::undo::UndoHistory::new();
        history.push(crate::undo::FileOperation::Delete { paths: vec![plain.clone()] });
        history.undo().unwrap();
        assert_eq!(fs::read_to_string(plain).unwrap(), "precious");
    }

    #[test]
    fn file_op_error_display() {
        let e = FileOpError::IoError(std::io::Error::new(std::io::ErrorKind::NotFound, "not found"));
        assert!(e.to_string().contains("not found"));

        let e = FileOpError::TrashError("trash fail".to_string());
        assert!(e.to_string().contains("trash fail"));

        let e = FileOpError::AlreadyExists(PathBuf::from("/tmp/file.txt"));
        assert!(e.to_string().contains("Already exists"));
    }

    // ── Linux data-safety regressions ──

    fn progress() -> ProgressHandle {
        ProgressHandle::new("test", 1)
    }

    fn state_error(p: &ProgressHandle) -> Option<String> {
        p.state.lock().error.clone()
    }

    #[test]
    fn copy_onto_itself_with_overwrite_keeps_source() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f.txt");
        fs::write(&file, "precious").unwrap();
        let dir = tmp.path().join("d");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("inner.txt"), "inner").unwrap();

        let p = progress();
        copy_batch_with_progress(&[file.clone(), dir.clone()], tmp.path(), true, &p);
        assert!(state_error(&p).is_some());
        assert_eq!(fs::read_to_string(&file).unwrap(), "precious");
        assert_eq!(fs::read_to_string(dir.join("inner.txt")).unwrap(), "inner");

        let p = progress();
        move_batch_with_progress(std::slice::from_ref(&file), tmp.path(), true, &p);
        assert_eq!(fs::read_to_string(&file).unwrap(), "precious");
    }

    #[test]
    fn copy_dir_into_own_subdir_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let p = progress();
        copy_batch_with_progress(std::slice::from_ref(&dir), &sub, false, &p);
        assert!(state_error(&p).is_some());
        assert!(!sub.join("d").exists());
        assert!(move_file_or_dir(&dir, &sub).is_err());
        assert!(dir.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn copy_through_same_dir_symlink_keeps_source() {
        // The destination folder is the source folder reached through a link
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("f.txt"), "precious").unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let p = progress();
        copy_batch_with_progress(&[real.join("f.txt")], &alias, true, &p);
        assert!(state_error(&p).is_some());
        assert_eq!(fs::read_to_string(real.join("f.txt")).unwrap(), "precious");
    }

    #[cfg(unix)]
    #[test]
    fn copy_keeps_symlinks_as_links_and_survives_loops() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("f.txt"), "x").unwrap();
        // A link to an ancestor: following it would recurse forever
        std::os::unix::fs::symlink("..", src.join("up")).unwrap();
        std::os::unix::fs::symlink("f.txt", src.join("rel")).unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();

        let p = progress();
        copy_batch_with_progress(std::slice::from_ref(&src), &dest, false, &p);
        assert_eq!(state_error(&p), None);
        let copied = dest.join("src");
        assert!(fs::symlink_metadata(copied.join("up")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(copied.join("rel")).unwrap(), Path::new("f.txt"));

        // The simple (undo/redo, cross-device move) copy behaves the same
        let dest2 = tmp.path().join("dest2");
        fs::create_dir(&dest2).unwrap();
        copy_file_or_dir(&src, &dest2).unwrap();
        assert!(fs::symlink_metadata(dest2.join("src/up")).unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_replaces_destination_symlink_not_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.txt");
        fs::write(&target, "keep me").unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        std::os::unix::fs::symlink(&target, dest.join("f.txt")).unwrap();
        // A dangling link is a conflict too, and must not create its target
        std::os::unix::fs::symlink(tmp.path().join("nowhere.txt"), dest.join("g.txt")).unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("f.txt"), "new").unwrap();
        fs::write(src.join("g.txt"), "new").unwrap();

        let conflicts = check_conflicts(&[src.join("f.txt"), src.join("g.txt")], &dest);
        assert_eq!(conflicts.len(), 2);

        let p = progress();
        copy_batch_with_progress(&[src.join("f.txt"), src.join("g.txt")], &dest, true, &p);
        assert_eq!(state_error(&p), None);
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep me");
        assert!(!tmp.path().join("nowhere.txt").exists());
        assert!(!fs::symlink_metadata(dest.join("f.txt")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(dest.join("f.txt")).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn permanent_delete_never_touches_link_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("a.txt"), "aaa").unwrap();
        let file = tmp.path().join("file.txt");
        fs::write(&file, "fff").unwrap();

        let dir_link = tmp.path().join("dir_link");
        std::os::unix::fs::symlink(&data, &dir_link).unwrap();
        delete_permanently(&dir_link).unwrap();
        assert!(fs::symlink_metadata(&dir_link).is_err());
        assert_eq!(fs::read_to_string(data.join("a.txt")).unwrap(), "aaa");

        // Inside a directory being deleted
        let tree = tmp.path().join("tree");
        fs::create_dir(&tree).unwrap();
        std::os::unix::fs::symlink(&data, tree.join("link")).unwrap();
        std::os::unix::fs::symlink(&file, tree.join("file_link")).unwrap();
        delete_permanently(&tree).unwrap();
        assert!(!tree.exists());
        assert_eq!(fs::read_to_string(data.join("a.txt")).unwrap(), "aaa");
        assert_eq!(fs::read_to_string(&file).unwrap(), "fff");
    }

    #[cfg(unix)]
    #[test]
    fn permanent_delete_keeps_other_hard_links_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.txt");
        fs::write(&a, "shared").unwrap();
        let b = tmp.path().join("b.txt");
        fs::hard_link(&a, &b).unwrap();

        delete_permanently(&a).unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "shared");
    }

    #[cfg(unix)]
    #[test]
    fn special_files_are_refused_or_skipped() {
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("f.txt"), "x").unwrap();
        let _listener = UnixListener::bind(dir.join("sock")).unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();

        // Top level: refused
        let p = progress();
        copy_batch_with_progress(&[dir.join("sock")], &dest, false, &p);
        assert!(state_error(&p).is_some());

        // Inside a directory: skipped, the rest is copied
        let p = progress();
        copy_batch_with_progress(std::slice::from_ref(&dir), &dest, false, &p);
        assert_eq!(state_error(&p), None);
        assert!(dest.join("d/f.txt").is_file());
        assert!(fs::symlink_metadata(dest.join("d/sock")).is_err());
    }

    /// Names in `dir` left behind by an overwrite (temporary or set-aside entries).
    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".f2filer-"))
            .collect()
    }

    /// Make `path` unreadable. False when that does not stop reads (root).
    #[cfg(unix)]
    fn make_unreadable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        fs::File::open(path).is_err()
    }

    #[test]
    fn overwrite_onto_folder_holding_the_source_is_refused() {
        // a/x/x copied or moved up into a: replacing a/x would delete the
        // source and everything next to it
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        fs::create_dir_all(a.join("x")).unwrap();
        fs::write(a.join("x/x"), "inner").unwrap();
        fs::write(a.join("x/other.txt"), "sibling").unwrap();
        let b = tmp.path().join("b");
        fs::create_dir_all(b.join("y/y")).unwrap();
        fs::write(b.join("y/y/data.txt"), "data").unwrap();
        fs::write(b.join("y/other.txt"), "sibling").unwrap();

        let p = progress();
        copy_batch_with_progress(&[a.join("x/x")], &a, true, &p);
        assert!(state_error(&p).is_some());
        let p = progress();
        move_batch_with_progress(&[a.join("x/x")], &a, true, &p);
        assert!(state_error(&p).is_some());
        let p = progress();
        copy_batch_with_progress(&[b.join("y/y")], &b, true, &p);
        assert!(state_error(&p).is_some());
        let p = progress();
        move_batch_with_progress(&[b.join("y/y")], &b, true, &p);
        assert!(state_error(&p).is_some());
        assert!(copy_file_or_dir_overwrite(&a.join("x/x"), &a).is_err());
        assert!(move_file_or_dir_overwrite(&b.join("y/y"), &b).is_err());

        assert_eq!(fs::read_to_string(a.join("x/x")).unwrap(), "inner");
        assert_eq!(fs::read_to_string(a.join("x/other.txt")).unwrap(), "sibling");
        assert_eq!(fs::read_to_string(b.join("y/y/data.txt")).unwrap(), "data");
        assert_eq!(fs::read_to_string(b.join("y/other.txt")).unwrap(), "sibling");
    }

    #[cfg(unix)]
    #[test]
    fn failed_overwrite_keeps_the_old_destination() {
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let src = tmp.path().join("src");
        fs::create_dir(&src).unwrap();

        // A source that cannot be copied at all (a socket)
        let _listener = UnixListener::bind(src.join("sock")).unwrap();
        fs::write(dest.join("sock"), "old precious").unwrap();
        let p = progress();
        copy_batch_with_progress(&[src.join("sock")], &dest, true, &p);
        assert!(state_error(&p).is_some());
        assert!(copy_file_or_dir_overwrite(&src.join("sock"), &dest).is_err());
        assert_eq!(fs::read_to_string(dest.join("sock")).unwrap(), "old precious");

        // An unreadable file, alone and inside a folder
        fs::write(src.join("f.txt"), "new").unwrap();
        fs::write(dest.join("f.txt"), "old precious").unwrap();
        fs::create_dir(src.join("d")).unwrap();
        fs::write(src.join("d/a.txt"), "new").unwrap();
        fs::write(src.join("d/b.txt"), "new").unwrap();
        fs::create_dir(dest.join("d")).unwrap();
        fs::write(dest.join("d/old.txt"), "old precious").unwrap();
        if make_unreadable(&src.join("f.txt")) && make_unreadable(&src.join("d/b.txt")) {
            let p = progress();
            copy_batch_with_progress(&[src.join("f.txt"), src.join("d")], &dest, true, &p);
            assert_eq!(p.state.lock().elevation_sources.len(), 2);
            assert_eq!(fs::read_to_string(dest.join("f.txt")).unwrap(), "old precious");
            assert_eq!(fs::read_to_string(dest.join("d/old.txt")).unwrap(), "old precious");
            assert!(!dest.join("d/a.txt").exists());
        }
        assert!(leftovers(&dest).is_empty());
    }

    #[test]
    fn overwrite_replaces_a_folder_instead_of_merging() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/d");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("new.txt"), "new").unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir_all(dest.join("d")).unwrap();
        fs::write(dest.join("d/old.txt"), "old").unwrap();
        fs::write(dest.join("f.txt"), "old").unwrap();
        fs::write(tmp.path().join("src/f.txt"), "new").unwrap();

        let p = progress();
        copy_batch_with_progress(&[src.clone(), tmp.path().join("src/f.txt")], &dest, true, &p);
        assert_eq!(state_error(&p), None);
        assert_eq!(fs::read_to_string(dest.join("d/new.txt")).unwrap(), "new");
        assert!(!dest.join("d/old.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("f.txt")).unwrap(), "new");
        assert!(leftovers(&dest).is_empty());

        // Same through the simple copy and a move
        fs::write(dest.join("d/old.txt"), "old").unwrap();
        copy_file_or_dir_overwrite(&src, &dest).unwrap();
        assert!(!dest.join("d/old.txt").exists());
        fs::write(dest.join("d/old.txt"), "old").unwrap();
        move_file_or_dir_overwrite(&src, &dest).unwrap();
        assert!(!src.exists());
        assert!(!dest.join("d/old.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("d/new.txt")).unwrap(), "new");
        assert!(leftovers(&dest).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn failed_folder_copy_leaves_nothing_behind() {
        // The administrator retry must find the destination as it was before
        // the failed attempt, or it reports the completed copy as failed
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(proj.join("ro")).unwrap();
        fs::write(proj.join("ro/f.txt"), "x").unwrap();
        fs::set_permissions(proj.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::write(proj.join("good.txt"), "x").unwrap();
        fs::write(proj.join("bad.txt"), "x").unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();

        if make_unreadable(&proj.join("bad.txt")) {
            let p = progress();
            copy_batch_with_progress(std::slice::from_ref(&proj), &dest, false, &p);
            assert_eq!(p.state.lock().elevation_sources, vec![proj.clone()]);
            assert!(fs::symlink_metadata(dest.join("proj")).is_err());
            assert!(copy_file_or_dir(&proj, &dest).is_err());
            assert!(fs::symlink_metadata(dest.join("proj")).is_err());
        }

        // A partial copy whose read-only folders are already complete
        let partial = dest.join("partial");
        fs::create_dir_all(partial.join("ro/deeper")).unwrap();
        fs::write(partial.join("ro/deeper/f.txt"), "x").unwrap();
        fs::set_permissions(partial.join("ro/deeper"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(partial.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
        remove_owned(&partial).unwrap();
        assert!(fs::symlink_metadata(&partial).is_err());

        fs::set_permissions(proj.join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copy_skips_special_files_in_folders_but_a_move_refuses_them() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("f.txt"), "x").unwrap();
        let _listener = UnixListener::bind(dir.join("sock")).unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();

        // The simple copy (redo) matches the progress copy
        copy_file_or_dir_overwrite(&dir, &dest).unwrap();
        assert!(dest.join("d/f.txt").is_file());
        assert!(fs::symlink_metadata(dest.join("d/sock")).is_err());

        // A move to another filesystem would delete what it skipped
        let Ok(shm) = tempfile::tempdir_in("/dev/shm") else { return };
        if fs::metadata(shm.path()).unwrap().dev() == fs::metadata(tmp.path()).unwrap().dev() {
            return;
        }
        let moved = shm.path().join("m");
        fs::create_dir(&moved).unwrap();
        fs::write(moved.join("f.txt"), "x").unwrap();
        let _listener2 = UnixListener::bind(moved.join("sock")).unwrap();
        assert!(move_file_or_dir(&moved, &dest).is_err());
        assert!(fs::symlink_metadata(moved.join("sock")).is_ok());
        assert!(moved.join("f.txt").is_file());
        assert!(fs::symlink_metadata(dest.join("m")).is_err());
        assert!(leftovers(&dest).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cross_device_move_replaces_the_destination() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let Ok(shm) = tempfile::tempdir_in("/dev/shm") else { return };
        if fs::metadata(shm.path()).unwrap().dev() == fs::metadata(tmp.path()).unwrap().dev() {
            return;
        }
        let src = shm.path().join("d");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("new.txt"), "new").unwrap();
        std::os::unix::fs::symlink("new.txt", src.join("link")).unwrap();
        fs::create_dir_all(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("d/old.txt"), "old").unwrap();

        let p = progress();
        move_batch_with_progress(std::slice::from_ref(&src), tmp.path(), true, &p);
        assert_eq!(state_error(&p), None);
        assert!(fs::symlink_metadata(&src).is_err());
        assert_eq!(fs::read_to_string(tmp.path().join("d/new.txt")).unwrap(), "new");
        assert_eq!(fs::read_link(tmp.path().join("d/link")).unwrap(), Path::new("new.txt"));
        assert!(!tmp.path().join("d/old.txt").exists());
        assert!(leftovers(tmp.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn failed_cross_device_overwrite_move_keeps_everything() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let Ok(shm) = tempfile::tempdir_in("/dev/shm") else { return };
        if fs::metadata(shm.path()).unwrap().dev() == fs::metadata(tmp.path()).unwrap().dev() {
            return;
        }
        let src = shm.path().join("d");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a.txt"), "new").unwrap();
        fs::write(src.join("b.txt"), "new").unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("d/old.txt"), "old").unwrap();
        if !make_unreadable(&src.join("b.txt")) {
            return;
        }

        let p = progress();
        move_batch_with_progress(std::slice::from_ref(&src), tmp.path(), true, &p);
        assert_eq!(p.state.lock().elevation_sources, vec![src.clone()]);
        assert_eq!(fs::read_to_string(tmp.path().join("d/old.txt")).unwrap(), "old");
        assert!(!tmp.path().join("d/a.txt").exists());
        assert!(src.join("a.txt").is_file());
        assert!(leftovers(tmp.path()).is_empty());
    }

    /// A move to another filesystem whose source cannot be deleted as a whole
    /// (a read-only folder in it) is refused before anything is copied or
    /// deleted. Found after the copy, the source would be left half-deleted,
    /// and the administrator retry offered would replace the complete copy
    /// with the leftovers.
    #[cfg(target_os = "linux")]
    #[test]
    fn cross_device_move_of_an_undeletable_source_changes_nothing() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if rustix::process::getuid().is_root() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let Ok(shm) = tempfile::tempdir_in("/dev/shm") else { return };
        if fs::metadata(shm.path()).unwrap().dev() == fs::metadata(tmp.path()).unwrap().dev() {
            return;
        }
        let src = shm.path().join("proj");
        fs::create_dir_all(src.join("build")).unwrap();
        fs::write(src.join("a.txt"), "new").unwrap();
        fs::write(src.join("build/out"), "built").unwrap();
        fs::set_permissions(src.join("build"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::create_dir(tmp.path().join("proj")).unwrap();
        fs::write(tmp.path().join("proj/old.txt"), "old").unwrap();

        let p = progress();
        move_batch_with_progress(std::slice::from_ref(&src), tmp.path(), true, &p);
        fs::set_permissions(src.join("build"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(p.state.lock().elevation_sources, vec![src.clone()]);
        assert_eq!(fs::read_to_string(tmp.path().join("proj/old.txt")).unwrap(), "old");
        assert!(!tmp.path().join("proj/a.txt").exists());
        assert_eq!(fs::read_to_string(src.join("a.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(src.join("build/out")).unwrap(), "built");
        assert!(leftovers(tmp.path()).is_empty());
    }

    #[test]
    fn same_named_sources_never_replace_each_other() {
        // Search results can hold a/README.md and b/README.md. With overwrite
        // confirmed for another name (foo), the second must not replace what
        // the first put there: for a move that deleted the first for good
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("README.md"), "A").unwrap();
        fs::write(b.join("README.md"), "B").unwrap();
        fs::write(a.join("foo"), "new foo").unwrap();
        let sources = [a.join("README.md"), b.join("README.md"), a.join("foo")];
        assert_eq!(duplicate_name(&sources).as_deref(), Some("README.md"));
        assert_eq!(duplicate_name(&sources[1..]), None);

        for is_move in [false, true] {
            let dest = tmp.path().join(if is_move { "moved" } else { "copied" });
            fs::create_dir(&dest).unwrap();
            fs::write(dest.join("foo"), "old foo").unwrap();
            assert_eq!(check_conflicts(&sources, &dest), ["foo"]);
            let p = progress();
            if is_move {
                move_batch_with_progress(&sources, &dest, true, &p);
            } else {
                copy_batch_with_progress(&sources, &dest, true, &p);
            }
            let state = p.state.lock();
            let error = state.error.clone().unwrap_or_default();
            assert!(error.contains("README.md"), "{error}");
            assert_eq!(state.succeeded_paths, [sources[0].clone(), sources[2].clone()]);
            drop(state);
            assert_eq!(fs::read_to_string(dest.join("README.md")).unwrap(), "A");
            assert_eq!(fs::read_to_string(b.join("README.md")).unwrap(), "B");
            assert_eq!(fs::read_to_string(dest.join("foo")).unwrap(), "new foo");
            assert!(leftovers(&dest).is_empty());
        }
    }

    /// Mount a tmpfs at `dir` (created if missing). False if that fails.
    #[cfg(target_os = "linux")]
    fn mount_tmpfs(dir: &Path, options: &str) -> bool {
        fs::create_dir_all(dir).unwrap();
        std::process::Command::new("mount")
            .args(["-t", "tmpfs", "-o", options, "none"])
            .arg(dir)
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mounts_and_full_volumes_are_handled_safely() {
        let work = tempfile::tempdir().unwrap();
        // The child mounts what it needs; this mount only proves it can
        let probe = work.path().join("probe");
        fs::create_dir(&probe).unwrap();
        let args = ["-t".as_ref(), "tmpfs".as_ref(), "tmpfs".as_ref(), probe.as_os_str()];
        run_in_mount_namespace(&args, "file_ops::tests::mount_child_mounts_and_full_volumes", work.path());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a mount namespace by mounts_and_full_volumes_are_handled_safely"]
    fn mount_child_mounts_and_full_volumes() {
        let Some(work) = std::env::var_os(TRASH_TEST_WORK_VAR).map(PathBuf::from) else {
            return;
        };
        let has_error = |p: &ProgressHandle, text: &str| {
            let error = state_error(p).unwrap_or_default();
            assert!(error.contains(text), "expected {text:?} in {error:?}");
        };

        // A folder to be replaced or deleted holds a mount: remove_dir_all
        // would empty the mounted filesystem before failing on its mount point
        let (src, dest) = (work.join("src"), work.join("dest"));
        fs::create_dir_all(src.join("d")).unwrap();
        fs::write(src.join("d/new.txt"), "new").unwrap();
        fs::create_dir_all(dest.join("d")).unwrap();
        fs::write(dest.join("d/old.txt"), "old").unwrap();
        let mnt = dest.join("d/mnt");
        assert!(mount_tmpfs(&mnt, "rw"));
        fs::create_dir(mnt.join("sub")).unwrap();
        fs::write(mnt.join("sub/precious.txt"), "precious").unwrap();
        let intact = || {
            assert_eq!(fs::read_to_string(mnt.join("sub/precious.txt")).unwrap(), "precious");
            assert_eq!(fs::read_to_string(dest.join("d/old.txt")).unwrap(), "old");
            assert!(!dest.join("d/new.txt").exists());
            assert!(leftovers(&dest).is_empty());
            assert!(src.join("d/new.txt").is_file());
        };
        let p = progress();
        copy_batch_with_progress(&[src.join("d")], &dest, true, &p);
        has_error(&p, "mount point");
        intact();
        let p = progress();
        move_batch_with_progress(&[src.join("d")], &dest, true, &p);
        has_error(&p, "mount point");
        intact();
        assert!(copy_file_or_dir_overwrite(&src.join("d"), &dest).is_err());
        assert!(move_file_or_dir_overwrite(&src.join("d"), &dest).is_err());
        intact();
        for path in [dest.join("d"), dest.clone(), mnt.clone()] {
            let err = delete_permanently(&path).unwrap_err().to_string();
            assert!(err.contains("mount point"), "{}: {err}", path.display());
            intact();
        }
        let p = progress();
        delete_permanent_batch_with_progress(&[dest.join("d")], &p);
        has_error(&p, "mount point");
        intact();

        // The kernel lists a mount point that is not UTF-8 as raw bytes
        // (escaping only space, tab, newline and backslash). One elsewhere
        // must not fail every check, and one inside the folder must be found
        {
            use std::os::unix::ffi::OsStrExt;
            let named = |name: &[u8]| work.join(std::ffi::OsStr::from_bytes(name));
            assert!(mount_tmpfs(&named(b"odd\xff"), "rw"));
            fs::create_dir_all(work.join("plain/x")).unwrap();
            delete_permanently(&work.join("plain")).unwrap();
            let into = work.join("into");
            fs::create_dir_all(into.join("d")).unwrap();
            fs::write(into.join("d/old.txt"), "old").unwrap();
            let p = progress();
            copy_batch_with_progress(&[src.join("d")], &into, true, &p);
            assert_eq!(state_error(&p), None);
            assert!(into.join("d/new.txt").is_file() && !into.join("d/old.txt").exists());

            let holder = named(b"hold er\xfe");
            assert!(mount_tmpfs(&holder.join("mnt"), "rw"));
            fs::write(holder.join("mnt/precious"), "precious").unwrap();
            let err = delete_permanently(&holder).unwrap_err().to_string();
            assert!(err.contains("mount point"), "{err}");
            // An overwrite of it by a same-named folder
            let newer = src.join(holder.file_name().unwrap());
            fs::create_dir(&newer).unwrap();
            let p = progress();
            copy_batch_with_progress(&[newer], &work, true, &p);
            has_error(&p, "mount point");
            assert_eq!(fs::read_to_string(holder.join("mnt/precious")).unwrap(), "precious");
        }

        // Moving a folder that holds a mount to another filesystem would copy
        // the mount's files and then delete them from it
        let other = work.join("other");
        assert!(mount_tmpfs(&other, "rw"));
        let e = src.join("e");
        fs::create_dir(&e).unwrap();
        fs::write(e.join("f.txt"), "f").unwrap();
        assert!(mount_tmpfs(&e.join("mnt"), "rw"));
        fs::write(e.join("mnt/precious.txt"), "precious").unwrap();
        let err = move_file_or_dir(&e, &other).unwrap_err().to_string();
        assert!(err.contains("mount point"), "{err}");
        assert_eq!(fs::read_to_string(e.join("mnt/precious.txt")).unwrap(), "precious");
        assert!(e.join("f.txt").is_file());
        assert!(!entry_exists(&other.join("e")));

        // Overwriting needs room for both versions until the swap: say so
        let vol = work.join("vol");
        assert!(mount_tmpfs(&vol, "size=1m"));
        let big = |c: u8| vec![c; 600 * 1024];
        fs::write(vol.join("big"), big(b'o')).unwrap();
        fs::write(src.join("big"), big(b'n')).unwrap();
        let p = progress();
        copy_batch_with_progress(&[src.join("big")], &vol, true, &p);
        has_error(&p, "room for both");
        assert!(fs::read(vol.join("big")).unwrap() == big(b'o'));
        assert!(leftovers(&vol).is_empty());
        // A move from another filesystem copies the same way
        let p = progress();
        move_batch_with_progress(&[src.join("big")], &vol, true, &p);
        has_error(&p, "room for both");
        assert!(fs::read(vol.join("big")).unwrap() == big(b'o'));
        assert!(src.join("big").is_file());
        assert!(leftovers(&vol).is_empty());

        // Names that differ only in case reach one entry on a case-insensitive
        // filesystem (FAT, or here a casefolded tmpfs folder)
        let folded = work.join("folded");
        if !mount_tmpfs(&folded, "casefold") {
            eprintln!("skipped casefold: tmpfs without casefold support");
            return;
        }
        let into = folded.join("into");
        fs::create_dir(&into).unwrap();
        const FS_CASEFOLD_FL: u32 = 0x4000_0000;
        let dir = fs::File::open(&into).unwrap();
        let flags = rustix::fs::ioctl_getflags(&dir).unwrap();
        let casefold = rustix::fs::IFlags::from_bits_retain(FS_CASEFOLD_FL);
        if rustix::fs::ioctl_setflags(&dir, flags | casefold).is_err() {
            eprintln!("skipped casefold: cannot set the casefold flag");
            return;
        }
        let (a, b) = (work.join("a"), work.join("b"));
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("README.md"), "A").unwrap();
        fs::write(b.join("readme.md"), "B").unwrap();
        fs::write(a.join("foo"), "new foo").unwrap();
        fs::write(into.join("foo"), "old foo").unwrap();
        let sources = [a.join("README.md"), b.join("readme.md"), a.join("foo")];
        assert_eq!(duplicate_name(&sources), None); // Linux names are case-sensitive
        for is_move in [false, true] {
            let p = progress();
            if is_move {
                fs::write(into.join("foo"), "old foo").unwrap();
                move_batch_with_progress(&sources, &into, true, &p);
            } else {
                copy_batch_with_progress(&sources, &into, true, &p);
            }
            has_error(&p, "readme.md");
            assert_eq!(fs::read_to_string(into.join("README.md")).unwrap(), "A");
            assert_eq!(fs::read_to_string(b.join("readme.md")).unwrap(), "B");
            assert_eq!(fs::read_to_string(into.join("foo")).unwrap(), "new foo");
            if !is_move {
                fs::remove_file(into.join("README.md")).unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_unsupported_by_the_destination_are_not_a_permission_problem() {
        // vfat/exfat answer symlink() with EPERM
        use rustix::io::Errno;
        let dest = Path::new("/media/usb/link");
        for errno in [Errno::PERM, Errno::OPNOTSUPP] {
            let e = symlink_error(std::io::Error::from_raw_os_error(errno.raw_os_error()), dest);
            assert_eq!(e.kind(), std::io::ErrorKind::Unsupported);
            assert!(!FileOpError::from(e).is_permission_denied());
        }
        let e = symlink_error(std::io::Error::from_raw_os_error(Errno::ACCESS.raw_os_error()), dest);
        assert!(FileOpError::from(e).is_permission_denied());
    }

    #[cfg(unix)]
    #[test]
    fn tar_extraction_blocks_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();

        // An archive with a symlink to `outside`, then a file "through" it
        let tar_path = tmp.path().join("evil.tar");
        {
            let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder.append_link(&mut header, "link", &outside).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(5);
            header.set_mode(0o644);
            builder.append_data(&mut header, "link/pwned.txt", &b"pwned"[..]).unwrap();
            builder.finish().unwrap();
        }

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let p = progress();
        decompress_tar_with_progress(&tar_path, &dest, &p);
        assert!(!outside.join("pwned.txt").exists());
        assert!(state_error(&p).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn tar_directory_entries_never_chmod_through_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();

        // A directory "x" (directory type, or an old-style header whose name
        // ends with '/', which tar also unpacks as a directory) and a symlink
        // "x" to `outside`, in both orders
        let cases = [
            ("x", tar::EntryType::Directory, true),
            ("x", tar::EntryType::Directory, false),
            ("x/", tar::EntryType::Regular, true),
            ("x/", tar::EntryType::Regular, false),
        ];
        for (n, (dir_name, dir_type, link_first)) in cases.into_iter().enumerate() {
            let tar_path = tmp.path().join(format!("evil{n}.tar"));
            {
                let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
                let mut link = tar::Header::new_gnu();
                link.set_entry_type(tar::EntryType::Symlink);
                link.set_size(0);
                link.set_mode(0o777);
                let mut dir = tar::Header::new_gnu();
                dir.set_entry_type(dir_type);
                dir.set_size(0);
                dir.set_mode(0o777);
                if link_first {
                    builder.append_link(&mut link, "x", &outside).unwrap();
                    builder.append_data(&mut dir, dir_name, std::io::empty()).unwrap();
                } else {
                    builder.append_data(&mut dir, dir_name, std::io::empty()).unwrap();
                    builder.append_link(&mut link, "x", &outside).unwrap();
                }
                // An ordinary directory still gets its mode
                let mut ok = tar::Header::new_gnu();
                ok.set_entry_type(tar::EntryType::Directory);
                ok.set_size(0);
                ok.set_mode(0o750);
                builder.append_data(&mut ok, "ok", std::io::empty()).unwrap();
                builder.finish().unwrap();
            }

            let dest = tmp.path().join(format!("dest{n}"));
            fs::create_dir(&dest).unwrap();
            let p = progress();
            decompress_tar_with_progress(&tar_path, &dest, &p);
            let mode = fs::metadata(&outside).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "case {n}: outside chmodded to {mode:o}");
            assert!(state_error(&p).is_some(), "case {n}");
            let ok_mode = fs::metadata(dest.join(format!("evil{n}/ok"))).unwrap().permissions().mode();
            assert_eq!(ok_mode & 0o777, umask_allows_dir(&dest, 0o750), "case {n}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn tar_lexical_fallback_refuses_links_and_creates_parents() {
        // The path taken on Windows volumes where canonicalize fails
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret"), "s").unwrap();
        let tar_path = tmp.path().join("t.tar");
        {
            let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            builder.append_link(&mut header, "link", &outside).unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(5);
            header.set_mode(0o644);
            builder.append_data(&mut header, "link/pwned.txt", &b"pwned"[..]).unwrap();
            // No directory entries: parents are created
            let mut header = tar::Header::new_gnu();
            header.set_size(3);
            header.set_mode(0o644);
            builder.append_data(&mut header, "a/b/c.txt", &b"abc"[..]).unwrap();
            // Hard links resolve inside the folder, never through a link
            for (name, target) in [("h", "a/b/c.txt"), ("h2", "link/secret")] {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                builder.append_link(&mut header, name, target).unwrap();
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            builder.append_link(&mut header, "h3", outside.join("secret")).unwrap();
            builder.finish().unwrap();
        }

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let mut archive = tar::Archive::new(fs::File::open(&tar_path).unwrap());
        let mut errors = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let rel_path = archive_relative_path(&entry.path().unwrap()).unwrap();
            unpack_tar_entry(&mut entry, &dest, &rel_path, false, "entry", &mut errors);
        }
        assert!(!outside.join("pwned.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("a/b/c.txt")).unwrap(), "abc");
        assert_eq!(fs::read_to_string(dest.join("h")).unwrap(), "abc");
        assert!(fs::symlink_metadata(dest.join("h2")).is_err());
        assert!(fs::symlink_metadata(dest.join("h3")).is_err());
        assert_eq!(errors.len(), 3, "{errors:?}");
    }

    #[test]
    fn archive_paths_must_stay_inside() {
        assert_eq!(archive_relative_path(Path::new("./a/b/")), Some(PathBuf::from("a/b")));
        assert_eq!(archive_relative_path(Path::new(".")), Some(PathBuf::new()));
        assert_eq!(archive_relative_path(Path::new("a/../b")), None);
        assert_eq!(archive_relative_path(Path::new("/etc/passwd")), None);
        #[cfg(windows)]
        assert_eq!(archive_relative_path(Path::new(r"\Windows\x")), None);
        #[cfg(windows)]
        assert_eq!(archive_relative_path(Path::new("C:x")), None);
    }

    #[cfg(unix)]
    #[test]
    fn zip_round_trip_keeps_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("pkg");
        fs::create_dir(&src).unwrap();
        let script = src.join("run.sh");
        fs::write(&script, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let zip_path = compress_to_zip(&[src], tmp.path(), "pkg").unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let extracted = decompress_zip(&zip_path, &out).unwrap();
        let mode = fs::metadata(extracted.join("pkg/run.sh")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, umask_allows(&out, 0o755));
    }

    /// `mode` limited to what a new file in `dir` may get under the current
    /// umask, execute bits along with the read bits (0755 under umask 022)
    #[cfg(unix)]
    fn umask_allows(dir: &Path, mode: u32) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        let probe = dir.join("umask-probe");
        let created = fs::File::create(&probe).unwrap().metadata().unwrap().permissions().mode() & 0o777;
        fs::remove_file(&probe).unwrap();
        mode & (created | ((created & 0o444) >> 2))
    }

    /// `mode` limited to what a new folder in `dir` may get under the current
    /// umask, execute bits included (0744 under umask 033): what tar extraction
    /// applies
    #[cfg(unix)]
    fn umask_allows_dir(dir: &Path, mode: u32) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        let probe = dir.join("umask-probe-dir");
        fs::create_dir(&probe).unwrap();
        let created = fs::metadata(&probe).unwrap().permissions().mode() & 0o777;
        fs::remove_dir(&probe).unwrap();
        mode & created
    }

    #[cfg(unix)]
    #[test]
    fn zip_modes_never_exceed_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("modes.zip");
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for name in ["open.sh", "dos.txt", "dos-ro.txt"] {
                zip.start_file(name, options.unix_permissions(0o777)).unwrap();
            }
            zip.finish().unwrap();
        }
        // Entries zipped on Windows: host DOS, archive attribute (and
        // read-only); zip makes up S_IFREG | 0664 (0444) for them
        let mut bytes = fs::read(&zip_path).unwrap();
        let mut pos = 0;
        while let Some(at) = bytes[pos..].windows(4).position(|w| w == b"PK\x01\x02") {
            let header = pos + at;
            let name_len = u16::from_le_bytes([bytes[header + 28], bytes[header + 29]]) as usize;
            let attributes: u32 = match &bytes[header + 46..header + 46 + name_len] {
                b"dos.txt" => 0x20,
                b"dos-ro.txt" => 0x21,
                _ => {
                    pos = header + 46;
                    continue;
                }
            };
            bytes[header + 5] = 0; // version made by: host system
            bytes[header + 38..header + 42].copy_from_slice(&attributes.to_le_bytes());
            pos = header + 46;
        }
        fs::write(&zip_path, bytes).unwrap();

        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let extracted = decompress_zip(&zip_path, &out).unwrap();
        for (name, mode) in [("dos.txt", 0o664), ("dos-ro.txt", 0o444), ("open.sh", 0o777)] {
            let got = fs::metadata(extracted.join(name)).unwrap().permissions().mode() & 0o777;
            assert_eq!(got, umask_allows(&out, mode), "{name}: {got:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn tar_modes_never_exceed_the_umask() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let tar_path = tmp.path().join("modes.tar");
        let entries = [
            // The extraction folder itself: tar never chmods it, it keeps the
            // mode it was created with
            ("./", tar::EntryType::Directory, 0o777),
            ("d/", tar::EntryType::Directory, 0o777),
            ("d/run.sh", tar::EntryType::Regular, 0o777),
            ("doc.txt", tar::EntryType::Regular, 0o666),
        ];
        {
            let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
            for (name, kind, mode) in entries {
                let mut header = tar::Header::new_gnu();
                // Written directly: the builder refuses "./" (`tar -C dir .` makes it)
                header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_mode(mode);
                header.set_cksum();
                builder.append(&header, std::io::empty()).unwrap();
            }
            builder.finish().unwrap();
        }

        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let p = progress();
        decompress_tar_with_progress(&tar_path, &dest, &p);
        assert_eq!(state_error(&p), None);
        for (name, _, mode) in entries {
            let path = dest.join("modes").join(name);
            let got = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(got, umask_allows_dir(&dest, mode), "{name}: {got:o}");
        }
        // The mask was found without leaving anything behind
        let names: Vec<_> = fs::read_dir(dest.join("modes")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn zip_symlink_entries_do_not_get_their_link_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("links.zip");
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
            zip.add_symlink("link", "real.txt", zip::write::SimpleFileOptions::default()).unwrap();
            zip.finish().unwrap();
        }
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let extracted = decompress_zip(&zip_path, &out).unwrap();
        // Written as a regular file holding the target; S_IFLNK's 0777 would
        // make it world-writable and executable
        let link = extracted.join("link");
        assert_eq!(fs::read_to_string(&link).unwrap(), "real.txt");
        let mode = fs::symlink_metadata(&link).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0, "mode {mode:o}");
    }

    #[test]
    fn multi_member_gzip_is_fully_decoded() {
        use flate2::write::GzEncoder;
        let tmp = tempfile::tempdir().unwrap();
        let mut data = Vec::new();
        for part in [&b"first "[..], &b"second"[..]] {
            let mut enc = GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(part).unwrap();
            data.extend(enc.finish().unwrap());
        }
        let gz = tmp.path().join("x.tar.gz");
        fs::write(&gz, data).unwrap();

        let p = progress();
        decompress_stream_with_progress(&gz, tmp.path(), &p);
        assert_eq!(state_error(&p), None);
        assert_eq!(fs::read_to_string(tmp.path().join("x.tar")).unwrap(), "first second");
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn gzip_trailing_zero_padding_is_ignored() {
        // Tape blocking / `dd conv=sync` pad the file with zeros; GNU gzip ignores them
        let tmp = tempfile::tempdir().unwrap();
        let mut data = gzip_bytes(b"first ");
        data.extend(gzip_bytes(b"second"));
        data.extend([0u8; 512]);
        let gz = tmp.path().join("x.tar.gz");
        fs::write(&gz, data).unwrap();

        let p = progress();
        decompress_stream_with_progress(&gz, tmp.path(), &p);
        assert_eq!(state_error(&p), None);
        assert_eq!(fs::read_to_string(tmp.path().join("x.tar")).unwrap(), "first second");
    }

    #[test]
    fn gzip_damaged_next_member_is_an_error() {
        // After the gzip magic it is a member, and a broken one must not pass
        let tmp = tempfile::tempdir().unwrap();
        let mut data = gzip_bytes(b"first");
        data.extend([0x1f, 0x8b, 0x08, 0x00]);
        let gz = tmp.path().join("x.tar.gz");
        fs::write(&gz, data).unwrap();

        let p = progress();
        decompress_stream_with_progress(&gz, tmp.path(), &p);
        assert!(state_error(&p).is_some());
        assert!(!tmp.path().join("x.tar").exists());
    }

    #[test]
    fn tar_compression_is_told_by_content() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(5);
        header.set_mode(0o644);
        builder.append_data(&mut header, "a.txt", &b"hello"[..]).unwrap();
        let plain = builder.into_inner().unwrap();
        let mut enc = xz2::write::XzEncoder::new(Vec::new(), 1);
        enc.write_all(&plain).unwrap();
        let xz = enc.finish().unwrap();

        for data in [&plain, &gzip_bytes(&plain), &xz] {
            for name in ["x.tar.gz", "x.tgz", "x.tar.xz", "x.txz"] {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path().join(name);
                fs::write(&path, data).unwrap();

                let p = progress();
                decompress_stream_with_progress(&path, tmp.path(), &p);
                assert_eq!(state_error(&p), None, "{name}");
                assert_eq!(fs::read(tmp.path().join("x.tar")).unwrap(), plain, "{name}");

                let p = progress();
                decompress_tar_with_progress(&path, tmp.path(), &p);
                assert_eq!(state_error(&p), None, "{name}");
                assert_eq!(fs::read_to_string(tmp.path().join("x/a.txt")).unwrap(), "hello");
            }
        }
        assert_gunzip_fails(b"neither gzip nor tar", "unknown content");
    }


    /// `u` on gzip data that must fail: an error, and no partial output
    fn assert_gunzip_fails(data: &[u8], what: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let gz = tmp.path().join("x.tar.gz");
        fs::write(&gz, data).unwrap();
        let p = progress();
        decompress_stream_with_progress(&gz, tmp.path(), &p);
        assert!(state_error(&p).is_some(), "{what}: no error");
        assert!(!tmp.path().join("x.tar").exists(), "{what}: partial output left");
    }

    #[test]
    fn gzip_damaged_later_member_magic_is_an_error() {
        // A flipped magic byte must not end the stream there: the members
        // after it would be dropped from an output reported as complete
        let first = gzip_bytes(b"first ");
        for i in 0..2 {
            let mut second = gzip_bytes(b"second");
            second[i] ^= 1;
            assert_gunzip_fails(&[first.clone(), second].concat(), &format!("magic byte {i}"));
        }
    }

    #[test]
    fn gzip_trailing_garbage_is_an_error() {
        // Only zero padding may follow the last member (GNU gzip warns and
        // exits with status 2 on anything else)
        let member = gzip_bytes(b"data");
        assert_gunzip_fails(&[&member[..], b"garbage!"].concat(), "garbage");
        assert_gunzip_fails(&[&member[..], &[0; 600], b"x"].concat(), "zeros, then garbage");
        assert_gunzip_fails(&[&member[..], &[0x1f]].concat(), "one byte of a magic");
    }

    #[test]
    fn gzip_magic_peek_across_buffer_boundary() {
        // The buffer holds one byte at a time: the peek must still see two
        let bytes = [0x1f, 0x8b, 0x08];
        let mut input = std::io::BufReader::with_capacity(1, std::io::Cursor::new(bytes));
        assert!(starts_gzip_member(&mut input).unwrap());
        let mut rest = Vec::new();
        input.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, bytes);
        let mut input = std::io::BufReader::with_capacity(1, std::io::Cursor::new([0x1f, 0x00]));
        assert!(!starts_gzip_member(&mut input).unwrap());
        let mut input = std::io::BufReader::with_capacity(1, std::io::Cursor::new([0x1f]));
        assert!(!starts_gzip_member(&mut input).unwrap());
        // Not consumed at the end of the data either: it is checked next
        let mut rest = Vec::new();
        input.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, [0x1f]);
    }

    #[cfg(not(windows))]
    #[test]
    fn mount_table_keeps_storage_and_skips_system_mounts() {
        let table = "\
/dev/mapper/root / btrfs rw 0 0
tmpfs /run tmpfs rw 0 0
/dev/mapper/root /nix btrfs rw 0 0
proc /proc proc rw 0 0
/dev/nvme1n1p1 /boot vfat rw 0 0
/dev/mapper/root /home btrfs rw 0 0
/dev/sda1 /mnt/hdd ntfs3 rw 0 0
/dev/sdb1 /run/media/u/USB\\040STICK vfat rw 0 0
portal /run/user/1000/doc fuse.portal rw 0 0
server:/export /mnt/nfs nfs4 rw 0 0
u@host: /home/u/remote fuse.sshfs rw 0 0
/dev/loop0 /snap/core/1 squashfs ro 0 0
/dev/sdc1 /home/u/.cache/app ext4 rw 0 0
systemd-1 /mnt/auto autofs rw 0 0
";
        assert_eq!(
            parse_mount_table(table),
            ["/boot", "/home", "/mnt/hdd", "/run/media/u/USB STICK", "/mnt/nfs", "/home/u/remote"]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn mount_table_keeps_zfs_datasets() {
        // ZFS names the dataset, not a device
        let table = "\
rpool/root / zfs rw 0 0
rpool/nix /nix zfs rw 0 0
rpool/home /home zfs rw 0 0
tank/media /mnt/media zfs rw 0 0
/dev/sda1:/dev/sdb1 /mnt/pool bcachefs rw 0 0
tmpfs /tmp tmpfs rw 0 0
";
        assert_eq!(parse_mount_table(table), ["/home", "/mnt/media", "/mnt/pool"]);
    }

    #[cfg(not(windows))]
    #[test]
    fn mount_field_unescapes_octal() {
        assert_eq!(unescape_mount_field(r"/a\040b\011c\134d"), "/a b\tc\\d");
        // Not an escape: left alone
        assert_eq!(unescape_mount_field(r"/a\09"), r"/a\09");
        assert_eq!(unescape_mount_field("/plain"), "/plain");
    }
}

use std::path::PathBuf;

use crate::file_ops;

/// Represents a file operation that can be undone/redone
pub enum FileOperation {
    /// Files copied from sources to dest_dir
    Copy {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        created: Vec<PathBuf>,
    },
    /// Files moved: (original_path, new_path) pairs
    Move {
        moves: Vec<(PathBuf, PathBuf)>,
    },
    /// Files deleted to trash
    Delete {
        paths: Vec<PathBuf>,
    },
    /// File or directory renamed
    Rename {
        old_path: PathBuf,
        new_path: PathBuf,
    },
    /// Directory created
    CreateDir {
        path: PathBuf,
    },
    /// File created
    CreateFile {
        path: PathBuf,
    },
    /// Files compressed into a zip
    Compress {
        sources: Vec<PathBuf>,
        zip_path: PathBuf,
    },
    /// Zip decompressed into a directory
    Decompress {
        zip_path: PathBuf,
        extracted_dir: PathBuf,
    },
}

impl FileOperation {
    pub fn description(&self) -> String {
        match self {
            FileOperation::Copy { created, .. } => {
                format!("Copy {} item(s)", created.len())
            }
            FileOperation::Move { moves } => {
                format!("Move {} item(s)", moves.len())
            }
            FileOperation::Delete { paths } => {
                format!("Delete {} item(s)", paths.len())
            }
            FileOperation::Rename { old_path, new_path } => {
                let old_name = old_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let new_name = new_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                format!("Rename {} → {}", old_name, new_name)
            }
            FileOperation::CreateDir { path } => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                format!("Create dir: {}", name)
            }
            FileOperation::CreateFile { path } => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                format!("Create file: {}", name)
            }
            FileOperation::Compress { zip_path, .. } => {
                let name = zip_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                format!("Compress: {}", name)
            }
            FileOperation::Decompress { extracted_dir, .. } => {
                let name = extracted_dir
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                format!("Decompress: {}", name)
            }
        }
    }
}

pub struct UndoHistory {
    undo_stack: Vec<FileOperation>,
    redo_stack: Vec<FileOperation>,
}

const MAX_UNDO_SIZE: usize = 50;

impl UndoHistory {
    pub fn new() -> Self {
        Self {
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    /// Record a new operation (clears redo stack)
    pub fn push(&mut self, op: FileOperation) {
        self.undo_stack.push(op);
        self.redo_stack.clear();
        if self.undo_stack.len() > MAX_UNDO_SIZE {
            self.undo_stack.remove(0);
        }
    }

    #[cfg(test)]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    #[cfg(test)]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Undo the last operation
    pub fn undo(&mut self) -> Result<String, String> {
        let mut op = self.undo_stack.pop().ok_or_else(|| "Nothing to undo".to_string())?;
        let desc = op.description();

        let note = match execute_undo(&mut op) {
            Ok(note) => note,
            // Put it back on the stack since undo failed (narrowed to what is
            // left to undo)
            Err(UndoError::Retry(e)) => {
                self.undo_stack.push(op);
                return Err(e);
            }
            // Not put back: it would fail every time and block every older undo
            Err(UndoError::Gone(e)) => return Err(e),
        };

        self.redo_stack.push(op);
        Ok(match note {
            Some(note) => format!("Undo: {desc} ({note})"),
            None => format!("Undo: {}", desc),
        })
    }

    /// Redo the last undone operation
    pub fn redo(&mut self) -> Result<String, String> {
        let op = self.redo_stack.pop().ok_or_else(|| "Nothing to redo".to_string())?;
        let desc = op.description();

        let result = execute_redo(&op);
        if let Err(e) = result {
            self.redo_stack.push(op);
            return Err(e);
        }

        self.undo_stack.push(op);
        Ok(format!("Redo: {}", desc))
    }
}

/// Why an undo did not complete
enum UndoError {
    /// It may succeed later (once a name collision is cleared, say): the
    /// operation stays on the undo stack
    Retry(String),
    /// It never can (what it would restore is gone): the operation is dropped,
    /// so that it does not block every older one
    Gone(String),
}

impl From<String> for UndoError {
    fn from(e: String) -> Self {
        UndoError::Retry(e)
    }
}

/// Undo `op`. `Ok(Some(note))` tells what it skipped because it is gone. A
/// `Delete` is narrowed to what it restored, or on failure to what is left.
//
// Entries are checked with `entry_exists`, not `Path::exists`: a symlink moved
// or copied as a link often dangles (a relative target), and `exists` follows
// it and would skip the link while reporting success.
fn execute_undo(op: &mut FileOperation) -> Result<Option<String>, UndoError> {
    match op {
        FileOperation::Copy { created, .. } => {
            for path in created.iter() {
                let Ok(meta) = std::fs::symlink_metadata(path) else { continue };
                // A link holds no data (redo makes it again), and trash would
                // refuse one bound for a trash on another filesystem
                let removed = if meta.file_type().is_symlink() {
                    file_ops::delete_permanently(path)
                } else {
                    trash_own_entry(path, &meta)
                };
                removed.map_err(|e| undo_failed("Undo copy failed", e))?;
            }
        }
        FileOperation::Move { moves } => {
            for (original, current) in moves {
                if file_ops::entry_exists(current)
                    && let Some(orig_dir) = original.parent()
                {
                    file_ops::move_file_or_dir(current, orig_dir)
                        .map_err(|e| undo_failed("Undo move failed", e))?;
                }
            }
        }
        FileOperation::Delete { paths } => {
            let gone = restore_from_trash(paths)?;
            if gone > 0 {
                return Ok(Some(format!("{gone} item(s) not found in the trash")));
            }
        }
        FileOperation::Rename { old_path, new_path } => {
            if file_ops::entry_exists(new_path) {
                let old_name = exact_file_name(old_path)?;
                file_ops::rename_file(new_path, old_name)
                    .map_err(|e| undo_failed("Undo rename failed", e))?;
            }
        }
        FileOperation::CreateDir { path } => {
            if file_ops::entry_exists(path) {
                file_ops::delete_to_trash(path)
                    .map_err(|e| undo_failed("Undo mkdir failed", e))?;
            }
        }
        FileOperation::CreateFile { path } => {
            if file_ops::entry_exists(path) {
                file_ops::delete_to_trash(path)
                    .map_err(|e| undo_failed("Undo create file failed", e))?;
            }
        }
        FileOperation::Compress { zip_path, .. } => {
            if file_ops::entry_exists(zip_path) {
                file_ops::delete_to_trash(zip_path)
                    .map_err(|e| undo_failed("Undo compress failed", e))?;
            }
        }
        FileOperation::Decompress { extracted_dir, .. } => {
            if let Ok(meta) = std::fs::symlink_metadata(&*extracted_dir) {
                trash_own_entry(extracted_dir, &meta)
                    .map_err(|e| undo_failed("Undo decompress failed", e))?;
            }
        }
    }
    Ok(None)
}

/// A failed undo goes back on the stack to be retried, unless it failed for
/// want of permission (the entry belongs to root after an administrator
/// operation, say): retrying cannot help then, and it would block every
/// older undo.
fn undo_failed(what: &str, e: file_ops::FileOpError) -> UndoError {
    if e.is_permission_denied() {
        UndoError::Gone(format!("{what}: {e}; removed from the undo history"))
    } else {
        UndoError::Retry(format!("{what}: {e}"))
    }
}

/// Move to the trash an entry f2filer made (a copy, an extracted folder). A
/// folder keeps the read-only mode of what it was made from (anything copied
/// from /nix/store is 0555), and the trash cannot move a folder the user
/// cannot write: make it writable first, as it is the user's own.
fn trash_own_entry(path: &std::path::Path, meta: &std::fs::Metadata) -> Result<(), file_ops::FileOpError> {
    #[cfg(unix)]
    if meta.is_dir() {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = meta.permissions();
        if permissions.mode() & 0o200 == 0 {
            permissions.set_mode(permissions.mode() | 0o200);
            // If this fails, the trash reports why
            let _ = std::fs::set_permissions(path, permissions);
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    file_ops::delete_to_trash(path).map(drop)
}

/// The file name of `path` as text. A name that is not valid UTF-8 (possible
/// on Linux) cannot be passed on as `&str` without altering it, and renaming
/// to an altered name would lose the original one.
fn exact_file_name(path: &std::path::Path) -> Result<&str, String> {
    let name = path.file_name().ok_or_else(|| "Invalid path".to_string())?;
    name.to_str()
        .ok_or_else(|| format!("Cannot restore the non-UTF-8 name {}", name.to_string_lossy()))
}

/// The path the trash records for a deleted `path`. The trash resolves
/// symlinks in the parent directory, so a file deleted as /home/u/link/x is
/// recorded as /data/x.
#[cfg(not(windows))]
fn trash_recorded_path(path: &std::path::Path) -> Option<PathBuf> {
    Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
}

#[cfg(windows)]
fn trash_recorded_path(_path: &std::path::Path) -> Option<PathBuf> {
    None
}

/// Whether a trashed item is still in the trash: emptying the trash, or
/// deleting the item there with another program, can leave its record behind.
#[cfg(not(windows))]
fn still_in_trash(item: &trash::TrashItem) -> bool {
    // The record `<trash>/info/<name>.trashinfo` is for `<trash>/files/<name>`
    let info = std::path::Path::new(&item.id);
    let (Some(trash), Some(name)) = (info.parent().and_then(|p| p.parent()), info.file_stem())
    else {
        return false;
    };
    file_ops::entry_exists(&trash.join("files").join(name))
}

#[cfg(windows)]
fn still_in_trash(_item: &trash::TrashItem) -> bool {
    true // The recycle bin lists only what it holds
}

/// Restore the trashed items of `paths`, the paths of an undone `Delete`, and
/// narrow `paths` to what this changed: on success to the items restored, so
/// that redo deletes those again and not a new file made at the path of an
/// item that has left the trash; on failure to the items still in the trash,
/// so that the retry neither restores twice nor counts what this attempt
/// restored as gone. Returns how many items were not found in the trash;
/// when that is all of them, the undo can never succeed (`UndoError::Gone`).
fn restore_from_trash(paths: &mut Vec<PathBuf>) -> Result<usize, UndoError> {
    let mut trash_items: Vec<Option<trash::TrashItem>> = file_ops::list_trash_holding(paths)
        .map_err(|e| format!("Failed to list trash: {}", e))?
        .into_iter()
        .map(Some)
        .collect();

    // For each target path, the most recently deleted matching trash item
    // that is still there
    let mut found: Vec<(PathBuf, trash::TrashItem)> = Vec::new();
    for target_path in paths.iter() {
        let recorded = trash_recorded_path(target_path);
        let best = trash_items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| Some((i, item.as_ref()?)))
            .filter(|(_, item)| {
                let original = item.original_path();
                original == *target_path || recorded.as_ref() == Some(&original)
            })
            .filter(|(_, item)| still_in_trash(item))
            .max_by_key(|(_, item)| item.time_deleted)
            .map(|(i, _)| i);
        if let Some(item) = best.and_then(|i| trash_items[i].take()) {
            found.push((target_path.clone(), item));
        }
    }
    // Whatever is at the path of an item not found now is not that item
    let gone = paths.len() - found.len();
    if found.is_empty() && gone > 0 {
        return Err(UndoError::Gone(format!(
            "Undo delete failed: {gone} item(s) not found in the trash (emptied, deleted from \
             it, or in the trash of a drive not mounted now); removed from the undo history"
        )));
    }

    let restored = trash::os_limited::restore_all(found.iter().map(|(_, item)| item.clone()));
    if restored.is_err() {
        found.retain(|(_, item)| still_in_trash(item));
    }
    *paths = found.into_iter().map(|(path, _)| path).collect();
    restored.map_err(|e| match gone {
        0 => format!("Failed to restore from trash: {e}"),
        // Said now: the retry no longer looks for them
        _ => format!("Failed to restore from trash: {e} ({gone} item(s) not found in the trash)"),
    })?;
    Ok(gone)
}

fn execute_redo(op: &FileOperation) -> Result<(), String> {
    match op {
        FileOperation::Copy { sources, dest_dir, .. } => {
            for src in sources {
                if file_ops::entry_exists(src) {
                    // Not overwriting: after the undo, whatever is at the
                    // destination is not this copy (the user's new file, or a
                    // complete copy left by an earlier failed redo)
                    file_ops::copy_file_or_dir(src, dest_dir)
                        .map_err(|e| format!("Redo copy failed: {}", e))?;
                }
            }
        }
        FileOperation::Move { moves } => {
            for (original, dest) in moves {
                if file_ops::entry_exists(original)
                    && let Some(dest_dir) = dest.parent()
                {
                    // Not overwriting, as for a copy. A failed move to another
                    // filesystem can leave a complete copy there and part of
                    // the original: replacing that copy with the leftovers
                    // would lose the rest
                    file_ops::move_file_or_dir(original, dest_dir)
                        .map_err(|e| format!("Redo move failed: {}", e))?;
                }
            }
        }
        FileOperation::Delete { paths } => {
            for path in paths {
                if file_ops::entry_exists(path) {
                    file_ops::delete_to_trash(path)
                        .map_err(|e| format!("Redo delete failed: {}", e))?;
                }
            }
        }
        FileOperation::Rename { old_path, new_path } => {
            if file_ops::entry_exists(old_path) {
                let new_name = exact_file_name(new_path)?;
                file_ops::rename_file(old_path, new_name)
                    .map_err(|e| format!("Redo rename failed: {}", e))?;
            }
        }
        FileOperation::CreateDir { path } => {
            if let Some(parent) = path.parent() {
                let name = path
                    .file_name()
                    .ok_or_else(|| "Invalid path".to_string())?
                    .to_string_lossy();
                file_ops::create_directory(parent, &name)
                    .map_err(|e| format!("Redo mkdir failed: {}", e))?;
            }
        }
        FileOperation::CreateFile { path } => {
            if let Some(parent) = path.parent() {
                let name = path
                    .file_name()
                    .ok_or_else(|| "Invalid path".to_string())?
                    .to_string_lossy();
                file_ops::create_file(parent, &name)
                    .map_err(|e| format!("Redo create file failed: {}", e))?;
            }
        }
        FileOperation::Compress { sources, zip_path } => {
            if let (Some(dest_dir), Some(name)) = (zip_path.parent(), zip_path.file_name()) {
                file_ops::compress_to_zip(sources, dest_dir, &name.to_string_lossy())
                    .map_err(|e| format!("Redo compress failed: {}", e))?;
            }
        }
        FileOperation::Decompress { zip_path, extracted_dir } => {
            if let Some(dest_dir) = extracted_dir.parent() {
                file_ops::decompress_zip(zip_path, dest_dir)
                    .map_err(|e| format!("Redo decompress failed: {}", e))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    // Tests whose undo or redo moves items to the trash or back run where the
    // trash is not the user's
    use crate::file_ops::tests::with_isolated_trash;
    use std::fs;

    #[test]
    fn undo_history_push_and_can_undo() {
        let mut history = UndoHistory::new();
        assert!(!history.can_undo());
        assert!(!history.can_redo());

        history.push(FileOperation::CreateDir {
            path: PathBuf::from("/tmp/test"),
        });
        assert!(history.can_undo());
        assert!(!history.can_redo());
    }

    #[test]
    fn push_clears_redo_stack() {
        let mut history = UndoHistory::new();

        // Simulate: push op, undo it (manually move to redo), then push new op
        history.redo_stack.push(FileOperation::CreateDir {
            path: PathBuf::from("/tmp/old"),
        });
        assert!(history.can_redo());

        history.push(FileOperation::CreateDir {
            path: PathBuf::from("/tmp/new"),
        });
        assert!(!history.can_redo());
    }

    #[test]
    fn max_undo_size() {
        let mut history = UndoHistory::new();
        for i in 0..(MAX_UNDO_SIZE + 10) {
            history.push(FileOperation::CreateDir {
                path: PathBuf::from(format!("/tmp/dir{}", i)),
            });
        }
        assert_eq!(history.undo_stack.len(), MAX_UNDO_SIZE);
    }

    #[test]
    fn undo_empty_returns_error() {
        let mut history = UndoHistory::new();
        assert!(history.undo().is_err());
    }

    #[test]
    fn redo_empty_returns_error() {
        let mut history = UndoHistory::new();
        assert!(history.redo().is_err());
    }

    #[test]
    fn undo_redo_create_dir() {
        with_isolated_trash("undo::tests::undo_redo_create_dir", |work| {
            let dir_path = work.join("testdir");
            fs::create_dir(&dir_path).unwrap();
            assert!(dir_path.exists());

            let mut history = UndoHistory::new();
            history.push(FileOperation::CreateDir {
                path: dir_path.clone(),
            });

            // Undo: should delete dir (to trash)
            let result = history.undo();
            assert!(result.is_ok());
            assert!(result.unwrap().contains("Undo"));
            assert!(!dir_path.exists());
            assert!(history.can_redo());

            // Redo: should recreate dir
            let result = history.redo();
            assert!(result.is_ok());
            assert!(result.unwrap().contains("Redo"));
            assert!(dir_path.exists());
        });
    }

    #[test]
    fn undo_redo_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let old_path = tmp.path().join("old.txt");
        let new_path = tmp.path().join("new.txt");
        fs::write(&old_path, "data").unwrap();
        fs::rename(&old_path, &new_path).unwrap();

        let mut history = UndoHistory::new();
        history.push(FileOperation::Rename {
            old_path: old_path.clone(),
            new_path: new_path.clone(),
        });

        // Undo: rename back
        let result = history.undo();
        assert!(result.is_ok());
        assert!(old_path.exists());
        assert!(!new_path.exists());

        // Redo: rename forward
        let result = history.redo();
        assert!(result.is_ok());
        assert!(!old_path.exists());
        assert!(new_path.exists());
    }

    #[test]
    fn undo_redo_copy() {
        with_isolated_trash("undo::tests::undo_redo_copy", |work| {
            let src = work.join("source.txt");
            fs::write(&src, "hello").unwrap();

            let dest_dir = work.join("dest");
            fs::create_dir(&dest_dir).unwrap();
            let created = dest_dir.join("source.txt");

            // Simulate copy
            fs::copy(&src, &created).unwrap();
            assert!(created.exists());

            let mut history = UndoHistory::new();
            history.push(FileOperation::Copy {
                sources: vec![src.clone()],
                dest_dir: dest_dir.clone(),
                created: vec![created.clone()],
            });

            // Undo: delete copy
            let result = history.undo();
            assert!(result.is_ok());
            assert!(!created.exists());
            assert!(src.exists()); // source still there

            // Redo: re-copy
            let result = history.redo();
            assert!(result.is_ok());
            assert!(created.exists());
        });
    }

    /// A copy of a read-only folder (as from /nix/store) can be undone, and an
    /// undo that fails for want of permission does not block older undos.
    #[cfg(unix)]
    #[test]
    fn undo_is_not_blocked_by_read_only_or_foreign_entries() {
        use std::os::unix::fs::PermissionsExt;
        let test = "undo::tests::undo_is_not_blocked_by_read_only_or_foreign_entries";
        with_isolated_trash(test, |work| {
            if rustix::process::getuid().is_root() {
                return;
            }
            let older = work.join("older");
            fs::create_dir(&older).unwrap();
            let copy = work.join("copy");
            fs::create_dir(&copy).unwrap();
            fs::write(copy.join("f"), "x").unwrap();
            fs::set_permissions(&copy, fs::Permissions::from_mode(0o555)).unwrap();
            // Stands for a file an administrator copy left in a root-owned folder
            let locked = work.join("locked");
            fs::create_dir(&locked).unwrap();
            let foreign = locked.join("foreign.txt");
            fs::write(&foreign, "x").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

            let mut history = UndoHistory::new();
            history.push(FileOperation::CreateDir { path: older.clone() });
            history.push(FileOperation::Copy {
                sources: vec![work.join("source")],
                dest_dir: work.to_path_buf(),
                created: vec![copy.clone()],
            });
            history.push(FileOperation::Copy {
                sources: vec![work.join("source.txt")],
                dest_dir: locked.clone(),
                created: vec![foreign.clone()],
            });

            let first = history.undo();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            let error = first.unwrap_err();
            assert!(error.contains("removed from the undo history"), "{error}");
            assert!(foreign.exists());
            assert_eq!(history.undo().unwrap(), "Undo: Copy 1 item(s)");
            assert!(!copy.exists());
            history.undo().unwrap();
            assert!(!older.exists());
        });
    }

    /// Redo never replaces what is at the destination now: the user's new
    /// file, or a complete copy an earlier failed redo left there.
    #[test]
    fn redo_does_not_overwrite_the_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dest_dir) = (tmp.path().join("a.txt"), tmp.path().join("dest"));
        fs::write(&src, "moved").unwrap();
        fs::create_dir(&dest_dir).unwrap();
        fs::write(dest_dir.join("a.txt"), "new file").unwrap();

        let mut history = UndoHistory::new();
        history.redo_stack.push(FileOperation::Move { moves: vec![(src.clone(), dest_dir.join("a.txt"))] });
        assert!(history.redo().is_err());
        assert_eq!(fs::read_to_string(dest_dir.join("a.txt")).unwrap(), "new file");
        assert_eq!(fs::read_to_string(&src).unwrap(), "moved");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn undo_of_a_delete_skips_items_gone_from_the_trash() {
        let test = "undo::tests::undo_of_a_delete_skips_items_gone_from_the_trash";
        with_isolated_trash(test, |work| {
            let trash = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("Trash");
            let older = work.join("older");
            fs::create_dir(&older).unwrap();
            let mut history = UndoHistory::new();
            history.push(FileOperation::CreateDir { path: older.clone() });
            let trash_all = |names: &[&str]| {
                let paths: Vec<PathBuf> = names.iter().map(|n| work.join(n)).collect();
                for path in &paths {
                    fs::write(path, "data").unwrap();
                    assert_eq!(
                        file_ops::delete_to_trash(path).unwrap(),
                        file_ops::Trashed::Restorable
                    );
                }
                FileOperation::Delete { paths }
            };

            // One item removed from the trash by another program, which left
            // its record behind: the other one still comes back
            history.push(trash_all(&["a.txt", "b.txt"]));
            fs::remove_file(trash.join("files/a.txt")).unwrap();
            let message = history.undo().unwrap();
            assert!(message.contains("1 item(s) not found in the trash"), "{message}");
            assert!(work.join("b.txt").is_file());
            assert!(!file_ops::entry_exists(&work.join("a.txt")));

            // A name taken again: kept for a retry once it is free, which
            // does not count what the failed attempt already restored as gone
            history.push(trash_all(&["d.txt", "e.txt"]));
            fs::write(work.join("e.txt"), "new").unwrap();
            let error = history.undo().unwrap_err();
            assert!(error.contains("Failed to restore"), "{error}");
            fs::remove_file(work.join("e.txt")).unwrap();
            let message = history.undo().unwrap();
            assert!(!message.contains("not found"), "{message}");
            assert_eq!(fs::read_to_string(work.join("e.txt")).unwrap(), "data");
            assert!(work.join("d.txt").is_file());

            // The trash emptied: nothing to restore, ever. Dropped instead of
            // put back, where it would block every older undo
            history.push(trash_all(&["c.txt"]));
            fs::remove_dir_all(trash.join("files")).unwrap();
            fs::remove_dir_all(trash.join("info")).unwrap();
            let error = history.undo().unwrap_err();
            assert!(error.contains("not found in the trash"), "{error}");
            assert!(!file_ops::entry_exists(&work.join("c.txt")));
            history.undo().unwrap();
            assert!(!older.exists());
        });
    }

    /// A file made at the path of a deleted one that has since left the
    /// trash is another file: the undo does not count it as restored, and
    /// redo does not move it to the trash
    #[cfg(target_os = "linux")]
    #[test]
    fn undo_of_a_delete_does_not_take_a_new_file_for_the_deleted_one() {
        let test = "undo::tests::undo_of_a_delete_does_not_take_a_new_file_for_the_deleted_one";
        with_isolated_trash(test, |work| {
            let trash = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("Trash");
            let older = work.join("older");
            fs::create_dir(&older).unwrap();
            let mut history = UndoHistory::new();
            history.push(FileOperation::CreateDir { path: older.clone() });
            let trash_all = |names: &[&str]| {
                let paths: Vec<PathBuf> = names.iter().map(|n| work.join(n)).collect();
                for path in &paths {
                    fs::write(path, "old").unwrap();
                    assert_eq!(
                        file_ops::delete_to_trash(path).unwrap(),
                        file_ops::Trashed::Restorable
                    );
                }
                FileOperation::Delete { paths }
            };
            // As a trash program removes an item: the file and its record
            let purge = |name: &str| {
                fs::remove_file(trash.join("files").join(name)).unwrap();
                fs::remove_file(trash.join("info").join(format!("{name}.trashinfo"))).unwrap();
            };
            let read = |name: &str| fs::read_to_string(work.join(name)).ok();

            // Its only item gone, and the name taken by a new file: nothing
            // to restore
            history.push(trash_all(&["a.txt"]));
            purge("a.txt");
            fs::write(work.join("a.txt"), "new").unwrap();
            let error = history.undo().unwrap_err();
            assert!(error.contains("not found in the trash"), "{error}");
            assert_eq!(read("a.txt").as_deref(), Some("new"));
            assert!(!history.can_redo());

            // One of two: the other comes back, and redo deletes only that one
            history.push(trash_all(&["c.txt", "d.txt"]));
            purge("c.txt");
            fs::write(work.join("c.txt"), "new").unwrap();
            let message = history.undo().unwrap();
            assert!(message.contains("1 item(s) not found in the trash"), "{message}");
            assert_eq!(read("d.txt").as_deref(), Some("old"));
            history.redo().unwrap();
            assert_eq!(read("c.txt").as_deref(), Some("new"));
            assert_eq!(read("d.txt"), None);
            history.undo().unwrap();
            assert_eq!(read("d.txt").as_deref(), Some("old"));
            assert_eq!(read("c.txt").as_deref(), Some("new"));

            // One gone and one in the way: the failure says both, and the
            // retry once the way is clear restores the other one
            history.push(trash_all(&["e.txt", "f.txt"]));
            purge("e.txt");
            fs::write(work.join("f.txt"), "new").unwrap();
            let error = history.undo().unwrap_err();
            assert!(error.contains("1 item(s) not found in the trash"), "{error}");
            fs::remove_file(work.join("f.txt")).unwrap();
            let message = history.undo().unwrap();
            assert!(!message.contains("not found"), "{message}");
            assert_eq!(read("f.txt").as_deref(), Some("old"));

            // The dropped delete does not block the older operation
            history.undo().unwrap();
            assert!(!older.exists());
        });
    }

    /// Deleted on a drive that is then unmounted: the item is still in that
    /// drive's trash, out of reach, which the undo says. Run as root of a
    /// user and mount namespace, on a bind mount.
    #[cfg(target_os = "linux")]
    #[test]
    fn undo_of_a_delete_on_an_unmounted_drive_says_so() {
        let work = tempfile::tempdir().unwrap();
        let (drive, mount_point) = (work.path().join("drive"), work.path().join("mnt"));
        fs::create_dir(&drive).unwrap();
        fs::create_dir(&mount_point).unwrap();
        let args = ["--bind".as_ref(), drive.as_os_str(), mount_point.as_os_str()];
        let test = "undo::tests::undo_child_unmounted_drive";
        if crate::file_ops::tests::run_in_mount_namespace(&args, test, work.path()) {
            assert!(drive.join(".Trash-0/files/f.txt").is_file());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a mount namespace by undo_of_a_delete_on_an_unmounted_drive_says_so"]
    fn undo_child_unmounted_drive() {
        use crate::file_ops::tests::TRASH_TEST_WORK_VAR;
        let Some(work) = std::env::var_os(TRASH_TEST_WORK_VAR).map(PathBuf::from) else {
            return;
        };
        let mount_point = work.join("mnt");
        let file = mount_point.join("f.txt");
        fs::write(&file, "on the drive").unwrap();
        assert_eq!(file_ops::delete_to_trash(&file).unwrap(), file_ops::Trashed::Restorable);
        // In the drive's own trash (the namespace's root has uid 0)
        assert!(mount_point.join(".Trash-0/files/f.txt").is_file());
        let older = work.join("older");
        fs::create_dir(&older).unwrap();
        let mut history = UndoHistory::new();
        history.push(FileOperation::CreateDir { path: older.clone() });
        history.push(FileOperation::Delete { paths: vec![file] });

        let unmounted = std::process::Command::new("umount").arg(&mount_point).status();
        assert!(unmounted.unwrap().success());
        let error = history.undo().unwrap_err();
        assert!(error.contains("drive not mounted now"), "{error}");
        // Dropped all the same: put back, it would block every older undo
        // for as long as the drive stays away
        history.undo().unwrap();
        assert!(!older.exists());
    }

    #[test]
    fn undo_redo_move() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("srcdir");
        fs::create_dir(&src_dir).unwrap();
        let original = src_dir.join("file.txt");
        fs::write(&original, "data").unwrap();

        let dest_dir = tmp.path().join("destdir");
        fs::create_dir(&dest_dir).unwrap();
        let moved = dest_dir.join("file.txt");

        // Simulate move
        fs::rename(&original, &moved).unwrap();
        assert!(!original.exists());
        assert!(moved.exists());

        let mut history = UndoHistory::new();
        history.push(FileOperation::Move {
            moves: vec![(original.clone(), moved.clone())],
        });

        // Undo: move back
        let result = history.undo();
        assert!(result.is_ok());
        assert!(original.exists());
        assert!(!moved.exists());

        // Redo: move forward
        let result = history.redo();
        assert!(result.is_ok());
        assert!(!original.exists());
        assert!(moved.exists());
    }

    #[cfg(unix)]
    #[test]
    fn undo_redo_move_of_dangling_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("srcdir");
        let dest_dir = tmp.path().join("destdir");
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&dest_dir).unwrap();
        fs::write(src_dir.join("target.txt"), "data").unwrap();
        // Relative: dangles once moved to destdir
        let original = src_dir.join("link");
        std::os::unix::fs::symlink("target.txt", &original).unwrap();
        let moved = dest_dir.join("link");
        file_ops::move_file_or_dir(&original, &dest_dir).unwrap();
        let is_link =
            |p: &PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());

        let mut history = UndoHistory::new();
        history.push(FileOperation::Move {
            moves: vec![(original.clone(), moved.clone())],
        });
        history.undo().unwrap();
        assert!(is_link(&original));
        assert!(!is_link(&moved));
        history.redo().unwrap();
        assert!(!is_link(&original));
        assert!(is_link(&moved));
    }

    #[test]
    fn description_formats() {
        let op = FileOperation::Copy {
            sources: vec![],
            dest_dir: PathBuf::from("/tmp"),
            created: vec![PathBuf::from("/a"), PathBuf::from("/b")],
        };
        assert_eq!(op.description(), "Copy 2 item(s)");

        let op = FileOperation::Move {
            moves: vec![(PathBuf::from("/a"), PathBuf::from("/b"))],
        };
        assert_eq!(op.description(), "Move 1 item(s)");

        let op = FileOperation::Rename {
            old_path: PathBuf::from("/tmp/old.txt"),
            new_path: PathBuf::from("/tmp/new.txt"),
        };
        assert!(op.description().contains("old.txt"));
        assert!(op.description().contains("new.txt"));

        let op = FileOperation::CreateDir {
            path: PathBuf::from("/tmp/mydir"),
        };
        assert!(op.description().contains("mydir"));

        let op = FileOperation::Delete {
            paths: vec![PathBuf::from("/a"), PathBuf::from("/b"), PathBuf::from("/c")],
        };
        assert_eq!(op.description(), "Delete 3 item(s)");
    }
}

use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};

use crate::file_item::FileItem;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Extension,
    Size,
    Date,
    /// Shuffled files. The order is a function of the seed and the name, so
    /// re-sorting (the automatic refresh, arriving search results) keeps it.
    Random { seed: u64 },
}

impl SortKey {
    /// A new shuffle, different from any before.
    pub fn random() -> Self {
        SortKey::Random { seed: RandomState::new().hash_one(()) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrder {
    Ascending,
    Descending,
}

impl SortOrder {
    pub fn toggle(&self) -> Self {
        match self {
            SortOrder::Ascending => SortOrder::Descending,
            SortOrder::Descending => SortOrder::Ascending,
        }
    }
}

/// Serialize sort state to a compact string, e.g. "n+", "s-".
pub fn sort_to_string(key: SortKey, order: SortOrder) -> String {
    let k = match key {
        SortKey::Name => 'n',
        SortKey::Extension => 'e',
        SortKey::Size => 's',
        SortKey::Date => 'd',
        // Without the seed: shuffled anew on the next start
        SortKey::Random { .. } => 'r',
    };
    let o = match order {
        SortOrder::Ascending => '+',
        SortOrder::Descending => '-',
    };
    format!("{k}{o}")
}

/// Deserialize sort state from a string like "n+", "s-".
pub fn sort_from_string(s: &str) -> Option<(SortKey, SortOrder)> {
    let mut chars = s.chars();
    let key = match chars.next()? {
        'n' => SortKey::Name,
        'e' => SortKey::Extension,
        's' => SortKey::Size,
        'd' => SortKey::Date,
        'r' => SortKey::random(),
        _ => return None,
    };
    let order = match chars.next()? {
        '+' => SortOrder::Ascending,
        '-' => SortOrder::Descending,
        _ => return None,
    };
    Some((key, order))
}

pub fn sort_entries(entries: &mut [FileItem], key: SortKey, order: SortOrder) {
    if entries.is_empty() {
        return;
    }

    if let SortKey::Random { seed } = key {
        // Folders stay first and by name, to still be found
        entries.sort_by_cached_key(|e| {
            if e.is_dir {
                return (false, 0, e.name.to_lowercase());
            }
            let mut hasher = DefaultHasher::new();
            (seed, &e.name).hash(&mut hasher);
            (true, hasher.finish(), String::new())
        });
        return;
    }

    let slice = &mut entries[..];

    slice.sort_by(|a, b| {
        // Directories always come before files
        if a.is_dir != b.is_dir {
            return if a.is_dir {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }

        let cmp = match key {
            SortKey::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            SortKey::Extension => a
                .extension
                .to_lowercase()
                .cmp(&b.extension.to_lowercase())
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Date => a.modified.cmp(&b.modified),
            SortKey::Random { .. } => unreachable!("sorted above"),
        };

        match order {
            SortOrder::Ascending => cmp,
            SortOrder::Descending => cmp.reverse(),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    fn make_file(name: &str, ext: &str, size: u64, secs_ago: u64) -> FileItem {
        FileItem {
            name: name.to_string(),
            path: PathBuf::from(name),
            size,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - secs_ago)),
            is_dir: false,
            is_symlink: false,
            is_special: false,
            resolved: true,
            is_hidden: false,
            extension: ext.to_string(),
            cached_size: String::new(),
            cached_date: String::new(),
            attrs: None,
        }
    }

    fn make_dir(name: &str) -> FileItem {
        FileItem {
            name: name.to_string(),
            path: PathBuf::from(name),
            size: 0,
            modified: Some(SystemTime::UNIX_EPOCH),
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
    fn sort_order_toggle() {
        assert_eq!(SortOrder::Ascending.toggle(), SortOrder::Descending);
        assert_eq!(SortOrder::Descending.toggle(), SortOrder::Ascending);
    }

    #[test]
    fn sort_by_name_ascending() {
        let mut entries = vec![
            make_file("cherry.txt", "txt", 100, 0),
            make_file("apple.txt", "txt", 200, 0),
            make_file("banana.txt", "txt", 150, 0),
        ];
        sort_entries(&mut entries, SortKey::Name, SortOrder::Ascending);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["apple.txt", "banana.txt", "cherry.txt"]);
    }

    #[test]
    fn sort_by_name_descending() {
        let mut entries = vec![
            make_file("apple.txt", "txt", 200, 0),
            make_file("cherry.txt", "txt", 100, 0),
        ];
        sort_entries(&mut entries, SortKey::Name, SortOrder::Descending);
        assert_eq!(entries[0].name, "cherry.txt");
        assert_eq!(entries[1].name, "apple.txt");
    }

    #[test]
    fn sort_by_size() {
        let mut entries = vec![
            make_file("big.txt", "txt", 1000, 0),
            make_file("small.txt", "txt", 10, 0),
            make_file("medium.txt", "txt", 500, 0),
        ];
        sort_entries(&mut entries, SortKey::Size, SortOrder::Ascending);
        assert_eq!(entries[0].name, "small.txt");
        assert_eq!(entries[1].name, "medium.txt");
        assert_eq!(entries[2].name, "big.txt");
    }

    #[test]
    fn sort_by_extension() {
        let mut entries = vec![
            make_file("file.zip", "zip", 100, 0),
            make_file("file.txt", "txt", 100, 0),
            make_file("file.rs", "rs", 100, 0),
        ];
        sort_entries(&mut entries, SortKey::Extension, SortOrder::Ascending);
        assert_eq!(entries[0].extension, "rs");
        assert_eq!(entries[1].extension, "txt");
        assert_eq!(entries[2].extension, "zip");
    }

    #[test]
    fn sort_by_date() {
        let mut entries = vec![
            make_file("old.txt", "txt", 100, 1000),
            make_file("new.txt", "txt", 100, 0),
            make_file("mid.txt", "txt", 100, 500),
        ];
        sort_entries(&mut entries, SortKey::Date, SortOrder::Ascending);
        assert_eq!(entries[0].name, "old.txt");
        assert_eq!(entries[1].name, "mid.txt");
        assert_eq!(entries[2].name, "new.txt");
    }

    #[test]
    fn dirs_before_files() {
        let mut entries = vec![
            make_file("z_file.txt", "txt", 100, 0),
            make_dir("a_dir"),
            make_file("a_file.txt", "txt", 200, 0),
        ];
        sort_entries(&mut entries, SortKey::Name, SortOrder::Ascending);
        assert!(entries[0].is_dir);
        assert!(!entries[1].is_dir);
        assert!(!entries[2].is_dir);
    }

    #[test]
    fn dirs_sorted_before_files() {
        let mut entries = vec![
            make_file("z.txt", "txt", 100, 0),
            make_dir("a_dir"),
        ];
        sort_entries(&mut entries, SortKey::Name, SortOrder::Ascending);
        assert_eq!(entries[0].name, "a_dir");
        assert_eq!(entries[1].name, "z.txt");
    }

    #[test]
    fn sort_case_insensitive() {
        let mut entries = vec![
            make_file("Banana.txt", "txt", 100, 0),
            make_file("apple.txt", "txt", 100, 0),
        ];
        sort_entries(&mut entries, SortKey::Name, SortOrder::Ascending);
        assert_eq!(entries[0].name, "apple.txt");
        assert_eq!(entries[1].name, "Banana.txt");
    }

    #[test]
    fn random_sort_shuffles_files_by_seed_and_keeps_folders_first() {
        let sorted = |key| {
            let mut entries: Vec<FileItem> = (0..50).map(|i| make_file(&format!("{i:02}"), "", 0, 0)).collect();
            entries.insert(10, make_dir("b_dir"));
            entries.push(make_dir("a_dir"));
            sort_entries(&mut entries, key, SortOrder::Ascending);
            entries.into_iter().map(|e| e.name).collect::<Vec<_>>()
        };
        let (first, second) = (SortKey::random(), SortKey::random());
        assert_ne!(first, second);
        assert_eq!(sorted(first), sorted(first));
        assert_ne!(sorted(first), sorted(second));
        assert_ne!(sorted(first), sorted(SortKey::Name));
        assert_eq!(sorted(first)[..2], ["a_dir", "b_dir"]);
    }

    #[test]
    fn random_sort_is_saved_without_its_seed() {
        let saved = sort_to_string(SortKey::random(), SortOrder::Ascending);
        assert_eq!(saved, "r+");
        assert!(matches!(sort_from_string(&saved), Some((SortKey::Random { .. }, SortOrder::Ascending))));
    }

    #[test]
    fn sort_empty_slice() {
        let mut entries: Vec<FileItem> = vec![];
        sort_entries(&mut entries, SortKey::Name, SortOrder::Ascending);
        assert!(entries.is_empty());
    }
}

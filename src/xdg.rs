//! XDG Base Directory lookups for Linux and other freedesktop systems.
//! <https://specifications.freedesktop.org/basedir-spec/latest/>

use std::ffi::OsStr;
use std::path::PathBuf;

/// `$HOME`, if set to an absolute path.
pub fn home_dir() -> Option<PathBuf> {
    absolute_dir(std::env::var_os("HOME").as_deref())
}

/// `$XDG_CONFIG_HOME`, defaulting to `~/.config`.
pub fn config_home() -> Option<PathBuf> {
    absolute_dir(std::env::var_os("XDG_CONFIG_HOME").as_deref())
        .or_else(|| home_dir().map(|h| h.join(".config")))
}

/// `$XDG_DATA_HOME`, defaulting to `~/.local/share`.
pub fn data_home() -> Option<PathBuf> {
    absolute_dir(std::env::var_os("XDG_DATA_HOME").as_deref())
        .or_else(|| home_dir().map(|h| h.join(".local/share")))
}

/// `$XDG_CONFIG_DIRS`, defaulting to `/etc/xdg`.
pub fn config_dirs() -> Vec<PathBuf> {
    dir_list(std::env::var_os("XDG_CONFIG_DIRS").as_deref(), "/etc/xdg")
}

/// `$XDG_DATA_DIRS`, defaulting to `/usr/local/share:/usr/share`.
pub fn data_dirs() -> Vec<PathBuf> {
    dir_list(
        std::env::var_os("XDG_DATA_DIRS").as_deref(),
        "/usr/local/share:/usr/share",
    )
}

/// The spec requires relative paths in these variables to be ignored.
fn absolute_dir(value: Option<&OsStr>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|p| p.is_absolute())
}

/// An unset or empty list variable means the default; relative entries are dropped.
fn dir_list(value: Option<&OsStr>, default: &str) -> Vec<PathBuf> {
    let value = value.filter(|v| !v.is_empty()).unwrap_or(OsStr::new(default));
    std::env::split_paths(value)
        .filter(|p| p.is_absolute())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_dir_ignores_relative_and_unset() {
        assert_eq!(absolute_dir(None), None);
        assert_eq!(absolute_dir(Some(OsStr::new("relative/dir"))), None);
        assert_eq!(absolute_dir(Some(OsStr::new(""))), None);
        assert_eq!(
            absolute_dir(Some(OsStr::new("/home/u/.cfg"))),
            Some(PathBuf::from("/home/u/.cfg"))
        );
    }

    #[test]
    fn dir_list_defaults_when_unset_or_empty() {
        let expected = vec![PathBuf::from("/usr/local/share"), PathBuf::from("/usr/share")];
        assert_eq!(dir_list(None, "/usr/local/share:/usr/share"), expected);
        assert_eq!(dir_list(Some(OsStr::new("")), "/usr/local/share:/usr/share"), expected);
    }

    #[test]
    fn dir_list_drops_relative_entries() {
        assert_eq!(
            dir_list(Some(OsStr::new("/a:rel:/b")), "/default"),
            vec![PathBuf::from("/a"), PathBuf::from("/b")]
        );
    }
}

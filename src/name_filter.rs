//! What the filter input matches: a part of the name, or a glob once the text
//! contains `*` or `?`.

use regex::{Regex, RegexBuilder};

pub enum NameFilter {
    All,
    /// Lowercased text to find anywhere in the name.
    Contains(String),
    Glob {
        regex: Regex,
        /// The pattern has a `/` or a `**` (which can match one): match the
        /// whole relative path of a recursive search result, not just its
        /// file name.
        whole_path: bool,
    },
}

impl NameFilter {
    pub fn new(text: &str) -> Self {
        if text.is_empty() {
            return Self::All;
        }
        if text.contains(['*', '?']) {
            let mut pattern = String::from("^(?:");
            push_glob(text, true, &mut pattern);
            pattern.push_str(")$");
            // Only fails for a pattern too large to compile
            if let Ok(regex) = RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .dot_matches_new_line(true)
                .build()
            {
                return Self::Glob { regex, whole_path: text.contains('/') || text.contains("**") };
            }
        }
        Self::Contains(text.to_lowercase())
    }

    /// `name` is a file name, or a path relative to the search root with `/`
    /// between its components.
    pub fn matches(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Contains(text) => name.to_lowercase().contains(text),
            Self::Glob { regex, whole_path: true } => regex.is_match(name),
            Self::Glob { regex, whole_path: false } => {
                regex.is_match(name.rsplit('/').next().unwrap_or(name))
            }
        }
    }
}

/// Append `glob` to `out` as a regex. `at_start`: it begins a path component,
/// where `**/` means any number of whole folders. Any other `**` is any text,
/// `/` included.
///
/// Translated here because globset matches bytes: its `?` is a third of a
/// Japanese character, and it ignores case for ASCII only.
fn push_glob(glob: &str, mut at_start: bool, out: &mut String) {
    let mut rest = glob;
    while let Some(c) = rest.chars().next() {
        if at_start && let Some(after) = rest.strip_prefix("**/") {
            out.push_str("(?:[^/]+/)*");
            rest = after;
            continue;
        }
        if c == '{'
            && let Some((choices, after)) = rest[1..].split_once('}')
            && choices.contains(',')
        {
            out.push_str("(?:");
            for (i, choice) in choices.split(',').enumerate() {
                if i > 0 {
                    out.push('|');
                }
                push_glob(choice, at_start, out);
            }
            out.push(')');
            rest = after;
            at_start = false;
            continue;
        }
        match c {
            '*' => {
                out.push_str(if rest.starts_with("**") { ".*" } else { "[^/]*" });
                rest = rest.trim_start_matches('*');
            }
            '?' => {
                out.push_str("[^/]");
                rest = &rest[1..];
            }
            _ => {
                let (literal, after) = rest.split_at(c.len_utf8());
                out.push_str(&regex::escape(literal));
                rest = after;
            }
        }
        at_start = c == '/';
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(filter: &str, name: &str) -> bool {
        NameFilter::new(filter).matches(name)
    }

    #[test]
    fn text_without_wildcards_is_a_substring() {
        assert!(matches("", "a.txt"));
        assert!(matches("TXT", "sub/a.txt"));
        assert!(matches("sub/a", "sub/a.txt"));
        assert!(matches("{a,b}", "x{a,b}.txt"));
        assert!(!matches("a.t", "a_txt"));
    }

    #[test]
    fn glob_without_slash_matches_the_file_name_at_any_depth() {
        assert!(matches("*.zip", "a.zip"));
        assert!(matches("*.zip", "x/y/A.ZIP"));
        assert!(!matches("*.zip", "a.zip.txt"));
        assert!(!matches("*.zip", "x.zip/a.txt"));
        assert!(!matches("*.zip", "azip"));
        assert!(!matches("sub*", "sub/a.zip"));
        assert!(matches("**.zip", "x/a.zip"));
        assert!(matches("**", "x/a.zip"));
    }

    #[test]
    fn glob_with_slash_matches_the_whole_path() {
        assert!(matches("xx/*.zip", "xx/a.zip"));
        assert!(!matches("xx/*.zip", "xx/y/a.zip"));
        assert!(!matches("xx/*.zip", "w/xx/a.zip"));
        assert!(matches("**/xx/*.zip", "xx/a.zip"));
        assert!(matches("**/xx/*.zip", "v/w/xx/a.zip"));
        assert!(!matches("**/xx/*.zip", "wxx/a.zip"));
        assert!(matches("xx/**", "xx/y/a.zip"));
        assert!(!matches("xx/**", "xxx/a.zip"));
        assert!(!matches("xx?a.zip*", "xx/a.zip"));
        // In a plain listing names have no folders
        assert!(matches("**/*.zip", "a.zip"));
    }

    #[test]
    fn double_star_next_to_text_crosses_folders() {
        for name in ["a/b-fill/c.wav", "a/b/c-fill.wav", "Fill.wav", "fill/x/y.wav"] {
            assert!(matches("**fill**.wav", name), "{name}");
        }
        assert!(!matches("**fill**.wav", "a/fill/c.txt"));
        assert!(!matches("**fill**.wav", "a/b/c.wav"));
        // Anchored at the search root without the first `**`
        assert!(matches("fill**.wav", "fill-a/b.wav"));
        assert!(!matches("fill**.wav", "a/fill.wav"));
        assert!(matches("xx/a**/b.zip", "xx/a1/c/b.zip"));
        assert!(!matches("xx/a*/b.zip", "xx/a1/c/b.zip"));
    }

    #[test]
    fn star_then_double_star_needs_one_folder_or_more() {
        let filter = NameFilter::new("xx/*/**/zz/*.zip");
        assert!(filter.matches("xx/a/zz/f.zip"));
        assert!(filter.matches("xx/a/b/c/zz/f.zip"));
        assert!(!filter.matches("xx/zz/f.zip"));
        assert!(!filter.matches("xx/a/zz/b/f.zip"));
    }

    #[test]
    fn braces_are_choices_and_brackets_are_literal() {
        assert!(matches("*.{zip,7z}", "a.7z"));
        assert!(!matches("*.{zip,7z}", "a.rar"));
        assert!(matches("{xx,**/yy}/*.zip", "a/b/yy/f.zip"));
        assert!(matches("[2024]*.zip", "[2024] a.zip"));
        assert!(!matches("[2024]*.zip", "2.zip"));
        // Not a choice: no comma, or not closed (yet)
        assert!(matches("*{1}.zip", "a{1}.zip"));
        assert!(matches("*.{zip,7", "a.{zip,7"));
        assert!(!matches("*.{zip,7", "a.zip"));
    }

    #[test]
    fn wildcards_count_characters_and_ignore_case_beyond_ascii() {
        assert!(matches("資?.zip", "資料.zip"));
        assert!(!matches("資?.zip", "資.zip"));
        assert!(!matches("資?.zip", "資料集.zip"));
        assert!(matches("É*", "été.txt"));
        assert!(matches("*.txt", "a\nb.txt"));
    }

    #[test]
    fn pattern_too_large_to_compile_does_not_panic() {
        assert!(!matches(&"?".repeat(1_000_000), "a"));
    }
}

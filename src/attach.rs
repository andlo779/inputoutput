//! `@path` mentions: files named in a message are sent along with it.
//!
//! A mention is an `@` at the start of a word followed by a path:
//! `explain @src/main.rs`, `@~/notes.txt`, `@"my notes.txt"`. The text is
//! sent as typed, with each file's contents added below it. `a@b.com` is
//! not a mention (the `@` isn't at the start of a word).

use std::fs;
use std::path::{Path, PathBuf};

/// Largest file that can be attached.
pub const MAX_BYTES: u64 = 1_000_000;

/// Most suggestions offered by path completion.
const MAX_SUGGESTIONS: usize = 200;

/// A file that was read for a message.
#[derive(Debug, PartialEq, Eq)]
pub struct Attached {
    /// The path as written in the message.
    pub path: String,
    pub lines: usize,
    pub bytes: usize,
}

impl Attached {
    /// e.g. `src/main.rs (120 lines, 3.4 KB)`
    pub fn summary(&self) -> String {
        let lines = if self.lines == 1 { "line" } else { "lines" };
        format!(
            "{} ({} {lines}, {})",
            self.path,
            self.lines,
            size(self.bytes)
        )
    }
}

/// The message with the mentioned files added, and the files.
/// `base` is the folder relative paths start from; `home` replaces `~`.
/// `Err` explains why a file can't be attached.
pub fn expand(
    text: &str,
    base: &Path,
    home: Option<&Path>,
) -> Result<(String, Vec<Attached>), String> {
    let mut out = text.to_string();
    let mut files = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for mention in mentions(text) {
        let mention = mention?;
        let (written, path) = resolve(&mention, base, home)?;
        let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let content = read_text(&written, &path)?;
        let fence = "`".repeat(longest_backtick_run(&content).max(2) + 1);
        out.push_str(&format!("\n\nFile: {written}\n{fence}\n{content}"));
        if !content.is_empty() && !content.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&fence);
        files.push(Attached {
            path: written,
            lines: content.lines().count(),
            bytes: content.len(),
        });
    }
    Ok((out, files))
}

/// One `@` mention: the path text, and whether it was in quotes.
#[derive(Debug, PartialEq, Eq)]
struct Mention {
    path: String,
    quoted: bool,
}

/// The mentions in `text`, in order. A quote that isn't closed is an error.
fn mentions(text: &str) -> Vec<Result<Mention, String>> {
    let mut found = Vec::new();
    let mut prev: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let at_word_start = prev.is_none_or(char::is_whitespace);
        prev = Some(c);
        if c != '@' || !at_word_start {
            continue;
        }
        let rest = &text[i + 1..];
        if let Some(quoted) = rest.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                found.push(Err(format!("@{rest}: the closing \" is missing")));
                break;
            };
            let path = &quoted[..end];
            if !path.is_empty() {
                found.push(Ok(Mention {
                    path: path.to_string(),
                    quoted: true,
                }));
            }
            skip(&mut chars, i + 1 + 1 + end + 1, &mut prev);
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let path = &rest[..end];
            if !path.is_empty() {
                found.push(Ok(Mention {
                    path: path.to_string(),
                    quoted: false,
                }));
            }
            skip(&mut chars, i + 1 + end, &mut prev);
        }
    }
    found
}

/// Advance `chars` to byte position `to`, keeping `prev` up to date.
fn skip(
    chars: &mut std::iter::Peekable<std::str::CharIndices>,
    to: usize,
    prev: &mut Option<char>,
) {
    while let Some((_, c)) = chars.next_if(|(j, _)| *j < to) {
        *prev = Some(c);
    }
}

/// The file a mention points to, and the path as it is shown. Punctuation
/// after an unquoted path (`@main.rs,`) is dropped if the file exists
/// without it.
fn resolve(m: &Mention, base: &Path, home: Option<&Path>) -> Result<(String, PathBuf), String> {
    let mut written = m.path.as_str();
    loop {
        let path = full_path(written, base, home);
        if path.exists() {
            return Ok((written.to_string(), path));
        }
        let shorter = written.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '\'', '"']);
        if m.quoted || shorter == written || shorter.is_empty() {
            return Err(format!("@{}: no such file", m.path));
        }
        written = shorter;
    }
}

/// A path as typed: `~` and `~/…` are in `home`, relative paths start at
/// `base`.
pub fn full_path(written: &str, base: &Path, home: Option<&Path>) -> PathBuf {
    if let (Some(home), Some(rest)) = (home, written.strip_prefix('~')) {
        if rest.is_empty() {
            return home.to_path_buf();
        }
        if let Some(rest) = rest.strip_prefix('/') {
            return home.join(rest);
        }
    }
    base.join(written)
}

fn read_text(written: &str, path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| format!("@{written}: {e}"))?;
    if meta.is_dir() {
        return Err(format!("@{written} is a folder, not a file"));
    }
    if meta.len() > MAX_BYTES {
        return Err(format!(
            "@{written} is too large ({}; the limit is 1 MB)",
            size(meta.len() as usize)
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("@{written}: {e}"))?;
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(text),
        _ => Err(format!("@{written} is not a text file")),
    }
}

fn longest_backtick_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    longest
}

/// `999 bytes`, `3.4 KB`, `1.2 MB`
fn size(bytes: usize) -> String {
    match bytes {
        0..1000 => format!("{bytes} bytes"),
        1000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1000.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
    }
}

/// Completion for a path typed after `@` (without the `@`, maybe starting
/// with `"`). Returns full replacements for `typed`; folders end in `/`.
/// Paths with spaces are put in quotes (left open for folders, so typing
/// can go on).
pub fn complete_path(typed: &str, base: &Path, home: Option<&Path>) -> Vec<String> {
    let quoted = typed.starts_with('"');
    let typed = typed.trim_start_matches('"');
    let (dir_part, name_prefix) = match typed.rfind('/') {
        Some(i) => typed.split_at(i + 1),
        None => ("", typed),
    };
    let dir = if dir_part.is_empty() {
        base.to_path_buf()
    } else {
        full_path(dir_part, base, home)
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, bool)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            // Hidden files only when asked for.
            if name.starts_with('.') && !name_prefix.starts_with('.') {
                return None;
            }
            if !name.starts_with(name_prefix) {
                return None;
            }
            // Follows symlinks, so a link to a folder counts as a folder.
            let is_dir = e.path().is_dir();
            Some((name, is_dir))
        })
        .collect();
    found.sort();
    found.truncate(MAX_SUGGESTIONS);
    found
        .into_iter()
        .map(|(name, is_dir)| {
            let path = format!("{dir_part}{name}{}", if is_dir { "/" } else { "" });
            if quoted || path.contains(' ') {
                let close = if is_dir { "" } else { "\"" };
                format!("\"{path}{close}")
            } else {
                path
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(path: &str, quoted: bool) -> Result<Mention, String> {
        Ok(Mention {
            path: path.into(),
            quoted,
        })
    }

    #[test]
    fn finds_mentions_at_word_starts() {
        assert_eq!(
            mentions("explain @src/main.rs and @\"my file.txt\" please"),
            [m("src/main.rs", false), m("my file.txt", true)]
        );
        assert_eq!(mentions("@a\n@b"), [m("a", false), m("b", false)]);
        // Not mentions: inside a word, a lone @, an empty quote.
        assert!(mentions("mail a@b.com, @ alone, @\"\"").is_empty());
        assert_eq!(
            mentions("@\"open"),
            [Err("@\"open: the closing \" is missing".into())]
        );
        // After a quoted mention, the next word starts fresh.
        assert_eq!(mentions("@\"a b\" @c"), [m("a b", true), m("c", false)]);
    }

    fn setup() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        fs::write(dir.path().join("my notes.txt"), "line 1\nline 2").unwrap();
        fs::write(dir.path().join("ticks.md"), "```\ncode\n```\n").unwrap();
        fs::write(dir.path().join("bin"), [0u8, 159, 146, 150]).unwrap();
        fs::write(dir.path().join(".hidden"), "x").unwrap();
        dir
    }

    #[test]
    fn adds_files_below_the_text() {
        let dir = setup();
        let (text, files) =
            expand("look at @src/a.rs, and @\"my notes.txt\"", dir.path(), None).unwrap();
        assert_eq!(
            text,
            "look at @src/a.rs, and @\"my notes.txt\"\n\n\
             File: src/a.rs\n```\nfn a() {}\n```\n\n\
             File: my notes.txt\n```\nline 1\nline 2\n```"
        );
        assert_eq!(files[0].summary(), "src/a.rs (1 line, 10 bytes)");
        assert_eq!(files[1].summary(), "my notes.txt (2 lines, 13 bytes)");
    }

    #[test]
    fn text_without_mentions_is_unchanged() {
        let dir = setup();
        let (text, files) = expand("mail me at a@b.com", dir.path(), None).unwrap();
        assert_eq!(text, "mail me at a@b.com");
        assert!(files.is_empty());
    }

    #[test]
    fn fence_is_longer_than_backticks_in_the_file() {
        let dir = setup();
        let (text, _) = expand("@ticks.md", dir.path(), None).unwrap();
        assert!(text.ends_with("````\n```\ncode\n```\n````"), "{text}");
    }

    #[test]
    fn same_file_twice_is_added_once() {
        let dir = setup();
        let (text, files) = expand("@src/a.rs @./src/a.rs", dir.path(), None).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(text.matches("File:").count(), 1);
    }

    #[test]
    fn tilde_is_the_home_folder() {
        let dir = setup();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let (_, files) = expand("@~/src/a.rs", elsewhere.path(), Some(dir.path())).unwrap();
        assert_eq!(files[0].path, "~/src/a.rs");
    }

    #[test]
    fn explains_files_that_cant_be_attached() {
        let dir = setup();
        let err = |text: &str| expand(text, dir.path(), None).unwrap_err();
        assert_eq!(err("see @nope.rs"), "@nope.rs: no such file");
        assert_eq!(err("@src"), "@src is a folder, not a file");
        assert_eq!(err("@bin"), "@bin is not a text file");
        // Quoted paths are taken exactly.
        assert_eq!(err("@\"src/a.rs,\""), "@src/a.rs,: no such file");
        let big = dir.path().join("big.txt");
        fs::write(&big, "x".repeat(2_500_000)).unwrap();
        assert_eq!(
            err("@big.txt"),
            "@big.txt is too large (2.5 MB; the limit is 1 MB)"
        );
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(size(999), "999 bytes");
        assert_eq!(size(3400), "3.4 KB");
        assert_eq!(size(1_200_000), "1.2 MB");
    }

    #[test]
    fn completes_paths() {
        let dir = setup();
        let c = |typed: &str| complete_path(typed, dir.path(), Some(dir.path()));
        assert_eq!(c("s"), ["src/"]);
        assert_eq!(c("src/"), ["src/a.rs"]);
        assert_eq!(c("~/src/a"), ["~/src/a.rs"]);
        assert_eq!(c("my"), ["\"my notes.txt\""]);
        assert_eq!(c("\"t"), ["\"ticks.md\""]);
        assert_eq!(c("."), [".hidden"]);
        assert!(!c("").contains(&".hidden".to_string()));
        assert_eq!(c("").len(), 4);
        assert!(c("nope/x").is_empty());
    }
}

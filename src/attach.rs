//! `@path` mentions: files named in a message are sent along with it.
//!
//! A mention is an `@` at the start of a word followed by a path:
//! `explain @src/main.rs`, `@~/notes.txt`, `@"my notes.txt"`. The text is
//! sent as typed, with each file's contents added below it. `a@b.com` is
//! not a mention (the `@` isn't at the start of a word).
//!
//! Images (PNG, JPEG, GIF, WebP, recognised by their first bytes) go
//! along as images for models that can see (OpenAI `image_url` parts);
//! the text keeps only the mention.

use std::fs;
use std::path::{Path, PathBuf};

use crate::clipboard::base64;

/// Largest text file that can be attached.
pub const MAX_BYTES: u64 = 1_000_000;
/// Largest image (OpenAI's limit; base64 makes it a third larger).
pub const MAX_IMAGE_BYTES: u64 = 20_000_000;

/// Most suggestions offered by path completion.
const MAX_SUGGESTIONS: usize = 200;

/// A file that was read for a message.
#[derive(Debug, PartialEq, Eq)]
pub struct Attached {
    /// The path as written in the message.
    pub path: String,
    pub bytes: usize,
    pub kind: Kind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    Text {
        lines: usize,
    },
    /// The format's name, e.g. `PNG`.
    Image(&'static str),
    /// The output of the last `!command` (`@output`).
    Output {
        command: String,
        lines: usize,
    },
}

/// The output of the user's last `!command`, for `@output`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub command: String,
    /// How it ended, e.g. "exit 0".
    pub ending: String,
    /// The output, as the model gets it.
    pub text: String,
}

/// The mention for the last command's output.
pub const OUTPUT_MENTION: &str = "output";

impl Attached {
    /// e.g. `src/main.rs (120 lines, 3.4 KB)`, `cat.png (PNG image, 1.2 MB)`
    pub fn summary(&self) -> String {
        let lines = |n: usize| match n {
            1 => "1 line".to_string(),
            n => format!("{n} lines"),
        };
        let size = size(self.bytes as u64);
        match &self.kind {
            Kind::Text { lines: n } => format!("{} ({}, {size})", self.path, lines(*n)),
            Kind::Image(format) => format!("{} ({format} image, {size})", self.path),
            Kind::Output { command, lines: n } => {
                format!("output of {command} ({}, {size})", lines(*n))
            }
        }
    }
}

/// A message with what it mentions.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Expanded {
    /// The message with the text files' contents added below it.
    pub text: String,
    pub files: Vec<Attached>,
    /// The images, as `data:` URLs.
    pub images: Vec<String>,
}

/// The message with the mentioned files added, and the files.
/// `base` is the folder relative paths start from; `home` replaces `~`.
/// `@output` is `output`, the last command's output, if there is one
/// (`@./output` is a file). `Err` explains why a file can't be attached.
pub fn expand(
    text: &str,
    base: &Path,
    home: Option<&Path>,
    output: Option<&CommandOutput>,
) -> Result<Expanded, String> {
    let mut out = Expanded {
        text: text.to_string(),
        ..Expanded::default()
    };
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut output_added = false;
    for mention in mentions(text) {
        let mention = mention?;
        let means_output = !mention.quoted
            && mention.path.trim_end_matches(TRAILING_PUNCTUATION) == OUTPUT_MENTION;
        if let (true, Some(output)) = (means_output, output) {
            if !output_added {
                output_added = true;
                out.text.push_str(&format!(
                    "\n\nOutput of `{}` ({}):\n{}",
                    output.command,
                    output.ending,
                    fenced(&output.text)
                ));
                out.files.push(Attached {
                    path: format!("@{OUTPUT_MENTION}"),
                    bytes: output.text.len(),
                    kind: Kind::Output {
                        command: output.command.clone(),
                        lines: output.text.lines().count(),
                    },
                });
            }
            continue;
        }
        let (written, path) = match resolve(&mention, base, home) {
            Err(_) if means_output => {
                return Err(format!(
                    "@{OUTPUT_MENTION}: no command output yet (run one first, e.g. !git status)"
                ));
            }
            resolved => resolved?,
        };
        let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        match read(&written, &path)? {
            Content::Image {
                format,
                mime,
                bytes,
            } => {
                out.images
                    .push(format!("data:{mime};base64,{}", base64(&bytes)));
                out.files.push(Attached {
                    path: written,
                    bytes: bytes.len(),
                    kind: Kind::Image(format),
                });
            }
            Content::Text(content) => {
                let fence = "`".repeat(longest_backtick_run(&content).max(2) + 1);
                out.text
                    .push_str(&format!("\n\nFile: {written}\n{fence}\n{content}"));
                if !content.is_empty() && !content.ends_with('\n') {
                    out.text.push('\n');
                }
                out.text.push_str(&fence);
                out.files.push(Attached {
                    path: written,
                    bytes: content.len(),
                    kind: Kind::Text {
                        lines: content.lines().count(),
                    },
                });
            }
        }
    }
    Ok(out)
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

/// Punctuation that can follow a mention: `@main.rs,`.
const TRAILING_PUNCTUATION: [char; 9] = ['.', ',', ';', ':', '!', '?', ')', '\'', '"'];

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
        let shorter = written.trim_end_matches(TRAILING_PUNCTUATION);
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

/// A file's contents, as it is sent.
enum Content {
    Text(String),
    Image {
        format: &'static str,
        mime: &'static str,
        bytes: Vec<u8>,
    },
}

fn read(written: &str, path: &Path) -> Result<Content, String> {
    let meta = fs::metadata(path).map_err(|e| format!("@{written}: {e}"))?;
    if meta.is_dir() {
        return Err(format!("@{written} is a folder, not a file"));
    }
    let too_large = |limit| {
        format!(
            "@{written} is too large ({}; the limit is {limit})",
            size(meta.len())
        )
    };
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(too_large("1 MB, or 20 MB for an image"));
    }
    let bytes = fs::read(path).map_err(|e| format!("@{written}: {e}"))?;
    if let Some((format, mime)) = image_format(&bytes) {
        return Ok(Content::Image {
            format,
            mime,
            bytes,
        });
    }
    if meta.len() > MAX_BYTES {
        return Err(too_large("1 MB"));
    }
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(Content::Text(text)),
        _ if other_image(path) => Err(format!(
            "@{written}: this image format can't be sent (PNG, JPEG, GIF and WebP can)"
        )),
        _ => Err(format!("@{written} is not a text file")),
    }
}

/// The image format (name, media type) of a file starting with `bytes`,
/// if it is one models accept.
fn image_format(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("PNG", "image/png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("JPEG", "image/jpeg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("GIF", "image/gif"))
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some(("WebP", "image/webp"))
    } else {
        None
    }
}

/// Named like an image in a format models don't accept (e.g. a photo
/// from a phone in HEIC).
fn other_image(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["heic", "heif", "avif", "bmp", "tif", "tiff", "ico", "jxl"]
            .contains(&e.to_ascii_lowercase().as_str())
    })
}

/// `content` in a Markdown code fence longer than any backtick run in it.
pub fn fenced(content: &str) -> String {
    let fence = "`".repeat(longest_backtick_run(content).max(2) + 1);
    let newline = if content.is_empty() || content.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{fence}\n{content}{newline}{fence}")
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
fn size(bytes: u64) -> String {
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
        let Expanded { text, files, .. } = expand(
            "look at @src/a.rs, and @\"my notes.txt\"",
            dir.path(),
            None,
            None,
        )
        .unwrap();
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
    fn output_is_the_last_commands_output() {
        let dir = setup();
        let output = CommandOutput {
            command: "git status --short".into(),
            ending: "exit 0".into(),
            text: "M src/a.rs\n".into(),
        };
        let Expanded { text, files, .. } = expand(
            "explain @output? and @output",
            dir.path(),
            None,
            Some(&output),
        )
        .unwrap();
        // Once, like a file mentioned twice.
        assert_eq!(
            text,
            "explain @output? and @output\n\nOutput of `git status --short` (exit 0):\n```\nM src/a.rs\n```"
        );
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].summary(),
            "output of git status --short (1 line, 11 bytes)"
        );

        // No command run yet.
        let err = expand("see @output", dir.path(), None, None).unwrap_err();
        assert!(err.contains("no command output yet"), "{err}");
        // A file named "output": @./output, or @output without a command.
        std::fs::write(dir.path().join("output"), "a file\n").unwrap();
        let Expanded { text, .. } = expand("@output", dir.path(), None, None).unwrap();
        assert!(text.ends_with("a file\n```"), "{text}");
        let Expanded { text, .. } = expand("@./output", dir.path(), None, Some(&output)).unwrap();
        assert!(text.ends_with("a file\n```"), "{text}");
    }

    #[test]
    fn text_without_mentions_is_unchanged() {
        let dir = setup();
        let Expanded { text, files, .. } =
            expand("mail me at a@b.com", dir.path(), None, None).unwrap();
        assert_eq!(text, "mail me at a@b.com");
        assert!(files.is_empty());
    }

    #[test]
    fn fence_is_longer_than_backticks_in_the_file() {
        let dir = setup();
        let Expanded { text, .. } = expand("@ticks.md", dir.path(), None, None).unwrap();
        assert!(text.ends_with("````\n```\ncode\n```\n````"), "{text}");
    }

    #[test]
    fn same_file_twice_is_added_once() {
        let dir = setup();
        let Expanded { text, files, .. } =
            expand("@src/a.rs @./src/a.rs", dir.path(), None, None).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(text.matches("File:").count(), 1);
    }

    #[test]
    fn tilde_is_the_home_folder() {
        let dir = setup();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let Expanded { files, .. } =
            expand("@~/src/a.rs", elsewhere.path(), Some(dir.path()), None).unwrap();
        assert_eq!(files[0].path, "~/src/a.rs");
    }

    #[test]
    fn explains_files_that_cant_be_attached() {
        let dir = setup();
        let err = |text: &str| expand(text, dir.path(), None, None).unwrap_err();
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
    fn images_go_along_as_images() {
        let dir = setup();
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        fs::write(dir.path().join("cat.png"), png).unwrap();
        // Recognised by the contents, not the name.
        fs::write(dir.path().join("photo"), b"\xFF\xD8\xFF\xE0rest").unwrap();
        let Expanded {
            text,
            files,
            images,
        } = expand(
            "what is in @cat.png and @photo? see @src/a.rs",
            dir.path(),
            None,
            None,
        )
        .unwrap();
        // The text keeps the mentions; only text files are added to it.
        assert!(
            text.starts_with("what is in @cat.png and @photo? see @src/a.rs\n\nFile: src/a.rs\n")
        );
        assert!(!text.contains("cat.png\n"), "{text}");
        assert_eq!(
            images,
            [
                format!("data:image/png;base64,{}", base64(png)),
                format!("data:image/jpeg;base64,{}", base64(b"\xFF\xD8\xFF\xE0rest")),
            ]
        );
        assert_eq!(files[0].summary(), "cat.png (PNG image, 16 bytes)");
        assert_eq!(files[1].summary(), "photo (JPEG image, 8 bytes)");
        assert_eq!(files[2].kind, Kind::Text { lines: 1 });
    }

    #[test]
    fn knows_the_image_formats_models_accept() {
        assert_eq!(image_format(b"GIF89a.."), Some(("GIF", "image/gif")));
        assert_eq!(
            image_format(b"RIFF\0\0\0\0WEBPVP8 "),
            Some(("WebP", "image/webp"))
        );
        assert_eq!(image_format(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(image_format(b"\x89PNG"), None);
        assert_eq!(image_format(b""), None);
    }

    #[test]
    fn explains_images_that_cant_be_sent() {
        let dir = setup();
        let err = |text: &str| expand(text, dir.path(), None, None).unwrap_err();
        fs::write(dir.path().join("IMG_1.HEIC"), b"\0\0\0\x18ftypheic").unwrap();
        assert_eq!(
            err("@IMG_1.HEIC"),
            "@IMG_1.HEIC: this image format can't be sent (PNG, JPEG, GIF and WebP can)"
        );
        // Larger than a text file may be, but fine for an image.
        let mut big = b"\x89PNG\r\n\x1a\n".to_vec();
        big.resize(2_000_000, 0);
        fs::write(dir.path().join("big.png"), &big).unwrap();
        assert_eq!(
            expand("@big.png", dir.path(), None, None)
                .unwrap()
                .images
                .len(),
            1
        );
        let huge = fs::File::create(dir.path().join("huge.png")).unwrap();
        huge.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        assert_eq!(
            err("@huge.png"),
            "@huge.png is too large (20.0 MB; the limit is 1 MB, or 20 MB for an image)"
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

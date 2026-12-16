//! `/save`: writing the conversation to a Markdown file.
//!
//! Without a file name, conversations go to the XDG data folder
//! (`$XDG_DATA_HOME/inputoutput/conversations`, by default
//! `~/.local/share/inputoutput/conversations`), on Linux and macOS alike,
//! like the config uses `~/.config`. The config folder is only for
//! settings.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jiff::ZonedDateTime;

use crate::client::{Message, Role};

/// The folder for conversations saved without a name.
pub fn conversations_dir(home: &Path, xdg_data_home: Option<&str>) -> PathBuf {
    crate::xdg::data_dir(home, xdg_data_home).join("conversations")
}

/// The text the user typed for a message (without attached files).
fn typed(m: &Message) -> &str {
    m.typed.as_deref().unwrap_or(&m.content)
}

/// A file name like `2026-12-16-1430-is-1001-prime.md`: when it was
/// saved and the start of the first message.
pub fn file_name(history: &[Message], now: &ZonedDateTime) -> String {
    let first = history
        .iter()
        .find(|m| m.role == Role::User)
        .map(typed)
        .unwrap_or_default();
    let mut slug = String::new();
    for word in first
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(6)
    {
        let word = word.to_lowercase();
        if !slug.is_empty() && slug.chars().count() + word.chars().count() >= 40 {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(&word);
    }
    if slug.is_empty() {
        slug.push_str("conversation");
    }
    format!("{}-{slug}.md", now.strftime("%Y-%m-%d-%H%M"))
}

/// `dir/name`, or `dir/name-2.md`, `-3`, … if that exists.
pub fn unused_path(dir: &Path, name: &str) -> PathBuf {
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut path = dir.join(name);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}.{ext}"));
        n += 1;
    }
    path
}

/// The conversation as Markdown: a title (the first message), when it was
/// saved, then each turn under "You" or the model's name.
pub fn markdown(history: &[Message], now: &ZonedDateTime) -> String {
    let first = history
        .iter()
        .find(|m| m.role == Role::User)
        .map(typed)
        .unwrap_or_default();
    let title = first
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Conversation");
    let title = if title.chars().count() > 70 {
        format!("{}…", title.chars().take(70).collect::<String>().trim_end())
    } else {
        title.trim().to_string()
    };
    let mut out = format!(
        "# {title}\n\n_Saved from inputoutput on {}._\n",
        now.strftime("%Y-%m-%d at %H:%M %Z")
    );
    for m in history {
        let (who, text) = match m.role {
            // A /compact summary: shown as such, without its
            // acknowledgement.
            Role::User if m.summary => (SUMMARY_HEADING, typed(m)),
            Role::Assistant if m.summary => continue,
            Role::User => ("You", typed(m)),
            // Tool rounds are how the answer came about, not part of the
            // conversation as the user sees it.
            Role::Assistant if m.content.trim().is_empty() && !m.tool_calls.is_empty() => continue,
            Role::Assistant => (
                m.model.as_deref().unwrap_or("Assistant"),
                m.content.as_str(),
            ),
            Role::System | Role::Tool => continue,
        };
        out.push_str(&format!("\n## {who}\n\n{}\n", text.trim_end()));
    }
    out
}

/// A turn read back from a saved conversation.
#[derive(Debug, PartialEq, Eq)]
pub enum Turn {
    /// A `/compact` summary of the earlier conversation.
    Summary(String),
    User(String),
    Reply {
        model: String,
        text: String,
    },
}

const SUMMARY_HEADING: &str = "Summary of the earlier conversation";

/// Read a conversation written by [`markdown`] back. `## You` starts a
/// message of the user; the next heading starts the reply and names the
/// model. In a reply or summary only `## You` starts the next turn, so
/// their own headings stay; headings in code blocks never count. `Err`
/// if the text has no messages.
pub fn parse(text: &str) -> Result<Vec<Turn>, String> {
    let mut turns: Vec<Turn> = Vec::new();
    // The open code fence (its character and length), if any.
    let mut fence: Option<(char, usize)> = None;
    for line in text.lines() {
        if let Some((ch, len)) = crate::markdown::fence(line.trim_start()) {
            match fence {
                None => fence = Some((ch, len)),
                Some((open, open_len)) if open == ch && len >= open_len => fence = None,
                Some(_) => {}
            }
        }
        let heading = fence
            .is_none()
            .then(|| line.strip_prefix("## "))
            .flatten()
            .map(str::trim);
        let turn = match (heading, turns.last()) {
            (Some("You"), _) => Some(Turn::User(String::new())),
            (Some(SUMMARY_HEADING), None) => Some(Turn::Summary(String::new())),
            (Some(model), Some(Turn::User(_))) => Some(Turn::Reply {
                model: model.to_string(),
                text: String::new(),
            }),
            _ => None,
        };
        if let Some(turn) = turn {
            turns.push(turn);
            continue;
        }
        // Text before the first heading is the title and the date.
        let (Turn::Summary(body) | Turn::User(body) | Turn::Reply { text: body, .. }) =
            match turns.last_mut() {
                Some(turn) => turn,
                None => continue,
            };
        body.push_str(line);
        body.push('\n');
    }
    for turn in &mut turns {
        let (Turn::Summary(body) | Turn::User(body) | Turn::Reply { text: body, .. }) = turn;
        *body = body.trim_matches('\n').trim_end().to_string();
    }
    if !turns.iter().any(|t| matches!(t, Turn::User(_))) {
        return Err("it doesn't look like a conversation saved with /save".into());
    }
    Ok(turns)
}

/// Markdown files in `dir`, the newest (last changed) first.
pub fn saved(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "md"))
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    // Same time: by name, which starts with the time saved.
    files.sort_by(|a, b| b.cmp(a));
    files.into_iter().map(|(_, p)| p).collect()
}

/// Write `text` to `path` so only its owner can read it (0600; a missing
/// folder is created as 0700), for the conversations folder.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    crate::xdg::private_file(path)?;
    fs::write(path, text)
}

/// `path` with the home folder shown as `~`.
pub fn shown(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(time: &str) -> ZonedDateTime {
        format!("{time}[Europe/Stockholm]").parse().unwrap()
    }

    fn user(text: &str) -> Message {
        Message::new(Role::User, text)
    }

    fn answer(model: &str, text: &str) -> Message {
        Message {
            model: Some(model.into()),
            ..Message::new(Role::Assistant, text)
        }
    }

    #[test]
    fn data_folder_follows_xdg() {
        let home = Path::new("/home/me");
        let want = |p: &str| PathBuf::from(p).join("inputoutput/conversations");
        assert_eq!(conversations_dir(home, None), want("/home/me/.local/share"));
        assert_eq!(conversations_dir(home, Some("/data")), want("/data"));
        // Relative or empty values are ignored, as the spec says.
        assert_eq!(
            conversations_dir(home, Some("rel")),
            want("/home/me/.local/share")
        );
        assert_eq!(
            conversations_dir(home, Some("")),
            want("/home/me/.local/share")
        );
    }

    #[test]
    fn file_names_have_time_and_topic() {
        let now = at("2026-12-16T14:30:05");
        let name = |text: &str| file_name(&[user(text)], &now);
        assert_eq!(name("Is 1001 prime?"), "2026-12-16-1430-is-1001-prime.md");
        assert_eq!(
            name("Översätt: god morgon!"),
            "2026-12-16-1430-översätt-god-morgon.md"
        );
        assert_eq!(
            name("one two three four five six seven eight"),
            "2026-12-16-1430-one-two-three-four-five-six.md"
        );
        assert_eq!(
            name("internationalization localization globalization"),
            "2026-12-16-1430-internationalization-localization.md"
        );
        assert_eq!(name("???"), "2026-12-16-1430-conversation.md");
        assert_eq!(file_name(&[], &now), "2026-12-16-1430-conversation.md");
    }

    #[test]
    fn existing_files_are_not_reused() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(unused_path(dir.path(), "a.md"), dir.path().join("a.md"));
        fs::write(dir.path().join("a.md"), "").unwrap();
        assert_eq!(unused_path(dir.path(), "a.md"), dir.path().join("a-2.md"));
        fs::write(dir.path().join("a-2.md"), "").unwrap();
        assert_eq!(unused_path(dir.path(), "a.md"), dir.path().join("a-3.md"));
    }

    #[test]
    fn conversation_as_markdown() {
        let with_file = Message {
            typed: Some("explain @a.rs".into()),
            ..user("explain @a.rs\n\nFile: a.rs\n```\nfn a() {}\n```")
        };
        let history = [
            user("Is 1001 prime?\nThanks"),
            answer("local", "No: 7 × 11 × 13.\n"),
            with_file,
            answer("cloud", "It defines `a`."),
        ];
        assert_eq!(
            markdown(&history, &at("2026-12-16T14:30:00")),
            "# Is 1001 prime?\n\n\
             _Saved from inputoutput on 2026-12-16 at 14:30 CET._\n\n\
             ## You\n\nIs 1001 prime?\nThanks\n\n\
             ## local\n\nNo: 7 × 11 × 13.\n\n\
             ## You\n\nexplain @a.rs\n\n\
             ## cloud\n\nIt defines `a`.\n"
        );
    }

    #[test]
    fn tool_rounds_are_not_saved() {
        let call = crate::client::ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: crate::client::FunctionCall {
                name: "get_current_datetime".into(),
                arguments: "{}".into(),
            },
        };
        let history = [
            user("What's the date?"),
            Message {
                tool_calls: vec![call],
                ..answer("local", "")
            },
            Message {
                tool_call_id: Some("c".into()),
                ..Message::new(Role::Tool, "{\"date\":\"2026-12-16\"}")
            },
            answer("local", "Today is 2026-12-16."),
        ];
        let text = markdown(&history, &at("2026-12-16T14:30:00"));
        assert!(
            text.ends_with("## You\n\nWhat's the date?\n\n## local\n\nToday is 2026-12-16.\n"),
            "{text}"
        );
        assert_eq!(text.matches("## local").count(), 1);
    }

    #[test]
    fn saved_conversations_read_back() {
        let summary = Message {
            summary: true,
            typed: Some("We talked about primes.".into()),
            ..user("Summary of our conversation so far …")
        };
        let ack = Message {
            summary: true,
            ..answer("local", "Thanks, I'll continue from this summary.")
        };
        // A reply with headings of its own, and "## You" in a code block.
        let reply = "## Steps\n\n1. Divide.\n\n```md\n## You\n```\n\n## Result\n\n17 × 59.";
        let history = [
            summary,
            ack,
            user("And 1003?\n\nShow the steps."),
            answer("cloud model", reply),
            user("Thanks"),
            answer("local", "You're welcome."),
        ];
        let text = markdown(&history, &at("2026-12-16T14:30:00"));
        assert_eq!(
            parse(&text).unwrap(),
            [
                Turn::Summary("We talked about primes.".into()),
                Turn::User("And 1003?\n\nShow the steps.".into()),
                Turn::Reply {
                    model: "cloud model".into(),
                    text: reply.into()
                },
                Turn::User("Thanks".into()),
                Turn::Reply {
                    model: "local".into(),
                    text: "You're welcome.".into()
                },
            ]
        );
    }

    #[test]
    fn other_files_are_not_conversations() {
        for text in ["", "# Shopping\n\n- milk\n", "## Notes\n\ntext\n"] {
            assert!(parse(text).is_err(), "{text:?}");
        }
        // A message whose reply is missing (e.g. a file cut short) loads.
        assert_eq!(
            parse("# Hi\n\n## You\n\nHi\n").unwrap(),
            [Turn::User("Hi".into())]
        );
    }

    #[test]
    fn saved_lists_markdown_files_newest_first() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = |name: &str, age: u64| {
            let path = dir.path().join(name);
            fs::write(&path, "").unwrap();
            let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
            path
        };
        let old = file("2026-12-01-0900-old.md", 3600);
        let new = file("2026-12-16-1430-new.md", 10);
        file("notes.txt", 0);
        fs::create_dir(dir.path().join("folder.md")).unwrap();
        assert_eq!(saved(dir.path()), [new, old]);
        assert!(saved(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn home_is_shown_as_tilde() {
        let home = Path::new("/home/me");
        assert_eq!(shown(Path::new("/home/me/x/a.md"), Some(home)), "~/x/a.md");
        assert_eq!(shown(Path::new("/tmp/a.md"), Some(home)), "/tmp/a.md");
    }
}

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
            Role::User if m.summary => ("Summary of the earlier conversation", typed(m)),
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

/// Write `text` to `path`, creating the conversations folder if needed.
pub fn write(path: &Path, text: &str, create_dir: bool) -> io::Result<()> {
    if create_dir && let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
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
    fn home_is_shown_as_tilde() {
        let home = Path::new("/home/me");
        assert_eq!(shown(Path::new("/home/me/x/a.md"), Some(home)), "~/x/a.md");
        assert_eq!(shown(Path::new("/tmp/a.md"), Some(home)), "/tmp/a.md");
    }
}

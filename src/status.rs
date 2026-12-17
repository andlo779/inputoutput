//! Program status for the terminal (OSC 7501): tell it whether a reply is
//! being written, has finished or failed, so it can show that e.g. in the
//! tab of each session. Terminals that don't know the sequence ignore it.
//!
//! Spec: <https://www.superlogical.com/rex/docs/build/program-status>

use crate::clipboard::base64;

/// The stable name the terminal knows us by.
const APP: &str = "inputoutput";
/// Longest `title` and `msg`, in bytes before encoding (from the spec).
const MAX_TITLE: usize = 192;
const MAX_MSG: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Waiting for the user, nothing in progress (e.g. after Ctrl+C).
    Idle,
    /// A reply is being written.
    Working,
    /// Finished: there is something to read.
    Done,
    /// The request failed.
    Error,
    /// The chat ended: remove the record.
    Clear,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Done => "done",
            State::Error => "error",
            State::Clear => "clear",
        }
    }
}

/// The escape sequence reporting `state`. Each report replaces the last
/// one completely, so the title (the model) goes along every time.
pub fn report(state: State, title: Option<&str>, msg: Option<&str>) -> String {
    let mut body = format!("state={}", state.name());
    if state != State::Clear {
        body.push_str(&format!(":app={APP}"));
        for (key, text, max) in [("title", title, MAX_TITLE), ("msg", msg, MAX_MSG)] {
            let text = text.map(|t| one_line(t, max)).unwrap_or_default();
            if !text.is_empty() {
                body.push_str(&format!(":{key}={}", base64(text.as_bytes())));
            }
        }
    }
    format!("\x1b]7501;{body}\x1b\\")
}

/// `text` as one line without control characters (the terminal would
/// discard the whole report), cut to at most `max` bytes.
fn one_line(text: &str, max: usize) -> String {
    let line = text
        .split(char::is_control)
        .filter(|part| !part.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    if line.len() <= max {
        return line;
    }
    let mut end = max - '…'.len_utf8();
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", line[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(seq: &str) -> Vec<(String, String)> {
        let body = seq
            .strip_prefix("\x1b]7501;")
            .and_then(|s| s.strip_suffix("\x1b\\"))
            .expect("an OSC 7501 sequence ended by ST");
        body.split(':')
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap();
                (key.to_string(), value.to_string())
            })
            .collect()
    }

    #[test]
    fn reports_state_app_title_and_message() {
        let seq = report(State::Working, Some("llama"), Some("Writing a reply"));
        assert_eq!(
            decode(&seq),
            [
                ("state", "working"),
                ("app", "inputoutput"),
                ("title", &base64(b"llama")[..]),
                ("msg", &base64(b"Writing a reply")[..]),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    #[test]
    fn every_state_has_its_name() {
        for (state, name) in [
            (State::Idle, "idle"),
            (State::Working, "working"),
            (State::Done, "done"),
            (State::Error, "error"),
        ] {
            assert!(report(state, None, None).starts_with(&format!("\x1b]7501;state={name}:")));
        }
        // Clear needs nothing else.
        assert_eq!(
            report(State::Clear, Some("x"), Some("y")),
            "\x1b]7501;state=clear\x1b\\"
        );
    }

    #[test]
    fn empty_text_is_left_out() {
        let seq = report(State::Done, Some(""), Some(" \n "));
        assert_eq!(decode(&seq).len(), 2, "{seq:?}");
    }

    #[test]
    fn text_becomes_one_line_without_control_characters() {
        assert_eq!(
            one_line("error: 404\n  not found\r\n", 100),
            "error: 404 not found"
        );
        assert_eq!(one_line("a\x1b[31mb\tc", 100), "a [31mb c");
    }

    #[test]
    fn long_text_is_cut_at_a_character() {
        let long = "ö".repeat(200);
        let cut = one_line(&long, MAX_TITLE);
        assert!(cut.len() <= MAX_TITLE, "{}", cut.len());
        assert!(cut.ends_with('…'));
        let seq = report(State::Error, Some(&long), Some(&"x".repeat(5000)));
        // The whole sequence stays within the spec's 4096 bytes.
        assert!(seq.len() <= 4096, "{}", seq.len());
    }
}

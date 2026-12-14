//! Reading user input: a reedline-based editor for terminals and a plain
//! line reader for piped input.
//!
//! Newline keys in the editor:
//! - Shift+Enter (terminals with the kitty keyboard protocol)
//! - Alt+Enter and Ctrl+J (every terminal)
//! - a line ending in `\` continues on the next line
//!
//! Pasted text (bracketed paste) is inserted as a whole and never submitted
//! halfway. Up/Down move between lines and, at the first/last line, recall
//! earlier inputs from this session.

use std::borrow::Cow;
use std::io::{self, BufRead, Write};

use reedline::{
    EditCommand, Emacs, FileBackedHistory, KeyCode, KeyModifiers, Keybindings, Prompt,
    PromptEditMode, PromptHistorySearch, PromptHistorySearchStatus, Reedline, ReedlineEvent,
    Signal, ValidationResult, Validator, default_emacs_keybindings,
};

/// Max number of inputs kept for Up/Down recall (in memory only).
const HISTORY_SIZE: usize = 500;

#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    /// Submitted text (may contain newlines).
    Text(String),
    /// Ctrl+C at the prompt: the line was discarded.
    Interrupted,
    /// Ctrl+D on an empty line, or end of input.
    Eof,
}

pub trait InputSource {
    /// Show `prompt` and read the next input. `out` is used by sources that
    /// print the prompt themselves.
    fn read(&mut self, prompt: &str, out: &mut dyn Write) -> io::Result<Input>;
}

/// Plain line reader (one line per input) for non-terminal input.
pub struct PlainInput<R>(pub R);

impl<R: BufRead> InputSource for PlainInput<R> {
    fn read(&mut self, prompt: &str, out: &mut dyn Write) -> io::Result<Input> {
        write!(out, "{prompt}")?;
        out.flush()?;
        let mut line = String::new();
        if self.0.read_line(&mut line)? == 0 {
            writeln!(out)?;
            return Ok(Input::Eof);
        }
        Ok(Input::Text(line.trim_end_matches(['\n', '\r']).to_string()))
    }
}

/// Interactive editor for terminals.
pub struct EditorInput {
    editor: Reedline,
}

impl EditorInput {
    pub fn new() -> io::Result<Self> {
        let history =
            FileBackedHistory::new(HISTORY_SIZE).map_err(|e| io::Error::other(e.to_string()))?;
        let editor = Reedline::create()
            .with_edit_mode(Box::new(Emacs::new(keybindings())))
            .with_validator(Box::new(BackslashContinuation))
            .with_history(Box::new(history))
            .use_bracketed_paste(true)
            .use_kitty_keyboard_enhancement(true);
        Ok(Self { editor })
    }
}

impl InputSource for EditorInput {
    fn read(&mut self, prompt: &str, _out: &mut dyn Write) -> io::Result<Input> {
        let prompt = ChatPrompt(prompt);
        match self.editor.read_line(&prompt)? {
            Signal::Success(text) => Ok(Input::Text(join_continuations(&text))),
            Signal::CtrlC(_) => Ok(Input::Interrupted),
            Signal::CtrlD => Ok(Input::Eof),
            // Signal is non-exhaustive; we bind no host commands, so treat
            // anything else as "nothing typed".
            _ => Ok(Input::Interrupted),
        }
    }
}

/// Emacs-style bindings plus newline keys. Alt+Enter and Shift+Enter
/// already insert a newline by default; Ctrl+J submits by default and is
/// remapped to insert a newline.
pub fn keybindings() -> Keybindings {
    let mut kb = default_emacs_keybindings();
    let newline = || ReedlineEvent::Edit(vec![EditCommand::InsertNewline]);
    kb.add_binding(KeyModifiers::SHIFT, KeyCode::Enter, newline());
    kb.add_binding(KeyModifiers::ALT, KeyCode::Enter, newline());
    kb.add_binding(KeyModifiers::CONTROL, KeyCode::Char('j'), newline());
    kb
}

/// A line ending in `\` is continued on the next line when Enter is pressed.
struct BackslashContinuation;

impl Validator for BackslashContinuation {
    fn validate(&self, line: &str) -> ValidationResult {
        if line.ends_with('\\') {
            ValidationResult::Incomplete
        } else {
            ValidationResult::Complete
        }
    }
}

/// Remove the `\` that was used to continue a line.
pub fn join_continuations(text: &str) -> String {
    text.replace("\\\r\n", "\n").replace("\\\n", "\n")
}

/// Prompt like `[gpt-4o-mini] ❯ `; continuation lines start with `… `.
struct ChatPrompt<'a>(&'a str);

impl Prompt for ChatPrompt<'_> {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        let left = self.0.trim_end().trim_end_matches('❯').trim_end();
        Cow::Owned(left.to_string())
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(" ❯ ")
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("… ")
    }

    fn render_prompt_history_search_indicator(&self, search: PromptHistorySearch) -> Cow<'_, str> {
        let prefix = match search.status {
            PromptHistorySearchStatus::Passing => "",
            PromptHistorySearchStatus::Failing => "failing ",
        };
        Cow::Owned(format!("({prefix}search: {}) ", search.term))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_input_reads_lines_and_eof() {
        let mut src = PlainInput("one\r\ntwo\n".as_bytes());
        let mut out = Vec::new();
        assert_eq!(src.read("> ", &mut out).unwrap(), Input::Text("one".into()));
        assert_eq!(src.read("> ", &mut out).unwrap(), Input::Text("two".into()));
        assert_eq!(src.read("> ", &mut out).unwrap(), Input::Eof);
        assert_eq!(String::from_utf8(out).unwrap(), "> > > \n");
    }

    #[test]
    fn backslash_at_line_end_continues() {
        let v = BackslashContinuation;
        assert!(matches!(
            v.validate("hello \\"),
            ValidationResult::Incomplete
        ));
        assert!(matches!(v.validate("a\\b"), ValidationResult::Complete));
        assert!(matches!(v.validate("done"), ValidationResult::Complete));
    }

    #[test]
    fn continuation_backslashes_are_removed() {
        assert_eq!(join_continuations("one\\\ntwo\\\nthree"), "one\ntwo\nthree");
        assert_eq!(join_continuations("a\\\r\nb"), "a\nb");
        assert_eq!(join_continuations("C:\\path\nnext"), "C:\\path\nnext");
    }

    #[test]
    fn newline_keys_insert_newline() {
        let kb = keybindings();
        let newline = ReedlineEvent::Edit(vec![EditCommand::InsertNewline]);
        for (m, c) in [
            (KeyModifiers::SHIFT, KeyCode::Enter),
            (KeyModifiers::ALT, KeyCode::Enter),
            (KeyModifiers::CONTROL, KeyCode::Char('j')),
        ] {
            assert_eq!(kb.find_binding(m, c), Some(newline.clone()), "{m:?} {c:?}");
        }
        // Plain Enter still submits.
        assert_ne!(
            kb.find_binding(KeyModifiers::NONE, KeyCode::Enter),
            Some(newline)
        );
    }

    #[test]
    fn prompt_renders_model_name() {
        let p = ChatPrompt("[gpt-4o-mini] ❯ ");
        assert_eq!(p.render_prompt_left(), "[gpt-4o-mini]");
        assert_eq!(p.render_prompt_indicator(PromptEditMode::Default), " ❯ ");
    }
}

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
//! earlier inputs (kept across sessions in a history file, unless turned
//! off). Tab completes slash commands, model
//! names and `@` file paths. Ctrl+X opens the model picker.

use std::borrow::Cow;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use reedline::{
    ColumnarMenu, Completer, CompletionResult, EditCommand, Emacs, FileBackedHistory, History,
    HistoryItem, KeyCode, KeyModifiers, Keybindings, MenuBuilder, Prompt, PromptEditMode,
    PromptHistorySearch, PromptHistorySearchStatus, Reedline, ReedlineEvent, ReedlineMenu,
    SearchDirection, SearchQuery, Signal, Span, Suggestion, ValidationResult, Validator,
    default_emacs_keybindings,
};

use crate::attach;
use crate::chat::COMMANDS;

#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    /// Submitted text (may contain newlines).
    Text(String),
    /// Ctrl+C at the prompt: the line was discarded.
    Interrupted,
    /// Ctrl+D on an empty line, or end of input.
    Eof,
    /// Ctrl+X: choose the model. The text typed so far stays in the
    /// editor for the next read.
    ChooseModel,
}

/// What reedline reports for Ctrl+X.
const CHOOSE_MODEL: &str = "choose-model";

pub trait InputSource {
    /// Show `prompt` and read the next input. `out` is used by sources that
    /// print the prompt themselves.
    fn read(&mut self, prompt: &str, out: &mut dyn Write) -> io::Result<Input>;

    /// Model names offered by Tab completion (if the source supports it).
    fn set_model_names(&mut self, _names: &[String]) {}

    /// Keep the input history in `file` from now on, or only in memory
    /// (`None`). For sources with a history.
    fn set_history_file(&mut self, _file: Option<PathBuf>) -> io::Result<()> {
        Ok(())
    }

    /// Forget the input history, also the one stored in the file.
    fn clear_history(&mut self) -> io::Result<()> {
        Ok(())
    }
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
    model_names: Arc<Mutex<Vec<String>>>,
    /// Where the input history is kept; `None`: in memory only.
    history_file: Option<PathBuf>,
    /// How many inputs the history keeps (the oldest go first).
    history_size: usize,
}

/// An input history of `size` entries kept in `file` (created
/// owner-only), or in memory.
fn new_history(file: Option<&Path>, size: usize) -> io::Result<FileBackedHistory> {
    let history = match file {
        Some(file) => {
            crate::xdg::private_file(file)?;
            FileBackedHistory::with_file(size, file.to_path_buf())
        }
        None => FileBackedHistory::new(size),
    };
    history.map_err(|e| io::Error::other(e.to_string()))
}

impl EditorInput {
    /// `history_file`: where to keep the input history across sessions;
    /// `None` keeps it in memory for this session only. `history_size`:
    /// how many inputs it keeps.
    pub fn new(history_file: Option<PathBuf>, history_size: usize) -> io::Result<Self> {
        let history = new_history(history_file.as_deref(), history_size)?;
        let model_names = Arc::new(Mutex::new(Vec::new()));
        let completer = CommandCompleter {
            model_names: Arc::clone(&model_names),
        };
        let menu = ColumnarMenu::default().with_name(COMPLETION_MENU);
        let editor = Reedline::create()
            .with_edit_mode(Box::new(Emacs::new(keybindings())))
            .with_completer(Box::new(completer))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(menu)))
            .with_quick_completions(true)
            .with_partial_completions(true)
            .with_validator(Box::new(BackslashContinuation))
            .with_history(Box::new(history))
            .use_bracketed_paste(true)
            .use_kitty_keyboard_enhancement(true);
        Ok(Self {
            editor,
            model_names,
            history_file,
            history_size,
        })
    }

    /// The inputs in the history, oldest first.
    fn entries(&self) -> Vec<String> {
        self.editor
            .history()
            .search(SearchQuery::everything(SearchDirection::Forward, None))
            .map(|items| items.into_iter().map(|i| i.command_line).collect())
            .unwrap_or_default()
    }
}

impl InputSource for EditorInput {
    fn read(&mut self, prompt: &str, _out: &mut dyn Write) -> io::Result<Input> {
        let prompt = ChatPrompt(prompt);
        match self.editor.read_line(&prompt)? {
            Signal::Success(text) => Ok(Input::Text(join_continuations(&text))),
            Signal::CtrlC(_) => Ok(Input::Interrupted),
            Signal::CtrlD => Ok(Input::Eof),
            Signal::HostCommand(command) if command == CHOOSE_MODEL => Ok(Input::ChooseModel),
            // Signal is non-exhaustive, and Ctrl+X is our only host command,
            // so treat anything else as "nothing typed".
            _ => Ok(Input::Interrupted),
        }
    }

    fn set_model_names(&mut self, names: &[String]) {
        if let Ok(mut current) = self.model_names.lock() {
            names.clone_into(&mut current);
        }
    }

    fn set_history_file(&mut self, file: Option<PathBuf>) -> io::Result<()> {
        if file == self.history_file {
            return Ok(());
        }
        let mut history = new_history(file.as_deref(), self.history_size)?;
        if file.is_none() {
            // Session-only from now on: Up still finds what's there.
            for entry in self.entries() {
                history
                    .save(HistoryItem::from_command_line(entry))
                    .map_err(|e| io::Error::other(e.to_string()))?;
            }
        }
        let editor = std::mem::replace(&mut self.editor, Reedline::create());
        self.editor = editor.with_history(Box::new(history));
        self.history_file = file;
        Ok(())
    }

    fn clear_history(&mut self) -> io::Result<()> {
        // Removes the file too; it's created again (owner-only) so later
        // inputs don't land in a file with default permissions.
        let cleared = self.editor.history_mut().clear();
        if let Err(e) = cleared {
            let missing = self.history_file.as_ref().is_some_and(|f| !f.exists());
            if !missing {
                return Err(io::Error::other(e.to_string()));
            }
        }
        if let Some(file) = &self.history_file {
            crate::xdg::private_file(file)?;
        }
        Ok(())
    }
}

const COMPLETION_MENU: &str = "completion_menu";

/// Tab completion for slash commands and, after commands that take one,
/// model names.
struct CommandCompleter {
    model_names: Arc<Mutex<Vec<String>>>,
}

impl Completer for CommandCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let names = self
            .model_names
            .lock()
            .map(|n| n.clone())
            .unwrap_or_default();
        CompletionResult::fresh(suggest(line, pos, &names))
    }
}

/// Suggestions for the text before the cursor (`line[..pos]`). Paths after
/// `@` start from the current folder.
pub fn suggest(line: &str, pos: usize, model_names: &[String]) -> Vec<Suggestion> {
    let base = std::env::current_dir().unwrap_or_default();
    suggest_in(line, pos, model_names, &base, dirs::home_dir().as_deref())
}

fn suggest_in(
    line: &str,
    pos: usize,
    model_names: &[String],
    base: &Path,
    home: Option<&Path>,
) -> Vec<Suggestion> {
    let Some(before) = line.get(..pos) else {
        return Vec::new();
    };
    if let Some((start, typed)) = mention_at_cursor(before) {
        return attach::complete_path(typed, base, home)
            .into_iter()
            .map(|value| Suggestion {
                // Go on typing after a file, not after a folder.
                append_whitespace: !value.ends_with('/'),
                value,
                span: Span::new(start, pos),
                ..Suggestion::default()
            })
            .collect();
    }
    if !before.starts_with('/') || before.contains('\n') {
        return Vec::new();
    }
    let suggestion =
        |value: &str, description: Option<&str>, start: usize, space: bool| Suggestion {
            value: value.to_string(),
            description: description.map(str::to_string),
            span: Span::new(start, pos),
            append_whitespace: space,
            ..Suggestion::default()
        };

    match before.split_once(' ') {
        // Still typing the command name.
        None => COMMANDS
            .iter()
            .filter(|c| c.name.starts_with(before))
            .map(|c| suggestion(c.name, Some(c.description), 0, c.takes_model))
            .collect(),
        // Typing the argument: complete model names (which may contain
        // spaces, so the whole rest of the line is the prefix).
        Some((command, rest)) => {
            if !COMMANDS.iter().any(|c| c.name == command && c.takes_model) {
                return Vec::new();
            }
            let typed = rest.trim_start();
            let start = pos - typed.len();
            let typed_lower = typed.to_lowercase();
            model_names
                .iter()
                .filter(|n| n.to_lowercase().starts_with(&typed_lower))
                .map(|n| suggestion(n, None, start, false))
                .collect()
        }
    }
}

/// The `@` mention the cursor is in: where its path starts and the path
/// typed so far (maybe starting with `"`).
fn mention_at_cursor(before: &str) -> Option<(usize, &str)> {
    let at = before.rfind('@')?;
    let word_start = before[..at]
        .chars()
        .next_back()
        .is_none_or(char::is_whitespace);
    let typed = &before[at + 1..];
    let one_path = match typed.strip_prefix('"') {
        Some(quoted) => !quoted.contains('"'),
        None => !typed.contains(char::is_whitespace),
    };
    (word_start && one_path).then_some((at + 1, typed))
}

/// Emacs-style bindings plus newline keys. Alt+Enter and Shift+Enter
/// already insert a newline by default; Ctrl+J submits by default and is
/// remapped to insert a newline.
pub fn keybindings() -> Keybindings {
    let mut kb = default_emacs_keybindings();
    kb.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu(COMPLETION_MENU.to_string()),
            ReedlineEvent::MenuNext,
        ]),
    );
    kb.add_binding(
        KeyModifiers::SHIFT,
        KeyCode::BackTab,
        ReedlineEvent::MenuPrevious,
    );
    // Ctrl+X opens the model picker. A key reedline leaves unused, that
    // works in every terminal without setup.
    kb.add_binding(
        KeyModifiers::CONTROL,
        KeyCode::Char('x'),
        ReedlineEvent::ExecuteHostCommand(CHOOSE_MODEL.to_string()),
    );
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

    fn values(s: Vec<Suggestion>) -> Vec<(String, usize, usize, bool)> {
        s.into_iter()
            .map(|s| (s.value, s.span.start, s.span.end, s.append_whitespace))
            .collect()
    }

    fn names() -> Vec<String> {
        ["llama3.1", "Local Qwen", "local-big", "gpt-4o-mini"]
            .map(String::from)
            .to_vec()
    }

    #[test]
    fn completes_command_names() {
        let s = |line: &str| values(suggest(line, line.len(), &names()));
        assert_eq!(s("/ed"), [("/edit-model".into(), 0, 3, true)]);
        assert_eq!(s("/cl"), [("/clear".into(), 0, 3, false)]);
        let all = s("/");
        assert_eq!(all.len(), COMMANDS.len());
        assert!(s("/zz").is_empty());
        assert!(s("hello").is_empty());
        assert!(s("").is_empty());
    }

    #[test]
    fn completes_model_names_after_model_commands() {
        let n = names();
        let s = |line: &str| values(suggest(line, line.len(), &n));
        assert_eq!(s("/edit-model ll"), [("llama3.1".into(), 12, 14, false)]);
        // Case-insensitive, and names with spaces.
        assert_eq!(
            s("/remove-model loc"),
            [
                ("Local Qwen".into(), 14, 17, false),
                ("local-big".into(), 14, 17, false)
            ]
        );
        assert_eq!(
            s("/edit-model Local Q"),
            [("Local Qwen".into(), 12, 19, false)]
        );
        // Extra spaces before the name are kept, only the name is replaced.
        assert_eq!(
            s("/edit-model   gp"),
            [("gpt-4o-mini".into(), 14, 16, false)]
        );
        assert_eq!(s("/edit-model ").len(), 4);
        // Commands without a model argument get nothing.
        assert!(s("/clear ll").is_empty());
        assert!(s("/add-model ll").is_empty());
    }

    #[test]
    fn completion_uses_text_before_cursor_only() {
        let line = "/edit-model llama3.1";
        // Cursor after "/ed".
        assert_eq!(
            values(suggest(line, 3, &names())),
            [("/edit-model".into(), 0, 3, true)]
        );
        // Position inside a multi-byte character is ignored safely.
        assert!(suggest("/é", 2, &names()).is_empty());
        assert!(suggest("/edit-model x\nmore", 19, &names()).is_empty());
    }

    #[test]
    fn completes_paths_after_at() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("my notes.txt"), "").unwrap();
        let s = |line: &str| values(suggest_in(line, line.len(), &[], dir.path(), None));
        assert_eq!(s("explain @s"), [("src/".into(), 9, 10, false)]);
        assert_eq!(s("explain @src/m"), [("src/main.rs".into(), 9, 14, true)]);
        assert_eq!(s("/help @my"), [("\"my notes.txt\"".into(), 7, 9, true)]);
        assert_eq!(s("@\"my n"), [("\"my notes.txt\"".into(), 1, 6, true)]);
        // Not in a mention: an email address, or past the path.
        assert!(s("a@s").is_empty());
        assert!(s("@src/main.rs and").is_empty());
        assert!(s("@\"my notes.txt\" a").is_empty());
    }

    /// Type `inputs` into the editor's history and write it to disk, as a
    /// submitted line does.
    fn submit(input: &mut EditorInput, inputs: &[&str]) {
        for line in inputs {
            let history = input.editor.history_mut();
            history.save(HistoryItem::from_command_line(*line)).unwrap();
            history.sync().unwrap();
        }
    }

    #[test]
    fn history_is_kept_across_sessions() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("state/inputoutput/history");
        let mut first = EditorInput::new(Some(file.clone()), 1000).unwrap();
        submit(&mut first, &["hello", "two\nlines"]);
        drop(first);

        let second = EditorInput::new(Some(file.clone()), 1000).unwrap();
        assert_eq!(second.entries(), ["hello", "two\nlines"]);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn history_keeps_the_newest_entries() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("history");
        let mut input = EditorInput::new(Some(file.clone()), 2).unwrap();
        submit(&mut input, &["one", "two", "three"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\nthree\n");
        drop(input);
        let input = EditorInput::new(Some(file), 2).unwrap();
        assert_eq!(input.entries(), ["two", "three"]);
    }

    #[test]
    fn history_can_be_switched_off_and_cleared() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("history");
        let mut input = EditorInput::new(Some(file.clone()), 1000).unwrap();
        submit(&mut input, &["kept"]);

        // Off: earlier inputs stay for Up, new ones don't reach the file.
        input.set_history_file(None).unwrap();
        submit(&mut input, &["not on disk"]);
        assert_eq!(input.entries(), ["kept", "not on disk"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept\n");

        // On again, then clear: memory and file are empty, the file stays
        // owner-only for later inputs.
        input.set_history_file(Some(file.clone())).unwrap();
        input.clear_history().unwrap();
        assert!(input.entries().is_empty());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
        submit(&mut input, &["after"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after\n");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn ctrl_x_opens_the_model_picker() {
        let kb = keybindings();
        assert_eq!(
            kb.find_binding(KeyModifiers::CONTROL, KeyCode::Char('x')),
            Some(ReedlineEvent::ExecuteHostCommand(CHOOSE_MODEL.into()))
        );
        // Nothing else changed: reedline's own keys keep their meaning.
        let defaults = reedline::default_emacs_keybindings();
        assert_eq!(
            defaults.find_binding(KeyModifiers::CONTROL, KeyCode::Char('x')),
            None,
            "Ctrl+X was free"
        );
        for c in ['m', 'o', 'w', 'k'] {
            for m in [KeyModifiers::ALT, KeyModifiers::CONTROL] {
                assert_eq!(
                    kb.find_binding(m, KeyCode::Char(c)),
                    defaults.find_binding(m, KeyCode::Char(c)),
                    "{m:?}+{c}"
                );
            }
        }
    }

    #[test]
    fn tab_opens_completion_menu() {
        let kb = keybindings();
        assert_eq!(
            kb.find_binding(KeyModifiers::NONE, KeyCode::Tab),
            Some(ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu(COMPLETION_MENU.to_string()),
                ReedlineEvent::MenuNext,
            ]))
        );
    }
}

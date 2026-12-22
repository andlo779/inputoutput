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
//! names and `@` file paths. Ctrl+X opens the model picker. Ctrl+O (and
//! `/edit`) opens the input in the user's editor.

use std::borrow::Cow;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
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
    /// Ctrl+O: write the message in the user's editor, starting with the
    /// text typed so far (it stays in the input line).
    EditMessage,
}

/// What reedline reports for Ctrl+X.
const CHOOSE_MODEL: &str = "choose-model";
/// What reedline reports for Ctrl+O.
const EDIT_MESSAGE: &str = "edit-message";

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

    /// Let the user write a message in `editor` (a command for `sh`),
    /// starting from `initial`, or from the input line if `None`; what
    /// they wrote waits in the input line for the next read and is
    /// returned. Only in a terminal.
    fn edit(&mut self, _initial: Option<&str>, _editor: &str) -> io::Result<String> {
        Err(io::Error::other(crate::chat::NeedsTerminal))
    }

    /// Let the user edit `initial` in `editor` and return the result,
    /// without touching the input line (e.g. for `/instructions`). Only in
    /// a terminal.
    fn edit_text(&mut self, _initial: &str, _editor: &str) -> io::Result<String> {
        Err(io::Error::other(crate::chat::NeedsTerminal))
    }
}

/// Editors offered when the user's editor isn't known.
const KNOWN_EDITORS: [&str; 7] = ["vi", "vim", "nvim", "nano", "emacs", "micro", "hx"];

/// The user's editor from the environment, as git reads it: `$VISUAL`,
/// else `$EDITOR`. `None` if neither is set.
pub fn env_editor() -> Option<String> {
    let var = |name| std::env::var(name).ok();
    first_set([var("VISUAL"), var("EDITOR")])
}

/// The first value that is set and not blank.
fn first_set(values: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
}

/// The known editors that are installed, to choose from.
pub fn installed_editors() -> Vec<&'static str> {
    KNOWN_EDITORS
        .into_iter()
        .filter(|name| installed(name))
        .collect()
}

/// Whether `program` is an executable file in a folder on `$PATH`.
fn installed(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        std::fs::metadata(dir.join(program))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// `editor` run by `sh` with the arguments added later after it, so
/// values with options (`code --wait`) work.
fn shell_command(editor: &str) -> Command {
    let mut command = Command::new("sh");
    command.arg("-c").arg(format!("{editor} \"$@\"")).arg("sh");
    // The chat reports how to resume itself; the editor mustn't replace
    // that with its own command (OSC 7577).
    command.env_remove(crate::resume::TOKEN_VAR);
    command
}

/// Write `initial` to `file`, open it in `name` (the editor command) and
/// return what is in it afterwards (without trailing white space). An
/// editor that fails (e.g. vim's `:cq`) changes nothing.
fn edit_file(file: &Path, initial: &str, name: &str) -> io::Result<String> {
    crate::xdg::private_file(file)?;
    std::fs::write(file, initial)?;
    let status = shell_command(name)
        .arg(file)
        .status()
        .map_err(|e| io::Error::other(format!("could not start the editor ({name}): {e}")))?;
    // `sh` exits with 127 when it can't find the program.
    if status.code() == Some(127) {
        return Err(io::Error::other(format!(
            "could not find the editor \"{name}\". Set the one you use in your \
             shell, e.g. export EDITOR=nano (or vim, nvim, \"code --wait\"), or \
             change \"editor\" in the config"
        )));
    }
    if !status.success() {
        return Err(io::Error::other(format!(
            "the editor ({name}) quit with an error, so nothing changed"
        )));
    }
    let text = std::fs::read_to_string(file)?;
    Ok(text.trim_end().to_string())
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
    /// Where messages are written with the editor (`/edit`, Ctrl+O).
    message_file: Option<PathBuf>,
}

impl Drop for EditorInput {
    fn drop(&mut self) {
        if let Some(file) = &self.message_file {
            let _ = std::fs::remove_file(file);
        }
    }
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
        // Created (owner-only) when first used.
        let message_file = crate::xdg::message_file();
        Ok(Self {
            editor,
            model_names,
            history_file,
            history_size,
            message_file,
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
            Signal::HostCommand(command) if command == EDIT_MESSAGE => Ok(Input::EditMessage),
            // Signal is non-exhaustive, and those are our only host
            // commands, so treat anything else as "nothing typed".
            _ => Ok(Input::Interrupted),
        }
    }

    fn edit(&mut self, initial: Option<&str>, editor: &str) -> io::Result<String> {
        let Some(file) = &self.message_file else {
            return Err(io::Error::other(
                "no folder for the message file (no home folder found)",
            ));
        };
        let initial = initial.map_or_else(
            || self.editor.current_buffer_contents().to_string(),
            str::to_string,
        );
        let text = edit_file(file, &initial, editor)?;
        self.editor
            .run_edit_commands(&[EditCommand::Clear, EditCommand::InsertString(text.clone())]);
        Ok(text)
    }

    fn edit_text(&mut self, initial: &str, editor: &str) -> io::Result<String> {
        let Some(file) = &self.message_file else {
            return Err(io::Error::other(
                "no folder for the message file (no home folder found)",
            ));
        };
        edit_file(file, initial, editor)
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
        // `@output`: the last command's output.
        let output = (!typed.is_empty() && attach::OUTPUT_MENTION.starts_with(typed))
            .then(|| attach::OUTPUT_MENTION.to_string());
        return output
            .into_iter()
            .chain(
                attach::complete_path(typed, base, home)
                    .into_iter()
                    .filter(|p| p != attach::OUTPUT_MENTION),
            )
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
            .map(|c| {
                // A space after commands whose argument Tab completes.
                let space = c.takes_model || c.name == "/help";
                suggestion(c.name, Some(c.description), 0, space)
            })
            .collect(),
        // Typing the argument: complete model names (which may contain
        // spaces, so the whole rest of the line is the prefix).
        // `/help TOPIC`: command names and the extra topics.
        Some(("/help", rest)) => {
            let typed = rest.trim_start();
            let start = pos - typed.len();
            crate::chat::help_topics()
                .filter(|t| t.starts_with(typed))
                .map(|t| suggestion(t, None, start, false))
                .collect()
        }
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
    // Ctrl+O is reedline's own key for "open the input in an editor"; it
    // goes through the app, which knows (or asks) the user's editor.
    kb.add_binding(
        KeyModifiers::CONTROL,
        KeyCode::Char('o'),
        ReedlineEvent::ExecuteHostCommand(EDIT_MESSAGE.to_string()),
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
    fn the_editor_is_chosen_like_git_does() {
        let some = |v: &str| Some(v.to_string());
        assert_eq!(
            first_set([some("code --wait"), some("nano")]),
            some("code --wait")
        );
        assert_eq!(first_set([None, some("nvim")]), some("nvim"));
        assert_eq!(first_set([some(" "), some("nvim")]), some("nvim"));
        assert_eq!(first_set([None, None]), None);
        assert!(installed("sh"));
        assert!(!installed("no-such-editor-here"));
        let found = installed_editors();
        assert!(found.iter().all(|e| KNOWN_EDITORS.contains(e)), "{found:?}");
    }

    #[test]
    fn editing_a_message_in_a_file() {
        let dir = tempfile::TempDir::new().unwrap();
        // In a folder that doesn't exist yet, like the state folder.
        let file = dir.path().join("state/message.md");
        // An "editor" that adds a line, with options before the file.
        let appender = r#"sh -c 'printf "\nmore\n\n" >> "$1"' sh"#;
        let text = edit_file(&file, "start", appender).unwrap();
        assert_eq!(text, "start\nmore");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // An editor that fails (vim's :cq) or doesn't exist changes nothing.
        let failing = edit_file(&file, "x", "false").unwrap_err();
        assert!(
            failing.to_string().contains("quit with an error"),
            "{failing}"
        );
        let missing = edit_file(&file, "x", "no-such-editor-here")
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("could not find the editor \"no-such-editor-here\"")
                && missing.contains("export EDITOR="),
            "{missing}"
        );
    }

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
        assert_eq!(s("/edit-"), [("/edit-model".into(), 0, 6, true)]);
        assert_eq!(
            s("/ed"),
            [
                ("/edit".into(), 0, 3, false),
                ("/edit-model".into(), 0, 3, true)
            ]
        );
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
    fn completes_help_topics() {
        let s = |line: &str| values(suggest(line, line.len(), &names()));
        assert_eq!(s("/hel"), [("/help".into(), 0, 4, true)]);
        assert_eq!(
            s("/help ed"),
            [
                ("edit".into(), 6, 8, false),
                ("edit-model".into(), 6, 8, false)
            ]
        );
        assert_eq!(s("/help sho"), [("shortcuts".into(), 6, 9, false)]);
        assert!(s("/help k").is_empty());
        assert_eq!(s("/help ").len(), COMMANDS.len() + 3);
    }

    #[test]
    fn completion_uses_text_before_cursor_only() {
        let line = "/edit-model llama3.1";
        // Cursor after "/edit-".
        assert_eq!(
            values(suggest(line, 6, &names())),
            [("/edit-model".into(), 0, 6, true)]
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
        // The last command's output, before files.
        std::fs::write(dir.path().join("out.txt"), "").unwrap();
        assert_eq!(
            s("see @ou"),
            [
                ("output".into(), 5, 7, true),
                ("out.txt".into(), 5, 7, true)
            ]
        );
        // A file named "output" isn't offered twice.
        std::fs::write(dir.path().join("output"), "").unwrap();
        assert_eq!(s("@outp"), [("output".into(), 1, 5, true)]);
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
        // Ctrl+O keeps its meaning (reedline's "open in editor"), through
        // the app so it uses the same editor as /edit.
        assert_eq!(
            defaults.find_binding(KeyModifiers::CONTROL, KeyCode::Char('o')),
            Some(ReedlineEvent::OpenEditor)
        );
        assert_eq!(
            kb.find_binding(KeyModifiers::CONTROL, KeyCode::Char('o')),
            Some(ReedlineEvent::ExecuteHostCommand(EDIT_MESSAGE.into()))
        );
        for c in ['m', 'w', 'k'] {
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

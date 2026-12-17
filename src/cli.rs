//! Command-line arguments. Kept by hand: there are only a few.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Which conversation the chat starts with.
#[derive(Debug, PartialEq, Eq, Default)]
pub enum Start {
    /// A new one.
    #[default]
    New,
    /// The newest saved one (`-c`).
    Latest,
    /// This saved one (`--resume FILE`, what the terminal runs to bring
    /// the chat back).
    File(PathBuf),
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Start the chat, or answer `question` and exit (one-shot mode).
    Run {
        question: Option<String>,
        /// Use this model for this run only (`-m NAME`).
        model: Option<String>,
        /// The conversation the chat starts with.
        start: Start,
    },
    Help,
    Version,
    /// Print the completion script for a shell (`--completions SHELL`).
    Completions(Shell),
    /// Print the configured model names, one per line, for completion
    /// scripts (`--model-names`, not in the help).
    ModelNames,
}

/// A shell with completions.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

/// Exit code for wrong usage (as most command-line tools use).
pub const USAGE_ERROR: u8 = 2;

/// Parse the arguments after the program name. `Err` is a message for the
/// user. `--help` and `--version` win over anything else, like in most tools.
///
/// Words that aren't options form the question; `--` ends the options, so
/// `inputoutput -- -1 explained` asks about "-1 explained".
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Action, String> {
    let mut version = false;
    let mut problem = None;
    let mut model = None;
    let mut start = Start::New;
    let mut words: Vec<String> = Vec::new();
    let mut only_words = false;
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str().map(str::to_string) else {
            problem.get_or_insert(format!(
                "argument '{}' is not valid UTF-8",
                arg.to_string_lossy()
            ));
            continue;
        };
        if only_words {
            words.push(arg);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(Action::Help),
            "--model-names" => return Ok(Action::ModelNames),
            "--completions" => match args.next().as_ref().and_then(|a| a.to_str()) {
                Some("bash") => return Ok(Action::Completions(Shell::Bash)),
                Some("zsh") => return Ok(Action::Completions(Shell::Zsh)),
                Some("fish") => return Ok(Action::Completions(Shell::Fish)),
                _ => {
                    problem.get_or_insert(
                        "option '--completions' needs a shell: bash, zsh or fish".into(),
                    );
                }
            },
            "-V" | "--version" => version = true,
            "--" => only_words = true,
            "-c" | "--continue" => start = Start::Latest,
            "--resume" => match args.next().and_then(|a| a.into_string().ok()) {
                Some(file) if !file.is_empty() => start = Start::File(file.into()),
                _ => {
                    problem.get_or_insert("option '--resume' needs a file".into());
                }
            },
            "-m" | "--model" => {
                // An option can't be the value: `-m -V` lacks a name.
                let value = args
                    .next_if(|a| a.to_str().is_some_and(|v| !v.starts_with('-')))
                    .and_then(|a| a.into_string().ok());
                match value {
                    Some(name) if !name.trim().is_empty() => model = Some(name),
                    _ => {
                        problem.get_or_insert(format!("option '{arg}' needs a model name"));
                    }
                }
            }
            other if other.starts_with("--model=") => {
                let name = &other["--model=".len()..];
                if name.trim().is_empty() {
                    problem.get_or_insert("option '--model' needs a model name".into());
                } else {
                    model = Some(name.to_string());
                }
            }
            // A lone "-" is a word, not an option.
            other if other.starts_with('-') && other.len() > 1 => {
                problem.get_or_insert(format!("unknown option '{other}'"));
            }
            _ => words.push(arg),
        }
    }
    if version {
        return Ok(Action::Version);
    }
    if let Some(problem) = problem {
        return Err(problem);
    }
    let question = if words.is_empty() {
        None
    } else {
        let joined = words.join(" ");
        if joined.trim().is_empty() {
            return Err("the question is empty".into());
        }
        Some(joined)
    };
    if question.is_some() {
        let option = match start {
            Start::New => None,
            Start::Latest => Some("--continue"),
            Start::File(_) => Some("--resume"),
        };
        if let Some(option) = option {
            return Err(format!(
                "{option} starts the chat; it can't be used with a question"
            ));
        }
    }
    Ok(Action::Run {
        question,
        model,
        start,
    })
}

pub fn version() -> String {
    format!("inputoutput {}", env!("CARGO_PKG_VERSION"))
}

/// The `--help` text. `config_path` is where the config is (or will be).
pub fn help(config_path: Option<&Path>) -> String {
    let config = match config_path {
        Some(path) => path.display().to_string(),
        None => "~/.config/inputoutput/config.jsonc".into(),
    };
    format!(
        "\
{version}
A terminal chat client for OpenAI-compatible AI models.

Usage: inputoutput [OPTIONS] [QUESTION...]

Without a question, the chat starts. With a question, the answer is
printed and the program exits; text piped in is added below the question:
  inputoutput \"What is a monad?\"
  git diff | inputoutput \"Write a commit message for this\"

Options:
  -m, --model <NAME>  Use this model (a name from the config) for this run
  -c, --continue      Continue the last saved conversation (from /save)
      --resume <FILE> Continue this saved conversation
  -h, --help          Show this help and exit
  -V, --version       Show the version and exit
      --completions <SHELL>
                      Print the completion script for bash, zsh or fish

Config file: {config}

Inside the chat, type /help for commands and keys.",
        version = version()
    )
}

/// Message for wrong usage, printed to stderr.
pub fn usage_error(problem: &str) -> String {
    format!(
        "error: {problem}\n\nUsage: inputoutput [OPTIONS] [QUESTION...]\nTry 'inputoutput --help' for more information."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Action, String> {
        parse(args.iter().map(OsString::from))
    }

    fn run(question: Option<&str>, model: Option<&str>) -> Result<Action, String> {
        Ok(Action::Run {
            question: question.map(str::to_string),
            model: model.map(str::to_string),
            start: Start::New,
        })
    }

    #[test]
    fn continue_starts_the_chat_with_the_last_save() {
        let resumed = |model: Option<&str>| {
            Ok(Action::Run {
                question: None,
                model: model.map(str::to_string),
                start: Start::Latest,
            })
        };
        assert_eq!(parse_strs(&["-c"]), resumed(None));
        assert_eq!(parse_strs(&["--continue", "-m", "x"]), resumed(Some("x")));
        assert_eq!(
            parse_strs(&["-c", "and then?"]),
            Err("--continue starts the chat; it can't be used with a question".into())
        );
    }

    #[test]
    fn resume_starts_the_chat_with_a_file() {
        assert_eq!(
            parse_strs(&["--resume", "/c/a b.md", "-m", "x"]),
            Ok(Action::Run {
                question: None,
                model: Some("x".into()),
                start: Start::File("/c/a b.md".into()),
            })
        );
        assert_eq!(
            parse_strs(&["--resume"]),
            Err("option '--resume' needs a file".into())
        );
        assert_eq!(
            parse_strs(&["--resume", "a.md", "why?"]),
            Err("--resume starts the chat; it can't be used with a question".into())
        );
    }

    #[test]
    fn prints_completions_and_model_names() {
        assert_eq!(
            parse_strs(&["--completions", "zsh"]),
            Ok(Action::Completions(Shell::Zsh))
        );
        assert_eq!(
            parse_strs(&["--completions", "fish"]),
            Ok(Action::Completions(Shell::Fish))
        );
        assert_eq!(
            parse_strs(&["--completions", "bash"]),
            Ok(Action::Completions(Shell::Bash))
        );
        for args in [&["--completions"][..], &["--completions", "tcsh"]] {
            assert_eq!(
                parse_strs(args),
                Err("option '--completions' needs a shell: bash, zsh or fish".into())
            );
        }
        assert_eq!(parse_strs(&["--model-names"]), Ok(Action::ModelNames));
        // Not in the help: only completion scripts use it.
        assert!(!help(None).contains("--model-names"));
        assert!(help(None).contains("--completions <SHELL>"));
    }

    #[test]
    fn parses_the_options() {
        assert_eq!(parse_strs(&[]), run(None, None));
        assert_eq!(parse_strs(&["--help"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["-h"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["--version"]), Ok(Action::Version));
        assert_eq!(parse_strs(&["-V"]), Ok(Action::Version));
        assert_eq!(parse_strs(&["-m", "local"]), run(None, Some("local")));
        assert_eq!(
            parse_strs(&["--model", "my model"]),
            run(None, Some("my model"))
        );
        assert_eq!(parse_strs(&["--model=local"]), run(None, Some("local")));
    }

    #[test]
    fn words_form_the_question() {
        assert_eq!(
            parse_strs(&["What is rust?"]),
            run(Some("What is rust?"), None)
        );
        assert_eq!(
            parse_strs(&["what", "is", "-m", "x", "rust"]),
            run(Some("what is rust"), Some("x"))
        );
        assert_eq!(
            parse_strs(&["--", "-1", "--help", "explained"]),
            run(Some("-1 --help explained"), None)
        );
        assert_eq!(parse_strs(&["-"]), run(Some("-"), None));
    }

    #[test]
    fn help_and_version_win_over_mistakes() {
        assert_eq!(parse_strs(&["--bogus", "-h"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["-V", "-h"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["x", "--version"]), Ok(Action::Version));
        assert_eq!(
            parse_strs(&["-m"]).unwrap_err(),
            "option '-m' needs a model name"
        );
        assert_eq!(parse_strs(&["-m", "-V"]), Ok(Action::Version));
    }

    #[test]
    fn reports_the_first_problem() {
        assert_eq!(
            parse_strs(&["--bogus"]),
            Err("unknown option '--bogus'".into())
        );
        assert_eq!(parse_strs(&["-v"]), Err("unknown option '-v'".into()));
        assert_eq!(
            parse_strs(&["--model=", "-x"]),
            Err("option '--model' needs a model name".into())
        );
        assert_eq!(parse_strs(&["  "]), Err("the question is empty".into()));
    }

    #[test]
    fn help_shows_version_usage_and_config_path() {
        let text = help(Some(Path::new("/home/me/.config/inputoutput/config.jsonc")));
        assert!(text.starts_with(&version()));
        assert!(text.contains("Config file: /home/me/.config/inputoutput/config.jsonc"));
        assert!(text.contains("-m, --model <NAME>"));
        assert!(text.contains("-c, --continue"));
        assert!(text.contains("git diff | inputoutput"));
        assert!(help(None).contains("~/.config/inputoutput/config.jsonc"));
    }

    #[test]
    fn version_uses_the_package_version() {
        assert_eq!(
            version(),
            format!("inputoutput {}", env!("CARGO_PKG_VERSION"))
        );
    }
}

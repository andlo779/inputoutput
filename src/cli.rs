//! Command-line arguments. Kept by hand: there are only a few.

use std::ffi::OsString;
use std::path::Path;

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Start the chat.
    Chat,
    Help,
    Version,
}

/// Exit code for wrong usage (as most command-line tools use).
pub const USAGE_ERROR: u8 = 2;

/// Parse the arguments after the program name. `Err` is a message for the
/// user. `--help` and `--version` win over anything else, like in most tools.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Action, String> {
    let mut action = Action::Chat;
    let mut problem = None;
    for arg in args {
        match arg.to_str() {
            Some("-h" | "--help") => return Ok(Action::Help),
            Some("-V" | "--version") => action = Action::Version,
            Some(other) if other.starts_with('-') => {
                problem.get_or_insert(format!("unknown option '{other}'"));
            }
            _ => {
                problem.get_or_insert(format!("unexpected argument '{}'", arg.to_string_lossy()));
            }
        }
    }
    match (action, problem) {
        (Action::Version, _) => Ok(Action::Version),
        (_, Some(problem)) => Err(problem),
        (action, None) => Ok(action),
    }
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

Usage: inputoutput [OPTIONS]

Options:
  -h, --help     Show this help and exit
  -V, --version  Show the version and exit

Config file: {config}

Inside the app, type /help for commands and keys.",
        version = version()
    )
}

/// Message for wrong usage, printed to stderr.
pub fn usage_error(problem: &str) -> String {
    format!(
        "error: {problem}\n\nUsage: inputoutput [OPTIONS]\nTry 'inputoutput --help' for more information."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Action, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_the_options() {
        assert_eq!(parse_strs(&[]), Ok(Action::Chat));
        assert_eq!(parse_strs(&["--help"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["-h"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["--version"]), Ok(Action::Version));
        assert_eq!(parse_strs(&["-V"]), Ok(Action::Version));
    }

    #[test]
    fn help_and_version_win_over_mistakes() {
        assert_eq!(parse_strs(&["--bogus", "-h"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["-V", "-h"]), Ok(Action::Help));
        assert_eq!(parse_strs(&["x", "--version"]), Ok(Action::Version));
    }

    #[test]
    fn reports_the_first_problem() {
        assert_eq!(
            parse_strs(&["--bogus"]),
            Err("unknown option '--bogus'".into())
        );
        assert_eq!(parse_strs(&["-v"]), Err("unknown option '-v'".into()));
        assert_eq!(
            parse_strs(&["hello", "--bogus"]),
            Err("unexpected argument 'hello'".into())
        );
    }

    #[test]
    fn help_shows_version_and_config_path() {
        let text = help(Some(Path::new("/home/me/.config/inputoutput/config.jsonc")));
        assert!(text.starts_with(&version()));
        assert!(text.contains("Config file: /home/me/.config/inputoutput/config.jsonc"));
        assert!(text.contains("-V, --version"));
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

//! Folders from the XDG Base Directory specification, used on Linux and
//! macOS alike (like the config's `~/.config`):
//!
//! - data the app creates (saved conversations): `$XDG_DATA_HOME`, by
//!   default `~/.local/share`
//! - state kept between runs (input history): `$XDG_STATE_HOME`, by default
//!   `~/.local/state`
//!
//! <https://specifications.freedesktop.org/basedir-spec/latest/>

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// `$var` if it is an absolute path (the spec says to ignore relative
/// ones), else `home/default`.
fn base(home: &Path, var: Option<&str>, default: &str) -> PathBuf {
    match var.filter(|d| Path::new(d).is_absolute()) {
        Some(dir) => PathBuf::from(dir),
        None => home.join(default),
    }
}

/// The app's folder for data it creates.
pub fn data_dir(home: &Path, xdg_data_home: Option<&str>) -> PathBuf {
    base(home, xdg_data_home, ".local/share").join("inputoutput")
}

/// The app's folder for state kept between runs.
pub fn state_dir(home: &Path, xdg_state_home: Option<&str>) -> PathBuf {
    base(home, xdg_state_home, ".local/state").join("inputoutput")
}

/// The input history file, from the environment. `None` without a home
/// folder.
pub fn history_file() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let state = std::env::var("XDG_STATE_HOME").ok();
    Some(state_dir(&home, state.as_deref()).join("history"))
}

/// The file a message is written in with the user's editor (`/edit`,
/// Ctrl+O): one per running app, in the state folder (owner-only), `.md`
/// so editors show Markdown. `None` without a home folder.
pub fn message_file() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let state = std::env::var("XDG_STATE_HOME").ok();
    Some(state_dir(&home, state.as_deref()).join(format!("message-{}.md", std::process::id())))
}

/// The folder for MCP servers' logs (what local servers write to
/// stderr), in the state folder. `None` without a home folder.
pub fn mcp_log_dir() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let state = std::env::var("XDG_STATE_HOME").ok();
    Some(state_dir(&home, state.as_deref()).join("mcp"))
}

/// Make sure `path` exists and only its owner can read it (0600); its
/// folder is created as 0700 if missing. For files that may hold anything
/// the user typed.
pub fn private_file(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.exists()
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    // Also for a file that existed with wider permissions.
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_follow_the_spec() {
        let home = Path::new("/home/me");
        assert_eq!(
            data_dir(home, None),
            Path::new("/home/me/.local/share/inputoutput")
        );
        assert_eq!(
            state_dir(home, None),
            Path::new("/home/me/.local/state/inputoutput")
        );
        assert_eq!(state_dir(home, Some("/s")), Path::new("/s/inputoutput"));
        // Relative or empty values are ignored.
        assert_eq!(
            state_dir(home, Some("rel")),
            Path::new("/home/me/.local/state/inputoutput")
        );
        assert_eq!(
            data_dir(home, Some("")),
            Path::new("/home/me/.local/share/inputoutput")
        );
    }

    #[test]
    fn private_files_are_owner_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("new/inputoutput/history");
        private_file(&file).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);

        // An existing file keeps its contents and loses wider permissions.
        fs::write(&file, "kept\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        private_file(&file).unwrap();
        assert_eq!(mode(&file), 0o600);
        assert_eq!(fs::read_to_string(&file).unwrap(), "kept\n");
    }
}

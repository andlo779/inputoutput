//! Program resume (OSC 7577): tell the terminal how to bring the chat back
//! after it restarts, i.e. `inputoutput --resume <conversation file>`.
//! Terminals that support it give each pane a secret token in
//! `OSC7577_TOKEN`; a report proves it knows the token with a hash, and
//! never contains it. The terminal decides whether to resume (Rex only
//! with a trust rule the user adds).
//!
//! Spec: <https://www.superlogical.com/rex/docs/build/program-resume>

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::clipboard::base64;

/// Where the terminal puts the token.
pub const TOKEN_VAR: &str = "OSC7577_TOKEN";
/// The resume command; a bare name is looked up on `PATH` when resuming.
const PROGRAM: &str = "inputoutput";
/// Longest report every terminal must accept (the whole sequence).
const MAX_REPORT: usize = 2048;

/// What was last reported for this pane.
#[derive(Debug, PartialEq)]
enum Reported {
    Nothing,
    File(PathBuf),
}

pub struct Resume {
    token: String,
    pid: u32,
    reported: Reported,
}

impl Resume {
    /// Support for resume: the token from the environment, if the
    /// terminal gave one that is valid.
    pub fn from_env() -> Option<Self> {
        let token = std::env::var(TOKEN_VAR).ok()?;
        Self::new(token, std::process::id())
    }

    pub fn new(token: String, pid: u32) -> Option<Self> {
        let valid = (22..=64).contains(&token.len())
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        valid.then_some(Self {
            token,
            pid,
            reported: Reported::Nothing,
        })
    }

    /// The report to send when the conversation's file is now `file`
    /// (`None`: no file, e.g. a new or cleared chat), or `None` if the
    /// terminal already knows. `now`: seconds since the Unix epoch.
    pub fn update(&mut self, file: Option<&Path>, cwd: Option<&Path>, now: u64) -> Option<String> {
        let wanted = match file {
            Some(f) => Reported::File(f.to_path_buf()),
            None => Reported::Nothing,
        };
        if wanted == self.reported {
            return None;
        }
        let report = file.and_then(|f| self.report(f, cwd, now));
        let had_record = self.reported != Reported::Nothing;
        match report {
            Some(report) => {
                self.reported = wanted;
                Some(report)
            }
            // A command that can't be sent mustn't leave the old one.
            None => {
                self.reported = Reported::Nothing;
                had_record.then(|| self.clear(now))
            }
        }
    }

    /// Send the report again, e.g. after another program (the editor)
    /// had the terminal and may have replaced it.
    pub fn forget(&mut self) {
        self.reported = Reported::Nothing;
    }

    /// The report removing the record (the user quit on purpose), if
    /// there is one.
    pub fn quit(&mut self, now: u64) -> Option<String> {
        let had_record = self.reported != Reported::Nothing;
        self.reported = Reported::Nothing;
        had_record.then(|| self.clear(now))
    }

    fn report(&self, file: &Path, cwd: Option<&Path>, now: u64) -> Option<String> {
        let file = text(file)?;
        let argv = [PROGRAM, "--resume", file]
            .map(|a| base64(a.as_bytes()))
            .join(",");
        let mut body = format!("pid={}:time={now}:argv={argv}", self.pid);
        // Where the chat ran, so @file attachments work after resuming.
        if let Some(cwd) = cwd.and_then(text) {
            body.push_str(&format!(":cwd={}", base64(cwd.as_bytes())));
        }
        Some(sequence(&body, &self.token)).filter(|s| s.len() <= MAX_REPORT)
    }

    fn clear(&self, now: u64) -> String {
        sequence(&format!("pid={}:time={now}:clear=1", self.pid), &self.token)
    }
}

/// An absolute path as text the spec allows (UTF-8, no control
/// characters).
fn text(path: &Path) -> Option<&str> {
    path.to_str()
        .filter(|p| path.is_absolute() && !p.chars().any(char::is_control))
}

/// The report: `body`, ended by the SHA-256 of the body, `:` and the token.
fn sequence(body: &str, token: &str) -> String {
    let mac = Sha256::digest(format!("{body}:{token}"));
    let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7577;{body}:mac={hex}\x1b\\")
}

/// Seconds since the Unix epoch, for `time`.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";
    const TIME: u64 = 1_795_543_200;

    fn resume() -> Resume {
        Resume::new(TOKEN.into(), 74877).unwrap()
    }

    #[test]
    fn matches_the_spec_examples() {
        assert_eq!(
            sequence(
                "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt",
                TOKEN
            ),
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );
        assert_eq!(
            resume().clear(TIME),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
        assert_eq!(
            sequence(
                "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==",
                TOKEN
            ),
            "\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\"
        );
    }

    #[test]
    fn reports_the_resume_command_with_the_folder() {
        let report = resume()
            .report(Path::new("/home/u/c.md"), Some(Path::new("/src")), TIME)
            .unwrap();
        let argv = ["inputoutput", "--resume", "/home/u/c.md"].map(|a| base64(a.as_bytes()));
        let body = format!(
            "pid=74877:time={TIME}:argv={}:cwd={}",
            argv.join(","),
            base64(b"/src")
        );
        assert_eq!(report, sequence(&body, TOKEN));
        // The token itself is never sent.
        assert!(!report.contains(TOKEN));
    }

    #[test]
    fn token_must_be_valid() {
        assert!(Resume::new("short".into(), 1).is_none());
        assert!(Resume::new("x".repeat(65), 1).is_none());
        assert!(Resume::new(format!("{TOKEN}!"), 1).is_none());
        assert!(Resume::new("a".repeat(22), 1).is_some());
    }

    #[test]
    fn reports_only_changes_and_clears() {
        let mut r = resume();
        let (a, b) = (Path::new("/c/a.md"), Path::new("/c/b.md"));
        // Nothing to resume yet: nothing to say.
        assert_eq!(r.update(None, None, TIME), None);
        assert_eq!(r.quit(TIME), None);
        let first = r.update(Some(a), None, TIME).unwrap();
        assert!(first.contains(":argv="), "{first:?}");
        assert_eq!(r.update(Some(a), None, TIME), None);
        // After the editor had the terminal.
        r.forget();
        assert_eq!(r.update(Some(a), None, TIME).as_deref(), Some(&first[..]));
        assert!(r.update(Some(b), None, TIME).unwrap().contains(":argv="));
        // /clear: the record goes.
        assert_eq!(r.update(None, None, TIME), Some(r.clear(TIME)));
        assert_eq!(r.update(None, None, TIME), None);
        r.update(Some(a), None, TIME).unwrap();
        assert_eq!(r.quit(TIME), Some(r.clear(TIME)));
        assert_eq!(r.quit(TIME), None);
    }

    #[test]
    fn a_file_that_cant_be_reported_removes_the_old_record() {
        let mut r = resume();
        r.update(Some(Path::new("/c/a.md")), None, TIME).unwrap();
        let bad = Path::new("/c/line\nbreak.md");
        assert_eq!(r.update(Some(bad), None, TIME), Some(r.clear(TIME)));
        let long = PathBuf::from(format!("/{}", "x".repeat(2000)));
        assert_eq!(r.update(Some(&long), None, TIME), None);
        // A folder that can't be sent is left out.
        let report = r
            .update(Some(Path::new("/c/a.md")), Some(Path::new("rel")), TIME)
            .unwrap();
        assert!(!report.contains(":cwd="), "{report:?}");
    }
}

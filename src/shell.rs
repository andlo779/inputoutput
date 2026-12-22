//! Shell commands: the model's `run_shell_command` tool (only with
//! `"shell": true` in the config; asks before each command unless it is
//! allowed) and the user's own `!command`, whose output goes with the next
//! message.
//!
//! A command runs in the user's shell (zsh or bash, from `$SHELL`) with
//! their aliases, functions and options: like Claude Code, the shell is
//! started interactively once, on first use, and what its startup files
//! set up is saved to a private file (a snapshot) that each command
//! sources before it runs. Without that (another shell, or the snapshot
//! failed) commands run with plain `sh`.
//!
//! Commands run in the folder the app was started in, with no input
//! (nothing can wait for keys), stderr merged into stdout, and no pager
//! or password prompts. Each runs in its own process group, so stopping it
//! (Ctrl+C, the time limit) also stops what it started.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

/// The tool's name, for the model.
pub const TOOL_NAME: &str = "run_shell_command";

/// How long a command of the model may run.
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// The most output (in characters) a model gets from one command: the
/// start and the end, as errors are usually at the end.
pub const MAX_OUTPUT_CHARS: usize = 30_000;
const KEEP_END_CHARS: usize = 10_000;

/// Output kept in memory while a command runs (bytes); beyond this only
/// the size is counted.
const MAX_KEPT_BYTES: usize = 4_000_000;

/// Characters that make one command run others, or write files: such a
/// command always asks, even if it starts like an allowed one
/// (`git status; rm -rf ~`).
const SHELL_SYNTAX: &[char] = &[';', '&', '|', '`', '$', '<', '>', '(', ')', '\n', '\r'];

/// Commands where "always allow" is not offered: one approval would allow
/// every use of them.
const ASK_EVERY_TIME: &[&str] = &[
    "rm", "sudo", "su", "doas", "dd", "mkfs", "shred", "chmod", "chown", "kill", "pkill",
    "killall", "shutdown", "reboot", "sh", "bash", "zsh", "fish", "eval", "exec", "xargs", "env",
];

/// Whether `command` uses shell syntax that runs or redirects more than
/// one plain command.
pub fn has_shell_syntax(command: &str) -> bool {
    command.contains(SHELL_SYNTAX)
}

/// Whether `command` starts with `prefix`, word by word (`ls` allows
/// `ls -la` but not `lsblk`).
fn starts_with_words(command: &str, prefix: &str) -> bool {
    let mut words = command.split_whitespace();
    let mut wanted = prefix.split_whitespace().peekable();
    wanted.peek().is_some() && wanted.all(|w| words.next() == Some(w))
}

/// What "always allow" would allow for `command`: its program, and its
/// subcommand if it has one (`git status`, `cargo test`). `None` if it
/// shouldn't be offered: shell syntax, or a command like `rm`.
pub fn always_prefix(command: &str) -> Option<String> {
    if has_shell_syntax(command) {
        return None;
    }
    let mut words = command.split_whitespace();
    let program = words.next()?;
    let name = program.rsplit('/').next().unwrap_or(program);
    if ASK_EVERY_TIME.contains(&name) {
        return None;
    }
    let subcommand = words.next().filter(|w| {
        !w.starts_with('-')
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    });
    Some(match subcommand {
        Some(sub) => format!("{program} {sub}"),
        None => program.to_string(),
    })
}

/// Problems with `"allowed_commands"` entries, for config validation.
pub fn problems(allowed: &[String]) -> Vec<String> {
    allowed
        .iter()
        .filter_map(|entry| {
            if entry.trim().is_empty() {
                Some("allowed_commands: an entry is empty".to_string())
            } else if has_shell_syntax(entry) {
                Some(format!(
                    "allowed_commands: \"{entry}\" contains shell syntax ({}); give the start of \
                     a plain command, e.g. \"git status\"",
                    "; & | ` $ < > ( )"
                ))
            } else {
                None
            }
        })
        .collect()
}

/// How long the user's shell may take to start for the snapshot.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

/// Shells whose setup can be snapshotted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zsh,
    Bash,
}

impl Kind {
    /// The kind of the shell at `path` (by its name), if supported.
    pub fn of(path: &Path) -> Option<Kind> {
        match path.file_name()?.to_str()? {
            "zsh" => Some(Kind::Zsh),
            "bash" => Some(Kind::Bash),
            _ => None,
        }
    }

    /// Run in an interactive shell with the snapshot file as `$1`: writes
    /// what the startup files set up, as commands to source.
    fn snapshot_script(self) -> &'static str {
        match self {
            // Aliases first go: a function named like an alias (zsh has
            // `run-help`) would be a parse error. Options that only an
            // interactive shell can have are left out.
            Kind::Zsh => {
                r#"{
  print -r -- "unalias -m '*' 2>/dev/null"
  typeset -f
  alias -L
  for o in $(setopt); do
    case $o in
      interactive|zle|monitor|shinstdin|login|privileged|restricted|singlecommand) ;;
      *) print -r -- "setopt $o 2>/dev/null" ;;
    esac
  done
  print -r -- "export PATH=${(q)PATH}"
} > "$1""#
            }
            Kind::Bash => {
                r#"{
  echo 'unalias -a 2>/dev/null'
  declare -f
  alias -p
  printf 'export PATH=%q\n' "$PATH"
} > "$1""#
            }
        }
    }

    /// Runs `$2` after sourcing the snapshot `$1`.
    fn run_script(self) -> &'static str {
        match self {
            Kind::Zsh => r#"exec 2>&1; source "$1" >/dev/null 2>&1; eval "$2""#,
            // Non-interactive bash expands aliases only when told to.
            Kind::Bash => {
                r#"exec 2>&1; shopt -s expand_aliases; source "$1" >/dev/null 2>&1; eval "$2""#
            }
        }
    }
}

/// How commands are started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// `sh -c`, nothing else.
    Plain,
    /// The user's shell, sourcing the snapshot first.
    Snapshot {
        program: PathBuf,
        kind: Kind,
        file: PathBuf,
    },
}

impl Launch {
    fn command(&self, command: &str) -> tokio::process::Command {
        match self {
            Launch::Plain => {
                let mut cmd = tokio::process::Command::new("sh");
                cmd.args(["-c", r#"exec 2>&1; eval "$1""#, "sh", command]);
                cmd
            }
            Launch::Snapshot {
                program,
                kind,
                file,
            } => {
                let mut cmd = tokio::process::Command::new(program);
                cmd.arg("-c")
                    .arg(kind.run_script())
                    .arg("shell")
                    .arg(file)
                    .arg(command);
                cmd
            }
        }
    }
}

/// The shell tool's state for the session.
pub struct Shell {
    /// Where commands run: the folder the app was started in.
    pub dir: PathBuf,
    /// Prefixes the user allowed for this session ("always allow").
    always: Mutex<HashSet<String>>,
    /// The user's shell, if its setup is to be used (zsh or bash).
    user_shell: Option<(PathBuf, Kind)>,
    /// How commands start, once known (the snapshot is made on first use).
    launch: Mutex<Option<Arc<Launch>>>,
    /// Why the user's setup isn't used, until the user was told.
    notice: Mutex<Option<String>>,
    /// A home folder for the user's shell instead of `$HOME` (tests).
    home: Option<PathBuf>,
    /// How long the user's shell may take to start for the snapshot.
    snapshot_timeout: Duration,
}

impl Default for Shell {
    /// Plain `sh` in the current folder (tests).
    fn default() -> Self {
        Self::new(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if let Ok(launch) = self.launch.lock()
            && let Some(Launch::Snapshot { file, .. }) = launch.as_deref()
        {
            let _ = std::fs::remove_file(file);
        }
    }
}

impl Shell {
    /// Plain `sh`, in `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            always: Mutex::default(),
            user_shell: None,
            launch: Mutex::default(),
            notice: Mutex::default(),
            home: None,
            snapshot_timeout: SNAPSHOT_TIMEOUT,
        }
    }

    /// `program` with its setup from the startup files in `home` (tests).
    #[cfg(test)]
    fn with_user_shell(dir: PathBuf, program: PathBuf, kind: Kind, home: PathBuf) -> Self {
        let mut shell = Self::new(dir);
        shell.user_shell = Some((program, kind));
        shell.home = Some(home);
        shell
    }

    /// The user's shell from `$SHELL`, with their setup if it is zsh or
    /// bash, in the current folder.
    pub fn from_env() -> Self {
        let mut shell = Self::default();
        let program = std::env::var_os("SHELL").map(PathBuf::from);
        match program.as_deref().map(|p| (p, Kind::of(p))) {
            Some((path, Some(kind))) => shell.user_shell = Some((path.to_path_buf(), kind)),
            Some((path, None)) => {
                *shell.notice.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                    "Commands run with sh: your aliases and functions are only used with \
                     zsh or bash, not {}.",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            None => {}
        }
        shell
    }

    /// The shell's name for the model, e.g. "zsh".
    pub fn name(&self) -> String {
        match &self.user_shell {
            Some((path, _)) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            None => "sh".into(),
        }
    }

    /// Why the user's setup isn't used, once a command ran (once).
    pub fn take_notice(&self) -> Option<String> {
        if self.launch.lock().ok()?.is_none() {
            return None;
        }
        self.notice.lock().ok()?.take()
    }

    /// How commands start: the first call makes the snapshot.
    async fn launch(&self) -> Arc<Launch> {
        if let Some(launch) = self.launch.lock().ok().and_then(|l| l.clone()) {
            return launch;
        }
        let launch = match &self.user_shell {
            None => Launch::Plain,
            Some((program, kind)) => {
                match snapshot(
                    program,
                    *kind,
                    &self.dir,
                    self.home.as_deref(),
                    self.snapshot_timeout,
                )
                .await
                {
                    Ok(file) => Launch::Snapshot {
                        program: program.clone(),
                        kind: *kind,
                        file,
                    },
                    Err(e) => {
                        if let Ok(mut notice) = self.notice.lock() {
                            *notice = Some(format!(
                                "Commands run with sh: your {} setup could not be loaded ({e}).",
                                self.name()
                            ));
                        }
                        Launch::Plain
                    }
                }
            }
        };
        let launch = Arc::new(launch);
        if let Ok(mut current) = self.launch.lock() {
            *current = Some(Arc::clone(&launch));
        }
        launch
    }

    /// Run `command` (see [`run`]), in the user's shell if possible.
    pub async fn run(
        &self,
        command: &str,
        timeout: Option<Duration>,
        on_output: impl FnMut(&str),
    ) -> Ran {
        let launch = self.launch().await;
        run_with(&launch, command, &self.dir, timeout, on_output).await
    }

    /// Allow commands starting with `prefix` for the rest of the session.
    pub fn allow(&self, prefix: &str) {
        if let Ok(mut always) = self.always.lock() {
            always.insert(prefix.to_string());
        }
    }

    fn allowed_this_session(&self, command: &str) -> bool {
        self.always
            .lock()
            .is_ok_and(|always| always.iter().any(|p| starts_with_words(command, p)))
    }
}

/// The shell tool for one reply: the session state and the config's
/// `"allowed_commands"`.
#[derive(Clone, Copy)]
pub struct Access<'a> {
    pub shell: &'a Shell,
    pub allowed: &'a [String],
}

impl Access<'_> {
    /// Whether `command` runs without asking: it starts with an allowed
    /// command (config or this session) and has no shell syntax.
    pub fn allows(&self, command: &str) -> bool {
        !has_shell_syntax(command)
            && (self.allowed.iter().any(|p| starts_with_words(command, p))
                || self.shell.allowed_this_session(command))
    }

    /// The OpenAI `tools` entry. `only_allowed`: nobody can approve, so
    /// the model is told which commands it may run.
    pub fn definition(&self, only_allowed: bool) -> Value {
        let mut description = format!(
            "Run a shell command on the user's computer ({}, with their aliases, in {}) and \
             get its output \
             (stdout and stderr together) and exit code. Use it to look at files, run \
             programs, builds and tests, or use git. Commands get no input, so nothing \
             interactive (no editors, pagers or password prompts), and stop after {} \
             seconds. Long output is cut in the middle. Prefer short, specific commands.",
            self.shell.name(),
            self.shell.dir.display(),
            TOOL_TIMEOUT.as_secs()
        );
        if only_allowed {
            description.push_str(&format!(
                " Only commands starting with one of these run: {}. Others are refused.",
                self.allowed.join(", ")
            ));
        } else {
            description.push_str(" The user approves each command before it runs.");
        }
        json!({
            "type": "function",
            "function": {
                "name": TOOL_NAME,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The command line, e.g. \"git status --short\"",
                        },
                    },
                    "required": ["command"],
                },
            }
        })
    }
}

/// The command in the tool call's arguments.
pub fn command_of(arguments: &str) -> Result<String, String> {
    let args: Value = serde_json::from_str(arguments)
        .map_err(|e| format!("the arguments are not valid JSON: {e}"))?;
    match args["command"].as_str().map(str::trim) {
        Some(command) if !command.is_empty() => Ok(command.to_string()),
        _ => Err("\"command\" is missing or empty".to_string()),
    }
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// Its exit code.
    Exited(i32),
    /// Ended by a signal (e.g. killed).
    Signalled,
    /// Stopped after this long.
    TimedOut(Duration),
    /// It couldn't be started.
    Failed(String),
}

/// What running a command gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub end: End,
    /// Its output (stdout and stderr), up to `MAX_KEPT_BYTES`.
    pub output: String,
    /// Bytes of output beyond what was kept.
    pub dropped: usize,
}

impl Ran {
    /// e.g. "exit 0", "exit 1", "stopped after 120 s".
    pub fn ending(&self) -> String {
        match &self.end {
            End::Exited(code) => format!("exit {code}"),
            End::Signalled => "killed".to_string(),
            End::TimedOut(after) => format!("stopped after {} s", after.as_secs()),
            End::Failed(e) => format!("could not start: {e}"),
        }
    }

    /// The output as the model gets it: at most `MAX_OUTPUT_CHARS`.
    pub fn output_for_model(&self) -> String {
        let mut output = shorten(&self.output, MAX_OUTPUT_CHARS, KEEP_END_CHARS);
        if self.dropped > 0 {
            output.push_str(&format!(
                "\n[… {} more bytes of output not kept]",
                self.dropped
            ));
        }
        output
    }

    /// The tool result for the model (JSON).
    pub fn result(&self) -> String {
        let output = self.output_for_model();
        match &self.end {
            End::Exited(code) => json!({"exit_code": code, "output": output}),
            End::Signalled => json!({"error": "the command was killed", "output": output}),
            End::TimedOut(after) => json!({
                "error": format!("the command was stopped after {} seconds", after.as_secs()),
                "output": output,
            }),
            End::Failed(e) => json!({"error": format!("the command could not start: {e}")}),
        }
        .to_string()
    }
}

/// `text` if it has at most `max` characters; else its start and its last
/// `keep_end` characters, with a note of what was left out.
pub fn shorten(text: &str, max: usize, keep_end: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let keep_start = max.saturating_sub(keep_end);
    let start: String = text.chars().take(keep_start).collect();
    let end: String = text.chars().skip(count - keep_end).collect();
    format!(
        "{start}\n[… {} characters left out …]\n{end}",
        count - keep_start - keep_end
    )
}

/// One line for showing a command, at most `max` characters.
pub fn short(command: &str, max: usize) -> String {
    let first = command.lines().next().unwrap_or("");
    let more = command.lines().nth(1).is_some();
    if first.chars().count() > max {
        format!("{}…", first.chars().take(max).collect::<String>())
    } else if more {
        format!("{first} …")
    } else {
        first.to_string()
    }
}

/// Write a snapshot of the setup of the user's shell `program` to a new
/// private file, and return it. The shell starts interactively, so it
/// reads its startup files; anything it prints is thrown away.
async fn snapshot(
    program: &Path,
    kind: Kind,
    dir: &Path,
    home: Option<&Path>,
    timeout: Duration,
) -> Result<PathBuf, String> {
    let file = private_file().map_err(|e| format!("no file for it: {e}"))?;
    let made = async {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(["-i", "-c", kind.snapshot_script(), "snapshot"])
            .arg(&file)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        own_session(&mut cmd);
        if let Some(home) = home {
            cmd.env("HOME", home).env("ZDOTDIR", home);
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let mut group = Group(child.id());
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(_)) => group.0 = None,
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => {
                return Err(format!(
                    "it took longer than {} s to start",
                    timeout.as_secs_f32()
                ));
            }
        }
        // An interactive shell's exit code says little; the file tells.
        match std::fs::metadata(&file) {
            Ok(m) if m.len() > 0 => Ok(()),
            _ => Err("it wrote nothing".to_string()),
        }
    }
    .await;
    match made {
        Ok(()) => Ok(file),
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            Err(e)
        }
    }
}

/// A new empty file only the user can read, in the temp folder.
fn private_file() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let path = std::env::temp_dir().join(format!(
        "inputoutput-shell-{}-{nanos}.sh",
        std::process::id()
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    Ok(path)
}

/// Run `command` with plain `sh` in `dir`; `on_output` gets the output as
/// it comes. `timeout`: stop it after that long. Dropping the future stops
/// it too.
#[cfg(test)]
pub async fn run(
    command: &str,
    dir: &Path,
    timeout: Option<Duration>,
    on_output: impl FnMut(&str),
) -> Ran {
    run_with(&Launch::Plain, command, dir, timeout, on_output).await
}

/// `run`, started as `launch` says.
async fn run_with(
    launch: &Launch,
    command: &str,
    dir: &Path,
    timeout: Option<Duration>,
    mut on_output: impl FnMut(&str),
) -> Ran {
    // The scripts start with `exec 2>&1`: stderr goes to the same pipe,
    // in order. The command is an argument, not part of the script.
    let mut cmd = launch.command(command);
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true);
    own_session(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Ran {
                end: End::Failed(e.to_string()),
                output: String::new(),
                dropped: 0,
            };
        }
    };
    // Stops the whole group if the command doesn't end by itself.
    let mut group = Group(child.id());
    let mut stdout = child.stdout.take().expect("stdout is piped");

    let mut kept = Vec::new();
    let mut dropped = 0;
    let mut decoder = Utf8Chunks::default();
    let work = async {
        let mut buf = [0u8; 8192];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    on_output(&decoder.push(chunk));
                    let room = MAX_KEPT_BYTES.saturating_sub(kept.len());
                    kept.extend_from_slice(&chunk[..n.min(room)]);
                    dropped += n.saturating_sub(room);
                }
            }
        }
        child.wait().await
    };
    let status = match timeout {
        Some(limit) => tokio::time::timeout(limit, work).await.ok(),
        None => Some(work.await),
    };
    let end = match status {
        None => End::TimedOut(timeout.unwrap_or_default()),
        Some(Ok(status)) => {
            // It ended: nothing of the group is left to stop.
            group.0 = None;
            match status.code() {
                Some(code) => End::Exited(code),
                None => End::Signalled,
            }
        }
        Some(Err(e)) => End::Failed(e.to_string()),
    };
    let rest = decoder.finish();
    if !rest.is_empty() {
        on_output(&rest);
    }
    Ran {
        end,
        output: String::from_utf8_lossy(&kept).into_owned(),
        dropped,
    }
}

/// Start `cmd` in a session of its own, without the app's terminal.
/// In the app's terminal, but not in its foreground group, a process that
/// touches the terminal is stopped by the system and never ends: an
/// interactive shell reading its startup files does (job control,
/// prompts), and so does a command asking for a password. Without a
/// terminal they go on, or fail. The session is also a process group,
/// with the command's process ID, so `Group` can stop it and all it
/// started.
fn own_session(cmd: &mut tokio::process::Command) {
    // SAFETY: `setsid` is async-signal-safe and touches no memory, so it
    // may run between fork and exec. It can't fail here: the new process
    // leads no group yet.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// A process group to stop when dropped (unless it ended).
struct Group(Option<u32>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // The group has the command's process ID (`own_session`).
            // `kill` the program, as std can't signal a group.
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// Turns bytes into text as they arrive, keeping a character split
/// between two chunks for the next one.
#[derive(Default)]
struct Utf8Chunks {
    pending: Vec<u8>,
}

impl Utf8Chunks {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    text.push_str(valid);
                    self.pending.clear();
                    return text;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    text.push_str(std::str::from_utf8(&self.pending[..valid]).unwrap_or_default());
                    match e.error_len() {
                        // Cut off at the end: wait for the rest.
                        None => {
                            self.pending.drain(..valid);
                            return text;
                        }
                        Some(bad) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            self.pending.drain(..valid + bad);
                        }
                    }
                }
            }
        }
    }

    fn finish(&mut self) -> String {
        let rest = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_syntax_is_recognised() {
        assert!(!has_shell_syntax("git status --short"));
        assert!(!has_shell_syntax("ls -la *.rs ~/notes"));
        for c in [
            "git status; rm -rf ~",
            "ls && rm x",
            "ls | sh",
            "echo `id`",
            "echo $(id)",
            "echo $HOME",
            "ls > out",
            "cat < in",
            "ls\nrm x",
        ] {
            assert!(has_shell_syntax(c), "{c}");
        }
    }

    #[test]
    fn allowed_commands_match_whole_words() {
        let shell = Shell::new(PathBuf::from("/tmp"));
        let allowed = ["git status".to_string(), "ls".to_string()];
        let access = Access {
            shell: &shell,
            allowed: &allowed,
        };
        assert!(access.allows("ls"));
        assert!(access.allows("ls -la src"));
        assert!(access.allows("git status --short"));
        assert!(!access.allows("lsblk"));
        assert!(!access.allows("git statusx"));
        assert!(!access.allows("git push"));
        assert!(!access.allows("git"));
        // Shell syntax always asks.
        assert!(!access.allows("ls; rm -rf ~"));
        assert!(!access.allows("git status && git push"));

        assert!(!access.allows("cargo test"));
        shell.allow("cargo test");
        assert!(access.allows("cargo test --quiet"));
        assert!(!access.allows("cargo publish"));
    }

    #[test]
    fn always_allow_offers_the_command_and_subcommand() {
        assert_eq!(
            always_prefix("git status --short"),
            Some("git status".into())
        );
        assert_eq!(always_prefix("cargo test -q"), Some("cargo test".into()));
        assert_eq!(always_prefix("ls -la"), Some("ls".into()));
        assert_eq!(always_prefix("cat src/main.rs"), Some("cat".into()));
        assert_eq!(always_prefix("rm -rf target"), None);
        assert_eq!(always_prefix("/usr/bin/sudo ls"), None);
        assert_eq!(always_prefix("ls | wc -l"), None);
        assert_eq!(always_prefix("  "), None);
    }

    #[test]
    fn config_problems() {
        assert!(problems(&["git status".into(), "ls".into()]).is_empty());
        let found = problems(&["".into(), "ls; rm".into()]);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[1].contains("\"ls; rm\""));
    }

    #[test]
    fn the_command_comes_from_the_arguments() {
        assert_eq!(command_of(r#"{"command": " ls "}"#), Ok("ls".into()));
        assert!(command_of(r#"{"command": ""}"#).is_err());
        assert!(command_of(r#"{}"#).is_err());
        assert!(command_of("not json").is_err());
    }

    #[test]
    fn long_output_keeps_start_and_end() {
        assert_eq!(shorten("abc", 5, 2), "abc");
        let text: String = ('a'..='z').collect();
        assert_eq!(
            shorten(&text, 10, 4),
            "abcdef\n[… 16 characters left out …]\nwxyz"
        );
        assert_eq!(short("git status", 20), "git status");
        assert_eq!(short("a very long command line", 6), "a very…");
        assert_eq!(short("one\ntwo", 20), "one …");
    }

    #[test]
    fn utf8_split_between_chunks() {
        let mut d = Utf8Chunks::default();
        let bytes = "aé".as_bytes();
        assert_eq!(d.push(&bytes[..2]), "a");
        assert_eq!(d.push(&bytes[2..]), "é");
        assert_eq!(d.push(&[b'x', 0xff, b'y']), "x\u{fffd}y");
        assert_eq!(d.push(&[0xc3]), "");
        assert_eq!(d.finish(), "\u{fffd}");
    }

    #[tokio::test]
    async fn runs_a_command_with_both_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let mut seen = String::new();
        let ran = run(
            "echo out; echo err >&2; pwd; exit 3",
            dir.path(),
            Some(Duration::from_secs(10)),
            |s| seen.push_str(s),
        )
        .await;
        assert_eq!(ran.end, End::Exited(3));
        let pwd = dir.path().canonicalize().unwrap();
        assert_eq!(ran.output, format!("out\nerr\n{}\n", pwd.display()));
        assert_eq!(seen, ran.output);
        assert_eq!(ran.ending(), "exit 3");
        let result: Value = serde_json::from_str(&ran.result()).unwrap();
        assert_eq!(result["exit_code"], 3);
    }

    /// A shell's aliases and functions from its startup file in a
    /// temporary home folder; `None` if the shell isn't installed.
    async fn with_setup(name: &str, rc: &str) -> Option<(Shell, tempfile::TempDir)> {
        let program = ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"]
            .iter()
            .map(|d| Path::new(d).join(name))
            .find(|p| p.exists())?;
        let home = tempfile::tempdir().unwrap();
        let file = if name == "zsh" { ".zshrc" } else { ".bashrc" };
        std::fs::write(home.path().join(file), rc).unwrap();
        let kind = Kind::of(&program).unwrap();
        let shell = Shell::with_user_shell(
            home.path().to_path_buf(),
            program,
            kind,
            home.path().to_path_buf(),
        );
        Some((shell, home))
    }

    #[tokio::test]
    async fn aliases_and_functions_from_the_users_shell() {
        let rc = "alias greet='echo hello from'\nshout() { echo \"$1\" | tr a-z A-Z; }\n\
                  echo noise from the rc file\nexport PATH=\"$HOME/bin:$PATH\"\n";
        for name in ["bash", "zsh"] {
            let Some((shell, home)) = with_setup(name, rc).await else {
                eprintln!("{name} isn't installed: not tested");
                continue;
            };
            std::fs::create_dir(home.path().join("bin")).unwrap();
            let tool = home.path().join("bin/mytool");
            std::fs::write(&tool, "#!/bin/sh\necho mytool ran\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

            let ran = shell
                .run(
                    "greet the alias; shout function; mytool",
                    Some(Duration::from_secs(20)),
                    |_| {},
                )
                .await;
            assert_eq!(
                ran.output, "hello from the alias\nFUNCTION\nmytool ran\n",
                "{name}: {ran:?}"
            );
            assert_eq!(shell.take_notice(), None, "{name}");
            // The command is passed as it is: no second round of quoting.
            let ran = shell.run(r#"echo "a  b" '$HOME'"#, None, |_| {}).await;
            assert_eq!(ran.output, "a  b $HOME\n", "{name}");
            // The snapshot is private and removed with the shell.
            let file = match shell.launch().await.as_ref() {
                Launch::Snapshot { file, .. } => file.clone(),
                Launch::Plain => panic!("{name}: no snapshot"),
            };
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
            drop(shell);
            assert!(!file.exists(), "{name}");
        }
    }

    #[tokio::test]
    async fn a_broken_setup_falls_back_to_sh() {
        // The startup file never finishes.
        let Some((mut shell, _home)) = with_setup("bash", "while :; do sleep 1; done\n").await
        else {
            return;
        };
        shell.snapshot_timeout = Duration::from_millis(500);
        let started = std::time::Instant::now();
        let ran = shell.run("echo still works", None, |_| {}).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(ran.output, "still works\n");
        let notice = shell.take_notice().unwrap();
        assert!(notice.contains("could not be loaded"), "{notice}");
        assert_eq!(shell.take_notice(), None);
    }

    #[test]
    fn supported_shells() {
        assert_eq!(Kind::of(Path::new("/bin/zsh")), Some(Kind::Zsh));
        assert_eq!(Kind::of(Path::new("/usr/local/bin/bash")), Some(Kind::Bash));
        assert_eq!(Kind::of(Path::new("/usr/bin/fish")), None);
        // Before a command runs there's nothing to tell.
        let shell = Shell::new(PathBuf::from("."));
        assert_eq!(shell.take_notice(), None);
    }

    #[tokio::test]
    async fn commands_get_no_input() {
        let ran = run(
            "cat; echo done",
            Path::new("."),
            Some(Duration::from_secs(10)),
            |_| {},
        )
        .await;
        assert_eq!(ran.output, "done\n");
    }

    #[tokio::test]
    async fn the_time_limit_stops_what_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("still-running");
        // A child in the background that would write a file later.
        let command = format!("(sleep 1; touch {}) & sleep 30", marker.display());
        let started = std::time::Instant::now();
        let ran = run(
            &command,
            dir.path(),
            Some(Duration::from_millis(300)),
            |_| {},
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(ran.end, End::TimedOut(Duration::from_millis(300)));
        assert!(ran.result().contains("stopped after"));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "the background child was not stopped");
    }
}

//! Chat session (in-memory history), Ctrl+C handling and the line-based REPL.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::runtime::Runtime;
use tokio::sync::watch;

use crate::attach;
use crate::cli::Start;
use crate::client::{Client, ClientError, Message, Role};
use crate::clipboard;
use crate::config::{self, Config, Edit, ModelConfig, Profile};
use crate::input::{self, Input, InputSource};
use crate::markdown;
use crate::mcp::{self, Approval, Mcp};
use crate::resume::{self, Resume};
use crate::save;
use crate::shell::{self, Shell};
use crate::status::{self, State};
use crate::think::Delta;
use crate::tools;
use crate::wizard::{self, ListModels, Ui};

/// Most rounds of tool use for one message; the last round offers no
/// tools, so the model has to answer.
const MAX_TOOL_ROUNDS: usize = 10;
/// A rough count for an image, when the server doesn't say (models use
/// from about 250 to over 1000 tokens per image).
const IMAGE_TOKENS: usize = 1000;
/// After an API error in a conversation with images.
const IMAGES_HINT: &str = "  (This conversation has images: if the model can't see, use one \
that can, or /clear.)";
/// After a model rejected the image in the message just sent.
const IMAGES_REJECTED_HINT: &str = "  (Switch to a model that can see (Ctrl+X) and /retry. This \
model now gets the conversation without its images.)";

/// Exchanges `/compact` keeps word for word (the user's choice);
/// `/compact all` keeps none.
const COMPACT_KEEP: usize = 2;

/// Below this (estimated) size, summarising isn't worth a request: a
/// summary wouldn't be shorter.
const MIN_COMPACT_TOKENS: usize = 500;

/// What `/compact` asks the model for.
const COMPACT_PROMPT: &str = "Summarise our conversation so far, so that we can continue \
it with only your summary instead of the messages. Keep everything still needed: what I \
want and my preferences; decisions made and why; facts, names, numbers, file names and \
code that matter; open questions and next steps. Leave out greetings and small talk. \
Make it as short as possible while keeping what's needed: compact notes in the language \
of our conversation.";

/// Conversation history for the current session only.
#[derive(Debug, Default)]
pub struct Session {
    history: Vec<Message>,
    /// The last message sent, for `/retry`, and where its turn starts in
    /// the history (`None` if it isn't there, e.g. after an error).
    last_sent: Option<(String, Option<usize>)>,
    /// What the user typed for the next message, if it differs from what
    /// is sent (attached files); kept in the history for `/save`.
    typed: Option<String>,
    /// `typed` of the last message sent, for `/retry`.
    last_typed: Option<String>,
    /// Images for the next message (`data:` URLs).
    images: Vec<String>,
    /// `images` of the last message sent, for `/retry`.
    last_images: Vec<String>,
    /// Models (by name) whose server rejected tools in this session.
    no_tools: std::collections::HashSet<String>,
    /// Models (by name) that rejected images in this session; they get
    /// the conversation without them, other models still with them.
    no_images: std::collections::HashSet<String>,
    /// The last request had images.
    images_sent: bool,
    /// Numbers about the last complete reply (`/stats`).
    last_stats: Option<Stats>,
    /// How full the context is: tokens of the last request and its reply,
    /// and whether that's an estimate (no counts from the server, or after
    /// `/compact`).
    context: Option<(u64, bool)>,
    /// Context limits found out per model (by name) this session.
    limits: std::collections::HashMap<String, Option<u64>>,
    /// The highest warning shown for this conversation (80, 95 or 100 %).
    warned: u8,
    /// The conversation's file in the conversations folder, once it is
    /// saved there (auto-save and `/save` keep using it).
    file: Option<PathBuf>,
    /// An auto-save failed and the user was told (once per session).
    autosave_failed: bool,
    /// Instructions set with `/instructions`: they replace every model's
    /// own (`system_prompt`) until the program ends or `/instructions
    /// reset`; `/clear` keeps them. `Some("")`: none at all.
    instructions: Option<String>,
    /// The output of the user's last `!command`, for `@output`. Kept
    /// until the next one (also after `/clear`).
    last_output: Option<attach::CommandOutput>,
}

/// Numbers about a reply, for `/stats`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    /// Tokens the model wrote (all rounds, thinking included).
    pub tokens: u64,
    /// `tokens` is an estimate: the server reported no counts.
    pub estimated: bool,
    /// Time spent writing: from the first piece to the end, all rounds.
    /// `None` if the reply wasn't streamed.
    pub writing: Option<std::time::Duration>,
    /// From sending to the end, all rounds.
    pub total: std::time::Duration,
    /// Until the first piece of the reply.
    pub first_piece: Option<std::time::Duration>,
    /// Requests the reply took (more than one with tools).
    rounds: u32,
}

impl Stats {
    /// Count one round of a reply; `written`: the characters it showed.
    fn add(&mut self, answer: &crate::client::Answer, written: usize) {
        match answer.usage.and_then(|u| u.completion_tokens) {
            Some(tokens) => self.tokens += tokens,
            None => {
                // About 4 characters per token.
                self.tokens += written.div_ceil(4) as u64;
                self.estimated = true;
            }
        }
        let writing = answer
            .first_piece
            .map(|first| answer.elapsed.saturating_sub(first));
        if self.rounds == 0 {
            self.first_piece = answer.first_piece;
            self.writing = writing;
        } else {
            // Only known if every round was streamed.
            self.writing = self.writing.zip(writing).map(|(a, b)| a + b);
        }
        self.total += answer.elapsed;
        self.rounds += 1;
    }

    /// e.g. `452 tokens · 7.5 s · 60 tok/s · first token after 0.4 s`
    pub fn line(&self) -> String {
        let about = if self.estimated { "~" } else { "" };
        let unit = if self.tokens == 1 { "token" } else { "tokens" };
        let mut parts = vec![format!("{about}{} {unit}", self.tokens)];
        match self.writing {
            Some(writing) => {
                parts.push(format!("{:.1} s", writing.as_secs_f64()));
                // Too short to say anything about speed.
                if writing.as_secs_f64() >= 0.1 {
                    let speed = self.tokens as f64 / writing.as_secs_f64();
                    parts.push(format!("{about}{speed:.0} tok/s"));
                }
            }
            None => parts.push(format!("{:.1} s", self.total.as_secs_f64())),
        }
        if let Some(first) = self.first_piece {
            parts.push(format!("first token after {:.1} s", first.as_secs_f64()));
        }
        parts.join(" · ")
    }
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    /// Numbers about the last complete reply.
    pub fn last_stats(&self) -> Option<Stats> {
        self.last_stats
    }

    /// The conversation so far.
    pub fn history(&self) -> &[Message] {
        &self.history
    }

    pub fn clear(&mut self) {
        self.history.clear();
        self.last_sent = None;
        self.typed = None;
        self.last_typed = None;
        self.images.clear();
        self.last_images.clear();
        self.context = None;
        self.warned = 0;
        self.file = None;
    }

    /// How full the context is (tokens, estimated?), once known.
    pub fn context(&self) -> Option<(u64, bool)> {
        self.context
    }

    /// Where the part `/compact` keeps starts: the last
    /// `COMPACT_KEEP` exchanges stay as they are, or nothing with `all`.
    /// `None` if there is nothing (new) to summarise.
    pub fn compact_split(&self, all: bool) -> Option<usize> {
        if all {
            let anything = self.history.iter().any(|m| !m.summary);
            return anything.then_some(self.history.len());
        }
        let starts: Vec<usize> = self
            .history
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == Role::User && !m.summary)
            .map(|(i, _)| i)
            .collect();
        let split = *starts.iter().rev().nth(COMPACT_KEEP - 1)?;
        // Only a previous summary before it: nothing new to summarise.
        let older = self.history[..split].iter().any(|m| !m.summary);
        older.then_some(split)
    }

    /// Replace the history before `split` by `summary` (an exchange: the
    /// summary, and `model`'s acknowledgement, so roles keep alternating).
    pub fn replace_with_summary(&mut self, split: usize, summary: &str, model: &str) {
        let kept = self.history.split_off(split);
        self.history = summary_exchange(summary, model).to_vec();
        self.history.extend(kept);
        // Until the next reply brings real numbers.
        self.context = Some((estimate_tokens(&self.history) as u64, true));
        self.warned = 0;
        // /retry still works if the last turn was kept.
        self.last_sent = self.last_sent.take().and_then(|(text, start)| {
            let start = start.filter(|s| *s >= split)?;
            Some((text, Some(start - split + 2)))
        });
    }

    /// Continue a saved conversation: it replaces the current one.
    /// `model` acknowledges a summary (the saved file doesn't have that).
    pub fn load(&mut self, turns: Vec<save::Turn>, model: &str) {
        self.clear();
        for turn in turns {
            match turn {
                save::Turn::Summary(text) => {
                    self.history.extend(summary_exchange(&text, model));
                }
                save::Turn::User(text) => self.history.push(Message::new(Role::User, text)),
                save::Turn::Reply { model, text } => self.history.push(Message {
                    model: Some(model),
                    ..Message::new(Role::Assistant, text)
                }),
            }
        }
        // Until the first reply brings real numbers.
        self.context = Some((estimate_tokens(&self.history) as u64, true));
    }

    /// The next message sent was typed as `typed` (before files were
    /// added to it).
    pub fn set_typed(&mut self, typed: &str) {
        self.typed = Some(typed.to_string());
    }

    /// Keep the output of the user's `!command` for `@output`.
    pub fn set_last_output(&mut self, command: &str, ran: &shell::Ran) {
        self.last_output = Some(attach::CommandOutput {
            command: shell::short(command, 200),
            ending: ran.ending(),
            text: ran.output_for_model(),
        });
    }

    /// The output of the user's last `!command`.
    pub fn last_output(&self) -> Option<&attach::CommandOutput> {
        self.last_output.as_ref()
    }

    /// The next message sent has these images (`data:` URLs).
    pub fn set_images(&mut self, images: Vec<String>) {
        self.images = images;
    }

    /// Whether the last request had images.
    pub fn images_sent(&self) -> bool {
        self.images_sent
    }

    /// Whether `model` gets the conversation without its images (it
    /// rejected them in this session).
    pub fn images_rejected(&self, model: &str) -> bool {
        self.no_images.contains(model)
    }

    /// The last message sent, with its turn removed from the history so it
    /// can be sent again. `None` if nothing was sent since the last clear.
    pub fn take_retry(&mut self) -> Option<String> {
        let (text, start) = self.last_sent.take()?;
        self.typed = self.last_typed.take();
        self.images = std::mem::take(&mut self.last_images);
        if let Some(start) = start {
            // The user message, any tool rounds and the reply.
            self.history.truncate(start);
        }
        Some(text)
    }

    /// Send `text` with the whole history, calling `on_delta` for each
    /// piece of the reply as it arrives (thinking, answer, tool use). If
    /// `cancel` completes first, the reply is stopped. Only the answer is
    /// kept in the history; the thinking never is.
    ///
    /// `tools` are offered to the model (OpenAI function calling). When it
    /// calls some, they run, their results go back to it and it continues,
    /// for at most `MAX_TOOL_ROUNDS` rounds. If the server rejects tools,
    /// the request is sent again without them (and the model gets none for
    /// the rest of the session).
    ///
    /// History afterwards:
    /// - complete reply: user message, tool rounds and reply are kept
    /// - cancelled: the turn so far and the partial reply (what was shown)
    ///   are kept; if no answer text arrived yet, the turn is dropped
    /// - error: the turn is dropped
    // Each argument is a separate concern of one request; a struct for
    // them would only move the list elsewhere.
    #[allow(clippy::too_many_arguments)]
    pub async fn send(
        &mut self,
        client: &Client,
        model: &ModelConfig,
        api_key: Option<&str>,
        text: &str,
        tools: &[serde_json::Value],
        on_delta: impl FnMut(Delta),
        cancel: impl Future<Output = ()>,
    ) -> Result<Reply, ClientError> {
        let tools = Toolset {
            definitions: tools.to_vec(),
            ..Toolset::default()
        };
        self.send_with(
            client,
            model,
            api_key,
            text,
            &tools,
            on_delta,
            |_: &Ask| Approval::Deny,
            cancel,
        )
        .await
    }

    /// `send` with MCP tools and the shell: a call of one runs only if it
    /// is allowed, or `approve` says so (asking the user).
    #[allow(clippy::too_many_arguments)]
    pub async fn send_with(
        &mut self,
        client: &Client,
        model: &ModelConfig,
        api_key: Option<&str>,
        text: &str,
        tools: &Toolset<'_>,
        mut on_delta: impl FnMut(Delta),
        mut approve: impl FnMut(&Ask) -> Approval,
        cancel: impl Future<Output = ()>,
    ) -> Result<Reply, ClientError> {
        let start = self.history.len();
        let typed = self.typed.take();
        let images = std::mem::take(&mut self.images);
        self.history.push(Message {
            typed: typed.clone(),
            images: images.clone(),
            ..Message::new(Role::User, text)
        });
        let from_model = |role: Role, content: String| Message {
            model: Some(model.name.clone()),
            ..Message::new(role, content)
        };
        tokio::pin!(cancel);
        let mut partial = String::new();
        let mut round = 0;
        let mut stats = Stats::default();
        let mut last_usage = None;
        self.last_stats = None;
        // A new image: try it, even with a model that rejected images
        // before (its server may have changed).
        if !images.is_empty() {
            self.no_images.remove(&model.name);
        }
        let outcome = 'rounds: loop {
            let send_images = !self.no_images.contains(&model.name);
            self.images_sent = send_images && self.history.iter().any(|m| !m.images.is_empty());
            let offered = if round + 1 < MAX_TOOL_ROUNDS && !self.no_tools.contains(&model.name) {
                &tools.definitions[..]
            } else {
                &[]
            };
            partial.clear();
            // For an estimate if the server sends no token counts.
            let mut written = 0;
            let result = {
                let stream = client.stream_images(
                    model,
                    api_key,
                    &self.history,
                    offered,
                    send_images,
                    |d| {
                        match d {
                            Delta::Text(text) => {
                                partial.push_str(text);
                                written += text.chars().count();
                            }
                            Delta::Thinking(text) => written += text.chars().count(),
                            _ => {}
                        }
                        on_delta(d);
                    },
                );
                tokio::select! {
                    r = stream => Some(r),
                    () = &mut cancel => None,
                }
            };
            match result {
                None => break None,
                Some(Err(ClientError::ToolsUnsupported(_))) if !offered.is_empty() => {
                    self.no_tools.insert(model.name.clone());
                    on_delta(Delta::Note(
                        "This model can't use tools here; answering without them.",
                    ));
                }
                Some(Err(e @ ClientError::ImagesUnsupported(_))) => {
                    self.no_images.insert(model.name.clone());
                    // The message is about its new image: without it the
                    // question makes no sense.
                    if !images.is_empty() {
                        break Some(Err(e));
                    }
                    on_delta(Delta::Note(
                        "This model can't see images; sending the conversation without them.",
                    ));
                }
                Some(Err(e)) => break Some(Err(e)),
                Some(Ok(answer)) => {
                    stats.add(&answer, written);
                    last_usage = answer.usage;
                    if answer.tool_calls.is_empty() {
                        break Some(Ok(answer.text));
                    }
                    let calls = answer.tool_calls.clone();
                    self.history.push(Message {
                        tool_calls: answer.tool_calls,
                        ..from_model(Role::Assistant, answer.text)
                    });
                    for call in &calls {
                        let name = call.function.name.as_str();
                        let arguments = call.function.arguments.as_str();
                        let mcp_tool = tools.mcp.and_then(|mcp| Some((mcp, mcp.find(name)?)));
                        let shell = tools.shell.filter(|_| name == shell::TOOL_NAME);
                        let done = if let Some(access) = shell {
                            or_cancel(shell_call(access, arguments, &mut approve), &mut cancel)
                                .await
                        } else if let Some((mcp, (server, tool))) = mcp_tool {
                            let request = mcp::Request {
                                server: &server,
                                tool: &tool,
                                arguments,
                            };
                            or_cancel(mcp_call(mcp, &request, &mut approve), &mut cancel).await
                        } else {
                            Some(tools::run(call))
                        };
                        let Some(done) = done else {
                            // Stopped while it ran: the turn goes (a call
                            // without its result can't be sent again).
                            partial.clear();
                            break 'rounds None;
                        };
                        on_delta(Delta::Tool(&done.label));
                        self.history.push(Message {
                            tool_call_id: Some(call.id.clone()),
                            ..Message::new(Role::Tool, done.result)
                        });
                    }
                    round += 1;
                }
            }
        };
        if let Some(Ok(reply)) = &outcome {
            self.last_stats = Some(stats);
            // The last request plus its reply is what the next one starts
            // with.
            self.context = match last_usage {
                Some(crate::client::Usage {
                    prompt_tokens: Some(read),
                    completion_tokens: Some(written),
                }) => Some((read + written, false)),
                _ => {
                    let system = model.system_prompt.as_deref().unwrap_or("").chars().count();
                    let history = estimate_tokens(&self.history) + system.div_ceil(4);
                    Some((
                        history as u64 + reply.chars().count().div_ceil(4) as u64,
                        true,
                    ))
                }
            };
        }
        let (reply, kept) = match outcome {
            Some(Ok(reply)) => {
                self.history
                    .push(from_model(Role::Assistant, reply.clone()));
                (Ok(Reply::Complete(reply)), true)
            }
            Some(Err(e)) => {
                self.history.truncate(start);
                (Err(e), false)
            }
            None => {
                let kept = !partial.is_empty();
                if kept {
                    self.history
                        .push(from_model(Role::Assistant, partial.clone()));
                } else {
                    self.history.truncate(start);
                }
                (Ok(Reply::Cancelled(partial)), kept)
            }
        };
        self.last_sent = Some((text.to_string(), kept.then_some(start)));
        self.last_typed = typed;
        self.last_images = images;
        reply
    }
}

/// What the user is asked to allow.
pub enum Ask<'a> {
    /// A call of an MCP server's tool.
    Mcp(&'a mcp::Request<'a>),
    /// A shell command; `always`: what "always allow" would allow
    /// (`None`: not offered).
    Shell {
        command: &'a str,
        dir: &'a Path,
        always: Option<&'a str>,
    },
}

/// Ask the user whether a tool call may run: what it is and its
/// arguments, then Yes / Always (this session) / No. Cancelled means no.
fn ask_approval(
    ask: &Ask,
    view: &mut ReplyView,
    out: &mut impl Write,
    ui: &mut dyn Ui,
    color: bool,
) -> io::Result<Approval> {
    view.pause(out)?;
    let bold = console::Style::new().bold().force_styling(color);
    let dim = console::Style::new().dim().force_styling(color);
    let always = match ask {
        Ask::Mcp(request) => {
            writeln!(
                out,
                "⚙ {} wants to run {}",
                request.server,
                bold.apply_to(request.tool)
            )?;
            for line in request.shown_arguments(12).lines() {
                writeln!(out, "  {}", dim.apply_to(line))?;
            }
            Some(format!("Always allow {} (this session)", request.tool))
        }
        Ask::Shell {
            command,
            dir,
            always,
        } => {
            let home = dirs::home_dir();
            writeln!(
                out,
                "⚙ The model wants to run a command in {}:",
                save::shown(dir, home.as_deref())
            )?;
            for line in command.lines() {
                writeln!(out, "  {}", bold.apply_to(line))?;
            }
            always.map(|prefix| format!("Always allow \"{prefix} …\" (this session)"))
        }
    };
    out.flush()?;
    let mut items = vec!["Yes".to_string()];
    items.extend(always.clone());
    items.push("No".to_string());
    let answer = match ui.select("Allow it?", &items, 0)? {
        Some(0) => Approval::Once,
        Some(1) if always.is_some() => Approval::Always,
        _ => Approval::Deny,
    };
    view.resume(out)?;
    Ok(answer)
}

/// `job`, unless `cancel` completes first.
async fn or_cancel<T>(
    job: impl Future<Output = T>,
    cancel: &mut (impl Future<Output = ()> + Unpin),
) -> Option<T> {
    tokio::select! {
        done = job => Some(done),
        () = cancel => None,
    }
}

/// Run the model's shell command if it is allowed or the user approves
/// it.
async fn shell_call(
    access: shell::Access<'_>,
    arguments: &str,
    approve: &mut impl FnMut(&Ask) -> Approval,
) -> tools::Outcome {
    let command = match shell::command_of(arguments) {
        Ok(command) => command,
        Err(e) => {
            return tools::Outcome {
                label: "tried to run a command, without one".to_string(),
                result: serde_json::json!({"error": e}).to_string(),
            };
        }
    };
    let shown = shell::short(&command, 60);
    let always = shell::always_prefix(&command);
    let allowed = access.allows(&command)
        || match approve(&Ask::Shell {
            command: &command,
            dir: &access.shell.dir,
            always: always.as_deref(),
        }) {
            Approval::Once => true,
            Approval::Always => {
                if let Some(prefix) = &always {
                    access.shell.allow(prefix);
                }
                true
            }
            Approval::Deny => false,
        };
    if !allowed {
        return tools::Outcome {
            label: format!("not allowed: {shown}"),
            result: serde_json::json!({"error": "The user did not allow this command."})
                .to_string(),
        };
    }
    let ran = access
        .shell
        .run(&command, Some(shell::TOOL_TIMEOUT), |_| {})
        .await;
    tools::Outcome {
        label: format!("ran {shown} ({})", ran.ending()),
        result: ran.result(),
    }
}

/// The tools offered for a reply.
#[derive(Default)]
pub struct Toolset<'a> {
    /// OpenAI `tools` entries (built-in and MCP).
    pub definitions: Vec<serde_json::Value>,
    /// Where calls of MCP tools go.
    pub mcp: Option<&'a Mcp>,
    /// The shell tool, if offered.
    pub shell: Option<shell::Access<'a>>,
}

/// The tools for `model`: none if it doesn't use tools; else the built-in
/// ones, those of the ready MCP servers and the shell (if turned on).
/// `only_allowed`: nobody can approve, so just what runs without asking
/// (the shell only with `"allowed_commands"`).
fn toolset<'a>(
    model: &ModelConfig,
    mcp: Option<&'a Mcp>,
    shell: Option<shell::Access<'a>>,
    only_allowed: bool,
) -> Toolset<'a> {
    if !model.uses_tools() {
        return Toolset::default();
    }
    let mut definitions = tools::definitions();
    if let Some(mcp) = mcp {
        definitions.extend(mcp.definitions(only_allowed));
    }
    let shell = shell.filter(|s| !only_allowed || !s.allowed.is_empty());
    if let Some(access) = &shell {
        definitions.push(access.definition(only_allowed));
    }
    Toolset {
        definitions,
        mcp,
        shell,
    }
}

/// Run an MCP tool call if it is allowed or the user approves it.
async fn mcp_call(
    mcp: &Mcp,
    request: &mcp::Request<'_>,
    approve: &mut impl FnMut(&Ask) -> Approval,
) -> tools::Outcome {
    let (server, tool) = (request.server, request.tool);
    let allowed = mcp.allowed(server, tool)
        || match approve(&Ask::Mcp(request)) {
            Approval::Once => true,
            Approval::Always => {
                mcp.allow(server, tool);
                true
            }
            Approval::Deny => false,
        };
    if !allowed {
        return tools::Outcome {
            label: format!("{tool} ({server}): not allowed"),
            result: serde_json::json!({"error": "The user did not allow this tool call."})
                .to_string(),
        };
    }
    match mcp.call(server, tool, request.arguments).await {
        Ok(result) => tools::Outcome {
            label: format!("used {tool} ({server})"),
            result,
        },
        Err(e) => tools::Outcome {
            label: format!("{tool} ({server}) failed: {e}"),
            result: serde_json::json!({"error": e}).to_string(),
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Complete(String),
    /// Stopped by the user; holds the text received so far.
    Cancelled(String),
}

/// Ctrl+C handling: while a reply is streaming, Ctrl+C cancels it;
/// otherwise it quits the app.
pub struct Interrupts {
    rx: watch::Receiver<u64>,
    replying: Arc<AtomicBool>,
    /// Keeps the channel open when there is no signal task (tests).
    _tx: Option<watch::Sender<u64>>,
}

impl Interrupts {
    /// Install the Ctrl+C handler on `rt`.
    ///
    /// `quit_when_idle`: quit on Ctrl+C while no reply or wizard is running.
    /// Use it only for piped input. In a terminal the line editor reads
    /// Ctrl+C as a key, so a signal there can only be a late one from a
    /// wizard prompt that was just cancelled; quitting on it would be wrong.
    pub fn install(rt: &Runtime, quit_when_idle: bool) -> Self {
        let (tx, rx) = watch::channel(0u64);
        let replying = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&replying);
        rt.spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if flag.load(Ordering::SeqCst) {
                    tx.send_modify(|n| *n += 1);
                } else if quit_when_idle {
                    // Use stderr: the REPL holds the stdout lock while it
                    // waits for input, so println! would block forever.
                    eprintln!();
                    std::process::exit(130);
                }
            }
        });
        Self {
            rx,
            replying,
            _tx: None,
        }
    }

    /// Interrupts triggered by hand through the returned sender.
    #[cfg(test)]
    pub fn manual() -> (watch::Sender<u64>, Self) {
        let (tx, rx) = watch::channel(0u64);
        let me = Self {
            rx,
            replying: Arc::new(AtomicBool::new(true)),
            _tx: Some(tx.clone()),
        };
        (tx, me)
    }

    /// Route Ctrl+C to the app (stop a reply / cancel a wizard) instead of
    /// quitting, and forget earlier interrupts.
    fn capture(&mut self) {
        self.rx.borrow_and_update();
        self.replying.store(true, Ordering::SeqCst);
    }

    /// Ctrl+C quits again.
    fn release(&self) {
        self.replying.store(false, Ordering::SeqCst);
    }

    /// Completes on the next interrupt.
    async fn next(&mut self) {
        if self.rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// One-shot mode: send `text` to `model`, stream the answer to `out` and
/// end it with a newline. Ctrl+C (through `interrupts`) stops it.
/// The outer `Err` is a failure to write `out`.
pub fn answer_once(
    rt: &Runtime,
    client: &Client,
    model: &ModelConfig,
    text: &str,
    images: Vec<String>,
    interrupts: &mut Interrupts,
    out: &mut impl Write,
) -> io::Result<Result<Reply, ClientError>> {
    let api_key = model.api_key();
    let mut session = Session::new();
    session.set_images(images);
    let mut write_err = None;
    let mut ends_with_newline = true;
    interrupts.capture();
    let tools = toolset(model, None, None, true).definitions;
    let result = rt.block_on(session.send(
        client,
        model,
        api_key.as_deref(),
        text,
        &tools,
        |delta| {
            // Only the answer: the output may go to a file or a script.
            if let Delta::Text(text) = delta
                && write_err.is_none()
            {
                ends_with_newline = text.ends_with('\n');
                write_err = write!(out, "{text}").and_then(|()| out.flush()).err();
            }
        },
        interrupts.next(),
    ));
    interrupts.release();
    if let Some(e) = write_err {
        return Err(e);
    }
    if !ends_with_newline {
        writeln!(out)?;
    }
    out.flush()?;
    Ok(result)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Exit,
    Clear,
    /// The overview, or more about one topic.
    Help(Option<String>),
    AddModel,
    /// Switch the active model; optional name.
    Model(Option<String>),
    Models,
    /// Send the last message again.
    Retry,
    /// Copy the last reply; optional `code` for its last code block.
    Copy(Option<String>),
    /// Show or hide the thinking of reasoning models; `on` / `off`.
    Thinking(Option<String>),
    /// Turn Markdown formatting of replies on or off.
    Format(Option<String>),
    /// Show tokens and speed after each answer, or not.
    Stats(Option<String>),
    /// Save the conversation; optional file name.
    Save(Option<String>),
    /// Continue a saved conversation; optional file name.
    Load(Option<String>),
    /// Write a message in the user's editor; optional start of it.
    Edit(Option<String>),
    /// Save conversations automatically, or not.
    AutoSave(Option<String>),
    /// Set up or change what models are told about the user.
    Profile,
    /// The MCP servers, their state and tools.
    Mcp,
    /// The instructions for this session: edit, set (text), `show` or
    /// `reset`.
    Instructions(Option<String>),
    /// Summarise the older conversation; optional focus.
    Compact(Option<String>),
    /// Input history across sessions: `on`, `off` or `clear`.
    History(Option<String>),
    /// Optional model name given after the command.
    EditModel(Option<String>),
    RemoveModel(Option<String>),
    Unknown(String),
}

/// Parse a slash command. Returns `None` for normal chat input, including
/// any multi-line text.
pub fn parse_command(line: &str) -> Option<Command> {
    let line = line.trim();
    if line.contains('\n') {
        return None;
    }
    let rest = line.strip_prefix('/')?;
    let (name, arg) = match rest.split_once(char::is_whitespace) {
        Some((name, arg)) => (name, Some(arg.trim().to_string()).filter(|a| !a.is_empty())),
        None => (rest, None),
    };
    Some(match name {
        "exit" | "quit" => Command::Exit,
        "clear" => Command::Clear,
        "help" => Command::Help(arg),
        "add-model" => Command::AddModel,
        "model" => Command::Model(arg),
        "models" => Command::Models,
        "copy" => Command::Copy(arg),
        "retry" => Command::Retry,
        "thinking" => Command::Thinking(arg),
        "format" => Command::Format(arg),
        "stats" => Command::Stats(arg),
        "save" => Command::Save(arg),
        "load" => Command::Load(arg),
        "edit" => Command::Edit(arg),
        "autosave" => Command::AutoSave(arg),
        "profile" => Command::Profile,
        "instructions" => Command::Instructions(arg),
        "mcp" => Command::Mcp,
        "compact" => Command::Compact(arg),
        "history" => Command::History(arg),
        "edit-model" => Command::EditModel(arg),
        "remove-model" => Command::RemoveModel(arg),
        _ => Command::Unknown(line.to_string()),
    })
}

/// Where a command is listed in the `/help` overview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Chat,
    Conversations,
    Models,
    Settings,
    /// Only in the overview's last lines (`/help`, `/exit`).
    Other,
}

const GROUPS: [(Group, &str); 4] = [
    (Group::Chat, "Chat"),
    (Group::Conversations, "Conversations"),
    (Group::Models, "Models"),
    (Group::Settings, "Settings"),
];

/// A slash command: Tab completion and `/help`.
pub struct CommandInfo {
    pub name: &'static str,
    /// Shown next to the name by Tab completion.
    pub description: &'static str,
    /// The command takes a model name as argument.
    pub takes_model: bool,
    pub group: Group,
    /// One line in the `/help` overview.
    pub summary: &'static str,
    /// `/help NAME`: every form, examples, what is saved.
    pub details: &'static str,
}

pub const COMMANDS: &[CommandInfo] = &[
    CommandInfo {
        name: "/edit",
        description: "write a message in your editor ($VISUAL / $EDITOR; also Ctrl+O)",
        takes_model: false,
        group: Group::Chat,
        summary: "write a message in your editor",
        details: "  /edit           open your editor with an empty message
  /edit TEXT      start with TEXT, e.g. /edit Review this:

Ctrl+O does the same with what you typed so far. Save and close the editor,
and the text is in the input line: Enter sends it, Ctrl+C discards it.
The editor is $VISUAL, else $EDITOR, else the one saved as \"editor\" in the
config (asked the first time).",
    },
    CommandInfo {
        name: "/retry",
        description: "send the last message again",
        takes_model: false,
        group: Group::Chat,
        summary: "send your last message again",
        details: "  /retry          send your last message again and replace the answer

It goes to the current model, so /model other and then /retry compares
two models' answers.",
    },
    CommandInfo {
        name: "/copy",
        description: "copy the last reply (/copy code: its last code block)",
        takes_model: false,
        group: Group::Chat,
        summary: "copy the last reply",
        details: "  /copy           copy the last reply to the clipboard
  /copy code      copy only its last code block",
    },
    CommandInfo {
        name: "/compact",
        description: "summarise the older conversation (all: everything; or what matters most)",
        takes_model: false,
        group: Group::Chat,
        summary: "summarise the older conversation to make room",
        details: "  /compact        summarise all but your last 2 messages and their answers
  /compact all    summarise everything, the last answers too
  /compact FOCUS  tell the model what matters most,
                  e.g. /compact keep the SQL queries, /compact all keep the end

The summary replaces the messages, so the conversation takes less of the
model's context. Ctrl+C stops it and nothing changes. For a new topic,
/clear is usually better.",
    },
    CommandInfo {
        name: "/instructions",
        description: "change what models are told to do, this session only (show, reset)",
        takes_model: false,
        group: Group::Chat,
        summary: "change what models are told to do, for this session",
        details: "  /instructions         open your editor with the instructions in use
  /instructions TEXT    set them directly, e.g. /instructions Be brief.
  /instructions show    show the instructions in use
  /instructions reset   go back to each model's own instructions

They replace every model's own instructions (\"system_prompt\" in the
config) until you quit, also after /model and /clear. They aren't saved.",
    },
    CommandInfo {
        name: "/clear",
        description: "start a new conversation",
        takes_model: false,
        group: Group::Chat,
        summary: "start a new conversation",
        details: "  /clear          start a new conversation

The model forgets everything said so far. The old conversation stays saved
(if auto-save is on) and /load brings it back.",
    },
    CommandInfo {
        name: "/save",
        description: "save the conversation as Markdown (optional file name)",
        takes_model: false,
        group: Group::Conversations,
        summary: "save the conversation as Markdown",
        details: "  /save           save to the conversations folder (the auto-save file)
  /save FILE      save to FILE, e.g. /save notes.md or /save ~/Documents/
                  (a folder gets a generated file name)

An existing file is never replaced without asking. Attached files and the
thinking of reasoning models aren't saved.",
    },
    CommandInfo {
        name: "/load",
        description: "continue a saved conversation (choose one, or a file name)",
        takes_model: false,
        group: Group::Conversations,
        summary: "continue a saved conversation",
        details: "  /load           choose from your saved conversations, the latest first
  /load FILE      load a file: a path, or a name from the conversations
                  folder (.md can be left out)

It replaces the current conversation and goes to the active model with your
next message. Files attached with @ aren't saved, so attach them again.
Also from the shell: inputoutput -c (the last one), --resume FILE.",
    },
    CommandInfo {
        name: "/autosave",
        description: "save conversations automatically (on/off)",
        takes_model: false,
        group: Group::Conversations,
        summary: "save conversations automatically, or not",
        details: "  /autosave       show whether it is on
  /autosave on    save each conversation after every reply (the default)
  /autosave off   keep conversations in memory until you /save them

Saved in the config (\"auto_save\"). The files are in
~/.local/share/inputoutput/conversations/.",
    },
    CommandInfo {
        name: "/model",
        description: "switch the model",
        takes_model: true,
        group: Group::Models,
        summary: "switch the model",
        details: "  /model          choose the model from a list (also Ctrl+X)
  /model NAME     switch to NAME, e.g. /model local (Tab completes names)

The conversation continues with the new model. The choice is saved in the
config (\"active_model\").",
    },
    CommandInfo {
        name: "/models",
        description: "list the models",
        takes_model: false,
        group: Group::Models,
        summary: "list the models",
        details: "  /models         list the models; * marks the one in use",
    },
    CommandInfo {
        name: "/add-model",
        description: "add a model connection",
        takes_model: false,
        group: Group::Models,
        summary: "add a model",
        details: "  /add-model      add a model: asks for its name, the server's URL, the
                  API key and the model ID (picked from the server's list)

Saved in the config (\"models\"). Ctrl+C cancels.",
    },
    CommandInfo {
        name: "/edit-model",
        description: "change a model connection",
        takes_model: true,
        group: Group::Models,
        summary: "change a model",
        details: "  /edit-model        choose a model to change
  /edit-model NAME   change NAME: the same questions as /add-model, with
                     its current answers; also whether it gets your profile

Saved in the config. Ctrl+C cancels.",
    },
    CommandInfo {
        name: "/remove-model",
        description: "remove a model connection",
        takes_model: true,
        group: Group::Models,
        summary: "remove a model",
        details: "  /remove-model        choose a model to remove
  /remove-model NAME   remove NAME (asks first)",
    },
    CommandInfo {
        name: "/mcp",
        description: "MCP servers: their state and tools",
        takes_model: false,
        group: Group::Models,
        summary: "the MCP servers, their state and tools",
        details: "  /mcp            list the MCP servers, their state and tools

Servers are set up under \"mcpServers\" in the config and start with the
app (restart after changes). A tool asks before it runs: Yes, Always (for
this session) or No. Tools in a server's \"allowed_tools\" never ask.",
    },
    CommandInfo {
        name: "/profile",
        description: "what models are told about you (name, language, …)",
        takes_model: false,
        group: Group::Settings,
        summary: "what models are told about you",
        details: "  /profile        set up or change your profile: name, language, region,
                  units and anything else (every question can stay empty)

Saved in the config (\"profile\") and sent with every conversation. To keep
it from a model, answer no to \"Share your profile\" in /edit-model.",
    },
    CommandInfo {
        name: "/thinking",
        description: "show or hide the thinking of reasoning models (on/off)",
        takes_model: false,
        group: Group::Settings,
        summary: "show or hide the thinking of reasoning models",
        details: "  /thinking       show whether it is shown
  /thinking on    show the thinking of reasoning models, dimmed
  /thinking off   hide it (the default)

Saved in the config (\"show_thinking\").",
    },
    CommandInfo {
        name: "/format",
        description: "turn formatting of replies on or off",
        takes_model: false,
        group: Group::Settings,
        summary: "format replies (Markdown), or not",
        details: "  /format         show whether it is on
  /format on      format Markdown in replies: headings, lists, code (default)
  /format off     show replies as the model wrote them

Saved in the config (\"format_replies\").",
    },
    CommandInfo {
        name: "/stats",
        description: "show tokens and speed after each answer (on/off)",
        takes_model: false,
        group: Group::Settings,
        summary: "show tokens and speed after each answer",
        details: "  /stats          show whether it is on
  /stats on       add a dimmed line after each answer:
                  452 tokens · 7.5 s · 60 tok/s · first token after 0.4 s
  /stats off      no such line (the default)

Saved in the config (\"show_stats\").",
    },
    CommandInfo {
        name: "/history",
        description: "input history across sessions (on/off/clear)",
        takes_model: false,
        group: Group::Settings,
        summary: "keep your inputs across sessions, or not",
        details: "  /history        show whether it is on and where the file is
  /history on     keep your inputs after you quit (the default)
  /history off    keep them for this session only
  /history clear  delete the stored inputs

Up recalls earlier inputs, Ctrl+R searches them. Saved in the config
(\"save_input_history\"; \"history_size\" sets how many, default 1000).",
    },
    CommandInfo {
        name: "/help",
        description: "show commands and keys",
        takes_model: false,
        group: Group::Other,
        summary: "show this help",
        details: "  /help             the commands, by group
  /help COMMAND     more about a command, e.g. /help model
  /help shortcuts   the keyboard shortcuts
  /help files       sending files with @",
    },
    CommandInfo {
        name: "/exit",
        description: "quit",
        takes_model: false,
        group: Group::Other,
        summary: "quit",
        details: "  /exit           quit (also /quit, or Ctrl+D on an empty line)",
    },
];

/// `/help shortcuts`.
pub const SHORTCUTS_HELP: &str = "\
Keyboard shortcuts:
  Enter                 send
  Shift+Enter           new line (terminals with the kitty keyboard protocol)
  Alt+Enter, Ctrl+J     new line (every terminal)
  \\ then Enter          continue on the next line
  Ctrl+X                choose the model (keeps what you typed)
  Ctrl+O                write the message in your editor ($VISUAL / $EDITOR)
  Tab                   complete commands, model names and @paths
  Up / Down             move between lines, recall earlier inputs
  Ctrl+R                search earlier inputs
  Ctrl+C                stop the reply / clear the input / cancel a wizard
  Ctrl+D                quit (on an empty line)";

/// `/help files`.
pub const FILES_HELP: &str = "\
Files:
  @path           send a file with the message, e.g. explain @src/main.rs
  @\"my notes.txt\" quotes for spaces; Tab completes paths
  @output         the output of your last !command (/help shell)

Text files go in as text; PNG, JPEG, GIF and WebP pictures go to models
that can see. Attached files are sent again with every later message, as
they are part of the conversation.";

/// `/help shell`.
pub const SHELL_HELP: &str = "\
Shell commands:
  !COMMAND        run it here and see its output, e.g. !git diff
                  (Ctrl+C stops it); nothing goes to the model
  @output         send the last command's output with a message,
                  e.g. Write a commit message for @output

Models can run commands too, with \"shell\": true in the config. Each
command is shown first: Yes, Always allow (this session) or No. Commands
starting with an entry in \"allowed_commands\" (e.g. \"git status\") run
without asking, unless they contain ; & | $ < > or backticks.

Commands run in your shell (zsh or bash) with your aliases and functions,
in the folder you started the app in. They get no input; the model's stop
after 2 minutes.";

/// `/help`: the commands by group, one line each.
pub fn help_overview() -> String {
    let mut text = String::new();
    for (group, title) in GROUPS {
        text.push_str(title);
        text.push('\n');
        for c in COMMANDS.iter().filter(|c| c.group == group) {
            text.push_str(&format!("  {:<15} {}\n", c.name, c.summary));
        }
    }
    text.push_str(
        "\n@path sends a file with a message. !command runs a command; @output\n\
         sends its output.\n\
         More: /help COMMAND (e.g. /help model), /help shortcuts, /help files,\n\
         /help shell. /exit or Ctrl+D quits.",
    );
    text
}

/// `/help TOPIC`: a command (with or without `/`), `shortcuts` (also `keys`) or `files`.
pub fn help_topic(topic: &str) -> Option<String> {
    let topic = topic.trim().trim_start_matches('/').to_lowercase();
    match topic.as_str() {
        "shortcuts" | "shortcut" | "keys" | "key" | "keyboard" => {
            return Some(SHORTCUTS_HELP.to_string());
        }
        "files" | "file" | "@" => return Some(FILES_HELP.to_string()),
        "shell" | "!" => return Some(SHELL_HELP.to_string()),
        _ => {}
    }
    let name = match topic.as_str() {
        "quit" => "exit",
        other => other,
    };
    COMMANDS
        .iter()
        .find(|c| &c.name[1..] == name)
        .map(|c| format!("{}: {}\n{}", c.name, c.summary, c.details))
}

/// What `/help TOPIC` completes: command names without `/`, and the
/// extra topics.
pub fn help_topics() -> impl Iterator<Item = &'static str> {
    COMMANDS
        .iter()
        .map(|c| &c.name[1..])
        .chain(["shortcuts", "files", "shell"])
}

/// An on/off setting with a command, saved in the config.
struct Toggle {
    command: &'static str,
    /// The config key.
    key: &'static str,
    /// What it is about, for messages: "{subject} is {state}."
    subject: &'static str,
    /// How "on" and "off" read in messages.
    states: (&'static str, &'static str),
    get: fn(&Config) -> bool,
    set: fn(&mut Config, bool),
}

const THINKING: Toggle = Toggle {
    command: "/thinking",
    key: "show_thinking",
    subject: "The thinking of reasoning models",
    states: ("shown", "hidden"),
    get: Config::show_thinking,
    set: |c, v| c.show_thinking = Some(v),
};

const HISTORY: Toggle = Toggle {
    command: "/history",
    key: "save_input_history",
    subject: "Input history across sessions",
    states: ("on", "off"),
    get: Config::save_input_history,
    set: |c, v| c.save_input_history = Some(v),
};

const AUTOSAVE: Toggle = Toggle {
    command: "/autosave",
    key: "auto_save",
    subject: "Auto-save",
    states: ("on", "off"),
    get: Config::auto_save,
    set: |c, v| c.auto_save = Some(v),
};

const STATS: Toggle = Toggle {
    command: "/stats",
    key: "show_stats",
    subject: "The statistics line after answers",
    states: ("shown", "hidden"),
    get: Config::show_stats,
    set: |c, v| c.show_stats = Some(v),
};

const FORMAT: Toggle = Toggle {
    command: "/format",
    key: "format_replies",
    subject: "Formatting of replies",
    states: ("on", "off"),
    get: Config::format_replies,
    set: |c, v| c.format_replies = Some(v),
};

/// The prompt: `[local] ❯ `, or with how full the context is,
/// `[local · 3.2k/32k] ❯ `.
pub fn prompt(model: Option<&ModelConfig>, context: Option<&str>) -> String {
    let name = model.map_or("no model", |m| m.name.as_str());
    match context {
        Some(context) => format!("[{name} · {context}] ❯ "),
        None => format!("[{name}] ❯ "),
    }
}

/// `3.2k/32k`, `~3.2k` (estimated, no known limit).
fn context_label((used, estimated): (u64, bool), limit: Option<u64>) -> String {
    let about = if estimated { "~" } else { "" };
    let used = short_count(used);
    match limit {
        Some(limit) => format!("{about}{used}/{}", short_count(limit)),
        None => format!("{about}{used}"),
    }
}

/// A warning when the context passes 80, 95 or 100 % of `limit` (each
/// once per conversation); `warned` is the highest level shown so far.
fn context_warning(used: u64, limit: u64, warned: &mut u8) -> Option<String> {
    let percent = used.saturating_mul(100) / limit.max(1);
    let level = match percent {
        100.. => 100,
        95.. => 95,
        80.. => 80,
        _ => 0,
    };
    if level <= *warned {
        return None;
    }
    *warned = level;
    let (used, limit) = (short_count(used), short_count(limit));
    Some(if level == 100 {
        format!(
            "This conversation uses {used} tokens, more than the model's {limit}: the server \
             may drop the oldest messages. /compact makes room."
        )
    } else {
        format!("This conversation uses {used} of {limit} tokens. /compact makes room.")
    })
}

/// `model` as it is sent: with the session's instructions instead of its
/// own, if set, then the user's profile, if it shares it.
fn request_model<'m>(
    config: &Config,
    session: &Session,
    model: &'m ModelConfig,
) -> std::borrow::Cow<'m, ModelConfig> {
    match &session.instructions {
        None => config.request_model(model),
        Some(instructions) => {
            let model = ModelConfig {
                system_prompt: Some(instructions.clone()),
                ..model.clone()
            };
            std::borrow::Cow::Owned(config.request_model(&model).into_owned())
        }
    }
}

pub struct Repl<'a> {
    pub rt: &'a Runtime,
    pub client: &'a Client,
    pub config: Config,
    pub config_path: PathBuf,
    /// Show the "thinking…" indicator and the model's thinking (only on a
    /// real terminal).
    pub interactive: bool,
    /// Use colours (a terminal, and `NO_COLOR` not set).
    pub color: bool,
    pub interrupts: Interrupts,
    /// Prompts for the wizard; `None` when not running in a terminal.
    pub ui: Option<Box<dyn Ui>>,
    /// The conversation to start with (`--continue`, `--resume FILE`).
    pub start: Start,
    /// Tell the terminal how to bring the chat back after a restart
    /// (OSC 7577), if it supports that.
    pub resume: Option<Resume>,
    /// Where conversations are saved (`/save`, auto-save, `/load`);
    /// `None` without a home folder.
    pub conversations: Option<PathBuf>,
    /// The editor from `$VISUAL` / `$EDITOR`, if set.
    pub env_editor: Option<String>,
    /// The MCP servers (started before the chat).
    pub mcp: Mcp,
    /// The shell tool's session state (where commands run, what the user
    /// allowed).
    pub shell: Shell,
}

impl Repl<'_> {
    /// Read inputs until end of input, Ctrl+D or `/exit`.
    pub fn run(&mut self, input: impl InputSource, mut out: impl Write) -> io::Result<()> {
        let result = self.chat(input, &mut out);
        self.rt.block_on(self.mcp.shutdown());
        // The chat is over: nothing for the terminal to show any more.
        let cleared = self.status(State::Clear, "", &mut out);
        result?;
        cleared?;
        // The user quit (an error may mean the terminal is gone, when the
        // record is needed): nothing to bring back.
        if self.interactive
            && let Some(report) = self.resume.as_mut().and_then(|r| r.quit(resume::now()))
        {
            write!(out, "{report}")?;
            out.flush()?;
        }
        Ok(())
    }

    /// Tell the terminal how to resume the chat: continue `file` (the
    /// conversation's), or nothing without one. Only what changed.
    fn report_resume(&mut self, file: Option<&Path>, out: &mut impl Write) -> io::Result<()> {
        let Some(resume) = self.resume.as_mut().filter(|_| self.interactive) else {
            return Ok(());
        };
        let cwd = std::env::current_dir().ok();
        if let Some(report) = resume.update(file, cwd.as_deref(), resume::now()) {
            write!(out, "{report}")?;
            out.flush()?;
        }
        Ok(())
    }

    /// The editor had the terminal and may have reported its own resume
    /// command: report ours again.
    fn editor_closed(&mut self) {
        if let Some(resume) = self.resume.as_mut() {
            resume.forget();
        }
    }

    fn chat(&mut self, mut input: impl InputSource, mut out: impl Write) -> io::Result<()> {
        let mut session = Session::new();
        if self.config.active().is_none() && !self.config.models.is_empty() {
            self.choose_at_startup(&mut out)?;
        }
        // Once, in a terminal, until the user sets up a profile or says
        // "never" (`/profile` works any time).
        if self.interactive && self.ui.is_some() && self.config.offer_profile() {
            self.wizard(&mut out, Self::offer_profile, None)?;
        }
        match std::mem::take(&mut self.start) {
            Start::New => {}
            Start::Latest => self.load_latest(&mut session, &mut out)?,
            Start::File(file) => self.load_file(&mut session, &file, &mut out)?,
        }
        loop {
            // E.g. after the first auto-save, /load or /clear.
            self.report_resume(session.file.as_deref(), &mut out)?;
            self.report_mcp_failures(&mut out)?;
            if let Some(notice) = self.shell.take_notice() {
                let dim = console::Style::new().dim().force_styling(self.color);
                writeln!(out, "{}\n", dim.apply_to(notice))?;
            }
            input.set_model_names(&names(&self.config));
            // How full the context is, in a terminal (piped output stays
            // as it is).
            let context = session.context().filter(|_| self.interactive).map(|c| {
                let limit = self.config.active().and_then(|m| {
                    m.context_window
                        .or_else(|| session.limits.get(&m.name).copied().flatten())
                });
                context_label(c, limit)
            });
            let text =
                match input.read(&prompt(self.config.active(), context.as_deref()), &mut out)? {
                    Input::Text(text) => text,
                    Input::Interrupted => continue,
                    Input::Eof => return Ok(()),
                    Input::ChooseModel => {
                        // The text typed so far waits in the editor.
                        writeln!(out)?;
                        self.wizard(&mut out, Self::choose_model, None)?;
                        continue;
                    }
                    Input::EditMessage => {
                        // Starts with the text typed so far.
                        writeln!(out)?;
                        self.edit(None, &mut input, &mut out)?;
                        self.editor_closed();
                        continue;
                    }
                };
            let text = text.trim();
            if text.is_empty() {
                continue;
            }

            // `!command`: one line starting with `!`.
            if let Some(command) = text.strip_prefix('!').filter(|_| !text.contains('\n')) {
                self.run_user_command(&mut session, command.trim(), &mut out)?;
                continue;
            }
            match parse_command(text) {
                Some(Command::Exit) => return Ok(()),
                Some(Command::Clear) => {
                    session.clear();
                    writeln!(out, "Conversation cleared.")?;
                }
                Some(Command::Help(None)) => writeln!(out, "{}\n", help_overview())?,
                Some(Command::Help(Some(topic))) => match help_topic(&topic) {
                    Some(text) => writeln!(out, "{text}\n")?,
                    None => writeln!(out, "No help for \"{topic}\". /help lists the commands.\n")?,
                },
                Some(Command::AddModel) => self.wizard(&mut out, Self::add_model, None)?,
                Some(Command::Model(name)) => self.wizard(&mut out, Self::choose_model, name)?,
                Some(Command::Models) => self.list_models(&mut out)?,
                Some(Command::Retry) => self.retry(&mut session, &mut out)?,
                Some(Command::Copy(what)) => self.copy(&session, what.as_deref(), &mut out)?,
                Some(Command::Thinking(what)) => {
                    self.toggle(&THINKING, what.as_deref(), &mut out)?
                }
                Some(Command::Format(what)) => self.toggle(&FORMAT, what.as_deref(), &mut out)?,
                Some(Command::Stats(what)) => self.toggle(&STATS, what.as_deref(), &mut out)?,
                Some(Command::Save(file)) => self.save(&mut session, file.as_deref(), &mut out)?,
                Some(Command::Edit(text)) => {
                    let text = text.unwrap_or_default();
                    self.edit(Some(&text), &mut input, &mut out)?;
                    self.editor_closed();
                }
                Some(Command::AutoSave(what)) => {
                    self.toggle(&AUTOSAVE, what.as_deref(), &mut out)?
                }
                Some(Command::Load(file)) => self.load(&mut session, file.as_deref(), &mut out)?,
                Some(Command::Profile) => self.wizard(&mut out, Self::profile, None)?,
                Some(Command::Mcp) => self.list_mcp(&mut out)?,
                Some(Command::Instructions(what)) => {
                    self.instructions(&mut session, what.as_deref(), &mut input, &mut out)?;
                }
                Some(Command::Compact(focus)) => {
                    self.compact(&mut session, focus.as_deref(), &mut out)?
                }
                Some(Command::History(what)) => {
                    self.history(what.as_deref(), &mut input, &mut out)?
                }
                Some(Command::EditModel(name)) => self.wizard(&mut out, Self::edit_model, name)?,
                Some(Command::RemoveModel(name)) => {
                    self.wizard(&mut out, Self::remove_model, name)?
                }
                Some(Command::Unknown(cmd)) => {
                    writeln!(out, "Unknown command: {cmd} (type /help)")?;
                }
                None => self.send_message(&mut session, text, &mut out)?,
            }
        }
    }

    /// Send a message typed by the user, with the files it mentions
    /// (`@path`). If a file can't be attached, nothing is sent.
    fn send_message(
        &mut self,
        session: &mut Session,
        typed: &str,
        out: &mut impl Write,
    ) -> io::Result<()> {
        if self.config.active().is_none() {
            return self.no_model(out);
        }
        let base = std::env::current_dir().unwrap_or_default();
        let home = dirs::home_dir();
        let attach::Expanded {
            text,
            files,
            images,
        } = match attach::expand(typed, &base, home.as_deref(), session.last_output()) {
            Ok(expanded) => expanded,
            Err(problem) => {
                let hint = if self.interactive {
                    " (press Up to edit the message)"
                } else {
                    ""
                };
                return writeln!(out, "{problem}. Nothing was sent{hint}.\n");
            }
        };
        for file in &files {
            writeln!(out, "Attached {}", file.summary())?;
        }
        if !files.is_empty() {
            // `/save` keeps the message as typed, not the files' contents.
            session.set_typed(typed);
        }
        session.set_images(images);
        self.reply(session, &text, out)
    }

    /// `!command`: run it in the start folder and show its output as it
    /// comes; `@output` sends it with a message. Ctrl+C stops it.
    fn run_user_command(
        &mut self,
        session: &mut Session,
        command: &str,
        out: &mut impl Write,
    ) -> io::Result<()> {
        if command.is_empty() {
            return writeln!(
                out,
                "Type a command after !, e.g. !git status. Then @output sends its output \
                 with a message.\n"
            );
        }
        out.flush()?;
        let dim = console::Style::new().dim().force_styling(self.color);
        let mut write_err = None;
        let mut ends_with_newline = true;
        self.interrupts.capture();
        let interrupts = &mut self.interrupts;
        let ran = self.rt.block_on(async {
            let run = self.shell.run(command, None, |text| {
                if write_err.is_none() && !text.is_empty() {
                    ends_with_newline = text.ends_with('\n');
                    write_err = write!(out, "{text}").and_then(|()| out.flush()).err();
                }
            });
            or_cancel(run, &mut std::pin::pin!(interrupts.next())).await
        });
        self.interrupts.release();
        if let Some(e) = write_err {
            return Err(e);
        }
        if !ends_with_newline {
            writeln!(out)?;
        }
        let Some(ran) = ran else {
            // After the terminal's `^C`.
            let newline = if self.interactive { "\n" } else { "" };
            return writeln!(
                out,
                "{newline}{}\n",
                dim.apply_to("[command stopped; nothing added]")
            );
        };
        if let shell::End::Failed(_) = ran.end {
            return writeln!(out, "Could not run it: {}\n", ran.ending());
        }
        session.set_last_output(command, &ran);
        // The exit code only when it failed (the model always gets it).
        let what = "@output sends it with a message";
        let line = match ran.end {
            shell::End::Exited(0) => format!("↳ {what}"),
            _ => format!("↳ {} · {what}", ran.ending()),
        };
        writeln!(out, "{}\n", dim.apply_to(line))
    }

    /// Stream one reply to `out`; Ctrl+C stops it.
    fn reply(&mut self, session: &mut Session, text: &str, out: &mut impl Write) -> io::Result<()> {
        let uses_tools = self.config.active().is_some_and(ModelConfig::uses_tools);
        self.wait_for_mcp(uses_tools, out)?;
        let Some(model) = self.config.active() else {
            return self.no_model(out);
        };
        let api_key = model.api_key();
        let model = request_model(&self.config, session, model);
        let model = model.as_ref();

        // Markdown is formatted only with colours in a terminal of known
        // size (needed to redraw a finished line).
        let screen = console::Term::stdout()
            .size_checked()
            .filter(|_| self.interactive && self.color && self.config.format_replies())
            .map(|(rows, cols)| (usize::from(rows), usize::from(cols)));
        let mut view = ReplyView::new(
            self.interactive,
            self.interactive && self.config.show_thinking(),
            self.color,
            screen,
        );
        self.status(State::Working, "Writing a reply", out)?;
        view.start(out)?;
        self.interrupts.capture();
        // Nobody to ask without a terminal: only tools that don't ask.
        let shell = self.config.shell().then_some(shell::Access {
            shell: &self.shell,
            allowed: &self.config.allowed_commands,
        });
        let tools = toolset(model, Some(&self.mcp), shell, self.ui.is_none());
        let shared = std::cell::RefCell::new((view, &mut *out, None::<io::Error>));
        let ui = &mut self.ui;
        let color = self.color;
        let result = self.rt.block_on(session.send_with(
            self.client,
            model,
            api_key.as_deref(),
            text,
            &tools,
            |delta| {
                let (view, out, err) = &mut *shared.borrow_mut();
                if err.is_none() {
                    *err = view.delta(delta, *out).err();
                }
            },
            |request| {
                let (view, out, err) = &mut *shared.borrow_mut();
                let Some(ui) = ui.as_mut().filter(|_| err.is_none()) else {
                    return Approval::Deny;
                };
                match ask_approval(request, view, *out, ui.as_mut(), color) {
                    Ok(answer) => answer,
                    Err(e) => {
                        *err = Some(e);
                        Approval::Deny
                    }
                }
            },
            self.interrupts.next(),
        ));
        self.interrupts.release();
        let (mut view, out, write_err) = shared.into_inner();
        if let Some(e) = write_err {
            return Err(e);
        }
        view.end(out)?;
        match &result {
            Ok(Reply::Complete(_)) => self.status(State::Done, "Reply finished", out)?,
            Ok(Reply::Cancelled(_)) => self.status(State::Idle, "Reply stopped", out)?,
            Err(e) => self.status(State::Error, &e.to_string(), out)?,
        }
        match result {
            Ok(Reply::Complete(_)) => {
                if self.config.show_stats()
                    && let Some(stats) = session.last_stats()
                {
                    let dim = console::Style::new().dim().force_styling(self.color);
                    writeln!(out, "{}", dim.apply_to(stats.line()))?;
                }
                if let Some(warning) = self.context_warning(session) {
                    let yellow = console::Style::new().yellow().force_styling(self.color);
                    writeln!(out, "{}", yellow.apply_to(format!("! {warning}")))?;
                }
                writeln!(out)?;
            }
            // What arrived stays in the conversation, so it is saved too.
            Ok(Reply::Cancelled(_)) => writeln!(out, "[reply stopped]\n")?,
            Err(e) => {
                writeln!(out, "error: {e}")?;
                match e {
                    ClientError::ImagesUnsupported(_) => writeln!(out, "{IMAGES_REJECTED_HINT}")?,
                    ClientError::Api { .. } if session.images_sent() => {
                        writeln!(out, "{IMAGES_HINT}")?;
                    }
                    _ => {}
                }
                return writeln!(out);
            }
        }
        self.autosave(session, out)
    }

    /// Before a reply: wait for MCP servers that are still starting (their
    /// tools would be missing); Ctrl+C stops waiting.
    fn wait_for_mcp(&mut self, uses_tools: bool, out: &mut impl Write) -> io::Result<()> {
        let starting = self.mcp.starting();
        if starting.is_empty() || !uses_tools {
            return Ok(());
        }
        let dim = console::Style::new().dim().force_styling(self.color);
        let which = starting.join(", ");
        writeln!(
            out,
            "{}",
            dim.apply_to(format!(
                "Waiting for MCP servers to start: {which} (Ctrl+C: answer without them)"
            ))
        )?;
        out.flush()?;
        self.interrupts.capture();
        let waited = self.rt.block_on(async {
            tokio::select! {
                () = self.mcp.wait() => true,
                () = self.interrupts.next() => false,
            }
        });
        self.interrupts.release();
        if !waited {
            writeln!(
                out,
                "{}",
                dim.apply_to("Not waiting: answering without them.")
            )?;
        }
        self.report_mcp_failures(out)
    }

    /// Tell the user about MCP servers that couldn't start (each once).
    fn report_mcp_failures(&self, out: &mut impl Write) -> io::Result<()> {
        let failures = self.mcp.new_failures();
        if failures.is_empty() {
            return Ok(());
        }
        let yellow = console::Style::new().yellow().force_styling(self.color);
        for (name, problem) in &failures {
            writeln!(
                out,
                "{}",
                yellow.apply_to(format!(
                    "! MCP server \"{name}\" could not start: {problem}"
                ))
            )?;
        }
        writeln!(out, "  /mcp shows all servers.\n")
    }

    /// `/mcp`: the servers, their state and tools.
    fn list_mcp(&self, out: &mut impl Write) -> io::Result<()> {
        if self.mcp.is_empty() {
            return writeln!(
                out,
                "No MCP servers. Add them to \"mcpServers\" in {} (see the README), \
                 then restart.\n",
                self.config_path.display()
            );
        }
        // Shown here: no separate warning needed.
        self.mcp.new_failures();
        writeln!(out, "MCP servers:")?;
        for line in self.mcp.describe() {
            writeln!(out, "{line}")?;
        }
        writeln!(
            out,
            "\nTools ask before they run, unless in \"allowed_tools\" or allowed this session.\n"
        )
    }

    /// Tell the terminal what the chat is doing (OSC 7501), in a terminal
    /// unless `status_reports` is off. The title is the active model.
    fn status(&self, state: State, msg: &str, out: &mut impl Write) -> io::Result<()> {
        if !self.interactive || !self.config.status_reports() {
            return Ok(());
        }
        let model = self.config.active().map(|m| m.name.as_str());
        write!(out, "{}", status::report(state, model, Some(msg)))?;
        out.flush()
    }

    /// Auto-save: write the conversation to its file in the conversations
    /// folder (owner-only) after it changed. Only in a terminal, so
    /// scripts that pipe a conversation in leave no files.
    fn autosave(&self, session: &mut Session, out: &mut impl Write) -> io::Result<()> {
        let Some(dir) = self.conversations.as_deref() else {
            return Ok(());
        };
        if !self.interactive || !self.config.auto_save() || session.history.is_empty() {
            return Ok(());
        }
        let now = jiff::ZonedDateTime::now();
        let path = match &session.file {
            Some(path) => path.clone(),
            None => save::unused_path(dir, &save::file_name(&session.history, &now)),
        };
        match save::write_private(&path, &save::markdown(&session.history, &now)) {
            Ok(()) => session.file = Some(path),
            Err(e) if !session.autosave_failed => {
                session.autosave_failed = true;
                let shown = save::shown(&path, dirs::home_dir().as_deref());
                writeln!(
                    out,
                    "! Could not auto-save the conversation to {shown}: {e}\n  \
                     (/save notes.md saves it somewhere else; /autosave off stops trying)\n"
                )?;
            }
            Err(_) => {}
        }
        Ok(())
    }

    /// After a reply in a terminal: find out the active model's context
    /// limit (once per model and session; the server has it loaded now),
    /// and warn if the conversation gets close to it.
    fn context_warning(&self, session: &mut Session) -> Option<String> {
        if !self.interactive {
            return None;
        }
        let model = self.config.active()?;
        let limit = match model.context_window {
            Some(limit) => Some(limit),
            None => *session.limits.entry(model.name.clone()).or_insert_with(|| {
                let key = model.api_key();
                self.rt
                    .block_on(self.client.context_window(model, key.as_deref()))
            }),
        }?;
        let (used, _) = session.context()?;
        context_warning(used, limit, &mut session.warned)
    }

    /// Models exist but none is active: let the user pick one.
    fn choose_at_startup(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.ui.is_none() {
            return writeln!(
                out,
                "No model selected. Choose one with /model <name>. Models: {}\n",
                names(&self.config).join(", ")
            );
        }
        self.wizard(out, Self::choose_model, None)
    }

    fn no_model(&self, out: &mut impl Write) -> io::Result<()> {
        let hint = if self.config.models.is_empty() {
            "Add one with /add-model."
        } else {
            "Choose one with /model."
        };
        writeln!(out, "No model selected. {hint}\n")
    }

    /// `/compact`: replace all but the last exchanges by the model's
    /// summary of them. Nothing changes if it's stopped or fails.
    fn compact(
        &mut self,
        session: &mut Session,
        focus: Option<&str>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let Some(model) = self.config.active() else {
            return self.no_model(out);
        };
        // "/compact all [focus]" includes the last exchanges.
        let (all, focus) = match focus {
            Some("all") => (true, None),
            Some(f) => match f.strip_prefix("all ") {
                Some(rest) => (true, Some(rest.trim()).filter(|r| !r.is_empty())),
                None => (false, Some(f)),
            },
            None => (false, None),
        };
        let all_hint = "/compact all includes them too.";
        let Some(split) = session.compact_split(all) else {
            if all || session.history().is_empty() {
                return writeln!(out, "Nothing to compact yet.\n");
            }
            return writeln!(
                out,
                "Nothing to compact yet: the last {COMPACT_KEEP} exchanges are kept word \
                 for word.\n{all_hint}\n"
            );
        };
        let older = &session.history()[..split];
        let before = estimate_tokens(older);
        if before < MIN_COMPACT_TOKENS {
            // Not worth asking the model: the summary wouldn't be shorter.
            let size = short_count(before as u64);
            return if all {
                writeln!(
                    out,
                    "Only about {size} tokens in the conversation, too little to compact.\n"
                )
            } else {
                writeln!(
                    out,
                    "Only about {size} tokens before your last {COMPACT_KEEP} exchanges, too \
                     little to compact.\n{all_hint}\n"
                )
            };
        }
        let api_key = model.api_key();
        let model = request_model(&self.config, session, model);
        let model = model.as_ref();

        let shown = older
            .iter()
            .filter(|m| matches!(m.role, Role::User | Role::Assistant) && !m.content.is_empty())
            .count();
        let mut request = older.to_vec();
        let mut prompt = COMPACT_PROMPT.to_string();
        if let Some(focus) = focus {
            prompt.push_str(&format!(" Pay special attention to: {focus}"));
        }
        request.push(Message::new(Role::User, prompt));

        writeln!(out, "Summarising {shown} messages…")?;
        // Shown only to those who want to see the model work (/thinking).
        let show = self.config.show_thinking();
        let mut view = ReplyView::new(self.interactive, show, self.color, None);
        view.thinking_label = "Summary";
        self.status(State::Working, "Summarising the conversation", out)?;
        view.start(out)?;
        let mut write_err = None;
        self.interrupts.capture();
        let result = self.rt.block_on(async {
            let stream = self.client.stream_images(
                model,
                api_key.as_deref(),
                &request,
                &[],
                !session.images_rejected(&model.name),
                |d| {
                    // The summary is shown like thinking; the model's own
                    // thinking about it isn't.
                    if let Delta::Text(text) = d
                        && write_err.is_none()
                    {
                        write_err = view.delta(Delta::Thinking(text), out).err();
                    }
                },
            );
            tokio::select! {
                r = stream => Some(r),
                () = self.interrupts.next() => None,
            }
        });
        self.interrupts.release();
        if let Some(e) = write_err {
            return Err(e);
        }
        view.end(out)?;

        let summary = match result {
            None => {
                self.status(State::Idle, "Compacting stopped", out)?;
                return writeln!(out, "[compacting stopped, nothing changed]\n");
            }
            Some(Err(e)) => {
                self.status(State::Error, &e.to_string(), out)?;
                return writeln!(out, "error: {e}\nNothing was changed.\n");
            }
            Some(Ok(answer)) => {
                self.status(State::Done, "Compacting finished", out)?;
                answer.text.trim().to_string()
            }
        };
        if summary.is_empty() {
            return writeln!(out, "The model gave no summary; nothing changed.\n");
        }
        let after = estimate_tokens(&summary_exchange(&summary, &model.name));
        if after >= before {
            // Short conversations don't shrink; replacing would only cost.
            return writeln!(
                out,
                "\nThe summary isn't shorter than the messages it would replace \
                 (about {} → {} tokens), so nothing changed.\n",
                short_count(before as u64),
                short_count(after as u64)
            );
        }
        session.replace_with_summary(split, &summary, &model.name);
        let s = if shown == 1 { "" } else { "s" };
        writeln!(
            out,
            "\nCompacted {shown} message{s} into a summary (about {} → {} tokens).\n",
            short_count(before as u64),
            short_count(after as u64)
        )?;
        self.autosave(session, out)
    }

    /// Replace the last turn with a new reply to the same message.
    fn retry(&mut self, session: &mut Session, out: &mut impl Write) -> io::Result<()> {
        // Check first, so the last turn isn't lost when nothing can be sent.
        if self.config.active().is_none() {
            return self.no_model(out);
        }
        let Some(text) = session.take_retry() else {
            return writeln!(out, "Nothing to retry yet.\n");
        };
        writeln!(out, "Retrying: {}", preview(&text))?;
        self.reply(session, &text, out)
    }

    /// Put the last reply (or its last code block) on the clipboard.
    fn copy(&self, session: &Session, what: Option<&str>, out: &mut impl Write) -> io::Result<()> {
        if !self.interactive {
            return writeln!(out, "/copy needs an interactive terminal.\n");
        }
        let Some(reply) = session
            .history
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.content.is_empty())
        else {
            return writeln!(out, "Nothing to copy yet.\n");
        };
        let (text, label) = match what {
            None => (reply.content.clone(), "the last reply"),
            Some("code") => match clipboard::last_code_block(&reply.content) {
                Some(code) => (code, "the last code block"),
                None => return writeln!(out, "The last reply has no code block.\n"),
            },
            Some(other) => {
                return writeln!(
                    out,
                    "Unknown /copy option \"{other}\". Use /copy or /copy code.\n"
                );
            }
        };
        write!(out, "{}", clipboard::osc52(&text))?;
        writeln!(
            out,
            "Copied {label} to the clipboard ({} characters).\n",
            text.chars().count()
        )
    }

    /// Write the conversation to a Markdown file: `file` (relative to the
    /// current folder; a folder gets a generated name), or its file in the
    /// conversations folder (the one auto-save uses, else a new one).
    /// Never overwrites another file without asking.
    fn save(
        &mut self,
        session: &mut Session,
        file: Option<&str>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let history = session.history();
        if history.is_empty() {
            return writeln!(out, "Nothing to save yet.\n");
        }
        let home = dirs::home_dir();
        let now = jiff::ZonedDateTime::now();
        let name = save::file_name(history, &now);
        let path = match file {
            None => {
                let Some(dir) = self.conversations.as_deref() else {
                    return writeln!(
                        out,
                        "error: no home folder found. Give a file name: /save notes.md\n"
                    );
                };
                let path = match &session.file {
                    Some(path) => path.clone(),
                    None => save::unused_path(dir, &name),
                };
                let shown = save::shown(&path, home.as_deref());
                return match save::write_private(&path, &save::markdown(history, &now)) {
                    Ok(()) => {
                        let saved = saved_line(history, &shown);
                        session.file = Some(path);
                        writeln!(out, "{saved}\n")
                    }
                    Err(e) => writeln!(out, "error: could not save to {shown}: {e}\n"),
                };
            }
            Some(file) => {
                let base = std::env::current_dir().unwrap_or_default();
                let path = attach::full_path(file, &base, home.as_deref());
                if path.is_dir() {
                    save::unused_path(&path, &name)
                } else {
                    path
                }
            }
        };
        let shown = save::shown(&path, home.as_deref());

        if path.exists() {
            let Some(ui) = self.ui.as_mut() else {
                return writeln!(out, "{shown} already exists. Choose another name.\n");
            };
            self.interrupts.capture();
            let answer = ui.confirm(&format!("{shown} already exists. Replace it?"), false);
            self.interrupts.release();
            if answer? != Some(true) {
                return writeln!(out, "Not saved.\n");
            }
        }

        match std::fs::write(&path, save::markdown(history, &now)) {
            Ok(()) => writeln!(out, "{}\n", saved_line(history, &shown)),
            Err(e) => writeln!(out, "error: could not save to {shown}: {e}\n"),
        }
    }

    /// `/instructions`: without `what`, edit the instructions in use in the
    /// user's editor; `show` prints them, `reset` goes back to each model's
    /// own; any other text becomes the instructions. For this session only.
    fn instructions(
        &mut self,
        session: &mut Session,
        what: Option<&str>,
        input: &mut impl InputSource,
        out: &mut impl Write,
    ) -> io::Result<()> {
        // Owned: the editor may need `self` (asking for it).
        let active = self.config.active();
        let own = active
            .and_then(|m| m.system_prompt.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let name = active.map_or("the model", |m| m.name.as_str()).to_string();
        let current = match &session.instructions {
            Some(set) => Some(set.clone()).filter(|s| !s.is_empty()),
            None => own.clone(),
        };
        let current = current.as_deref();
        let new = match what {
            Some("show") => {
                let (heading, note) = match (&session.instructions, current) {
                    (Some(_), Some(_)) => (
                        "Instructions for this session:".to_string(),
                        "/instructions reset goes back to each model's own.",
                    ),
                    (Some(_), None) => {
                        return writeln!(
                            out,
                            "No instructions for this session. /instructions reset goes back \
                             to each model's own.\n"
                        );
                    }
                    (None, Some(_)) => (
                        format!("{name}'s own instructions, from the config:"),
                        "/instructions changes them for this session.",
                    ),
                    (None, None) => {
                        return writeln!(
                            out,
                            "No instructions: {name} has none in the config. /instructions \
                             writes some for this session.\n"
                        );
                    }
                };
                let text = current.unwrap_or_default();
                return writeln!(out, "{heading}\n\n{text}\n\n{note}\n");
            }
            Some("reset") => {
                if session.instructions.take().is_none() {
                    return writeln!(
                        out,
                        "No instructions set for this session; each model uses its own.\n"
                    );
                }
                let now = if own.is_some() {
                    format!("{name} uses its own from the config again")
                } else {
                    format!("{name} has none of its own")
                };
                return writeln!(out, "Instructions reset: {now}.\n");
            }
            Some(text) => text.to_string(),
            None => {
                if self.ui.is_none() {
                    return writeln!(
                        out,
                        "Without a terminal, give the text: /instructions Answer briefly.\n"
                    );
                }
                let Some(editor) = self.editor(out)? else {
                    return Ok(());
                };
                out.flush()?;
                let edited = input.edit_text(current.unwrap_or_default(), &editor);
                self.editor_closed();
                match edited {
                    Ok(text) => text.trim().to_string(),
                    Err(e) if e.get_ref().is_some_and(|e| e.is::<NeedsTerminal>()) => {
                        return writeln!(out, "This command needs an interactive terminal.\n");
                    }
                    Err(e) => return writeln!(out, "error: {e}\n"),
                }
            }
        };
        if new == current.unwrap_or_default() {
            return writeln!(out, "Instructions unchanged.\n");
        }
        let words = new.split_whitespace().count();
        session.instructions = Some(new);
        if words == 0 {
            writeln!(
                out,
                "No instructions for this session: models get none of their own either.\n\
                 /instructions reset goes back to each model's own.\n"
            )
        } else {
            let plural = if words == 1 { "" } else { "s" };
            writeln!(
                out,
                "Instructions set for this session ({words} word{plural}). They replace each \
                 model's own until you quit or /instructions reset.\n"
            )
        }
    }

    /// Write a message in the user's editor, starting with `text` (`None`:
    /// with what is in the input line, for Ctrl+O); it waits in the input
    /// line, to send with Enter.
    fn edit(
        &mut self,
        text: Option<&str>,
        input: &mut impl InputSource,
        out: &mut impl Write,
    ) -> io::Result<()> {
        if self.ui.is_none() {
            return writeln!(out, "This command needs an interactive terminal.\n");
        }
        let Some(editor) = self.editor(out)? else {
            return Ok(());
        };
        out.flush()?;
        match input.edit(text, &editor) {
            Ok(text) if text.trim().is_empty() => writeln!(out, "Nothing written.\n"),
            Ok(_) => writeln!(
                out,
                "Your message is in the input line: Enter sends it, Ctrl+C discards it.\n"
            ),
            Err(e) if e.get_ref().is_some_and(|e| e.is::<NeedsTerminal>()) => {
                writeln!(out, "This command needs an interactive terminal.\n")
            }
            Err(e) => writeln!(out, "error: {e}\n"),
        }
    }

    /// The user's editor: `$VISUAL` or `$EDITOR` (as git reads them), else
    /// `"editor"` from the config, else asked once and saved there. `None`
    /// if the user cancelled.
    fn editor(&mut self, out: &mut impl Write) -> io::Result<Option<String>> {
        let configured = self.config.editor.clone().filter(|e| !e.trim().is_empty());
        if let Some(editor) = self.env_editor.clone().or(configured) {
            return Ok(Some(editor));
        }
        let Some(ui) = self.ui.as_mut() else {
            return Ok(None);
        };
        writeln!(
            out,
            "$VISUAL and $EDITOR aren't set, so inputoutput doesn't know your editor.\n\
             Tip: set it in your shell to use it in git and other tools too, e.g.\n\
             export EDITOR=nvim in ~/.zshrc or ~/.bashrc.\n"
        )?;
        let installed = input::installed_editors();
        let mut items: Vec<String> = installed.iter().map(|e| (*e).to_string()).collect();
        items.push(OTHER_EDITOR.into());
        self.interrupts.capture();
        let choice = match ui.select("Which editor should inputoutput use?", &items, 0) {
            Ok(Some(i)) if i < installed.len() => Ok(Some(installed[i].to_string())),
            Ok(Some(_)) => ui
                .text("Editor command (e.g. code --wait)", "")
                .map(|e| e.map(|e| e.trim().to_string()).filter(|e| !e.is_empty())),
            other => other.map(|_| None),
        };
        self.interrupts.release();
        let Some(editor) = choice? else {
            writeln!(out, "Cancelled, nothing changed.\n")?;
            return Ok(None);
        };
        match config::save_edits(&self.config_path, &[Edit::SetText("editor", &editor)]) {
            Ok(_) => writeln!(
                out,
                "Saved to {}: \"editor\": \"{editor}\". $VISUAL or $EDITOR take over if you \
                 set them.\n",
                self.config_path.display()
            )?,
            Err(e) => writeln!(out, "error: {e}\nUsing {editor} for this session.\n")?,
        }
        self.config.editor = Some(editor.clone());
        Ok(Some(editor))
    }

    /// Continue a saved conversation: `file` (a path, or a name in the
    /// conversations folder), or one chosen from the saved ones.
    fn load(
        &mut self,
        session: &mut Session,
        file: Option<&str>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let home = dirs::home_dir();
        let dir = self.conversations.clone();
        let path = match file {
            Some(file) => {
                let base = std::env::current_dir().unwrap_or_default();
                let path = attach::full_path(file, &base, home.as_deref());
                // A name of a saved conversation, with or without `.md`.
                match &dir {
                    Some(dir) if !path.exists() && !file.contains('/') => {
                        [dir.join(file), dir.join(format!("{file}.md"))]
                            .into_iter()
                            .find(|p| p.is_file())
                            .unwrap_or(path)
                    }
                    _ => path,
                }
            }
            None => {
                let files = dir.as_deref().map(save::saved).unwrap_or_default();
                if files.is_empty() {
                    return writeln!(
                        out,
                        "No saved conversations yet. Save one with /save, or give a \
                         file: /load notes.md\n"
                    );
                }
                let Some(ui) = self.ui.as_mut() else {
                    return writeln!(out, "Give a file name: /load notes.md\n");
                };
                let files: Vec<PathBuf> = files.into_iter().take(LOAD_CHOICES).collect();
                let items: Vec<String> = files
                    .iter()
                    .map(|f| f.file_stem().unwrap_or_default().to_string_lossy().into())
                    .collect();
                self.interrupts.capture();
                let choice = ui.select("Continue which conversation?", &items, 0);
                self.interrupts.release();
                match choice? {
                    Some(i) => files[i].clone(),
                    None => return writeln!(out, "Nothing loaded.\n"),
                }
            }
        };
        self.load_file(session, &path, out)
    }

    /// `--continue`: load the newest saved conversation.
    fn load_latest(&mut self, session: &mut Session, out: &mut impl Write) -> io::Result<()> {
        let dir = self.conversations.as_deref();
        match dir.map(save::saved).unwrap_or_default().first() {
            Some(latest) => self.load_file(session, latest, out),
            None => writeln!(out, "No saved conversations yet; starting a new one.\n"),
        }
    }

    fn load_file(
        &mut self,
        session: &mut Session,
        path: &std::path::Path,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let shown = save::shown(path, dirs::home_dir().as_deref());
        let turns = match std::fs::read_to_string(path) {
            Ok(text) => save::parse(&text),
            Err(e) => return writeln!(out, "error: could not read {shown}: {e}\n"),
        };
        let turns = match turns {
            Ok(turns) => turns,
            Err(problem) => return writeln!(out, "error: could not load {shown}: {problem}.\n"),
        };
        let model = self
            .config
            .active()
            .map_or("Assistant", |m| m.name.as_str());
        session.load(turns, model);
        // Auto-save continues a file in the conversations folder; one from
        // elsewhere stays as it is (the conversation gets a new file).
        // Absolute, so the terminal can resume it from anywhere.
        session.file = self
            .conversations
            .as_deref()
            .is_some_and(|dir| in_folder(path, dir))
            .then(|| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
        let history = session.history();
        let turns = history
            .iter()
            .filter(|m| m.role == Role::User && !m.summary)
            .count();
        let s = if turns == 1 { "" } else { "s" };
        let last = history
            .iter()
            .rev()
            .find(|m| m.role == Role::User && !m.summary)
            .map(|m| format!(" Your last message: {}", preview(&m.content)))
            .unwrap_or_default();
        writeln!(out, "Continuing {shown} ({turns} message{s}).{last}\n")
    }

    /// The input history across sessions: where it is, on/off (saved in
    /// the config, applied right away), or clear it.
    fn history(
        &mut self,
        what: Option<&str>,
        input: &mut impl InputSource,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let file = crate::xdg::history_file();
        let home = dirs::home_dir();
        let shown = |f: &std::path::Path| save::shown(f, home.as_deref());
        match what {
            None => match (&file, self.config.save_input_history()) {
                (Some(f), true) => writeln!(
                    out,
                    "Your inputs are kept across sessions in {}.\n\
                     Turn that off with /history off; /history clear deletes them.\n",
                    shown(f)
                ),
                _ => writeln!(
                    out,
                    "Your inputs are kept for this session only. Keep them across \
                     sessions with /history on.\n"
                ),
            },
            Some("clear") => match input.clear_history() {
                Ok(()) => writeln!(out, "Deleted the input history.\n"),
                Err(e) => writeln!(out, "error: could not delete the input history: {e}\n"),
            },
            Some(choice @ ("on" | "off")) => {
                self.toggle(&HISTORY, Some(choice), out)?;
                let keep = self.config.save_input_history();
                if let Err(e) = input.set_history_file(keep.then_some(file).flatten()) {
                    return writeln!(out, "error: could not use the history file: {e}\n");
                }
                if !keep {
                    writeln!(out, "Inputs already stored stay until /history clear.\n")?;
                }
                Ok(())
            }
            Some(other) => writeln!(
                out,
                "Unknown /history option \"{other}\". Use on, off or clear.\n"
            ),
        }
    }

    /// Show an on/off setting, or switch it and save that.
    fn toggle(
        &mut self,
        toggle: &Toggle,
        what: Option<&str>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let Toggle {
            command,
            key,
            subject,
            states: (on, off),
            ..
        } = *toggle;
        let value = match what {
            None => {
                let (now, other) = if (toggle.get)(&self.config) {
                    (on, "off")
                } else {
                    (off, "on")
                };
                return writeln!(
                    out,
                    "{subject} is {now}. Change it with {command} {other}.\n"
                );
            }
            Some("on") => true,
            Some("off") => false,
            Some(other) => {
                return writeln!(
                    out,
                    "Unknown {command} option \"{other}\". Use on or off.\n"
                );
            }
        };
        match config::save_edits(&self.config_path, &[Edit::SetFlag(key, value)]) {
            Ok(_) => {
                // Only this setting: the rest of the config in memory (e.g.
                // a model chosen with -m) stays as it is.
                (toggle.set)(&mut self.config, value);
                let now = if value { on } else { off };
                writeln!(
                    out,
                    "{subject} is now {now}. Saved to {}.\n",
                    self.config_path.display()
                )
            }
            Err(e) => writeln!(out, "error: {e}\nNothing was changed.\n"),
        }
    }

    fn list_models(&self, out: &mut impl Write) -> io::Result<()> {
        if self.config.models.is_empty() {
            return writeln!(out, "No models configured. Add one with /add-model.\n");
        }
        let width = self
            .config
            .models
            .iter()
            .map(|m| m.name.chars().count())
            .max()
            .unwrap_or(0);
        for m in &self.config.models {
            let mark = if m.name == self.config.active_model {
                '*'
            } else {
                ' '
            };
            let pad = width - m.name.chars().count();
            writeln!(
                out,
                "{mark} {}{:pad$}  {} @ {}",
                m.name, "", m.model, m.base_url
            )?;
        }
        writeln!(out)
    }

    /// Run a wizard step with Ctrl+C routed to "cancel" instead of "quit".
    /// The step returns the edits to save and a message to show. Without a
    /// terminal a step still runs, but fails as soon as it needs to ask
    /// something (so `/model <name>` works in scripts).
    fn wizard(&mut self, out: &mut impl Write, step: Step, arg: Option<String>) -> io::Result<()> {
        let result = match self.ui.as_mut() {
            Some(ui) => {
                self.interrupts.capture();
                let (rt, client, interrupts) = (self.rt, self.client, &mut self.interrupts);
                let mut list = |m: &ModelConfig| list_models(rt, client, interrupts, m);
                let result = step(&self.config, ui.as_mut(), arg, &mut list);
                self.interrupts.release();
                result
            }
            None => step(&self.config, &mut NoTerminal, arg, &mut |_| {
                Err("no terminal".into())
            }),
        };
        let result = match result {
            Err(e) if e.get_ref().is_some_and(|e| e.is::<NeedsTerminal>()) => {
                return writeln!(out, "This command needs an interactive terminal.\n");
            }
            result => result?,
        };

        let (edits, done) = match result {
            WizardResult::Cancelled => return writeln!(out, "Cancelled, nothing changed.\n"),
            WizardResult::Message(msg) => return writeln!(out, "{msg}\n"),
            WizardResult::Save { edits, done } => (edits, done),
        };
        let edits: Vec<Edit> = edits.iter().map(OwnedEdit::as_edit).collect();
        match config::save_edits(&self.config_path, &edits) {
            Ok(config) => {
                self.config = config;
                writeln!(out, "{done}")?;
                writeln!(out, "Saved to {}.\n", self.config_path.display())
            }
            Err(e) => writeln!(out, "error: {e}\nNothing was changed.\n"),
        }
    }

    fn choose_model(
        config: &Config,
        ui: &mut dyn Ui,
        arg: Option<String>,
        _: &mut ListModels,
    ) -> io::Result<WizardResult> {
        let Some(picked) = pick(config, ui, arg, "Which model do you want to use?")? else {
            return Ok(WizardResult::Cancelled);
        };
        let model = match picked {
            Picked::Model(m) => m,
            Picked::Message(msg) => return Ok(WizardResult::Message(msg)),
        };
        if config.active_model == model.name {
            return Ok(WizardResult::Message(format!(
                "Already using \"{}\".",
                model.name
            )));
        }
        Ok(WizardResult::Save {
            edits: vec![OwnedEdit::SetActive(model.name.clone())],
            done: format!(
                "Now using \"{}\" ({} @ {}).",
                model.name, model.model, model.base_url
            ),
        })
    }

    fn add_model(
        config: &Config,
        ui: &mut dyn Ui,
        _: Option<String>,
        list: &mut ListModels,
    ) -> io::Result<WizardResult> {
        let taken: Vec<&str> = config.models.iter().map(|m| m.name.as_str()).collect();
        let Some(model) = wizard::ask_model_sharing(ui, None, &taken, list, has_profile(config))?
        else {
            return Ok(WizardResult::Cancelled);
        };
        let switch = match config.active() {
            None => true,
            Some(_) => match ui.confirm(&format!("Switch to \"{}\" now?", model.name), true)? {
                Some(answer) => answer,
                None => return Ok(WizardResult::Cancelled),
            },
        };
        let mut done = format!("Added \"{}\".", model.name);
        let mut edits = vec![OwnedEdit::Add(model.clone())];
        if switch {
            done.push_str(&format!(" Now using \"{}\".", model.name));
            edits.push(OwnedEdit::SetActive(model.name));
        }
        Ok(WizardResult::Save { edits, done })
    }

    /// "Set up a profile?" at startup.
    fn offer_profile(
        config: &Config,
        ui: &mut dyn Ui,
        _: Option<String>,
        list: &mut ListModels,
    ) -> io::Result<WizardResult> {
        match wizard::offer_profile(ui)? {
            Some(wizard::ProfileOffer::Yes) => Self::profile(config, ui, None, list),
            Some(wizard::ProfileOffer::Never) => Ok(WizardResult::Save {
                edits: vec![OwnedEdit::SetFlag("ask_for_profile", false)],
                done: "Okay, you won't be asked again. /profile sets one up any time.".into(),
            }),
            // Asked again next time.
            Some(wizard::ProfileOffer::NotNow) | None => Ok(WizardResult::Message(
                "No profile for now. /profile sets one up any time.".into(),
            )),
        }
    }

    /// `/profile`: what models are told about the user.
    fn profile(
        config: &Config,
        ui: &mut dyn Ui,
        _: Option<String>,
        _: &mut ListModels,
    ) -> io::Result<WizardResult> {
        let Some(profile) = wizard::ask_profile(ui, config.profile.as_ref())? else {
            return Ok(WizardResult::Cancelled);
        };
        let done = if profile.is_empty() {
            "Your profile is empty: models are told nothing about you."
        } else {
            "Saved your profile. Models get it with each conversation \
             (/edit-model turns that off per model)."
        };
        Ok(WizardResult::Save {
            edits: vec![OwnedEdit::SetProfile(profile)],
            done: done.into(),
        })
    }

    fn edit_model(
        config: &Config,
        ui: &mut dyn Ui,
        arg: Option<String>,
        list: &mut ListModels,
    ) -> io::Result<WizardResult> {
        let Some(old) = pick(config, ui, arg, "Which model do you want to change?")? else {
            return Ok(WizardResult::Cancelled);
        };
        let old = match old {
            Picked::Model(m) => m,
            Picked::Message(msg) => return Ok(WizardResult::Message(msg)),
        };
        let taken: Vec<&str> = config
            .models
            .iter()
            .map(|m| m.name.as_str())
            .filter(|n| *n != old.name)
            .collect();
        let Some(new) =
            wizard::ask_model_sharing(ui, Some(old), &taken, list, has_profile(config))?
        else {
            return Ok(WizardResult::Cancelled);
        };
        let mut edits = vec![OwnedEdit::Update {
            name: old.name.clone(),
            model: new.clone(),
        }];
        if config.active_model == old.name && new.name != old.name {
            edits.push(OwnedEdit::SetActive(new.name.clone()));
        }
        Ok(WizardResult::Save {
            edits,
            done: format!("Updated \"{}\".", new.name),
        })
    }

    fn remove_model(
        config: &Config,
        ui: &mut dyn Ui,
        arg: Option<String>,
        _: &mut ListModels,
    ) -> io::Result<WizardResult> {
        let Some(picked) = pick(config, ui, arg, "Which model do you want to remove?")? else {
            return Ok(WizardResult::Cancelled);
        };
        let model = match picked {
            Picked::Model(m) => m,
            Picked::Message(msg) => return Ok(WizardResult::Message(msg)),
        };
        if ui.confirm(&format!("Remove \"{}\"?", model.name), false)? != Some(true) {
            return Ok(WizardResult::Cancelled);
        }
        let mut edits = vec![OwnedEdit::Remove(model.name.clone())];
        let mut done = format!("Removed \"{}\".", model.name);
        if config.active_model == model.name {
            let others: Vec<String> = config
                .models
                .iter()
                .filter(|m| m.name != model.name)
                .map(|m| m.name.clone())
                .collect();
            if others.is_empty() {
                edits.push(OwnedEdit::SetActive(String::new()));
                done.push_str(" No models left; add one with /add-model.");
            } else {
                let Some(i) = ui.select(
                    "It was the active model. Which one do you want to use now?",
                    &others,
                    0,
                )?
                else {
                    return Ok(WizardResult::Cancelled);
                };
                done.push_str(&format!(" Now using \"{}\".", others[i]));
                edits.push(OwnedEdit::SetActive(others[i].clone()));
            }
        }
        Ok(WizardResult::Save { edits, done })
    }
}

/// A wizard step: gets the config, the prompts, the command's argument and
/// a way to ask the server for its models; returns what to save.
type Step = fn(&Config, &mut dyn Ui, Option<String>, &mut ListModels) -> io::Result<WizardResult>;

/// Ask the server of `m` for its model IDs. Ctrl+C skips the list.
fn list_models(
    rt: &Runtime,
    client: &Client,
    interrupts: &mut Interrupts,
    m: &ModelConfig,
) -> Result<Vec<String>, String> {
    let key = m.api_key();
    interrupts.rx.borrow_and_update();
    rt.block_on(async {
        tokio::select! {
            result = client.list_models(&m.base_url, key.as_deref()) => {
                result.map_err(|e| e.to_string())
            }
            () = interrupts.next() => Err("stopped".into()),
        }
    })
}

/// Marker error: a step needed to ask something without a terminal.
#[derive(Debug)]
pub struct NeedsTerminal;

impl std::fmt::Display for NeedsTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this command needs an interactive terminal")
    }
}

impl std::error::Error for NeedsTerminal {}

/// The [`Ui`] used without a terminal: every question fails.
struct NoTerminal;

impl NoTerminal {
    fn fail<T>() -> wizard::Answer<T> {
        Err(io::Error::other(NeedsTerminal))
    }
}

impl Ui for NoTerminal {
    fn text(&mut self, _: &str, _: &str) -> wizard::Answer<String> {
        Self::fail()
    }
    fn secret(&mut self, _: &str) -> wizard::Answer<String> {
        Self::fail()
    }
    fn select(&mut self, _: &str, _: &[String], _: usize) -> wizard::Answer<usize> {
        Self::fail()
    }
    fn confirm(&mut self, _: &str, _: bool) -> wizard::Answer<bool> {
        Self::fail()
    }
    fn note(&mut self, _: &str) {}
}

pub enum WizardResult {
    Cancelled,
    /// Nothing to save, just tell the user something.
    Message(String),
    Save {
        edits: Vec<OwnedEdit>,
        done: String,
    },
}

/// Owned version of [`Edit`], so a wizard step can return it.
pub enum OwnedEdit {
    SetActive(String),
    Add(ModelConfig),
    Update { name: String, model: ModelConfig },
    Remove(String),
    SetProfile(Profile),
    SetFlag(&'static str, bool),
}

impl OwnedEdit {
    fn as_edit(&self) -> Edit<'_> {
        match self {
            OwnedEdit::SetActive(n) => Edit::SetActive(n),
            OwnedEdit::Add(m) => Edit::AddModel(m),
            OwnedEdit::Update { name, model } => Edit::UpdateModel { name, model },
            OwnedEdit::Remove(n) => Edit::RemoveModel(n),
            OwnedEdit::SetProfile(p) => Edit::SetProfile(p),
            OwnedEdit::SetFlag(key, value) => Edit::SetFlag(key, *value),
        }
    }
}

/// The tool definitions offered to `model` (none if it has tools off).
/// The user filled in a profile (so models can be asked to share it).
fn has_profile(config: &Config) -> bool {
    config.profile.as_ref().is_some_and(|p| !p.is_empty())
}

enum Picked<'c> {
    Model(&'c ModelConfig),
    Message(String),
}

/// The model named `arg`, or one chosen from a list. `None` = cancelled.
fn pick<'c>(
    config: &'c Config,
    ui: &mut dyn Ui,
    arg: Option<String>,
    question: &str,
) -> io::Result<Option<Picked<'c>>> {
    if config.models.is_empty() {
        return Ok(Some(Picked::Message(
            "No models configured. Add one with /add-model.".into(),
        )));
    }
    if let Some(name) = arg {
        return Ok(Some(match config.models.iter().find(|m| m.name == name) {
            Some(m) => Picked::Model(m),
            None => Picked::Message(format!(
                "No model named \"{name}\". Models: {}",
                names(config).join(", ")
            )),
        }));
    }
    let items = names(config);
    let default = config
        .models
        .iter()
        .position(|m| m.name == config.active_model)
        .unwrap_or(0);
    Ok(ui
        .select(question, &items, default)?
        .map(|i| Picked::Model(&config.models[i])))
}

/// The first line of `text`, shortened to about 60 characters.
/// Prints a streamed reply: the "thinking…" indicator, the model's
/// thinking (dimmed, with a margin) and the answer.
struct ReplyView {
    /// The heading above the dimmed thinking ("Thinking", or "Summary"
    /// for `/compact`).
    thinking_label: &'static str,
    /// "thinking…" is on screen.
    indicator: bool,
    /// Show "thinking…" while waiting (again after each tool round).
    use_indicator: bool,
    show_thinking: bool,
    dim: console::Style,
    phase: Phase,
    /// Some thinking text was printed.
    wrote_thinking: bool,
    /// Newlines in the thinking not printed yet: trailing ones are dropped.
    pending_newlines: usize,
    /// The next thinking text starts a line (needs the margin).
    at_line_start: bool,
    ends_with_newline: bool,
    /// Formats the answer's Markdown; `None` prints it as it is.
    markdown: Option<markdown::Renderer>,
    /// Terminal size (rows, columns), for redrawing a finished line.
    screen: (usize, usize),
    /// The answer's current line as printed so far (raw).
    line: String,
    /// Screen rows of finished lines the renderer holds back (table rows,
    /// still raw), to be replaced together later.
    held_rows: usize,
}

#[derive(PartialEq)]
enum Phase {
    Waiting,
    Thinking,
    Answer,
}

impl ReplyView {
    /// `screen` (rows, columns) turns on Markdown formatting.
    fn new(
        indicator: bool,
        show_thinking: bool,
        color: bool,
        screen: Option<(usize, usize)>,
    ) -> Self {
        Self {
            markdown: screen.map(|(_, cols)| markdown::Renderer::new(cols)),
            held_rows: 0,
            screen: screen.unwrap_or((0, 0)),
            line: String::new(),
            thinking_label: "Thinking",
            indicator,
            use_indicator: indicator,
            show_thinking,
            dim: console::Style::new().dim().force_styling(color),
            phase: Phase::Waiting,
            wrote_thinking: false,
            pending_newlines: 0,
            at_line_start: true,
            ends_with_newline: true,
        }
    }

    fn start(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.indicator {
            write!(out, "thinking…")?;
            out.flush()?;
        }
        Ok(())
    }

    fn delta(&mut self, delta: Delta, out: &mut impl Write) -> io::Result<()> {
        match delta {
            Delta::Thinking(text) => {
                // Hidden: "thinking…" stays until the answer starts.
                if !self.show_thinking || self.phase == Phase::Answer {
                    return Ok(());
                }
                if self.phase == Phase::Waiting {
                    self.clear_indicator(out)?;
                    writeln!(out, "{}", self.dim.apply_to(self.thinking_label))?;
                    self.phase = Phase::Thinking;
                }
                self.thinking_text(text, out)?;
            }
            Delta::Tool(text) | Delta::Note(text) => {
                self.pause(out)?;
                let mark = if matches!(delta, Delta::Tool(_)) {
                    "⚙ "
                } else {
                    ""
                };
                writeln!(out, "{}", self.dim.apply_to(format!("{mark}{text}")))?;
                // Another round follows.
                self.resume(out)?;
            }
            Delta::Text(text) => {
                if self.phase != Phase::Answer {
                    self.clear_indicator(out)?;
                    self.end_thinking(out)?;
                    self.phase = Phase::Answer;
                }
                if self.markdown.is_some() {
                    self.answer_text(text, out)?;
                } else {
                    write!(out, "{text}")?;
                }
                self.ends_with_newline = text.ends_with('\n');
            }
        }
        out.flush()
    }

    /// The reply is over (complete, stopped or failed): end the last line.
    fn end(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.clear_indicator(out)?;
        self.format_line(out, true)?;
        if self.phase == Phase::Thinking && self.wrote_thinking {
            writeln!(out)?;
        }
        if !self.ends_with_newline {
            writeln!(out)?;
        }
        Ok(())
    }

    /// Print answer text raw; each finished line is redrawn formatted.
    fn answer_text(&mut self, text: &str, out: &mut impl Write) -> io::Result<()> {
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                self.format_line(out, false)?;
                writeln!(out)?;
            }
            if !part.is_empty() {
                // Tabs have no fixed width; spaces can be measured.
                let part = part.replace('\t', "    ");
                write!(out, "{part}")?;
                self.line.push_str(&part);
            }
        }
        Ok(())
    }

    /// Replace the current line (printed raw, maybe wrapped over several
    /// rows), and any held lines above it, by their formatted form. The
    /// cursor is at the end of the line. `at_end`: the reply is over.
    fn format_line(&mut self, out: &mut impl Write, at_end: bool) -> io::Result<()> {
        let Some(renderer) = self.markdown.as_mut() else {
            return Ok(());
        };
        let raw = std::mem::take(&mut self.line);
        let (rows, cols) = self.screen;
        // Rows of this line above the cursor's row.
        let rows_up = console::measure_text_width(&raw).saturating_sub(1) / cols.max(1);
        // Also for unchanged lines: the renderer tracks code blocks.
        let mut text = if at_end {
            renderer.finish(&raw)
        } else {
            match renderer.line(&raw) {
                markdown::Step::Show(text) => text,
                markdown::Step::Hold => {
                    self.held_rows += rows_up + 1;
                    return Ok(());
                }
            }
        };
        let held = std::mem::take(&mut self.held_rows);
        if held == 0 && text == raw {
            return Ok(());
        }
        // At the end, the cursor may be on an empty line below held rows;
        // the text then needs its own newline.
        if at_end && raw.is_empty() && held > 0 {
            text.push('\n');
        }
        let up = held + rows_up;
        // Rows that scrolled off the screen can't be redrawn.
        if up + 1 >= rows {
            return Ok(());
        }
        write!(out, "\r")?;
        if up > 0 {
            write!(out, "\x1b[{up}A")?;
        }
        write!(out, "\x1b[J{text}")
    }

    /// End what this round showed (its thinking or text) so lines can be
    /// written below it, e.g. a tool or a question to the user.
    fn pause(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.clear_indicator(out)?;
        match self.phase {
            Phase::Waiting => {}
            Phase::Thinking => {
                if self.wrote_thinking {
                    writeln!(out)?;
                }
            }
            Phase::Answer => {
                self.format_line(out, true)?;
                if !self.ends_with_newline {
                    writeln!(out)?;
                }
            }
        }
        self.phase = Phase::Waiting;
        self.wrote_thinking = false;
        self.pending_newlines = 0;
        self.at_line_start = true;
        self.ends_with_newline = true;
        Ok(())
    }

    /// Wait for the next round after `pause`: "thinking…" again.
    fn resume(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.use_indicator && !self.indicator {
            self.indicator = true;
            write!(out, "thinking…")?;
            out.flush()?;
        }
        Ok(())
    }

    fn clear_indicator(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.indicator {
            write!(out, "\r\x1b[2K")?;
            self.indicator = false;
        }
        Ok(())
    }

    fn thinking_text(&mut self, text: &str, out: &mut impl Write) -> io::Result<()> {
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                self.pending_newlines += 1;
            }
            // Blank lines and spaces before the first words are dropped.
            let part = if self.wrote_thinking {
                part
            } else {
                self.pending_newlines = 0;
                part.trim_start()
            };
            if part.is_empty() {
                continue;
            }
            for n in (0..self.pending_newlines).rev() {
                writeln!(out)?;
                // An empty line in the thinking keeps the margin.
                if n > 0 {
                    write!(out, "{}", self.dim.apply_to("│"))?;
                }
                self.at_line_start = true;
            }
            self.pending_newlines = 0;
            if self.at_line_start {
                write!(out, "{}", self.dim.apply_to("│ "))?;
                self.at_line_start = false;
            }
            write!(out, "{}", self.dim.apply_to(part))?;
            self.wrote_thinking = true;
        }
        Ok(())
    }

    /// Leave a blank line between the thinking and the answer.
    fn end_thinking(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.phase == Phase::Thinking {
            if self.wrote_thinking {
                writeln!(out)?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}

/// The exchange that replaces the summarised messages: the summary, and
/// `model`'s acknowledgement, so roles keep alternating.
fn summary_exchange(summary: &str, model: &str) -> [Message; 2] {
    [
        Message {
            typed: Some(summary.to_string()),
            summary: true,
            ..Message::new(
                Role::User,
                format!(
                    "Summary of our conversation so far (it replaces the earlier \
                     messages):\n\n{summary}"
                ),
            )
        },
        Message {
            model: Some(model.to_string()),
            summary: true,
            ..Message::new(Role::Assistant, "Thanks, I'll continue from this summary.")
        },
    ]
}

/// A rough token count for messages: about 4 characters per token.
fn estimate_tokens(messages: &[Message]) -> usize {
    let text = messages
        .iter()
        .map(|m| {
            m.content.chars().count()
                + m.tool_calls
                    .iter()
                    .map(|c| c.function.arguments.len() + 20)
                    .sum::<usize>()
        })
        .sum::<usize>()
        .div_ceil(4);
    let images: usize = messages.iter().map(|m| m.images.len()).sum();
    text + images * IMAGE_TOKENS
}

/// `950`, `6.1k`, `12k`.
fn short_count(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{}k", n / 1000),
    }
}

fn preview(text: &str) -> String {
    const MAX: usize = 60;
    let first = text.lines().next().unwrap_or("");
    let more = text.lines().nth(1).is_some();
    if first.chars().count() > MAX {
        format!("{}…", first.chars().take(MAX).collect::<String>())
    } else if more {
        format!("{first} …")
    } else {
        first.to_string()
    }
}

/// Whether `file` is directly in `dir` (also via other paths to them).
fn in_folder(file: &std::path::Path, dir: &std::path::Path) -> bool {
    let canonical = |p: &std::path::Path| std::fs::canonicalize(p).ok();
    file.parent()
        .and_then(canonical)
        .is_some_and(|parent| Some(parent) == canonical(dir))
}

/// e.g. `Saved the conversation (2 messages) to ~/chat.md.`
fn saved_line(history: &[Message], shown: &str) -> String {
    let turns = history.iter().filter(|m| m.role == Role::User).count();
    let s = if turns == 1 { "" } else { "s" };
    format!("Saved the conversation ({turns} message{s}) to {shown}.")
}

/// The last choice for the editor: type a command.
const OTHER_EDITOR: &str = "Other (type the command)…";

/// How many saved conversations `/load` offers.
const LOAD_CHOICES: usize = 20;

fn names(config: &Config) -> Vec<String> {
    config.models.iter().map(|m| m.name.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::PlainInput;
    use crate::test_support::{DONE_EVENT, delta_event, streaming_server};
    use serde_json::Value;
    use std::path::Path;
    use std::time::Duration;
    use tokio::sync::Notify;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    /// An answer as kept in the history: written by the "mock" model.
    fn from_mock(text: &str) -> Message {
        Message {
            model: Some("mock".into()),
            ..Message::new(Role::Assistant, text)
        }
    }

    fn model(base_url: &str) -> ModelConfig {
        ModelConfig {
            name: "mock".into(),
            base_url: base_url.into(),
            model: "m".into(),
            api_key: None,
            api_key_env: None,
            temperature: None,
            system_prompt: None,
            share_profile: None,
            tools: None,
            context_window: None,
        }
    }

    /// Streams "reply N" (in two pieces) where N is the number of messages
    /// received; a user message "fail" yields a 500.
    struct Echo;
    impl Respond for Echo {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let messages = body["messages"].as_array().unwrap();
            if messages.last().unwrap()["content"] == "fail" {
                return ResponseTemplate::new(500).set_body_string("boom");
            }
            let sse = format!(
                "{}{}{DONE_EVENT}",
                delta_event("reply "),
                delta_event(&messages.len().to_string())
            );
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        }
    }

    async fn echo_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(Echo)
            .mount(&server)
            .await;
        server
    }

    /// Sends a message that is never cancelled and collects the deltas.
    async fn send(
        s: &mut Session,
        client: &Client,
        m: &ModelConfig,
        text: &str,
    ) -> Result<Reply, ClientError> {
        s.send(client, m, None, text, &[], |_| {}, std::future::pending())
            .await
    }

    /// Answers like a model with tools: asks for the date when tools are
    /// offered, answers with it once it has the result. `tools_ok: false`
    /// rejects requests with tools (like Ollama for some models); `greedy`
    /// asks for a tool every time tools are offered.
    struct ToolModel {
        tools_ok: bool,
        greedy: bool,
    }
    impl Respond for ToolModel {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let offered = body.get("tools").is_some();
            if offered && !self.tools_ok {
                return ResponseTemplate::new(400).set_body_json(
                    serde_json::json!({"error": {"message": "this model does not support tools"}}),
                );
            }
            let last = body["messages"].as_array().unwrap().last().unwrap().clone();
            let sse = if offered && (self.greedy || last["role"] == "user") {
                let call = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
                    "index": 0, "id": "call_9", "type": "function",
                    "function": {"name": "get_current_datetime", "arguments": "{}"}}]}}]});
                format!("data: {call}\n\n{DONE_EVENT}")
            } else if last["role"] == "tool" {
                let result: Value =
                    serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
                format!(
                    "{}{DONE_EVENT}",
                    delta_event(&format!("Today is {}.", result["date"].as_str().unwrap()))
                )
            } else {
                format!("{}{DONE_EVENT}", delta_event("No tools needed."))
            };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        }
    }

    async fn tool_server(tools_ok: bool, greedy: bool) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ToolModel { tools_ok, greedy })
            .mount(&server)
            .await;
        server
    }

    /// A small MCP server with one tool, `echo`, that returns its text.
    struct EchoServer;
    impl rmcp::ServerHandler for EchoServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.capabilities.tools = Some(Default::default());
            info
        }
        async fn list_tools(
            &self,
            _: Option<rmcp::model::PaginatedRequestParams>,
            _: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
            let schema = serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            });
            let Value::Object(schema) = schema else {
                unreachable!()
            };
            Ok(rmcp::model::ListToolsResult {
                tools: vec![rmcp::model::Tool::new("echo", "Repeat the text.", schema)],
                ..Default::default()
            })
        }
        async fn call_tool(
            &self,
            request: rmcp::model::CallToolRequestParams,
            _: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
            let text = request
                .arguments
                .and_then(|a| a.get("text").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            Ok(
                rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
                    format!("echo: {text}"),
                )])
                .into(),
            )
        }
    }

    /// The MCP server "t" with `EchoServer`, connected in memory.
    async fn echo_mcp(allowed: &[&str]) -> Mcp {
        use rmcp::ServiceExt;
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let running = EchoServer.serve(theirs).await.unwrap();
            let _ = running.waiting().await;
        });
        let config = mcp::ServerConfig {
            command: Some("echo-server".into()),
            allowed_tools: allowed.iter().map(|t| (*t).to_string()).collect(),
            ..Default::default()
        };
        Mcp::connected("t", config, ours).await
    }

    /// A model that calls `t__echo` if offered, and then repeats the
    /// result.
    struct EchoModel;
    impl Respond for EchoModel {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let offered = body["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["function"]["name"] == "t__echo"));
            let last = body["messages"].as_array().unwrap().last().unwrap().clone();
            let sse = if offered && last["role"] == "user" {
                let call = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "t__echo", "arguments": "{\"text\": \"hi\"}"}}]}}]});
                format!("data: {call}\n\n{DONE_EVENT}")
            } else if last["role"] == "tool" {
                let said = last["content"].as_str().unwrap();
                format!("{}{DONE_EVENT}", delta_event(&format!("Tool said: {said}")))
            } else {
                format!("{}{DONE_EVENT}", delta_event("No tool."))
            };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        }
    }

    #[tokio::test]
    async fn mcp_tools_run_only_when_allowed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(EchoModel)
            .mount(&server)
            .await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mcp = echo_mcp(&[]).await;
        let tools = toolset(&m, Some(&mcp), None, false);
        assert!(
            tools
                .definitions
                .iter()
                .any(|d| d["function"]["name"] == "t__echo"
                    && d["function"]["parameters"]["required"][0] == "text")
        );
        // Without a terminal only allowed tools are offered.
        assert!(
            toolset(&m, Some(&mcp), None, true)
                .definitions
                .iter()
                .all(|d| d["function"]["name"] != "t__echo")
        );

        let mut s = Session::new();
        let mut asked = Vec::new();
        let mut answers = vec![Approval::Always, Approval::Deny];
        let mut seen = Vec::new();
        for _ in 0..3 {
            let reply = s
                .send_with(
                    &client,
                    &m,
                    None,
                    "echo hi",
                    &tools,
                    |d| {
                        if let Delta::Tool(t) = d {
                            seen.push(t.to_string());
                        }
                    },
                    |ask| {
                        let Ask::Mcp(r) = ask else {
                            panic!("not an MCP call")
                        };
                        asked.push(format!("{}/{} {}", r.server, r.tool, r.arguments));
                        answers.pop().unwrap()
                    },
                    std::future::pending(),
                )
                .await
                .unwrap();
            seen.push(format!("{reply:?}"));
        }
        assert_eq!(
            seen,
            [
                "echo (t): not allowed",
                "Complete(\"Tool said: {\\\"error\\\":\\\"The user did not allow this tool call.\\\"}\")",
                "used echo (t)",
                "Complete(\"Tool said: echo: hi\")",
                // Allowed for the session: not asked again.
                "used echo (t)",
                "Complete(\"Tool said: echo: hi\")",
            ]
        );
        assert_eq!(asked, [r#"t/echo {"text": "hi"}"#; 2]);
        assert!(mcp.allowed("t", "echo"));
        mcp.shutdown().await;
    }

    #[tokio::test]
    async fn allowed_mcp_tools_dont_ask() {
        let mcp = echo_mcp(&["echo"]).await;
        assert!(mcp.allowed("t", "echo"));
        assert!(!mcp.allowed("t", "other"));
        assert_eq!(mcp.definitions(true).len(), 1);
        assert_eq!(mcp.find("t__echo"), Some(("t".into(), "echo".into())));
        assert_eq!(mcp.find("t__nope"), None);
        let request = mcp::Request {
            server: "t",
            tool: "echo",
            arguments: r#"{"text": "yo"}"#,
        };
        let done = mcp_call(&mcp, &request, &mut |_| panic!("asked")).await;
        assert_eq!(done.label, "used echo (t)");
        assert_eq!(done.result, "echo: yo");
        let bad = mcp::Request {
            arguments: "[1]",
            ..request
        };
        let done = mcp_call(&mcp, &bad, &mut |_| panic!("asked")).await;
        assert_eq!(
            done.label,
            "echo (t) failed: the arguments must be a JSON object"
        );
        let lines = mcp.describe().join("\n");
        assert!(lines.contains("t  ready, 1 tool"), "{lines}");
        assert!(lines.contains("tools: echo (allowed)"), "{lines}");
        mcp.shutdown().await;
        assert!(mcp.describe()[0].contains("stopped"));
    }

    #[test]
    fn approval_shows_the_call_and_asks() {
        let request = mcp::Request {
            server: "files",
            tool: "write_file",
            arguments: r#"{"path": "a.txt"}"#,
        };
        for (answer, expected) in [
            (A::Pick(0), Approval::Once),
            (A::Pick(1), Approval::Always),
            (A::Pick(2), Approval::Deny),
            (A::Cancel, Approval::Deny),
        ] {
            let mut ui = ScriptedUi::new(vec![answer]);
            let mut view = ReplyView::new(false, false, false, None);
            let mut out = Vec::new();
            let got =
                ask_approval(&Ask::Mcp(&request), &mut view, &mut out, &mut ui, false).unwrap();
            assert_eq!(got, expected);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "⚙ files wants to run write_file\n  {\n    \"path\": \"a.txt\"\n  }\n"
            );
            assert!(
                ui.log
                    .iter()
                    .any(|l| l.contains("Always allow write_file (this session)")),
                "{:?}",
                ui.log
            );
        }
    }

    /// A model that runs `command` with the shell tool when it has it,
    /// then repeats what the tool said.
    struct ShellModel {
        command: &'static str,
    }
    impl Respond for ShellModel {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let offered = body["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["function"]["name"] == shell::TOOL_NAME));
            let last = body["messages"].as_array().unwrap().last().unwrap().clone();
            let sse = if offered && last["role"] == "user" {
                let arguments = serde_json::json!({"command": self.command}).to_string();
                let call = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": shell::TOOL_NAME, "arguments": arguments}}]}}]});
                format!("data: {call}\n\n{DONE_EVENT}")
            } else if last["role"] == "tool" {
                let said = last["content"].as_str().unwrap();
                format!("{}{DONE_EVENT}", delta_event(&format!("Tool said: {said}")))
            } else {
                format!("{}{DONE_EVENT}", delta_event("No tool."))
            };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        }
    }

    #[test]
    fn the_shell_is_offered_only_when_turned_on_and_possible() {
        let m = model("http://unused");
        let shell = Shell::new(PathBuf::from("/tmp"));
        let none: Vec<String> = Vec::new();
        let some = vec!["git status".to_string()];
        let names = |set: Toolset| -> Vec<String> {
            set.definitions
                .iter()
                .map(|d| d["function"]["name"].as_str().unwrap().to_string())
                .collect()
        };
        let access = |allowed| shell::Access {
            shell: &shell,
            allowed,
        };
        assert!(!names(toolset(&m, None, None, false)).contains(&shell::TOOL_NAME.into()));
        assert!(
            names(toolset(&m, None, Some(access(&none)), false)).contains(&shell::TOOL_NAME.into())
        );
        // Nobody to ask: only with allowed commands, and the model is told.
        assert!(
            !names(toolset(&m, None, Some(access(&none)), true)).contains(&shell::TOOL_NAME.into())
        );
        let only = toolset(&m, None, Some(access(&some)), true);
        let description = only.definitions.last().unwrap()["function"]["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(description.contains("Only commands starting with one of these run: git status"));
        // A model without tools gets none.
        let mut no_tools = m.clone();
        no_tools.tools = Some(false);
        assert!(
            toolset(&no_tools, None, Some(access(&none)), false)
                .definitions
                .is_empty()
        );
    }

    #[tokio::test]
    async fn shell_commands_run_only_when_allowed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ShellModel { command: "echo hi" })
            .mount(&server)
            .await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let shell = Shell::new(dir.path().to_path_buf());
        let tools = toolset(
            &m,
            None,
            Some(shell::Access {
                shell: &shell,
                allowed: &[],
            }),
            false,
        );

        let mut s = Session::new();
        let mut asked = Vec::new();
        let mut answers = vec![Approval::Always, Approval::Deny];
        let mut seen = Vec::new();
        for _ in 0..3 {
            let reply = s
                .send_with(
                    &client,
                    &m,
                    None,
                    "say hi",
                    &tools,
                    |d| {
                        if let Delta::Tool(t) = d {
                            seen.push(t.to_string());
                        }
                    },
                    |ask| {
                        let Ask::Shell {
                            command, always, ..
                        } = ask
                        else {
                            panic!("not a shell command")
                        };
                        asked.push(format!("{command} / {always:?}"));
                        answers.pop().unwrap()
                    },
                    std::future::pending(),
                )
                .await
                .unwrap();
            seen.push(format!("{reply:?}"));
        }
        assert_eq!(
            seen,
            [
                "not allowed: echo hi",
                r#"Complete("Tool said: {\"error\":\"The user did not allow this command.\"}")"#,
                "ran echo hi (exit 0)",
                r#"Complete("Tool said: {\"exit_code\":0,\"output\":\"hi\\n\"}")"#,
                // "echo hi" allowed for the session: not asked again.
                "ran echo hi (exit 0)",
                r#"Complete("Tool said: {\"exit_code\":0,\"output\":\"hi\\n\"}")"#,
            ]
        );
        assert_eq!(asked, [r#"echo hi / Some("echo hi")"#; 2]);
    }

    #[tokio::test]
    async fn stopping_a_reply_stops_its_command() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ShellModel {
                command: "sleep 30",
            })
            .mount(&server)
            .await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let shell = Shell::new(std::env::temp_dir());
        let allowed = vec!["sleep".to_string()];
        let tools = toolset(
            &m,
            None,
            Some(shell::Access {
                shell: &shell,
                allowed: &allowed,
            }),
            false,
        );
        let mut s = Session::new();
        let started = std::time::Instant::now();
        let reply = s
            .send_with(
                &client,
                &m,
                None,
                "wait",
                &tools,
                |_| {},
                |_: &Ask| panic!("allowed commands don't ask"),
                tokio::time::sleep(std::time::Duration::from_millis(500)),
            )
            .await
            .unwrap();
        assert_eq!(reply, Reply::Cancelled(String::new()));
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        // The unfinished turn is gone.
        assert!(s.history().is_empty());
    }

    #[test]
    fn approving_a_shell_command() {
        let dir = PathBuf::from("/srv/project");
        for (command, always, answer, expected) in [
            (
                "git status",
                Some("git status"),
                A::Pick(1),
                Approval::Always,
            ),
            ("git status", Some("git status"), A::Pick(2), Approval::Deny),
            // No "always" for rm: the second choice is No.
            ("rm -rf target", None, A::Pick(1), Approval::Deny),
            ("rm -rf target", None, A::Pick(0), Approval::Once),
        ] {
            let mut ui = ScriptedUi::new(vec![answer]);
            let mut view = ReplyView::new(false, false, false, None);
            let mut out = Vec::new();
            let ask = Ask::Shell {
                command,
                dir: &dir,
                always,
            };
            let got = ask_approval(&ask, &mut view, &mut out, &mut ui, false).unwrap();
            assert_eq!(got, expected, "{command}");
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("⚙ The model wants to run a command in /srv/project:\n  {command}\n")
            );
            let offered = ui.log.iter().any(|l| l.contains("Always allow"));
            assert_eq!(offered, always.is_some(), "{:?}", ui.log);
        }
    }

    #[test]
    fn command_output_goes_only_where_asked_for() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "models": [{{"name": "a", "base_url": "{}", "model": "m"}}]}}"#,
            server.uri()
        ));
        let out = fx.run_plain(
            "explain @output\n!\n!echo hello\n!printf 'no newline'; exit 2\nhi\nexplain @output\n",
        );
        assert!(
            out.contains("@output: no command output yet (run one first, e.g. !git status). Nothing was sent."),
            "{out}"
        );
        assert!(out.contains("Type a command after !"), "{out}");
        assert!(
            out.contains("hello\n↳ @output sends it with a message\n"),
            "{out}"
        );
        assert!(
            out.contains("no newline\n↳ exit 2 · @output sends it with a message\n"),
            "{out}"
        );
        assert!(
            out.contains("Attached output of printf 'no newline'; exit 2 (1 line, 10 bytes)"),
            "{out}"
        );
        let requests = rt.block_on(server.received_requests()).unwrap();
        let last = |i: usize| {
            let body: Value = serde_json::from_slice(&requests[i].body).unwrap();
            body["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        // Not sent by itself.
        assert_eq!(last(0), "hi");
        // Only the last command's output, where asked for.
        assert_eq!(
            last(1),
            "explain @output\n\nOutput of `printf 'no newline'; exit 2` (exit 2):\n```\nno newline\n```"
        );
        assert_eq!(requests.len(), 2);
    }

    /// Send with the real tools; returns the reply and what was shown.
    async fn send_with_tools(
        s: &mut Session,
        client: &Client,
        m: &ModelConfig,
        text: &str,
    ) -> (Result<Reply, ClientError>, Vec<String>) {
        let mut seen = Vec::new();
        let reply = s
            .send(
                client,
                m,
                None,
                text,
                &tools::definitions(),
                |d| match d {
                    Delta::Tool(t) => seen.push(format!("tool: {t}")),
                    Delta::Note(t) => seen.push(format!("note: {t}")),
                    _ => {}
                },
                std::future::pending(),
            )
            .await;
        (reply, seen)
    }

    fn bodies(requests: Vec<Request>) -> Vec<Value> {
        requests
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn tools_run_and_the_model_continues() {
        let server = tool_server(true, false).await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mut s = Session::new();
        let (reply, seen) = send_with_tools(&mut s, &client, &m, "What's the date?").await;
        let today = jiff::ZonedDateTime::now().strftime("%Y-%m-%d").to_string();
        assert_eq!(reply.unwrap(), complete(&format!("Today is {today}.")));
        assert_eq!(seen, ["tool: checked the date and time"]);

        // The second request carries the call and its result, as in
        // OpenAI function calling.
        let sent = bodies(server.received_requests().await.unwrap());
        assert_eq!(sent.len(), 2);
        let messages = sent[1]["messages"].as_array().unwrap();
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_9");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_9");
        assert!(messages[2]["content"].as_str().unwrap().contains(&today));

        // The whole turn is kept, and /retry takes all of it back.
        assert_eq!(s.history().len(), 4);
        assert_eq!(s.take_retry().as_deref(), Some("What's the date?"));
        assert!(s.history().is_empty());
    }

    #[tokio::test]
    async fn models_without_tool_support_answer_without() {
        let server = tool_server(false, false).await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mut s = Session::new();
        let (reply, seen) = send_with_tools(&mut s, &client, &m, "hi").await;
        assert_eq!(reply.unwrap(), complete("No tools needed."));
        assert_eq!(
            seen,
            ["note: This model can't use tools here; answering without them."]
        );
        // Remembered: the next message doesn't offer tools at all.
        let (reply, seen) = send_with_tools(&mut s, &client, &m, "again").await;
        assert_eq!(reply.unwrap(), complete("No tools needed."));
        assert!(seen.is_empty());
        let sent = bodies(server.received_requests().await.unwrap());
        let offered: Vec<bool> = sent.iter().map(|b| b.get("tools").is_some()).collect();
        assert_eq!(offered, [true, false, false]);
    }

    #[tokio::test]
    async fn tool_rounds_are_limited() {
        let server = tool_server(true, true).await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mut s = Session::new();
        let (reply, seen) = send_with_tools(&mut s, &client, &m, "loop forever").await;
        // The last round offers no tools, so the model has to answer.
        assert!(matches!(reply.unwrap(), Reply::Complete(_)));
        assert_eq!(seen.len(), MAX_TOOL_ROUNDS - 1);
        let sent = bodies(server.received_requests().await.unwrap());
        assert_eq!(sent.len(), MAX_TOOL_ROUNDS);
        assert!(sent.last().unwrap().get("tools").is_none());
    }

    #[test]
    fn context_in_the_prompt() {
        let m = model("http://x/v1");
        assert_eq!(prompt(Some(&m), None), "[mock] ❯ ");
        assert_eq!(prompt(Some(&m), Some("3.2k/32k")), "[mock · 3.2k/32k] ❯ ");
        assert_eq!(prompt(None, None), "[no model] ❯ ");
        assert_eq!(context_label((3200, false), Some(32768)), "3.2k/32k");
        assert_eq!(context_label((950, true), None), "~950");
    }

    #[test]
    fn context_warnings_once_per_level() {
        let mut warned = 0;
        assert_eq!(context_warning(25_000, 32_000, &mut warned), None);
        assert_eq!(
            context_warning(27_000, 32_000, &mut warned).as_deref(),
            Some("This conversation uses 27k of 32k tokens. /compact makes room.")
        );
        assert_eq!(
            context_warning(28_000, 32_000, &mut warned),
            None,
            "said already"
        );
        assert!(
            context_warning(31_000, 32_000, &mut warned).is_some(),
            "95 %"
        );
        let full = context_warning(33_000, 32_000, &mut warned).unwrap();
        assert!(full.contains("may drop the oldest messages"), "{full}");
        assert_eq!(warned, 100);
    }

    #[tokio::test]
    async fn context_size_comes_from_the_server_or_an_estimate() {
        let client = Client::new().unwrap();
        // With counts: read + written.
        let usage = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":34}}\n\n";
        let url = streaming_server(vec![
            (Duration::ZERO, delta_event("hi")),
            (Duration::ZERO, usage.into()),
            (Duration::ZERO, DONE_EVENT.into()),
        ])
        .await;
        let mut s = Session::new();
        assert_eq!(s.context(), None);
        send(&mut s, &client, &model(&url), "q").await.unwrap();
        assert_eq!(s.context(), Some((1234, false)));
        s.clear();
        assert_eq!(s.context(), None);

        // Without counts: an estimate.
        let server = echo_server().await;
        send(&mut s, &client, &model(&server.uri()), &"x".repeat(400))
            .await
            .unwrap();
        let (tokens, estimated) = s.context().unwrap();
        assert!(estimated && (100..110).contains(&tokens), "{tokens}");
    }

    #[test]
    fn stats_line() {
        let s = |tokens, estimated, writing: Option<u64>, first: Option<u64>| Stats {
            tokens,
            estimated,
            writing: writing.map(Duration::from_millis),
            total: Duration::from_millis(9000),
            first_piece: first.map(Duration::from_millis),
            rounds: 1,
        };
        assert_eq!(
            s(452, false, Some(7500), Some(400)).line(),
            "452 tokens · 7.5 s · 60 tok/s · first token after 0.4 s"
        );
        assert_eq!(
            s(12, true, Some(200), Some(300)).line(),
            "~12 tokens · 0.2 s · ~60 tok/s · first token after 0.3 s"
        );
        // Too short for a speed; not streamed: the total time.
        assert_eq!(
            s(1, false, Some(20), Some(100)).line(),
            "1 token · 0.0 s · first token after 0.1 s"
        );
        assert_eq!(s(5, false, None, None).line(), "5 tokens · 9.0 s");
    }

    #[tokio::test]
    async fn stats_add_up_over_tool_rounds() {
        let server = tool_server(true, false).await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mut s = Session::new();
        send_with_tools(&mut s, &client, &m, "What's the date?")
            .await
            .0
            .unwrap();
        let stats = s.last_stats().unwrap();
        // The mock sends no counts: an estimate over both rounds.
        assert!(stats.estimated);
        assert!(stats.tokens >= 4, "{stats:?}");
        assert_eq!(stats.rounds, 2);
        assert!(stats.writing.is_some() && stats.first_piece.is_some());
    }

    #[test]
    fn stats_command_shows_the_line() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "models": [{{"name": "a", "base_url": "{}", "model": "m"}}]}}"#,
            server.uri()
        ));
        let out = fx.run_plain("hi\n/stats on\nhi again\n");
        assert!(
            out.contains("The statistics line after answers is now shown"),
            "{out}"
        );
        let lines: Vec<&str> = out.lines().filter(|l| l.contains("tokens ·")).collect();
        assert_eq!(lines.len(), 1, "only after /stats on: {out}");
        assert!(lines[0].starts_with("~2 tokens · "), "{out}");
    }

    #[test]
    fn tool_use_is_shown_between_rounds() {
        use Delta::{Text, Tool};
        let clear = "\r\x1b[2K";
        assert_eq!(
            view(
                false,
                &[
                    Text("Let me check."),
                    Tool("checked the date and time"),
                    Text("It's Wednesday.")
                ]
            ),
            format!(
                "thinking…{clear}Let me check.\n⚙ checked the date and time\n\
                 thinking…{clear}It's Wednesday.\n"
            )
        );
        assert_eq!(
            view(false, &[Tool("checked the date and time"), Text("Hi")]),
            format!("thinking…{clear}⚙ checked the date and time\nthinking…{clear}Hi\n")
        );
    }

    fn exchange(n: usize) -> [Message; 2] {
        [
            Message::new(Role::User, format!("q{n}")),
            from_mock(&format!("a{n}")),
        ]
    }

    #[test]
    fn compact_keeps_the_last_two_exchanges() {
        let mut s = Session::new();
        assert_eq!(s.compact_split(false), None);
        assert_eq!(s.compact_split(true), None);
        s.history.extend(exchange(1));
        s.history.extend(exchange(2));
        assert_eq!(s.compact_split(false), None, "only the kept exchanges");
        // "all" includes them.
        assert_eq!(s.compact_split(true), Some(4));
        s.history.extend(exchange(3));
        assert_eq!(s.compact_split(false), Some(2));

        // The last message can be retried after compacting.
        s.last_sent = Some(("q3".into(), Some(4)));
        s.replace_with_summary(2, "We talked about q1.", "mock");
        let contents: Vec<&str> = s.history.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            [
                "Summary of our conversation so far (it replaces the earlier messages):\n\n\
                 We talked about q1.",
                "Thanks, I'll continue from this summary.",
                "q2",
                "a2",
                "q3",
                "a3"
            ]
        );
        assert!(s.history[0].summary && s.history[1].summary);
        assert_eq!(s.history[1].role, Role::Assistant, "roles keep alternating");
        assert_eq!(s.take_retry().as_deref(), Some("q3"));
        assert_eq!(s.history.len(), 4);

        // A summary alone before the kept part: nothing new to compact.
        s.history.extend(exchange(4));
        assert_eq!(s.compact_split(false), None);
        s.history.extend(exchange(5));
        assert_eq!(s.compact_split(false), Some(4));
    }

    #[test]
    fn retry_of_a_summarised_turn_is_gone() {
        let mut s = Session::new();
        for n in 1..=3 {
            s.history.extend(exchange(n));
        }
        s.last_sent = Some(("q1".into(), Some(0)));
        s.replace_with_summary(2, "sum", "mock");
        assert_eq!(s.take_retry(), None);
    }

    /// Answers "reply N" (N messages received), or a summary when asked
    /// for one.
    struct Summariser;
    impl Respond for Summariser {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let messages = body["messages"].as_array().unwrap();
            let last = messages.last().unwrap()["content"].as_str().unwrap();
            let text = if last.starts_with("Summarise our conversation") {
                let focus = last
                    .split("Pay special attention to: ")
                    .nth(1)
                    .unwrap_or("-");
                let summary = format!("SUMMARY of {} messages, focus {focus}", messages.len() - 1);
                if focus == "verbose" {
                    summary.repeat(200)
                } else {
                    summary
                }
            } else if last.starts_with("story") {
                // About 750 tokens.
                "Once upon a time ".repeat(180)
            } else {
                format!("reply {}", messages.len())
            };
            let sse = format!("{}{DONE_EVENT}", delta_event(&text));
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        }
    }

    #[test]
    fn loading_replaces_the_conversation() {
        let mut s = Session::new();
        s.history.push(Message::new(Role::User, "old"));
        s.load(
            vec![
                save::Turn::Summary("We talked about primes.".into()),
                save::Turn::User("And 1003?".into()),
                save::Turn::Reply {
                    model: "b".into(),
                    text: "17 × 59.".into(),
                },
            ],
            "a",
        );
        let h = s.history();
        assert_eq!(h.len(), 4);
        // The summary goes in as /compact makes it, acknowledged by "a".
        assert!(h[0].summary && h[1].summary);
        assert_eq!(h[1].model.as_deref(), Some("a"));
        assert_eq!(h[2].content, "And 1003?");
        assert_eq!(
            (h[3].role, h[3].model.as_deref()),
            (Role::Assistant, Some("b"))
        );
        // The prompt shows an estimate until the next reply.
        assert!(matches!(s.context(), Some((_, true))));
    }

    #[test]
    fn compact_command_replaces_older_messages() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(Summariser)
                .mount(&server)
                .await;
            server
        });
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "show_thinking": true, "models": [{{"name": "a", "base_url": "{}", "model": "m"}}]}}"#,
            server.uri()
        ));
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("chat.md");
        // A long first message, so the summary is smaller than it.
        let long = format!("one {}", "word ".repeat(600));
        let out = fx.run_plain(&format!(
            "{long}\ntwo\n/compact\nthree\n/compact the numbers\nfour\n/save {}\n",
            file.display()
        ));
        assert!(
            out.contains("Nothing to compact yet: the last 2 exchanges are kept word for word."),
            "{out}"
        );
        assert!(
            out.contains("Summarising 2 messages…\nSummary\n│ SUMMARY of 2 messages"),
            "{out}"
        );
        assert!(
            out.contains("Compacted 2 messages into a summary (about "),
            "{out}"
        );
        assert!(out.contains("focus the numbers"), "{out}");

        // After compacting (the first /compact had nothing to do), "four"
        // is sent with the summary exchange, then the last two exchanges
        // word for word.
        let requests = rt.block_on(server.received_requests()).unwrap();
        let last: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        let contents: Vec<String> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["content"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(contents.len(), 7, "{contents:?}");
        assert!(
            contents[0].contains("SUMMARY of 2 messages, focus the numbers"),
            "{contents:?}"
        );
        assert_eq!(
            contents[2..],
            ["two", "reply 3", "three", "reply 5", "four"].map(String::from)
        );

        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(
            saved.contains("## Summary of the earlier conversation\n\nSUMMARY of 2 messages"),
            "{saved}"
        );
        assert!(!saved.contains("Thanks, I'll continue"), "{saved}");
    }

    #[test]
    fn compact_keeps_short_conversations_as_they_are() {
        let (rt, server, fx) = summariser_fixture(false);
        let out = fx.run_plain("hi\nhey\nyo\n/compact\n/compact all\n/retry\n");
        assert!(
            out.contains(
                "Only about 3 tokens before your last 2 exchanges, too little to compact.\n\
                 /compact all includes them too."
            ),
            "{out}"
        );
        assert!(
            out.contains("tokens in the conversation, too little to compact."),
            "{out}"
        );
        // The model wasn't even asked; /retry still works.
        assert!(out.contains("Retrying: yo"), "{out}");
        let requests = rt.block_on(server.received_requests()).unwrap();
        assert_eq!(requests.len(), 4, "3 messages and the retry");
    }

    #[test]
    fn compact_all_includes_the_last_exchanges() {
        let (rt, server, fx) = summariser_fixture(true);
        // One big answer: the story is in the last 2 exchanges.
        let out = fx.run_plain("story please\n/compact\n/compact all\nand now?\n");
        assert!(
            out.contains(
                "Nothing to compact yet: the last 2 exchanges are kept word for word.\n\
                 /compact all includes them too."
            ),
            "{out}"
        );
        assert!(out.contains("Summarising 2 messages…"), "{out}");
        assert!(out.contains("Compacted 2 messages into a summary"), "{out}");
        let requests = rt.block_on(server.received_requests()).unwrap();
        let last: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        let roles: Vec<&str> = last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            ["user", "assistant", "user"],
            "summary, ack, new message"
        );
        assert!(
            last["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("SUMMARY of 2")
        );
    }

    #[test]
    fn compact_keeps_everything_if_the_summary_is_longer() {
        let (_rt, _server, fx) = summariser_fixture(true);
        let out = fx.run_plain("story please\n/compact all verbose\n");
        assert!(
            out.contains("The summary isn't shorter than the messages it would replace"),
            "{out}"
        );
        assert!(out.contains("so nothing changed."), "{out}");
    }

    /// A server with `Summariser`, and a config using it (`/thinking` as
    /// given).
    fn summariser_fixture(show_thinking: bool) -> (Runtime, MockServer, Fixture) {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(Summariser)
                .mount(&server)
                .await;
            server
        });
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "show_thinking": {show_thinking},
                "models": [{{"name": "a", "base_url": "{}", "model": "m"}}]}}"#,
            server.uri()
        ));
        (rt, server, fx)
    }

    #[tokio::test]
    async fn retry_takes_back_the_last_turn() {
        let server = echo_server().await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mut s = Session::new();
        assert_eq!(s.take_retry(), None);

        send(&mut s, &client, &m, "a").await.unwrap();
        send(&mut s, &client, &m, "b").await.unwrap();
        assert_eq!(s.take_retry().as_deref(), Some("b"));
        assert_eq!(s.history().len(), 2, "only the turn for b is removed");
        // Only once: a second retry without sending has nothing.
        assert_eq!(s.take_retry(), None);
        assert_eq!(s.history().len(), 2);

        // A failed message isn't in the history; retry sends it again.
        send(&mut s, &client, &m, "a").await.unwrap();
        send(&mut s, &client, &m, "fail").await.unwrap_err();
        assert_eq!(s.history().len(), 4);
        assert_eq!(s.take_retry().as_deref(), Some("fail"));
        assert_eq!(s.history().len(), 4, "earlier turns stay");

        s.clear();
        assert_eq!(s.take_retry(), None);
    }

    #[tokio::test]
    async fn retry_after_repeated_text_that_failed_keeps_the_first_turn() {
        let server = echo_server().await;
        let client = Client::new().unwrap();
        let ok = model(&server.uri());
        let broken = model("http://127.0.0.1:9");
        let mut s = Session::new();
        send(&mut s, &client, &ok, "same").await.unwrap();
        send(&mut s, &client, &broken, "same").await.unwrap_err();
        assert_eq!(s.take_retry().as_deref(), Some("same"));
        assert_eq!(
            s.history(),
            [Message::new(Role::User, "same"), from_mock("reply 1")]
        );
    }

    #[test]
    fn preview_shortens() {
        assert_eq!(preview("hi"), "hi");
        assert_eq!(preview("line 1\nline 2"), "line 1 …");
        let long = "x".repeat(70);
        assert_eq!(preview(&long), format!("{}…", "x".repeat(60)));
    }

    fn complete(text: &str) -> Reply {
        Reply::Complete(text.into())
    }

    #[test]
    fn help_overview_is_short_and_lists_every_command() {
        let help = help_overview();
        assert!(help.lines().count() <= 30, "{help}");
        for line in help.lines() {
            assert!(line.chars().count() <= 80, "too long: {line}");
        }
        for c in COMMANDS.iter().filter(|c| c.group != Group::Other) {
            assert!(help.contains(&format!("  {} ", c.name)), "{}", c.name);
        }
        assert!(help.contains("/help shortcuts"));
    }

    #[test]
    fn help_tells_more_about_each_command() {
        for c in COMMANDS {
            let text = help_topic(&c.name[1..]).unwrap();
            assert!(text.starts_with(&format!("{}: ", c.name)), "{text}");
            // Every form starts with the command itself.
            assert!(text.contains(&format!("\n  {}", c.name)), "{text}");
            for line in text.lines() {
                assert!(line.chars().count() <= 80, "too long: {line}");
            }
        }
        assert_eq!(help_topic("/model"), help_topic("model"));
        assert_eq!(help_topic(" Model "), help_topic("model"));
        assert_eq!(help_topic("quit"), help_topic("exit"));
        for line in SHORTCUTS_HELP
            .lines()
            .chain(FILES_HELP.lines())
            .chain(SHELL_HELP.lines())
        {
            assert!(line.chars().count() <= 80, "too long: {line}");
        }
        assert!(help_topic("shortcuts").unwrap().contains("Ctrl+R"));
        // The old name and similar words still work.
        assert_eq!(help_topic("keys"), help_topic("shortcuts"));
        assert_eq!(help_topic("keyboard"), help_topic("shortcuts"));
        assert!(help_topic("files").unwrap().contains("@path"));
        assert!(help_topic("shell").unwrap().contains("allowed_commands"));
        assert_eq!(help_topic("!"), help_topic("shell"));
        assert_eq!(help_topic("nonsense"), None);
    }

    #[test]
    fn parses_commands() {
        assert_eq!(parse_command("/exit"), Some(Command::Exit));
        assert_eq!(parse_command("  /quit  "), Some(Command::Exit));
        assert_eq!(parse_command("/clear"), Some(Command::Clear));
        assert_eq!(parse_command("/help"), Some(Command::Help(None)));
        assert_eq!(
            parse_command("/help model"),
            Some(Command::Help(Some("model".into())))
        );
        assert_eq!(
            parse_command("/nope"),
            Some(Command::Unknown("/nope".into()))
        );
        assert_eq!(parse_command("hello /exit"), None);
        assert_eq!(parse_command("/exit\nand more text"), None);
        assert_eq!(parse_command("/add-model"), Some(Command::AddModel));
        assert_eq!(parse_command("/model"), Some(Command::Model(None)));
        assert_eq!(
            parse_command("/model  local llama "),
            Some(Command::Model(Some("local llama".into())))
        );
        assert_eq!(parse_command("/models"), Some(Command::Models));
        assert_eq!(parse_command("/copy"), Some(Command::Copy(None)));
        assert_eq!(
            parse_command("/copy code"),
            Some(Command::Copy(Some("code".into())))
        );
        assert_eq!(parse_command("/edit-model"), Some(Command::EditModel(None)));
        assert_eq!(
            parse_command("/edit-model  my model "),
            Some(Command::EditModel(Some("my model".into())))
        );
        assert_eq!(
            parse_command("/remove-model x"),
            Some(Command::RemoveModel(Some("x".into())))
        );
    }

    #[tokio::test]
    async fn session_keeps_history_and_drops_failed_turns() {
        let server = echo_server().await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mut s = Session::new();

        assert_eq!(
            send(&mut s, &client, &m, "one").await.unwrap(),
            complete("reply 1")
        );
        assert_eq!(
            send(&mut s, &client, &m, "two").await.unwrap(),
            complete("reply 3")
        );
        assert_eq!(s.history().len(), 4);

        assert!(send(&mut s, &client, &m, "fail").await.is_err());
        assert_eq!(s.history().len(), 4);
        assert_eq!(s.history()[3], from_mock("reply 3"));

        s.clear();
        assert_eq!(
            send(&mut s, &client, &m, "again").await.unwrap(),
            complete("reply 1")
        );
    }

    #[tokio::test]
    async fn cancel_keeps_partial_reply_in_history() {
        let url = streaming_server(vec![
            (Duration::ZERO, delta_event("Hel")),
            (Duration::from_secs(10), DONE_EVENT.into()),
        ])
        .await;
        let client = Client::new().unwrap();
        let m = model(&url);
        let mut s = Session::new();
        let got_data = Notify::new();

        let reply = s
            .send(
                &client,
                &m,
                None,
                "hi",
                &[],
                |_| got_data.notify_one(),
                got_data.notified(),
            )
            .await
            .unwrap();
        assert_eq!(reply, Reply::Cancelled("Hel".into()));
        assert_eq!(
            s.history(),
            [Message::new(Role::User, "hi"), from_mock("Hel")]
        );
        // A retry replaces the stopped reply.
        assert_eq!(s.take_retry().as_deref(), Some("hi"));
        assert!(s.history().is_empty());
    }

    #[tokio::test]
    async fn cancel_before_any_data_drops_the_turn() {
        let url = streaming_server(vec![(Duration::from_secs(10), DONE_EVENT.into())]).await;
        let client = Client::new().unwrap();
        let mut s = Session::new();

        let started = std::time::Instant::now();
        let reply = s
            .send(
                &client,
                &model(&url),
                None,
                "hi",
                &[],
                |_| {},
                tokio::time::sleep(Duration::from_millis(100)),
            )
            .await
            .unwrap();
        assert_eq!(reply, Reply::Cancelled(String::new()));
        assert!(s.history().is_empty());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn repl<'a>(
        rt: &'a Runtime,
        client: &'a Client,
        m: &'a ModelConfig,
        interrupts: Interrupts,
    ) -> Repl<'a> {
        Repl {
            rt,
            client,
            config: Config {
                active_model: m.name.clone(),
                models: vec![m.clone()],
                ..Default::default()
            },
            config_path: PathBuf::from("/nonexistent/config.jsonc"),
            interactive: false,
            color: false,
            interrupts,
            ui: None,
            start: Start::New,
            resume: None,
            conversations: None,
            env_editor: None,
            mcp: Mcp::default(),
            shell: Shell::default(),
        }
    }

    #[test]
    fn repl_runs_a_conversation() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let (tx, interrupts) = Interrupts::manual();
        // An interrupt from before the reply started must not cancel it.
        tx.send_modify(|n| *n += 1);

        let input = "hi\n\nthere\nfail\n/clear\nfresh\n/bogus\n/exit\nnever sent\n";
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput(input.as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();

        let p = "[mock] ❯ ";
        let expected = [
            format!("{p}reply 1\n\n"),
            p.to_string(),
            format!("{p}reply 3\n\n"),
            format!("{p}error: API error (500): boom\n\n"),
            format!("{p}Conversation cleared.\n"),
            format!("{p}reply 1\n\n"),
            format!("{p}Unknown command: /bogus (type /help)\n"),
            p.to_string(),
        ]
        .concat();
        assert_eq!(out, expected);
    }

    #[test]
    fn repl_ctrl_c_stops_the_reply_and_continues() {
        let rt = Runtime::new().unwrap();
        let url = rt.block_on(streaming_server(vec![
            (Duration::ZERO, delta_event("Hel")),
            (Duration::from_secs(10), DONE_EVENT.into()),
        ]));
        let client = Client::new().unwrap();
        let m = model(&url);
        let (tx, interrupts) = Interrupts::manual();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.send_modify(|n| *n += 1);
            tokio::time::sleep(Duration::from_secs(30)).await; // keep tx alive
        });

        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput("hi\n/help\n".as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        let p = "[mock] ❯ ";
        assert_eq!(
            out,
            format!("{p}Hel\n[reply stopped]\n\n{p}{}\n\n{p}\n", help_overview())
        );
    }

    #[test]
    fn repl_exits_on_eof() {
        let rt = Runtime::new().unwrap();
        let client = Client::new().unwrap();
        let m = model("http://127.0.0.1:9");
        let (_tx, interrupts) = Interrupts::manual();
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput(&b""[..]), &mut out)
            .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "[mock] ❯ \n");
    }

    // ----- wizard commands -----

    use crate::wizard::testing::{A, ScriptedUi};

    const TWO_MODELS: &str = r#"{
  // keep me
  "active_model": "a",
  "models": [
    { "name": "a", "base_url": "http://127.0.0.1:9/v1", "model": "ma" }, // first
    { "name": "b", "base_url": "http://127.0.0.1:9/v1", "model": "mb" }
  ]
}
"#;

    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
        rt: Runtime,
        client: Client,
    }

    impl Fixture {
        fn new(text: &str) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let path = dir.path().join("config.jsonc");
            std::fs::write(&path, text).unwrap();
            Self {
                _dir: dir,
                path,
                rt: Runtime::new().unwrap(),
                client: Client::new().unwrap(),
            }
        }

        /// Run the REPL on `input` with scripted wizard answers; returns
        /// the output.
        fn run(&self, input: &str, answers: Vec<A>) -> String {
            self.run_with(input, Some(Box::new(ScriptedUi::new(answers))))
        }

        /// Run without a terminal (piped input).
        fn run_plain(&self, input: &str) -> String {
            self.run_with(input, None)
        }

        fn run_with(&self, input: &str, ui: Option<Box<dyn Ui>>) -> String {
            self.run_as(input, ui, false)
        }

        /// As in a real terminal (`interactive`): e.g. the profile question
        /// at startup.
        fn run_interactive(&self, input: &str, answers: Vec<A>) -> String {
            self.run_as(input, Some(Box::new(ScriptedUi::new(answers))), true)
        }

        fn run_as(&self, input: &str, ui: Option<Box<dyn Ui>>, interactive: bool) -> String {
            self.run_full(input, ui, interactive, None, false)
        }

        /// With conversations saved in `dir` (auto-save, `/load`); in a
        /// terminal if `interactive`, starting like `--continue` if `resume`.
        fn run_saving(&self, input: &str, dir: &Path, interactive: bool, resume: bool) -> String {
            let ui = Box::new(ScriptedUi::new(Vec::new()));
            self.run_full(input, Some(ui), interactive, Some(dir), resume)
        }

        /// In a terminal that supports resume (OSC 7577), saving to `dir`,
        /// starting with `start`.
        fn run_resuming(&self, input: &str, dir: &Path, start: Start) -> String {
            let (_tx, interrupts) = Interrupts::manual();
            let mut repl = Repl {
                rt: &self.rt,
                client: &self.client,
                config: config::load(&self.path).unwrap(),
                config_path: self.path.clone(),
                interactive: true,
                color: false,
                interrupts,
                ui: Some(Box::new(ScriptedUi::new(Vec::new()))),
                start,
                resume: Resume::new(RESUME_TOKEN.into(), 42),
                conversations: Some(dir.to_path_buf()),
                env_editor: None,
                mcp: Mcp::default(),
                shell: Shell::default(),
            };
            let mut out = Vec::new();
            repl.run(PlainInput(input.as_bytes()), &mut out).unwrap();
            String::from_utf8(out).unwrap()
        }

        fn run_full(
            &self,
            input: &str,
            ui: Option<Box<dyn Ui>>,
            interactive: bool,
            conversations: Option<&Path>,
            resume: bool,
        ) -> String {
            let (_tx, interrupts) = Interrupts::manual();
            let mut repl = Repl {
                rt: &self.rt,
                client: &self.client,
                config: config::load(&self.path).unwrap(),
                config_path: self.path.clone(),
                interactive,
                color: false,
                interrupts,
                ui,
                start: if resume { Start::Latest } else { Start::New },
                resume: None,
                conversations: conversations.map(Path::to_path_buf),
                env_editor: None,
                mcp: Mcp::default(),
                shell: Shell::default(),
            };
            let mut out = Vec::new();
            repl.run(PlainInput(input.as_bytes()), &mut out).unwrap();
            String::from_utf8(out).unwrap()
        }

        /// As in a terminal, with `/edit` and Ctrl+O recorded instead of
        /// opening an editor: returns the output and each (start text,
        /// editor). `env_editor`: as if `$EDITOR` were set.
        fn run_editing(
            &self,
            input: &str,
            answers: Vec<A>,
            env_editor: Option<&str>,
        ) -> (String, Vec<(Option<String>, String)>) {
            /// An editor opened: the text it started with, the editor.
            type Opened = (Option<String>, String);
            /// Piped lines; "^O" stands for Ctrl+O.
            struct Editing<'a> {
                lines: PlainInput<&'a [u8]>,
                edits: std::rc::Rc<std::cell::RefCell<Vec<Opened>>>,
            }
            impl InputSource for Editing<'_> {
                fn read(&mut self, prompt: &str, out: &mut dyn Write) -> io::Result<Input> {
                    match self.lines.read(prompt, out)? {
                        Input::Text(t) if t == "^O" => Ok(Input::EditMessage),
                        other => Ok(other),
                    }
                }
                fn edit(&mut self, initial: Option<&str>, editor: &str) -> io::Result<String> {
                    self.edits
                        .borrow_mut()
                        .push((initial.map(str::to_string), editor.to_string()));
                    Ok("written".into())
                }
                fn edit_text(&mut self, initial: &str, editor: &str) -> io::Result<String> {
                    self.edits
                        .borrow_mut()
                        .push((Some(initial.to_string()), editor.to_string()));
                    Ok("  Answer in haiku.\n".into())
                }
            }
            let (_tx, interrupts) = Interrupts::manual();
            let mut repl = Repl {
                rt: &self.rt,
                client: &self.client,
                config: config::load(&self.path).unwrap(),
                config_path: self.path.clone(),
                interactive: false,
                color: false,
                interrupts,
                ui: Some(Box::new(ScriptedUi::new(answers))),
                start: Start::New,
                resume: None,
                conversations: None,
                env_editor: env_editor.map(str::to_string),
                mcp: Mcp::default(),
                shell: Shell::default(),
            };
            let edits = std::rc::Rc::default();
            let source = Editing {
                lines: PlainInput(input.as_bytes()),
                edits: std::rc::Rc::clone(&edits),
            };
            let mut out = Vec::new();
            repl.run(source, &mut out).unwrap();
            (String::from_utf8(out).unwrap(), edits.take())
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.path).unwrap()
        }

        fn config(&self) -> Config {
            config::load(&self.path).unwrap()
        }
    }

    #[test]
    fn add_model_on_empty_config_switches_and_chats() {
        let fx = Fixture::new("{}");
        let server = fx.rt.block_on(echo_server());
        let url: &'static str = Box::leak(server.uri().into_boxed_str());
        let out = fx.run(
            "/add-model\nhi\n",
            vec![
                A::Text("local"),
                A::Text(url),
                A::Pick(2), // no key
                A::Text("llama"),
                A::Text(""),
                A::Text(""),
                A::Yes, // save
            ],
        );
        assert!(
            out.contains("Added \"local\". Now using \"local\"."),
            "{out}"
        );
        assert!(out.contains("[local] ❯ reply 1"), "{out}");
        let cfg = fx.config();
        assert_eq!(cfg.active().unwrap().model, "llama");
    }

    #[test]
    fn add_model_asks_before_switching() {
        let fx = Fixture::new(TWO_MODELS);
        let out = fx.run(
            "/add-model\n",
            vec![
                A::Text("c"),
                A::Text("http://127.0.0.1:9/v1"),
                A::Pick(2),
                A::Text("mc"),
                A::Text(""),
                A::Text(""),
                A::Yes, // save
                A::No,  // don't switch
            ],
        );
        assert!(out.contains("Added \"c\".\nSaved to"), "{out}");
        let cfg = fx.config();
        assert_eq!(cfg.active_model, "a");
        assert_eq!(cfg.models.len(), 3);
        assert!(fx.text().contains("// keep me") && fx.text().contains("// first"));
    }

    #[test]
    fn edit_active_model_rename_follows() {
        let fx = Fixture::new(TWO_MODELS);
        let out = fx.run(
            "/edit-model a\n",
            vec![
                A::Text("a2"),
                A::Text("http://127.0.0.1:9/v1"),
                A::Pick(0), // keep key (none)
                A::Text("ma"),
                A::Text(""),
                A::Text(""),
                A::Yes,
            ],
        );
        assert!(out.contains("Updated \"a2\"."), "{out}");
        assert!(out.ends_with("[a2] ❯ \n"), "{out}");
        assert_eq!(fx.config().active().unwrap().name, "a2");
        assert!(fx.text().contains("// first"));
    }

    #[test]
    fn edit_rejects_name_of_another_model() {
        let fx = Fixture::new(TWO_MODELS);
        fx.run(
            "/edit-model\n",
            vec![
                A::Pick(0),   // which model: a
                A::Text("b"), // taken by the other model
                A::Text("a"), // own name is fine
                A::Text("http://127.0.0.1:9/v1"),
                A::Pick(0),
                A::Text("ma-new"),
                A::Text(""),
                A::Text(""),
                A::Yes,
            ],
        );
        let cfg = fx.config();
        assert_eq!(cfg.models[0].model, "ma-new");
        assert_eq!(cfg.models.len(), 2);
    }

    #[test]
    fn remove_active_model_picks_another() {
        let fx = Fixture::new(TWO_MODELS);
        let out = fx.run("/remove-model a\n", vec![A::Yes, A::Pick(0)]);
        assert!(out.contains("Removed \"a\". Now using \"b\"."), "{out}");
        let cfg = fx.config();
        assert_eq!(cfg.active_model, "b");
        assert_eq!(cfg.models.len(), 1);
        assert!(fx.text().contains("// keep me"));
    }

    #[test]
    fn remove_last_model_leaves_no_model() {
        let fx = Fixture::new(TWO_MODELS);
        let out = fx.run(
            "/remove-model b\n/remove-model a\nhello\n",
            vec![A::Yes, A::Yes],
        );
        assert!(
            out.contains("No models left; add one with /add-model."),
            "{out}"
        );
        assert!(out.contains("[no model] ❯ No model selected."), "{out}");
        assert_eq!(fx.config(), Config::default());
    }

    #[test]
    fn cancel_and_decline_change_nothing() {
        let fx = Fixture::new(TWO_MODELS);
        let out = fx.run(
            "/add-model\n/remove-model a\n/remove-model\n/edit-model zzz\n",
            vec![A::Cancel, A::No, A::Cancel],
        );
        assert_eq!(
            out.matches("Cancelled, nothing changed.").count(),
            3,
            "{out}"
        );
        assert!(
            out.contains("No model named \"zzz\". Models: a, b"),
            "{out}"
        );
        assert_eq!(fx.text(), TWO_MODELS);
    }

    #[test]
    fn save_error_is_reported_and_state_kept() {
        let fx = Fixture::new(TWO_MODELS);
        let (_tx, interrupts) = Interrupts::manual();
        let mut repl = Repl {
            rt: &fx.rt,
            client: &fx.client,
            config: fx.config(),
            config_path: fx.path.clone(),
            interactive: false,
            color: false,
            interrupts,
            ui: Some(Box::new(ScriptedUi::new([A::Yes]))),
            start: Start::New,
            resume: None,
            conversations: None,
            env_editor: None,
            mcp: Mcp::default(),
            shell: Shell::default(),
        };
        // The file gets broken by hand while the app runs.
        std::fs::write(&fx.path, "{ broken").unwrap();
        let mut out = Vec::new();
        repl.run(PlainInput("/remove-model b\n".as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Nothing was changed."), "{out}");
        assert_eq!(repl.config.models.len(), 2);
        assert_eq!(fx.text(), "{ broken");
    }

    #[test]
    fn wizard_needs_a_terminal() {
        let rt = Runtime::new().unwrap();
        let client = Client::new().unwrap();
        let m = model("http://127.0.0.1:9");
        let (_tx, interrupts) = Interrupts::manual();
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput("/add-model\n".as_bytes()), &mut out)
            .unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("needs an interactive terminal")
        );
    }

    const NONE_ACTIVE: &str = r#"{
  "active_model": "",
  "models": [
    { "name": "a", "base_url": "http://127.0.0.1:9/v1", "model": "ma" },
    { "name": "b", "base_url": "http://127.0.0.1:9/v1", "model": "mb" }
  ]
}
"#;

    #[test]
    fn profile_is_offered_once_at_startup() {
        let fx = Fixture::new(r#"{"active_model": "", "models": []}"#);
        // "Not now": nothing saved, asked again next time.
        let out = fx.run_interactive("", vec![A::Pick(1)]);
        assert!(out.contains("No profile for now."), "{out}");
        assert!(fx.config().offer_profile());

        // "Never": saved, not asked again (no scripted answer left).
        let out = fx.run_interactive("", vec![A::Pick(2)]);
        assert!(out.contains("you won't be asked again"), "{out}");
        assert_eq!(fx.config().ask_for_profile, Some(false));
        fx.run_interactive("", vec![]);

        // /profile still works.
        let answers = vec![
            A::Text("Alex"),
            A::Text(""),
            A::Text("Sweden"),
            A::Pick(0),
            A::Text(""),
            A::Yes,
        ];
        let out = fx.run_interactive("/profile\n", answers);
        assert!(out.contains("Saved your profile."), "{out}");
        let profile = fx.config().profile.unwrap();
        assert_eq!(profile.region.as_deref(), Some("Sweden"));
        // Never asked without a terminal.
        let fresh = Fixture::new("{}");
        fresh.run("", vec![]);
    }

    /// A server where the model "blind" rejects images (like llama.cpp
    /// without a vision file); everything else answers "ok".
    struct Blind;
    impl Respond for Blind {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let images = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"].is_array());
            if body["model"] == "blind" && images {
                return ResponseTemplate::new(400).set_body_json(
                    serde_json::json!({"error": {"message": "image input is not supported"}}),
                );
            }
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"choices": [{"message": {"content": "ok"}}]}))
        }
    }

    #[test]
    fn a_model_that_rejects_images_gets_the_conversation_without_them() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(Blind)
                .mount(&server)
                .await;
            server
        });
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "models": [
                {{"name": "a", "base_url": "{u}", "model": "vision", "tools": false}},
                {{"name": "b", "base_url": "{u}", "model": "blind", "tools": false}}
            ]}}"#,
            u = server.uri()
        ));
        let dir = tempfile::TempDir::new().unwrap();
        let image = dir.path().join("cat.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
        let out = fx.run_plain(&format!(
            "what is @{i}?\n/model b\nand now?\nmore?\n/model a\nlast\n/model b\nand @{i}?\n",
            i = image.display()
        ));
        let requests = rt.block_on(server.received_requests()).unwrap();
        let sent: Vec<(String, bool)> = requests
            .iter()
            .map(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                let messages = body["messages"].as_array().unwrap();
                let images = messages.iter().any(|m| m["content"].is_array());
                (body["model"].as_str().unwrap().to_string(), images)
            })
            .collect();
        let s = |m: &str, images| (m.to_string(), images);
        assert_eq!(
            sent,
            [
                s("vision", true),
                // Rejected, then sent again without the image.
                s("blind", true),
                s("blind", false),
                // Remembered: straight away without.
                s("blind", false),
                // Another model still gets it.
                s("vision", true),
                // A new image is tried, and rejected again.
                s("blind", true),
            ]
        );
        assert_eq!(
            out.matches("This model can't see images; sending the conversation without them.")
                .count(),
            1,
            "{out}"
        );
        assert!(
            out.contains("error: this model can't see images: image input is not supported"),
            "{out}"
        );
        assert_eq!(out.matches(IMAGES_REJECTED_HINT).count(), 1, "{out}");
    }

    #[test]
    fn the_profile_reaches_models_that_share_it() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&format!(
            r#"{{
  "active_model": "a",
  "profile": {{"region": "Sweden", "about": "Christmas is on 24 December."}},
  "models": [
    {{"name": "a", "base_url": "{u}", "model": "m", "system_prompt": "Be brief."}},
    {{"name": "b", "base_url": "{u}", "model": "m", "share_profile": false}}
  ]
}}"#,
            u = server.uri()
        ));
        fx.run_plain("days to Christmas?\n/model b\nand now?\n");
        let requests = rt.block_on(server.received_requests()).unwrap();
        let system = |i: usize| -> Option<String> {
            let body: Value = serde_json::from_slice(&requests[i].body).unwrap();
            let first = &body["messages"][0];
            (first["role"] == "system").then(|| first["content"].as_str().unwrap().to_string())
        };
        let a = system(0).unwrap();
        assert!(a.starts_with("Be brief.\n\nAbout the user"), "{a}");
        assert!(a.contains("- Lives in: Sweden"), "{a}");
        assert!(a.contains("Christmas is on 24 December."), "{a}");
        // "b" doesn't share it (and has no system prompt of its own).
        assert_eq!(system(1), None);
    }

    #[test]
    fn instructions_replace_every_models_own_for_the_session() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&format!(
            r#"{{
  "active_model": "a",
  "profile": {{"region": "Sweden"}},
  "models": [
    {{"name": "a", "base_url": "{u}", "model": "m", "system_prompt": "Be brief."}},
    {{"name": "b", "base_url": "{u}", "model": "m", "share_profile": false}}
  ]
}}"#,
            u = server.uri()
        ));
        let out = fx.run_plain(
            "/instructions show
/instructions Answer in German.
hi
/model b
hi
/clear
hi
             /instructions show
/instructions Answer in German.
/instructions reset
hi
             /instructions reset
/instructions show
/instructions
",
        );
        let requests = rt.block_on(server.received_requests()).unwrap();
        let system = |i: usize| -> Option<String> {
            let body: Value = serde_json::from_slice(&requests[i].body).unwrap();
            let first = &body["messages"][0];
            (first["role"] == "system").then(|| first["content"].as_str().unwrap().to_string())
        };
        // Instead of "a"'s own, still followed by the profile.
        let a = system(0).unwrap();
        assert!(a.starts_with("Answer in German.\n\nAbout the user"), "{a}");
        // Also for "b" (no profile), and after /clear.
        assert_eq!(system(1).as_deref(), Some("Answer in German."));
        assert_eq!(system(2).as_deref(), Some("Answer in German."));
        // Reset: "b" has none of its own.
        assert_eq!(system(3), None);
        assert_eq!(requests.len(), 4);

        assert!(
            out.contains("a's own instructions, from the config:\n\nBe brief.\n"),
            "{out}"
        );
        assert!(
            out.contains("Instructions set for this session (3 words)."),
            "{out}"
        );
        assert!(
            out.contains(
                "Instructions for this session:\n\nAnswer in German.\n\n/instructions reset"
            ),
            "{out}"
        );
        assert!(out.contains("Instructions unchanged."), "{out}");
        assert!(
            out.contains("Instructions reset: b has none of its own."),
            "{out}"
        );
        assert!(
            out.contains("No instructions set for this session; each model uses its own."),
            "{out}"
        );
        assert!(
            out.contains("No instructions: b has none in the config."),
            "{out}"
        );
        assert!(
            out.contains("Without a terminal, give the text: /instructions Answer briefly."),
            "{out}"
        );
    }

    #[test]
    fn instructions_are_edited_in_the_editor() {
        let fx = Fixture::new(
            r#"{"active_model": "a", "models": [
                {"name": "a", "base_url": "http://127.0.0.1:9/v1", "model": "m",
                 "system_prompt": "Be brief."}]}"#,
        );
        let (out, edits) = fx.run_editing(
            "/instructions
/instructions show
",
            vec![],
            Some("nano"),
        );
        // Starts with the instructions in use; the input line isn't touched.
        assert_eq!(edits, [(Some("Be brief.".into()), "nano".into())]);
        assert!(
            out.contains("Instructions set for this session (3 words)."),
            "{out}"
        );
        assert!(out.contains("\n\nAnswer in haiku.\n"), "{out}");
        assert!(!out.contains("Enter sends it"), "{out}");
        // Session only: the config keeps its own.
        assert_eq!(
            fx.config().models[0].system_prompt.as_deref(),
            Some("Be brief.")
        );
    }

    #[test]
    fn save_writes_the_conversation() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "models": [{{"name": "a", "base_url": "{}", "model": "m"}}]}}"#,
            server.uri()
        ));
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("chat.md");
        let input = format!(
            "/save\nIs 1001 prime?\n/save {f}\n/save {f}\n/save {d}\n",
            f = file.display(),
            d = dir.path().display()
        );
        let out = fx.run_plain(&input);
        assert!(out.contains("Nothing to save yet."), "{out}");
        assert!(
            out.contains(&format!(
                "Saved the conversation (1 message) to {}.",
                file.display()
            )),
            "{out}"
        );
        // Never overwritten without a terminal to ask.
        assert!(
            out.contains(&format!(
                "{} already exists. Choose another name.",
                file.display()
            )),
            "{out}"
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            text.starts_with("# Is 1001 prime?\n\n_Saved from inputoutput on "),
            "{text}"
        );
        assert!(
            text.ends_with("## You\n\nIs 1001 prime?\n\n## a\n\nreply 1\n"),
            "{text}"
        );
        // A folder gets a generated name inside it.
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n != "chat.md")
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].ends_with("-is-1001-prime.md"), "{names:?}");
    }

    #[test]
    fn load_continues_a_saved_conversation() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "models": [{{"name": "a", "base_url": "{}", "model": "m"}}]}}"#,
            server.uri()
        ));
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("chat.md");
        let other = dir.path().join("notes.md");
        std::fs::write(&other, "# Shopping\n\n- milk\n").unwrap();
        let input = format!(
            "Is 1001 prime?\n/save {f}\n/clear\n/load {f}\nAnd 1003?\n\
             /load {missing}\n/load {o}\nstill here\n",
            f = file.display(),
            o = other.display(),
            missing = dir.path().join("nope.md").display(),
        );
        let out = fx.run_plain(&input);
        assert!(
            out.contains(&format!(
                "Continuing {} (1 message). Your last message: Is 1001 prime?",
                file.display()
            )),
            "{out}"
        );
        // The model got the loaded messages: 1001?, its reply, 1003?.
        assert!(out.contains("reply 3"), "{out}");
        assert!(out.contains("error: could not read"), "{out}");
        assert!(
            out.contains("doesn't look like a conversation saved with /save"),
            "{out}"
        );
        // A failed load keeps the conversation: 4 messages + "still here".
        assert!(out.contains("reply 5"), "{out}");
    }

    /// A config with model "a" at `uri` that doesn't offer the profile.
    fn saving_config(uri: &str) -> String {
        format!(
            r#"{{"active_model": "a", "ask_for_profile": false, "models": [{{"name": "a", "base_url": "{uri}", "model": "m"}}]}}"#
        )
    }

    /// The files in `dir`, sorted, with their text.
    fn files(dir: &Path) -> Vec<(String, String)> {
        let mut files: Vec<(String, String)> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().path())
                    .map(|p| {
                        let text = std::fs::read_to_string(&p).unwrap();
                        (p.file_name().unwrap().to_string_lossy().into(), text)
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }

    const RESUME_TOKEN: &str = "test-token-0123456789abcdef";

    /// The OSC 7577 reports in `out`, in order: the file to resume, or
    /// "clear". Each one's hash is checked.
    fn resume_reports(out: &str) -> Vec<String> {
        use sha2::{Digest, Sha256};
        out.split("\x1b]7577;")
            .skip(1)
            .map(|rest| {
                let body = rest.split('\x1b').next().unwrap();
                let (signed, mac) = body.rsplit_once(":mac=").unwrap();
                let hash = Sha256::digest(format!("{signed}:{RESUME_TOKEN}"));
                let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
                assert_eq!(mac, hex, "{body}");
                assert!(signed.starts_with("pid=42:time="), "{body}");
                if signed.ends_with(":clear=1") {
                    return "clear".into();
                }
                let argv = signed
                    .split(":argv=")
                    .nth(1)
                    .unwrap()
                    .split(':')
                    .next()
                    .unwrap();
                let args: Vec<String> = argv.split(',').map(decode_base64).collect();
                assert_eq!(args[..2], ["inputoutput", "--resume"], "{args:?}");
                Path::new(&args[2])
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into()
            })
            .collect()
    }

    fn decode_base64(text: &str) -> String {
        const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bits: Vec<u8> = text
            .bytes()
            .filter(|b| *b != b'=')
            .map(|b| CHARS.iter().position(|c| *c == b).unwrap() as u8)
            .collect();
        let bytes: Vec<u8> = bits
            .chunks(4)
            .flat_map(|c| {
                let n = c
                    .iter()
                    .enumerate()
                    .fold(0u32, |n, (i, v)| n | u32::from(*v) << (18 - 6 * i));
                (0..c.len() - 1).map(move |i| (n >> (16 - 8 * i)) as u8)
            })
            .collect();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn tells_the_terminal_how_to_resume() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&saving_config(&server.uri()));
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join("conversations");

        // Nothing to resume before the first save.
        let out = fx.run_resuming("/models\n", &dir, Start::New);
        assert_eq!(resume_reports(&out), Vec::<String>::new());

        let out = fx.run_resuming(
            "Is 1001 prime?\nAnd 1003?\n/clear\nWhat is a monad?\n",
            &dir,
            Start::New,
        );
        let saved = files(&dir);
        let name = |end: &str| {
            saved
                .iter()
                .find(|(n, _)| n.ends_with(end))
                .unwrap()
                .0
                .clone()
        };
        let (prime, monad) = (name("-is-1001-prime.md"), name("-what-is-a-monad.md"));
        // Once per file, a clear for /clear, and one when quitting.
        assert_eq!(
            resume_reports(&out),
            [&prime[..], "clear", &monad[..], "clear"]
        );

        // What the terminal runs after a restart.
        let out = fx.run_resuming("Go on\n", &dir, Start::File(dir.join(&prime)));
        assert!(out.contains("Continuing"), "{out}");
        assert_eq!(resume_reports(&out), [&prime[..], "clear"]);
        let text = std::fs::read_to_string(dir.join(&prime)).unwrap();
        assert!(text.contains("## You\n\nGo on\n"), "{text}");
    }

    /// The OSC 7501 states reported in `out`, in order.
    fn states(out: &str) -> Vec<&str> {
        out.split("\x1b]7501;state=")
            .skip(1)
            .map(|s| s.split([':', '\x1b']).next().unwrap())
            .collect()
    }

    #[test]
    fn status_is_reported_to_the_terminal() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&saving_config(&server.uri()));
        let out = fx.run_interactive("Hi\nfail\n/models\n", vec![]);
        assert_eq!(
            states(&out),
            ["working", "done", "working", "error", "clear"]
        );
        // The model is the title; the error is the message.
        let done = status::report(State::Done, Some("a"), Some("Reply finished"));
        assert!(out.contains(&done), "{out:?}");
        assert!(out.contains(":msg="), "{out:?}");

        // Not into pipes, and not when turned off.
        assert_eq!(states(&fx.run_plain("Hi\n")), Vec::<&str>::new());
        let off = saving_config(&server.uri()).replacen('{', r#"{"status_reports": false, "#, 1);
        let fx = Fixture::new(&off);
        assert_eq!(
            states(&fx.run_interactive("Hi\n", vec![])),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn autosave_keeps_each_conversation_in_one_file() {
        use std::os::unix::fs::PermissionsExt;
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&saving_config(&server.uri()));
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join("conversations");
        // Commands alone don't make a file.
        fx.run_saving("/models\n", &dir, true, false);
        assert!(!dir.exists());

        let out = fx.run_saving(
            "Is 1001 prime?\nAnd 1003?\n/save\n/clear\nWhat is a monad?\n",
            &dir,
            true,
            false,
        );
        let saved = files(&dir);
        assert_eq!(saved.len(), 2, "{saved:?}");
        let (first, monad) = if saved[0].0.ends_with("-is-1001-prime.md") {
            (&saved[0], &saved[1])
        } else {
            (&saved[1], &saved[0])
        };
        assert!(first.0.ends_with("-is-1001-prime.md"), "{saved:?}");
        assert!(
            first
                .1
                .ends_with("## You\n\nAnd 1003?\n\n## a\n\nreply 3\n"),
            "{}",
            first.1
        );
        assert!(monad.0.ends_with("-what-is-a-monad.md"), "{saved:?}");
        // /save without a name used the auto-saved file.
        assert!(
            out.contains(&format!(
                "Saved the conversation (2 messages) to {}.",
                dir.join(&first.0).display()
            )),
            "{out}"
        );
        // Only the user can read them, as they hold all that was written.
        let mode = std::fs::metadata(dir.join(&first.0))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn autosave_can_be_turned_off_and_skips_scripts() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&saving_config(&server.uri()));
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join("conversations");
        // Piped in (no terminal): nothing is written.
        fx.run_saving("hi\n", &dir, false, false);
        assert!(!dir.exists());

        let out = fx.run_saving("/autosave\n/autosave off\nhi\n", &dir, true, false);
        assert!(
            out.contains("Auto-save is on. Change it with /autosave off."),
            "{out}"
        );
        assert!(out.contains("Auto-save is now off."), "{out}");
        assert!(fx.text().contains(r#""auto_save": false"#), "{}", fx.text());
        assert!(!dir.exists());
    }

    #[test]
    fn continuing_updates_the_same_file() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&saving_config(&server.uri()));
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join("conversations");
        fx.run_saving("Is 1001 prime?\n", &dir, true, false);
        let name = files(&dir)[0].0.clone();

        // --continue: the next reply goes into the same file.
        let out = fx.run_saving("And 1003?\n", &dir, true, true);
        assert!(out.contains("Continuing "), "{out}");
        let saved = files(&dir);
        assert_eq!(saved.len(), 1, "{saved:?}");
        assert!(
            saved[0]
                .1
                .ends_with("## You\n\nAnd 1003?\n\n## a\n\nreply 3\n")
        );

        // A file from elsewhere is never changed: the continuation gets a
        // new file in the conversations folder.
        let outside = home.path().join("notes.md");
        std::fs::copy(dir.join(&name), &outside).unwrap();
        let before = std::fs::read_to_string(&outside).unwrap();
        fx.run_saving(
            &format!("/load {}\nAnd 1007?\n", outside.display()),
            &dir,
            true,
            false,
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), before);
        assert_eq!(files(&dir).len(), 2);
    }

    #[test]
    fn edit_uses_the_editor_from_the_environment() {
        let fx = Fixture::new(r#"{"models": []}"#);
        let (out, edits) = fx.run_editing("/edit Dear model,\n^O\n", vec![], Some("code --wait"));
        assert_eq!(
            edits,
            [
                (Some("Dear model,".into()), "code --wait".into()),
                // Ctrl+O starts with what is in the input line.
                (None, "code --wait".into()),
            ]
        );
        assert!(out.contains("Enter sends it, Ctrl+C discards it."), "{out}");
        // Nothing asked, nothing saved.
        assert!(!fx.text().contains("editor"), "{}", fx.text());
    }

    #[test]
    fn edit_asks_for_the_editor_once_and_saves_it() {
        let fx = Fixture::new(r#"{"models": []}"#);
        let other = input::installed_editors().len();
        let (out, edits) = fx.run_editing(
            "/edit\n/edit\n",
            vec![A::Pick(other), A::Text(" code --wait ")],
            None,
        );
        assert!(out.contains("$VISUAL and $EDITOR aren't set"), "{out}");
        assert!(out.contains("export EDITOR=nvim"), "{out}");
        assert_eq!(edits.len(), 2);
        assert!(edits.iter().all(|(_, e)| e == "code --wait"), "{edits:?}");
        assert_eq!(fx.config().editor.as_deref(), Some("code --wait"));
        // Next time it comes from the config: no question (no answers left).
        let (out, edits) = fx.run_editing("/edit\n", vec![], None);
        assert!(!out.contains("aren't set"), "{out}");
        assert_eq!(edits[0].1, "code --wait");

        // Cancelling chooses nothing and opens nothing.
        let fx = Fixture::new(r#"{"models": []}"#);
        let (out, edits) = fx.run_editing("/edit\n", vec![A::Cancel], None);
        assert!(out.contains("Cancelled, nothing changed."), "{out}");
        assert!(edits.is_empty());
        assert_eq!(fx.config().editor, None);
    }

    #[test]
    fn edit_needs_a_terminal() {
        let fx = Fixture::new(r#"{"models": []}"#);
        let out = fx.run_plain("/edit hello\n");
        assert!(
            out.contains("This command needs an interactive terminal."),
            "{out}"
        );
    }

    #[test]
    fn save_asks_before_replacing_a_file() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let fx = Fixture::new(&format!(
            r#"{{"active_model": "a", "models": [{{"name": "a", "base_url": "{}", "model": "m"}}]}}"#,
            server.uri()
        ));
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("chat.md");
        std::fs::write(&file, "old").unwrap();
        let input = format!("hi\n/save {f}\n/save {f}\n", f = file.display());
        let out = fx.run(&input, vec![A::No, A::Yes]);
        assert!(out.contains("Not saved."), "{out}");
        assert!(out.contains("Saved the conversation"), "{out}");
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("## You\n\nhi\n")
        );
    }

    #[test]
    fn images_stay_in_the_conversation() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let dir = tempfile::TempDir::new().unwrap();
        let png = b"\x89PNG\r\n\x1a\n-pixels-";
        let image = dir.path().join("cat.png");
        std::fs::write(&image, png).unwrap();
        let (_tx, interrupts) = Interrupts::manual();
        let input = format!(
            "what is in @{}?\n/retry\nand its colour?\n",
            image.display()
        );
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput(input.as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains(&format!(
                "Attached {} (PNG image, 16 bytes)",
                image.display()
            )),
            "{out}"
        );
        let url = format!("data:image/png;base64,{}", clipboard::base64(png));
        let requests = rt.block_on(server.received_requests()).unwrap();
        assert_eq!(requests.len(), 3);
        // The first, the retried and the follow-up question all have it.
        for request in &requests {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                body["messages"][0]["content"],
                serde_json::json!([
                    {"type": "text", "text": format!("what is in @{}?", image.display())},
                    {"type": "image_url", "image_url": {"url": url}}
                ]),
                "{body}"
            );
        }
        let last: Value = serde_json::from_slice(&requests[2].body).unwrap();
        assert_eq!(last["messages"][2]["content"], "and its colour?");
    }

    #[test]
    fn another_error_with_images_gets_a_hint() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(400).set_body_json(
                    serde_json::json!({"error": {"message": "the request is too large"}}),
                ))
                .mount(&server)
                .await;
            server
        });
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let dir = tempfile::TempDir::new().unwrap();
        let image = dir.path().join("cat.gif");
        std::fs::write(&image, b"GIF89a").unwrap();
        let (_tx, interrupts) = Interrupts::manual();
        let input = format!("@{}\nhello\n", image.display());
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput(input.as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        // Only after the message with the image (the failed turn is gone).
        assert_eq!(out.matches(IMAGES_HINT).count(), 1, "{out}");
        assert!(out.contains("the request is too large"), "{out}");
    }

    #[test]
    fn save_keeps_the_message_as_typed() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let dir = tempfile::TempDir::new().unwrap();
        let attached = dir.path().join("a.txt");
        std::fs::write(&attached, "secret contents\n").unwrap();
        let saved = dir.path().join("out.md");
        let (_tx, interrupts) = Interrupts::manual();
        let input = format!(
            "read @{a}\n/retry\n/save {s}\n",
            a = attached.display(),
            s = saved.display()
        );
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput(input.as_bytes()), &mut out)
            .unwrap();
        let text = std::fs::read_to_string(&saved).unwrap();
        // The file's contents went to the model, but aren't in the save,
        // also after /retry.
        assert!(
            text.contains(&format!("## You\n\nread @{}\n", attached.display())),
            "{text}"
        );
        assert!(!text.contains("secret contents"), "{text}");
        assert!(text.contains("## mock\n\nreply 1\n"), "{text}");
    }

    #[test]
    fn model_switch_keeps_the_conversation() {
        let rt = Runtime::new().unwrap();
        let (one, two) = rt.block_on(async { (echo_server().await, echo_server().await) });
        let fx = Fixture::new(&format!(
            r#"{{
  "active_model": "a", // keep me
  "models": [
    {{ "name": "a", "base_url": "{}", "model": "ma" }},
    {{ "name": "b", "base_url": "{}", "model": "mb" }}
  ]
}}"#,
            one.uri(),
            two.uri()
        ));
        // Without a terminal: a named switch needs no questions.
        let out = fx.run_plain("hi\n/model b\nagain\n");
        assert!(out.contains("[a] ❯ reply 1"), "{out}");
        assert!(
            out.contains(&format!("Now using \"b\" (mb @ {}).", two.uri())),
            "{out}"
        );
        // Server two got the whole history: hi, reply, again.
        assert!(out.contains("[b] ❯ reply 3"), "{out}");
        assert_eq!(rt.block_on(two.received_requests()).unwrap().len(), 1);
        assert_eq!(fx.config().active_model, "b");
        assert!(fx.text().contains("// keep me"));
    }

    #[test]
    fn model_without_name_asks() {
        let fx = Fixture::new(TWO_MODELS);
        let out = fx.run(
            "/model\n/model b\n/model zzz\n/model\n",
            vec![A::Pick(1), A::Cancel],
        );
        assert!(out.contains("Now using \"b\""), "{out}");
        // Switching to the active one saves nothing.
        assert_eq!(out.matches("Saved to").count(), 1, "{out}");
        assert!(out.contains("Already using \"b\"."), "{out}");
        assert!(
            out.contains("No model named \"zzz\". Models: a, b"),
            "{out}"
        );
        assert!(out.contains("Cancelled, nothing changed."), "{out}");
        assert_eq!(fx.config().active_model, "b");
    }

    #[test]
    fn model_without_name_needs_a_terminal() {
        let fx = Fixture::new(TWO_MODELS);
        let out = fx.run_plain("/model\n");
        assert!(out.contains("needs an interactive terminal"), "{out}");
        assert_eq!(fx.text(), TWO_MODELS);
    }

    #[test]
    fn models_lists_and_marks_the_active_one() {
        let fx = Fixture::new(
            r#"{"active_model": "b", "models": [
              {"name": "long name", "base_url": "http://h/v1", "model": "m1"},
              {"name": "b", "base_url": "http://h/v1", "model": "m2"}]}"#,
        );
        let out = fx.run_plain("/models\n");
        assert!(
            out.contains("  long name  m1 @ http://h/v1\n* b          m2 @ http://h/v1\n\n"),
            "{out}"
        );
        let out = Fixture::new("{}").run_plain("/models\n");
        assert!(out.contains("No models configured."), "{out}");
    }

    #[test]
    fn startup_asks_for_a_model_when_none_is_active() {
        let fx = Fixture::new(NONE_ACTIVE);
        let out = fx.run("", vec![A::Pick(1)]);
        assert!(out.starts_with("Now using \"b\""), "{out}");
        assert_eq!(fx.config().active_model, "b");
    }

    #[test]
    fn startup_cancel_leaves_no_model() {
        let fx = Fixture::new(NONE_ACTIVE);
        let out = fx.run("hi\n", vec![A::Cancel]);
        assert!(out.starts_with("Cancelled, nothing changed."), "{out}");
        assert!(
            out.contains("[no model] ❯ No model selected. Choose one with /model."),
            "{out}"
        );
        assert_eq!(fx.text(), NONE_ACTIVE);
    }

    #[test]
    fn startup_without_terminal_shows_a_hint() {
        let fx = Fixture::new(NONE_ACTIVE);
        let out = fx.run_plain("/model a\n");
        assert!(
            out.starts_with("No model selected. Choose one with /model <name>. Models: a, b"),
            "{out}"
        );
        assert!(out.contains("Now using \"a\""), "{out}");
    }

    #[test]
    fn add_model_picks_the_id_from_the_server() {
        let fx = Fixture::new("{}");
        let server = fx.rt.block_on(async {
            let server = echo_server().await;
            Mock::given(method("GET"))
                .and(wiremock::matchers::path("/models"))
                .and(wiremock::matchers::header(
                    "authorization",
                    "Bearer sk-local",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{"id": "qwen3"}, {"id": "llama3.1"}]
                })))
                .mount(&server)
                .await;
            server
        });
        let url: &'static str = Box::leak(server.uri().into_boxed_str());
        let out = fx.run(
            "/add-model\nhi\n",
            vec![
                A::Text("local"),
                A::Text(url),
                A::Pick(1), // store the key in the config
                A::Text("sk-local"),
                A::Pick(1), // qwen3 (the list is sorted)
                A::Text(""),
                A::Text(""),
                A::Yes,
            ],
        );
        assert!(out.contains("[local] ❯ reply 1"), "{out}");
        assert_eq!(fx.config().active().unwrap().model, "qwen3");
    }

    #[test]
    fn ctrl_c_skips_a_slow_model_list() {
        let rt = Runtime::new().unwrap();
        let client = Client::new().unwrap();
        let url = rt.block_on(streaming_server(vec![(
            Duration::from_secs(30),
            "HTTP/1.1 200 OK\r\n\r\n".into(),
        )]));
        let (tx, mut interrupts) = Interrupts::manual();
        // Pressed before the request: must not count.
        tx.send_modify(|n| *n += 1);
        let started = std::time::Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            tx.send_modify(|n| *n += 1);
        });
        let result = list_models(&rt, &client, &mut interrupts, &model(&url));
        assert_eq!(result, Err("stopped".to_string()));
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn copy_sends_the_reply_to_the_terminal_clipboard() {
        let rt = Runtime::new().unwrap();
        let reply = "Use this:\n```sh\nls -la\n```\nDone.";
        let server = rt.block_on(async {
            let server = MockServer::start().await;
            let sse = format!("{}{DONE_EVENT}", delta_event(reply));
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
                .mount(&server)
                .await;
            server
        });
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let (_tx, interrupts) = Interrupts::manual();
        let mut repl = repl(&rt, &client, &m, interrupts);
        repl.interactive = true;
        let mut out = Vec::new();
        repl.run(
            PlainInput("/copy\nhi\n/copy\n/copy code\n/copy all\n".as_bytes()),
            &mut out,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();

        assert!(out.contains("Nothing to copy yet."), "{out}");
        let whole = clipboard::osc52(reply);
        assert!(
            out.contains(&format!(
                "{whole}Copied the last reply to the clipboard ({} characters).",
                reply.chars().count()
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "{}Copied the last code block to the clipboard (6 characters).",
                clipboard::osc52("ls -la")
            )),
            "{out}"
        );
        assert!(out.contains("Unknown /copy option \"all\"."), "{out}");
    }

    #[test]
    fn copy_needs_a_terminal() {
        let rt = Runtime::new().unwrap();
        let client = Client::new().unwrap();
        let m = model("http://127.0.0.1:9");
        let (_tx, interrupts) = Interrupts::manual();
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput("/copy\n".as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("/copy needs an interactive terminal."),
            "{out}"
        );
        assert!(!out.contains("\x1b]52"), "{out}");
    }

    #[test]
    fn repl_retry() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let (_tx, interrupts) = Interrupts::manual();
        let input = "/retry\nhi\nthere\n/retry\nfail\n/retry\n/clear\n/retry\n";
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput(input.as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();

        let p = "[mock] ❯ ";
        let expected = [
            format!("{p}Nothing to retry yet.\n\n"),
            format!("{p}reply 1\n\n"),
            format!("{p}reply 3\n\n"),
            // The turn for "there" is replaced, so the count stays 3.
            format!("{p}Retrying: there\nreply 3\n\n"),
            format!("{p}error: API error (500): boom\n\n"),
            format!("{p}Retrying: fail\nerror: API error (500): boom\n\n"),
            format!("{p}Conversation cleared.\n"),
            format!("{p}Nothing to retry yet.\n\n"),
            format!("{p}\n"),
        ]
        .concat();
        assert_eq!(out, expected);
    }

    #[test]
    fn mentioned_files_are_sent_with_the_message() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "hello\n").unwrap();
        let file = file.display().to_string();

        let (_tx, interrupts) = Interrupts::manual();
        let input = format!("read @{file}\n@{file}.missing too\n/retry\n");
        let mut out = Vec::new();
        repl(&rt, &client, &m, interrupts)
            .run(PlainInput(input.as_bytes()), &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();

        let p = "[mock] ❯ ";
        let expected = [
            format!("{p}Attached {file} (1 line, 6 bytes)\nreply 1\n\n"),
            format!("{p}@{file}.missing: no such file. Nothing was sent.\n\n"),
            // Long temp paths (macOS) are shortened in the preview.
            format!(
                "{p}Retrying: {}\nreply 1\n\n",
                preview(&format!("read @{file}\nFile: …"))
            ),
            format!("{p}\n"),
        ]
        .concat();
        assert_eq!(out, expected);

        // Both requests (the message and its retry) carry the file.
        let requests = rt.block_on(server.received_requests()).unwrap();
        assert_eq!(requests.len(), 2);
        for req in requests {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(
                body["messages"][0]["content"],
                format!("read @{file}\n\nFile: {file}\n```\nhello\n```")
            );
        }
    }

    /// Feed `deltas` to a view and return what it printed.
    fn view(show_thinking: bool, deltas: &[Delta]) -> String {
        let mut v = ReplyView::new(true, show_thinking, false, None);
        let mut out = Vec::new();
        v.start(&mut out).unwrap();
        for d in deltas {
            v.delta(*d, &mut out).unwrap();
        }
        v.end(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn thinking_is_shown_with_a_margin() {
        use Delta::{Text, Thinking};
        let clear = "\r\x1b[2K";
        let deltas = [
            Thinking("\n\nFirst"),
            Thinking(" line\n"),
            Thinking("\nsecond line\n\n"),
            Text("The answer."),
        ];
        assert_eq!(
            view(true, &deltas),
            format!("thinking…{clear}Thinking\n│ First line\n│\n│ second line\n\nThe answer.\n")
        );
        // Hidden: "thinking…" stays until the answer.
        assert_eq!(
            view(false, &deltas),
            format!("thinking…{clear}The answer.\n")
        );
        // Stopped while thinking: the line is ended.
        assert_eq!(
            view(true, &[Thinking("hmm")]),
            format!("thinking…{clear}Thinking\n│ hmm\n")
        );
        // No thinking at all: as before.
        assert_eq!(view(true, &[Text("hi\n")]), format!("thinking…{clear}hi\n"));
    }

    #[test]
    fn finished_lines_are_redrawn_formatted() {
        use Delta::Text;
        // A 10-column, 5-row terminal.
        let mut v = ReplyView::new(false, false, true, Some((5, 10)));
        let mut out = Vec::new();
        for d in [
            Text("# Ti"),
            Text("tle\nplain\n**bold** and more words"),
            Text("\n\tx\n"),
            Text("```\n**x**\n```\n"),
            Text("*end*"),
        ] {
            v.delta(d, &mut out).unwrap();
        }
        v.end(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let expected = [
            // Streamed raw, then redrawn on its row.
            "# Title\r\x1b[J\x1b[1mTitle\x1b[22m\n",
            // Plain text needs no redraw.
            "plain\n",
            // 23 columns = 3 rows: up 2 rows, then redrawn.
            "**bold** and more words\r\x1b[2A\x1b[J\x1b[1mbold\x1b[22m and more words\n",
            // Tabs become spaces.
            "    x\n",
            // Code blocks: fences dimmed, code coloured, no formatting.
            "```\r\x1b[J\x1b[2m```\x1b[22m\n",
            "**x**\r\x1b[J\x1b[36m**x**\x1b[39m\n",
            "```\r\x1b[J\x1b[2m```\x1b[22m\n",
            // The last line without a newline is formatted at the end.
            "*end*\r\x1b[J\x1b[3mend\x1b[23m\n",
        ]
        .concat();
        assert_eq!(out, expected);
    }

    #[test]
    fn tables_are_redrawn_when_complete() {
        use Delta::Text;
        let mut v = ReplyView::new(false, false, true, Some((20, 40)));
        let mut out = Vec::new();
        for d in [Text("| a | b |\n|---|---|\n| 1 | 2 |\n"), Text("done")] {
            v.delta(d, &mut out).unwrap();
        }
        v.end(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        // Three raw rows, then up 3 rows, clear, the table and "done".
        assert!(
            out.starts_with("| a | b |\n|---|---|\n| 1 | 2 |\ndone\r\x1b[3A\x1b[J\x1b[2m╭"),
            "{out:?}"
        );
        assert!(out.ends_with("\ndone\n"), "{out:?}");
        assert_eq!(
            console::strip_ansi_codes(&out).matches(" │ ").count(),
            2,
            "one between the columns of each row (header and one row)"
        );
    }

    #[test]
    fn table_at_the_very_end_gets_a_newline() {
        let mut v = ReplyView::new(false, false, true, Some((20, 40)));
        let mut out = Vec::new();
        v.delta(Delta::Text("| a |\n|---|\n| 1 |\n"), &mut out)
            .unwrap();
        v.end(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\r\x1b[3A\x1b[J"), "{out:?}");
        assert!(out.ends_with("╯\x1b[22m\n"), "{out:?}");
    }

    #[test]
    fn lines_taller_than_the_screen_stay_raw() {
        let mut v = ReplyView::new(false, false, true, Some((3, 10)));
        let mut out = Vec::new();
        let long = format!("**{}**", "x".repeat(40));
        v.delta(Delta::Text(&long), &mut out).unwrap();
        v.end(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("{long}\n"));
    }

    #[test]
    fn history_command_saves_the_choice() {
        let fx = Fixture::new(r#"{"active_model": "", "models": []}"#);
        let out = fx.run_plain("/history\n/history off\n/history\n/history clear\n/history x\n");
        assert!(
            out.contains("Your inputs are kept across sessions in "),
            "{out}"
        );
        assert!(
            out.contains("Input history across sessions is now off. Saved to"),
            "{out}"
        );
        assert!(
            out.contains("Inputs already stored stay until /history clear."),
            "{out}"
        );
        assert!(out.contains("kept for this session only"), "{out}");
        assert!(out.contains("Deleted the input history."), "{out}");
        assert!(out.contains("Unknown /history option \"x\""), "{out}");
        assert_eq!(fx.config().save_input_history, Some(false));
    }

    #[test]
    fn format_command_saves_the_choice() {
        let fx = Fixture::new(r#"{"active_model": "", "models": []}"#);
        let out = fx.run_plain("/format\n/format off\n/format\n");
        assert!(
            out.contains("Formatting of replies is on. Change it with /format off."),
            "{out}"
        );
        assert!(
            out.contains("Formatting of replies is now off. Saved to"),
            "{out}"
        );
        assert!(out.contains("is off. Change it with /format on."), "{out}");
        assert_eq!(fx.config().format_replies, Some(false));
        assert_eq!(fx.config().show_thinking, None, "other settings untouched");
    }

    #[test]
    fn thinking_command_saves_the_choice() {
        let fx = Fixture::new(r#"{"active_model": "", "models": []}"#);
        let out = fx.run_plain("/thinking\n/thinking on\n/thinking\n/thinking maybe\n");
        // Hidden by default.
        assert!(
            out.contains("is hidden. Change it with /thinking on."),
            "{out}"
        );
        assert!(out.contains("is now shown. Saved to"), "{out}");
        assert!(
            out.contains("is shown. Change it with /thinking off."),
            "{out}"
        );
        assert!(out.contains("Unknown /thinking option \"maybe\""), "{out}");
        assert_eq!(fx.config().show_thinking, Some(true));
    }

    #[tokio::test]
    async fn thinking_is_not_kept_in_the_history() {
        let ms = Duration::from_millis;
        let event = |d: Value| {
            format!(
                "data: {}\n\n",
                serde_json::json!({"choices": [{"delta": d}]})
            )
        };
        let url = streaming_server(vec![
            (
                ms(0),
                event(serde_json::json!({"reasoning_content": "hmm"})),
            ),
            (ms(0), delta_event("Yes.")),
            (ms(0), DONE_EVENT.into()),
        ])
        .await;
        let client = Client::new().unwrap();
        let mut s = Session::new();
        let mut seen = Vec::new();
        let reply = s
            .send(
                &client,
                &model(&url),
                None,
                "q",
                &[],
                |d| seen.push(format!("{d:?}")),
                std::future::pending(),
            )
            .await
            .unwrap();
        assert_eq!(reply, complete("Yes."));
        assert_eq!(seen, ["Thinking(\"hmm\")", "Text(\"Yes.\")"]);
        assert_eq!(s.history()[1], from_mock("Yes."));
    }

    #[test]
    fn retry_without_a_model_keeps_the_turn() {
        let fx = Fixture::new(r#"{"active_model": "", "models": []}"#);
        let out = fx.run_plain("/retry\n");
        assert!(
            out.contains("No model selected. Add one with /add-model."),
            "{out}"
        );
    }

    #[test]
    fn answer_once_streams_and_ends_with_a_newline() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let (_tx, mut interrupts) = Interrupts::manual();

        let mut out = Vec::new();
        let reply = answer_once(
            &rt,
            &client,
            &m,
            "hi",
            Vec::new(),
            &mut interrupts,
            &mut out,
        )
        .unwrap();
        assert_eq!(reply.unwrap(), complete("reply 1"));
        assert_eq!(String::from_utf8(out).unwrap(), "reply 1\n");

        let mut out = Vec::new();
        let err = answer_once(
            &rt,
            &client,
            &m,
            "fail",
            Vec::new(),
            &mut interrupts,
            &mut out,
        )
        .unwrap()
        .unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");
        assert!(out.is_empty());
    }

    #[test]
    fn answer_once_stops_on_ctrl_c() {
        let rt = Runtime::new().unwrap();
        let url = rt.block_on(streaming_server(vec![
            (Duration::ZERO, delta_event("partial")),
            (Duration::from_secs(30), DONE_EVENT.into()),
        ]));
        let client = Client::new().unwrap();
        let (tx, mut interrupts) = Interrupts::manual();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            tx.send_modify(|n| *n += 1);
        });
        let mut out = Vec::new();
        let reply = answer_once(
            &rt,
            &client,
            &model(&url),
            "hi",
            Vec::new(),
            &mut interrupts,
            &mut out,
        )
        .unwrap()
        .unwrap();
        assert_eq!(reply, Reply::Cancelled("partial".into()));
        assert_eq!(String::from_utf8(out).unwrap(), "partial\n");
    }
}

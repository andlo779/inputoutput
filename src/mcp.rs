//! Tools from Model Context Protocol (MCP) servers.
//!
//! Servers are configured like in Claude Desktop, Cursor and most server
//! READMEs (`"mcpServers": {"name": {...}}`): a local program (`command`,
//! `args`, `env`; spoken to over stdio) or a URL (Streamable HTTP, with
//! optional `headers`). All of them start in the background when the chat
//! starts; their tools are offered to the model as `<server>__<tool>`
//! once they are ready. A call runs only after the user allowed it (once,
//! or for the session), unless the tool is in the server's
//! `allowed_tools`.
//!
//! Uses `rmcp`, the official Rust SDK.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
    Implementation, Tool,
};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

/// How long a server may take to start and list its tools (`npx` may
/// download the server first).
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// Tool results longer than this (in characters) are cut, so one call
/// can't fill the model's context.
const MAX_RESULT_CHARS: usize = 100_000;

/// The longest tool name OpenAI accepts.
const MAX_NAME: usize = 64;

// Doc comments here become the descriptions in `config.schema.json`.

/// One MCP server: either a local one ("command") or a remote one ("url").
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ServerConfig {
    /// A local server: the program to start (found on PATH), e.g. "npx".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Arguments for "command". ${VAR} and a leading ~/ are expanded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables for the program.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// A remote server: its Streamable HTTP endpoint (http:// or https://).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Sent with every request to "url", e.g. "Authorization": "Bearer ${TOKEN}".
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// "stdio" or "http". Optional: "command" or "url" says it already.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = ["stdio", "http", "streamable-http", "streamableHttp"]))]
    pub kind: Option<String>,
    /// Tools that run without asking; "*" means all of this server's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    /// true: don't start this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

impl ServerConfig {
    fn enabled(&self) -> bool {
        self.disabled != Some(true)
    }

    fn allows(&self, tool: &str) -> bool {
        self.allowed_tools.iter().any(|t| t == tool || t == "*")
    }

    /// Where it runs, for `/mcp`: the command line or the URL.
    fn target(&self) -> String {
        match (&self.command, &self.url) {
            (Some(command), _) => std::iter::once(command.as_str())
                .chain(self.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            (None, Some(url)) => url.clone(),
            (None, None) => String::new(),
        }
    }
}

/// Problems with the `"mcpServers"` entries, for the config check.
pub fn problems(servers: &BTreeMap<String, ServerConfig>) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, s) in servers {
        let label = format!("MCP server \"{name}\"");
        if name.trim().is_empty() {
            problems.push("mcpServers: a server name must not be empty".into());
        }
        match (&s.command, &s.url) {
            (Some(_), Some(_)) => {
                problems.push(format!(
                    "{label}: give either \"command\" or \"url\", not both"
                ));
            }
            (None, None) => problems.push(format!(
                "{label}: needs \"command\" (a local program) or \"url\" (a remote server)"
            )),
            (Some(command), None) if command.trim().is_empty() => {
                problems.push(format!("{label}: \"command\" must not be empty"));
            }
            (None, Some(url)) if !(url.starts_with("http://") || url.starts_with("https://")) => {
                problems.push(format!(
                    "{label}: \"url\" must start with http:// or https://"
                ));
            }
            _ => {}
        }
        match s.kind.as_deref() {
            None | Some("stdio" | "http" | "streamable-http" | "streamableHttp") => {}
            Some("sse") => problems.push(format!(
                "{label}: the older SSE transport isn't supported; use the server's \
                 Streamable HTTP URL (often ending in /mcp) with \"type\": \"http\""
            )),
            Some(other) => problems.push(format!(
                "{label}: unknown \"type\" \"{other}\" (stdio or http)"
            )),
        }
    }
    problems
}

/// `${VAR}` and `${VAR:-default}` replaced by environment variables (so
/// tokens can stay out of the config).
fn expand(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let Some(len) = rest[start..].find('}') else {
            return Err(format!("\"{text}\": \"${{\" without \"}}\""));
        };
        let inner = &rest[start + 2..start + len];
        let (name, default) = match inner.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (inner, None),
        };
        match lookup(name).filter(|v| !v.is_empty()) {
            Some(value) => out.push_str(&value),
            None => match default {
                Some(default) => out.push_str(default),
                None => return Err(format!("the environment variable {name} is not set")),
            },
        }
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A leading `~/` as the home folder (servers get paths as arguments).
fn expand_home(text: &str, home: Option<&Path>) -> String {
    match (text.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => text.to_string(),
    }
}

/// The name the model sees for `tool` of `server`: `server__tool`, only
/// with the characters OpenAI allows, at most 64 long.
pub fn function_name(server: &str, tool: &str) -> String {
    let full = format!("{server}__{tool}");
    let clean: String = full
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.len() <= MAX_NAME && clean == full {
        return clean;
    }
    // Changed or too long: a hash of the full name keeps it unique.
    use sha2::Digest;
    let hash = sha2::Sha256::digest(full.as_bytes());
    let hash: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
    let keep: String = clean.chars().take(MAX_NAME - hash.len() - 1).collect();
    format!("{keep}_{hash}")
}

/// What the user decided about a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Once,
    /// This tool of this server, until the program ends.
    Always,
    Deny,
}

/// A tool call waiting for the user's approval.
#[derive(Debug)]
pub struct Request<'a> {
    pub server: &'a str,
    pub tool: &'a str,
    /// As the model sent them (JSON).
    pub arguments: &'a str,
}

impl Request<'_> {
    /// The arguments to show: pretty JSON, at most `max_lines` lines.
    pub fn shown_arguments(&self, max_lines: usize) -> String {
        let pretty = match serde_json::from_str::<Value>(self.arguments) {
            Ok(Value::Object(map)) if map.is_empty() => return String::new(),
            Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_default(),
            Err(_) => self.arguments.trim().to_string(),
        };
        let lines: Vec<&str> = pretty.lines().collect();
        let mut shown: Vec<String> = lines
            .iter()
            .take(max_lines)
            .map(|l| {
                if l.chars().count() > 200 {
                    format!("{}…", l.chars().take(200).collect::<String>())
                } else {
                    (*l).to_string()
                }
            })
            .collect();
        if lines.len() > max_lines {
            shown.push(format!("… ({} more lines)", lines.len() - max_lines));
        }
        shown.join("\n")
    }
}

enum State {
    Starting,
    Ready {
        service: RunningService<RoleClient, Handler>,
        tools: Vec<Tool>,
    },
    Failed(String),
    Stopped,
}

/// One configured server.
pub struct Server {
    name: String,
    config: ServerConfig,
    state: Mutex<State>,
    /// What the program writes to stderr (local servers).
    log: Option<PathBuf>,
    /// A failure to start was shown to the user.
    reported: AtomicBool,
}

impl Server {
    fn set(&self, state: State) {
        if let Ok(mut current) = self.state.lock() {
            *current = state;
        }
    }

    fn with_state<T>(&self, f: impl FnOnce(&State) -> T) -> Option<T> {
        self.state.lock().ok().map(|s| f(&s))
    }

    fn tools(&self) -> Vec<Tool> {
        self.with_state(|s| match s {
            State::Ready { tools, .. } => tools.clone(),
            _ => Vec::new(),
        })
        .unwrap_or_default()
    }

    /// The last thing the program wrote to stderr, if anything.
    fn last_log_line(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.log.as_ref()?).ok()?;
        let line = text.lines().rev().find(|l| !l.trim().is_empty())?;
        Some(line.chars().take(200).collect())
    }
}

/// Answers the server: who we are, and a new tool list when it says the
/// tools changed.
pub struct Handler {
    server: Weak<Server>,
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("inputoutput", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        let Ok(tools) = context.peer.list_all_tools().await else {
            return;
        };
        if let Some(server) = self.server.upgrade()
            && let Ok(mut state) = server.state.lock()
            && let State::Ready { tools: current, .. } = &mut *state
        {
            *current = tools;
        }
    }
}

/// The MCP servers of this session.
#[derive(Default)]
pub struct Mcp {
    servers: Vec<Arc<Server>>,
    /// Tools the user allowed for the session: (server, tool).
    always: Mutex<HashSet<(String, String)>>,
}

impl Mcp {
    /// Start all enabled servers in the background on `rt`. `log_dir`:
    /// where local servers' stderr goes (`<name>.log`); `None`: nowhere.
    pub fn start(
        rt: &Runtime,
        servers: &BTreeMap<String, ServerConfig>,
        log_dir: Option<&Path>,
    ) -> Self {
        let mcp = Self::configured(servers, log_dir);
        for server in &mcp.servers {
            rt.spawn(connect(Arc::clone(server)));
        }
        mcp
    }

    fn configured(servers: &BTreeMap<String, ServerConfig>, log_dir: Option<&Path>) -> Self {
        let servers = servers
            .iter()
            .filter(|(_, c)| c.enabled())
            .map(|(name, config)| {
                Arc::new(Server {
                    name: name.clone(),
                    config: config.clone(),
                    state: Mutex::new(State::Starting),
                    log: config
                        .command
                        .as_ref()
                        .and(log_dir)
                        .map(|dir| dir.join(format!("{}.log", safe_file_name(name)))),
                    reported: AtomicBool::new(false),
                })
            })
            .collect();
        Self {
            servers,
            always: Mutex::default(),
        }
    }

    /// One server, connected over `transport` (tests).
    #[cfg(test)]
    pub async fn connected<T, E, A>(name: &str, config: ServerConfig, transport: T) -> Self
    where
        T: rmcp::transport::IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let mut servers = BTreeMap::new();
        servers.insert(name.to_string(), config);
        let mcp = Self::configured(&servers, None);
        let server = &mcp.servers[0];
        let handler = Handler {
            server: Arc::downgrade(server),
        };
        let service = handler.serve(transport).await.unwrap();
        let tools = service.list_all_tools().await.unwrap();
        server.set(State::Ready { service, tools });
        mcp
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Names of the servers that are still starting.
    pub fn starting(&self) -> Vec<String> {
        self.servers
            .iter()
            .filter(|s| s.with_state(|s| matches!(s, State::Starting)) == Some(true))
            .map(|s| s.name.clone())
            .collect()
    }

    /// Wait until no server is starting any more.
    pub async fn wait(&self) {
        while !self.starting().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Servers that failed to start and weren't reported yet: (name,
    /// problem). Each is returned once.
    pub fn new_failures(&self) -> Vec<(String, String)> {
        self.servers
            .iter()
            .filter_map(|s| {
                let problem = s
                    .with_state(|state| match state {
                        State::Failed(problem) => Some(problem.clone()),
                        _ => None,
                    })
                    .flatten()?;
                (!s.reported.swap(true, Ordering::SeqCst)).then(|| (s.name.clone(), problem))
            })
            .collect()
    }

    /// Whether `tool` of `server` may run without asking.
    pub fn allowed(&self, server: &str, tool: &str) -> bool {
        let configured = self
            .servers
            .iter()
            .any(|s| s.name == server && s.config.allows(tool));
        configured
            || self
                .always
                .lock()
                .is_ok_and(|a| a.contains(&(server.to_string(), tool.to_string())))
    }

    /// Let `tool` of `server` run without asking, for this session.
    pub fn allow(&self, server: &str, tool: &str) {
        if let Ok(mut always) = self.always.lock() {
            always.insert((server.to_string(), tool.to_string()));
        }
    }

    /// The tools of the ready servers as OpenAI `tools` entries; with
    /// `only_allowed`, just the ones that run without asking (nobody to
    /// ask without a terminal).
    pub fn definitions(&self, only_allowed: bool) -> Vec<Value> {
        let mut definitions = Vec::new();
        for server in &self.servers {
            for tool in server.tools() {
                if only_allowed && !self.allowed(&server.name, &tool.name) {
                    continue;
                }
                let mut description = tool
                    .description
                    .as_deref()
                    .or(tool.title.as_deref())
                    .unwrap_or_default()
                    .to_string();
                if description.is_empty() {
                    description =
                        format!("{} (from the MCP server \"{}\")", tool.name, server.name);
                }
                definitions.push(json!({
                    "type": "function",
                    "function": {
                        "name": function_name(&server.name, &tool.name),
                        "description": description,
                        "parameters": Value::Object((*tool.input_schema).clone()),
                    }
                }));
            }
        }
        definitions
    }

    /// The server and tool behind a name the model used, if it is one of
    /// the MCP tools.
    pub fn find(&self, function: &str) -> Option<(String, String)> {
        self.servers.iter().find_map(|server| {
            server
                .tools()
                .into_iter()
                .find(|t| function_name(&server.name, &t.name) == function)
                .map(|t| (server.name.clone(), t.name.to_string()))
        })
    }

    /// Run `tool` of `server` with `arguments` (JSON from the model).
    /// `Ok`: the result for the model (the tool may still report an error
    /// in it); `Err`: the call itself failed.
    pub async fn call(&self, server: &str, tool: &str, arguments: &str) -> Result<String, String> {
        let peer = self
            .servers
            .iter()
            .find(|s| s.name == server)
            .and_then(|s| {
                s.with_state(|state| match state {
                    State::Ready { service, .. } => Some(service.peer().clone()),
                    _ => None,
                })
                .flatten()
            })
            .ok_or_else(|| format!("the MCP server \"{server}\" is not running"))?;
        let arguments = match arguments.trim() {
            "" => serde_json::Map::new(),
            text => match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(map)) => map,
                Ok(_) => return Err("the arguments must be a JSON object".into()),
                Err(e) => return Err(format!("the arguments are not valid JSON: {e}")),
            },
        };
        let params = CallToolRequestParams::new(tool.to_string()).with_arguments(arguments);
        let result = peer.call_tool(params).await.map_err(|e| e.to_string())?;
        Ok(result_text(&result))
    }

    /// A line per server for `/mcp`: name, state, what runs, and its
    /// tools.
    pub fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for server in &self.servers {
            let state = server
                .with_state(|state| match state {
                    State::Starting => "starting…".to_string(),
                    State::Ready { tools, .. } => match tools.len() {
                        1 => "ready, 1 tool".to_string(),
                        n => format!("ready, {n} tools"),
                    },
                    State::Failed(problem) => format!("failed: {problem}"),
                    State::Stopped => "stopped".to_string(),
                })
                .unwrap_or_default();
            lines.push(format!("  {}  {state}", server.name));
            lines.push(format!("    {}", server.config.target()));
            let tools: Vec<String> = server
                .tools()
                .iter()
                .map(|t| {
                    let allowed = self.allowed(&server.name, &t.name);
                    format!("{}{}", t.name, if allowed { " (allowed)" } else { "" })
                })
                .collect();
            if !tools.is_empty() {
                lines.push(format!("    tools: {}", tools.join(", ")));
            }
            if let Some(log) = &server.log {
                lines.push(format!("    log: {}", log.display()));
            }
        }
        lines
    }

    /// Stop all servers (local programs are ended).
    pub async fn shutdown(&self) {
        let services: Vec<_> = self
            .servers
            .iter()
            .filter_map(|s| {
                let mut state = s.state.lock().ok()?;
                match std::mem::replace(&mut *state, State::Stopped) {
                    State::Ready { service, .. } => Some(service),
                    other => {
                        *state = other;
                        None
                    }
                }
            })
            .collect();
        for service in services {
            let _ = tokio::time::timeout(Duration::from_secs(2), service.cancel()).await;
        }
    }
}

/// `name` usable as a file name.
fn safe_file_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Connect to `server` and list its tools; the outcome goes into its
/// state.
async fn connect(server: Arc<Server>) {
    let result = tokio::time::timeout(START_TIMEOUT, handshake(&server)).await;
    let state = match result {
        Ok(Ok((service, tools))) => State::Ready { service, tools },
        Ok(Err(problem)) => State::Failed(problem),
        Err(_) => State::Failed(format!(
            "no answer within {} seconds",
            START_TIMEOUT.as_secs()
        )),
    };
    let state = match state {
        State::Failed(problem) => {
            let said = server
                .last_log_line()
                .map(|line| format!(" (it said: {line})"))
                .unwrap_or_default();
            State::Failed(format!("{problem}{said}"))
        }
        other => other,
    };
    // Stopped meanwhile (the chat ended): don't bring it back.
    if server.with_state(|s| matches!(s, State::Stopped)) == Some(true) {
        if let State::Ready { service, .. } = state {
            let _ = service.cancel().await;
        }
        return;
    }
    server.set(state);
}

async fn handshake(
    server: &Arc<Server>,
) -> Result<(RunningService<RoleClient, Handler>, Vec<Tool>), String> {
    let handler = Handler {
        server: Arc::downgrade(server),
    };
    let lookup = |name: &str| std::env::var(name).ok();
    let config = &server.config;
    let service = match (&config.command, &config.url) {
        (Some(command), _) => {
            let home = dirs::home_dir();
            let command = expand_home(&expand(command, &lookup)?, home.as_deref());
            let mut cmd = tokio::process::Command::new(&command);
            for arg in &config.args {
                cmd.arg(expand_home(&expand(arg, &lookup)?, home.as_deref()));
            }
            for (name, value) in &config.env {
                cmd.env(name, expand(value, &lookup)?);
            }
            let stderr = match &server.log {
                Some(log) => {
                    match crate::xdg::private_file(log).and_then(|()| std::fs::File::create(log)) {
                        Ok(file) => std::process::Stdio::from(file),
                        Err(_) => std::process::Stdio::null(),
                    }
                }
                None => std::process::Stdio::null(),
            };
            let (transport, _) = TokioChildProcess::builder(cmd)
                .stderr(stderr)
                .process_tree_cleanup(true)
                .spawn()
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => {
                        format!("could not find the program \"{command}\"")
                    }
                    _ => format!("could not start {command}: {e}"),
                })?;
            handler.serve(transport).await.map_err(|e| e.to_string())?
        }
        (None, Some(url)) => {
            let mut transport =
                StreamableHttpClientTransportConfig::with_uri(expand(url, &lookup)?);
            for (name, value) in &config.headers {
                let value = expand(value, &lookup)?;
                let name = reqwest::header::HeaderName::try_from(name.as_str())
                    .map_err(|_| format!("\"{name}\" is not a valid header name"))?;
                let value = reqwest::header::HeaderValue::try_from(value)
                    .map_err(|_| format!("the value of header \"{name}\" is not valid"))?;
                transport.custom_headers.insert(name, value);
            }
            let transport = StreamableHttpClientTransport::from_config(transport);
            handler.serve(transport).await.map_err(|e| e.to_string())?
        }
        (None, None) => return Err("neither \"command\" nor \"url\" is set".into()),
    };
    let tools = service
        .list_all_tools()
        .await
        .map_err(|e| format!("could not list its tools: {e}"))?;
    Ok((service, tools))
}

/// A tool's result as text for the model.
fn result_text(result: &CallToolResult) -> String {
    let mut parts: Vec<String> = result
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(t) => t.text.clone(),
            ContentBlock::Image(i) => format!("[image ({}) not shown]", i.mime_type),
            ContentBlock::Audio(a) => format!("[audio ({}) not shown]", a.mime_type),
            ContentBlock::Resource(r) => serde_json::to_value(&r.resource)
                .ok()
                .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "[embedded resource not shown]".into()),
            ContentBlock::ResourceLink(link) => format!("[resource: {}]", link.uri),
            _ => "[content not shown]".into(),
        })
        .collect();
    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(structured.to_string());
    }
    let mut text = parts.join("\n");
    if result.is_error == Some(true) {
        text = format!("Error: {text}");
    }
    let total = text.chars().count();
    if total > MAX_RESULT_CHARS {
        text = text.chars().take(MAX_RESULT_CHARS).collect();
        text.push_str(&format!(
            "\n[… cut: {} more characters]",
            total - MAX_RESULT_CHARS
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_is_the_standard_shape() {
        let servers: BTreeMap<String, ServerConfig> = serde_json::from_str(
            r#"{
              "files": {"command": "npx", "args": ["-y", "server-files", "~/notes"],
                        "env": {"DEBUG": "1"}, "allowed_tools": ["read_file"]},
              "docs": {"type": "http", "url": "https://example.com/mcp",
                       "headers": {"Authorization": "Bearer ${TOKEN}"}},
              "old": {"command": "x", "disabled": true, "unknown": 1}
            }"#,
        )
        .unwrap();
        assert!(problems(&servers).is_empty(), "{:?}", problems(&servers));
        assert_eq!(servers["files"].args[2], "~/notes");
        assert!(servers["files"].allows("read_file"));
        assert!(!servers["files"].allows("write_file"));
        assert_eq!(servers["docs"].headers["Authorization"], "Bearer ${TOKEN}");
        assert!(!servers["old"].enabled());
    }

    #[test]
    fn config_problems() {
        let servers: BTreeMap<String, ServerConfig> = serde_json::from_str(
            r#"{
              "none": {},
              "both": {"command": "x", "url": "https://h/mcp"},
              "ftp": {"url": "ftp://h"},
              "sse": {"type": "sse", "url": "https://h/sse"},
              "odd": {"type": "ws", "command": "x"}
            }"#,
        )
        .unwrap();
        let problems = problems(&servers).join("\n");
        for expected in [
            "\"none\": needs \"command\"",
            "\"both\": give either",
            "\"ftp\": \"url\" must start with http",
            "\"sse\": the older SSE transport isn't supported",
            "\"odd\": unknown \"type\" \"ws\"",
        ] {
            assert!(problems.contains(expected), "{expected}\n{problems}");
        }
    }

    #[test]
    fn variables_are_expanded() {
        let lookup = |name: &str| (name == "TOKEN").then(|| "abc".to_string());
        assert_eq!(expand("Bearer ${TOKEN}", &lookup).unwrap(), "Bearer abc");
        assert_eq!(expand("${NOPE:-x}/${TOKEN}", &lookup).unwrap(), "x/abc");
        assert_eq!(expand("plain $HOME", &lookup).unwrap(), "plain $HOME");
        assert_eq!(
            expand("${NOPE}", &lookup).unwrap_err(),
            "the environment variable NOPE is not set"
        );
        assert!(expand("${TOKEN", &lookup).is_err());
        let home = Path::new("/home/u");
        assert_eq!(expand_home("~/notes", Some(home)), "/home/u/notes");
        assert_eq!(expand_home("a~/b", Some(home)), "a~/b");
    }

    #[test]
    fn function_names_follow_openai_rules() {
        assert_eq!(function_name("files", "read_file"), "files__read_file");
        let odd = function_name("my files", "read.file");
        assert!(odd.starts_with("my_files__read_file_"), "{odd}");
        assert_ne!(odd, function_name("my_files", "read_file"));
        let long = function_name(&"s".repeat(40), &"t".repeat(40));
        assert_eq!(long.len(), MAX_NAME);
        assert!(
            long.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
    }

    #[test]
    fn arguments_are_shown_pretty_and_short() {
        let request = Request {
            server: "s",
            tool: "t",
            arguments: r#"{"path": "a.txt", "lines": [1, 2, 3]}"#,
        };
        assert_eq!(
            request.shown_arguments(3),
            "{\n  \"lines\": [\n    1,\n… (5 more lines)"
        );
        let empty = Request {
            arguments: "{}",
            ..request
        };
        assert_eq!(empty.shown_arguments(3), "");
    }

    #[test]
    fn results_become_text() {
        let result: CallToolResult = serde_json::from_value(json!({
            "content": [
                {"type": "text", "text": "line one"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                {"type": "resource", "resource": {"uri": "file:///a", "text": "inside"}}
            ],
            "isError": true
        }))
        .unwrap();
        assert_eq!(
            result_text(&result),
            "Error: line one\n[image (image/png) not shown]\ninside"
        );
        let structured: CallToolResult = serde_json::from_value(json!({
            "content": [], "structuredContent": {"n": 1}
        }))
        .unwrap();
        assert_eq!(result_text(&structured), r#"{"n":1}"#);
        let long: CallToolResult = serde_json::from_value(json!({
            "content": [{"type": "text", "text": "x".repeat(MAX_RESULT_CHARS + 5)}]
        }))
        .unwrap();
        assert!(result_text(&long).ends_with("[… cut: 5 more characters]"));
    }
}

//! Client for OpenAI-compatible `POST {base_url}/chat/completions`.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::ModelConfig;
use crate::sse::SseParser;
use crate::think::{Delta, Splitter};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Max time without receiving data from the server.
const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// Asking a server for a model's context size is optional too.
const CONTEXT_TIMEOUT: Duration = Duration::from_secs(2);
/// Listing models is optional, so the wizard shouldn't wait long for it.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const USER_AGENT: &str = concat!("inputoutput/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    /// A tool's result, answering an assistant's tool call.
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// Tools the assistant asked to run (OpenAI function calling).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// For a `tool` message: the call it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// What the user typed, when `content` holds more (attached files).
    /// Kept for `/save`; never sent.
    #[serde(skip)]
    pub typed: Option<String>,
    /// The model (its config name) that wrote an assistant message. Kept
    /// for `/save`; never sent.
    #[serde(skip)]
    pub model: Option<String>,
    /// Part of a `/compact` summary (the summary, or the model's
    /// acknowledgement of it). Kept for `/save`; never sent.
    #[serde(skip)]
    pub summary: bool,
    /// Images sent with a user message, as `data:` URLs. On the wire the
    /// content becomes a list of parts (OpenAI vision): the text, then
    /// the images.
    #[serde(skip)]
    pub images: Vec<String>,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            typed: None,
            model: None,
            summary: false,
            images: Vec::new(),
        }
    }
}

/// A message as it is sent: with images (if they are sent), the content
/// is a list of parts.
struct Wire<'a>(&'a Message, bool);

impl Serialize for Wire<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Part<'a> {
            Text { text: &'a str },
            ImageUrl { image_url: Url<'a> },
        }
        #[derive(Serialize)]
        struct Url<'a> {
            url: &'a str,
        }
        #[derive(Serialize)]
        struct WithImages<'a> {
            role: Role,
            content: Vec<Part<'a>>,
        }
        let m = self.0;
        if m.images.is_empty() || !self.1 {
            return m.serialize(serializer);
        }
        let text = (!m.content.is_empty()).then_some(Part::Text { text: &m.content });
        let images = m.images.iter().map(|url| Part::ImageUrl {
            image_url: Url { url },
        });
        WithImages {
            role: m.role,
            content: text.into_iter().chain(images).collect(),
        }
        .serialize(serializer)
    }
}

/// A tool call, as in OpenAI function calling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    /// Always "function".
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// The arguments as a JSON text.
    pub arguments: String,
}

/// A finished reply: its text, and the tools it asks to run (if any).
#[derive(Debug, Default, PartialEq)]
pub struct Answer {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    /// Token counts, if the server reported them.
    pub usage: Option<Usage>,
    /// From sending the request to the first piece of the reply (`None`
    /// if the reply came in one piece, not streamed).
    pub first_piece: Option<Duration>,
    /// From sending the request to the end of the reply.
    pub elapsed: Duration,
}

/// Token counts reported by the server (`usage`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// What the model read: the whole request.
    pub prompt_tokens: Option<u64>,
    /// What it wrote (including any thinking).
    pub completion_tokens: Option<u64>,
}

impl Usage {
    /// From a response's `usage` field, if it has one.
    fn from(value: &serde_json::Value) -> Option<Usage> {
        let usage = value.get("usage").filter(|u| u.is_object())?;
        let count = |key: &str| usage.get(key).and_then(serde_json::Value::as_u64);
        let usage = Usage {
            prompt_tokens: count("prompt_tokens"),
            completion_tokens: count("completion_tokens"),
        };
        (usage != Usage::default()).then_some(usage)
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid base_url \"{url}\": {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("could not connect to {url} ({detail}). Is the server running and base_url correct?")]
    Connect { url: String, detail: String },
    #[error("the server did not respond within {} seconds", .0.as_secs())]
    Timeout(Duration),
    #[error("authentication failed (401): {0}. Check api_key / api_key_env in the config.")]
    Unauthorized(String),
    #[error("access denied (403): {0}")]
    Forbidden(String),
    #[error("not found (404): {message}. Check base_url ({url}) and the model ID \"{model}\".")]
    NotFound {
        url: String,
        model: String,
        message: String,
    },
    #[error("rate limited (429): {0}")]
    RateLimited(String),
    #[error("API error ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("the server reported an error during the reply: {0}")]
    StreamError(String),
    #[error("unexpected response from the server: {0}")]
    InvalidResponse(String),
    #[error("network error: {0}")]
    Network(String),
    /// The server rejected the request because of its `tools`.
    #[error("the server doesn't support tools for this model: {0}")]
    ToolsUnsupported(String),
    /// The server rejected the request because of its images (the model
    /// can't see).
    #[error("this model can't see images: {0}")]
    ImagesUnsupported(String),
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<Wire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    stream: bool,
    /// Tool definitions (OpenAI function calling); left out when empty.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [serde_json::Value],
    /// Asks for token counts at the end of the stream.
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Option<String>,
    /// Thinking of reasoning models. Kept loose (`Value`): only strings
    /// are used, other shapes are ignored instead of failing the reply.
    #[serde(default)]
    reasoning_content: Option<serde_json::Value>,
    #[serde(default)]
    reasoning: Option<serde_json::Value>,
    /// Kept loose too: servers differ in the details.
    #[serde(default)]
    tool_calls: Option<serde_json::Value>,
}

impl ResponseMessage {
    /// The thinking in this message, if any. Servers that send both
    /// fields send the same text, so the first one wins.
    fn thinking(&self) -> Option<&str> {
        [&self.reasoning_content, &self.reasoning]
            .into_iter()
            .find_map(|v| v.as_ref()?.as_str().filter(|s| !s.is_empty()))
    }
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: Option<ResponseMessage>,
}

fn is_json(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"))
}

/// Parse a non-streaming `chat.completion` body.
fn parse_full_response(text: &str) -> Result<(ResponseMessage, Option<Usage>), ClientError> {
    let invalid =
        |e: serde_json::Error| ClientError::InvalidResponse(format!("{e} in {}", truncate(text)));
    let value: serde_json::Value = serde_json::from_str(text).map_err(invalid)?;
    let usage = Usage::from(&value);
    let parsed: ChatResponse = serde_json::from_value(value).map_err(invalid)?;
    let message = parsed
        .choices
        .into_iter()
        .next()
        .map(|c| c.message)
        .filter(|m| m.content.is_some() || m.thinking().is_some() || m.tool_calls.is_some())
        .ok_or_else(|| ClientError::InvalidResponse("the reply contained no message".into()))?;
    Ok((message, usage))
}

/// Parse one `chat.completion.chunk` event; returns its delta, if any.
/// An `{"error": ..}` event is turned into an error.
fn parse_stream_event(data: &str) -> Result<(Option<ResponseMessage>, Option<Usage>), ClientError> {
    let value: serde_json::Value = serde_json::from_str(data)
        .map_err(|e| ClientError::InvalidResponse(format!("{e} in {}", truncate(data))))?;
    if value.get("error").is_some() {
        return Err(ClientError::StreamError(
            api_message(data).unwrap_or_default(),
        ));
    }
    let usage = Usage::from(&value);
    let chunk: StreamChunk = serde_json::from_value(value)
        .map_err(|e| ClientError::InvalidResponse(format!("{e} in {}", truncate(data))))?;
    Ok((
        chunk.choices.into_iter().next().and_then(|c| c.delta),
        usage,
    ))
}

/// The error for a failed request: tools the server rejects (e.g.
/// Ollama: "… does not support tools"; llama.cpp: "tools param requires
/// --jinja flag"; vLLM: "\"auto\" tool choice requires
/// --enable-auto-tool-choice …"), images it rejects (`images`: the
/// request had some), or the error for the status.
fn failure(
    status: StatusCode,
    text: &str,
    tools: &[serde_json::Value],
    images: bool,
    url: &Url,
    model: &str,
) -> ClientError {
    let lower = text.to_lowercase();
    let message = || api_message(text).unwrap_or_else(|| truncate(text));
    if !tools.is_empty() && lower.contains("tool") {
        return ClientError::ToolsUnsupported(message());
    }
    if images && rejects_images(&lower) {
        return ClientError::ImagesUnsupported(message());
    }
    status_error(status, text, url, model)
}

/// Whether an error (in lower case) says the model can't take images,
/// e.g. llama.cpp: "image input is not supported - hint: … mmproj";
/// vLLM: "… is not a multimodal model"; OpenAI: "image_url is only
/// supported by certain models"; Groq: "content must be a string".
fn rejects_images(error: &str) -> bool {
    [
        "image",
        "vision",
        "multimodal",
        "mmproj",
        "must be a string",
    ]
    .iter()
    .any(|word| error.contains(word))
}

/// Pass a message's thinking and content through the splitter.
fn take(
    splitter: &mut Splitter,
    calls: &mut ToolCalls,
    message: &ResponseMessage,
    on_delta: &mut impl FnMut(Delta),
) {
    if let Some(thinking) = message.thinking() {
        splitter.thinking(thinking, on_delta);
    }
    if let Some(content) = message.content.as_deref() {
        splitter.content(content, on_delta);
    }
    if let Some(tool_calls) = &message.tool_calls {
        calls.add(tool_calls);
    }
}

/// Tool calls put together from a reply. In a stream they arrive in
/// pieces, each with the `index` of its call: the id and name first, the
/// arguments (a JSON text) bit by bit. Some servers send whole calls, or
/// leave out ids or indexes; that works too.
#[derive(Debug, Default)]
struct ToolCalls {
    /// (index, id, name, arguments)
    calls: Vec<(Option<u64>, String, String, String)>,
}

impl ToolCalls {
    fn add(&mut self, list: &serde_json::Value) {
        let Some(list) = list.as_array() else {
            return;
        };
        for item in list {
            let index = item.get("index").and_then(serde_json::Value::as_u64);
            let at = match index.and_then(|i| self.calls.iter().position(|c| c.0 == Some(i))) {
                Some(at) => at,
                None => {
                    self.calls
                        .push((index, String::new(), String::new(), String::new()));
                    self.calls.len() - 1
                }
            };
            let call = &mut self.calls[at];
            if let Some(id) = item.get("id").and_then(|v| v.as_str())
                && call.1.is_empty()
            {
                call.1 = id.to_string();
            }
            let function = item.get("function");
            if let Some(name) = function
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                && call.2.is_empty()
            {
                call.2 = name.to_string();
            }
            match function.and_then(|f| f.get("arguments")) {
                Some(serde_json::Value::String(piece)) => call.3.push_str(piece),
                // Not standard, but some servers send an object.
                Some(args @ serde_json::Value::Object(_)) => call.3 = args.to_string(),
                _ => {}
            }
        }
    }

    fn finish(self) -> Vec<ToolCall> {
        self.calls
            .into_iter()
            .filter(|c| !c.2.is_empty())
            .enumerate()
            .map(|(i, (_, id, name, arguments))| ToolCall {
                id: if id.is_empty() {
                    format!("call_{i}")
                } else {
                    id
                },
                kind: "function".into(),
                function: FunctionCall {
                    name,
                    arguments: if arguments.trim().is_empty() {
                        "{}".into()
                    } else {
                        arguments
                    },
                },
            })
            .collect()
    }
}

pub struct Client {
    http: reqwest::Client,
    /// Base URLs whose server rejected `stream_options` (token counts).
    no_usage: Mutex<HashSet<String>>,
    read_timeout: Duration,
    list_timeout: Duration,
}

impl Client {
    pub fn new() -> Result<Self, ClientError> {
        Self::with_timeouts(CONNECT_TIMEOUT, READ_TIMEOUT)
    }

    pub fn with_timeouts(connect: Duration, read: Duration) -> Result<Self, ClientError> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(connect)
            .read_timeout(read)
            .build()
            .map_err(|e| ClientError::Network(error_chain(&e)))?;
        Ok(Self {
            http,
            no_usage: Mutex::new(HashSet::new()),
            read_timeout: read,
            list_timeout: LIST_TIMEOUT.min(read),
        })
    }

    /// How many tokens `model` can take in, as far as the server says.
    /// The OpenAI API has no field for it, so this tries what common
    /// servers offer, in turn (each briefly; `None` if none answers):
    /// - the model list (`{base_url}/models`): `max_model_len` (vLLM),
    ///   `context_length` (OpenRouter), `context_window` (Groq and others)
    /// - llama.cpp: `/props` → `n_ctx`
    /// - Ollama: `/api/ps` → the loaded model's `context_length` (its real
    ///   `num_ctx`, often smaller than what the model could do)
    /// - LM Studio: `/api/v0/models` → `loaded_context_length`
    pub async fn context_window(&self, model: &ModelConfig, api_key: Option<&str>) -> Option<u64> {
        let id = model.model.as_str();
        let base = model.base_url.trim().trim_end_matches('/');
        // The server's root: Ollama's and LM Studio's own APIs sit there.
        let root = base.strip_suffix("/v1").unwrap_or(base);
        let get = |url: String| async move {
            let mut request = self.http.get(url).timeout(CONTEXT_TIMEOUT);
            if let Some(key) = api_key.filter(|k| !k.is_empty()) {
                request = request.bearer_auth(key);
            }
            let response = request.send().await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            response.json::<serde_json::Value>().await.ok()
        };
        let number = |v: Option<&serde_json::Value>| {
            v.and_then(serde_json::Value::as_u64).filter(|n| *n > 0)
        };
        // An entry of a model list that is `id`: ignoring case, and with
        // Ollama's default tag ("gemma3" is "gemma3:latest").
        let plain = |name: &str| {
            let name = name.to_lowercase();
            name.strip_suffix(":latest")
                .map(str::to_string)
                .unwrap_or(name)
        };
        let same = |entry: &serde_json::Value, keys: &[&str]| {
            keys.iter().any(|k| {
                entry
                    .get(*k)
                    .and_then(|v| v.as_str())
                    .is_some_and(|name| plain(name) == plain(id))
            })
        };

        if let Some(list) = get(format!("{base}/models")).await
            && let Some(entry) = list["data"]
                .as_array()
                .and_then(|d| d.iter().find(|e| same(e, &["id"])))
        {
            for key in ["max_model_len", "context_length", "context_window"] {
                if let Some(n) = number(entry.get(key)) {
                    return Some(n);
                }
            }
        }
        if let Some(props) = get(format!("{root}/props")).await
            && let Some(n) = number(props.pointer("/default_generation_settings/n_ctx"))
                .or_else(|| number(props.get("n_ctx")))
        {
            return Some(n);
        }
        if let Some(ps) = get(format!("{root}/api/ps")).await
            && let Some(loaded) = ps["models"].as_array()
            // The model by name; or, if only one is loaded, that one: it
            // just answered (Ollama loads the model a request names).
            && let Some(entry) = loaded
                .iter()
                .find(|e| same(e, &["name", "model"]))
                .or_else(|| (loaded.len() == 1).then(|| &loaded[0]))
            && let Some(n) = number(entry.get("context_length"))
        {
            return Some(n);
        }
        if let Some(list) = get(format!("{root}/api/v0/models")).await
            && let Some(entry) = list["data"]
                .as_array()
                .and_then(|d| d.iter().find(|e| same(e, &["id"])))
        {
            return number(entry.get("loaded_context_length"))
                .or_else(|| number(entry.get("max_context_length")));
        }
        None
    }

    /// The model IDs the server offers (`GET {base_url}/models`), sorted.
    /// Gives up after [`LIST_TIMEOUT`] (or the read timeout, if shorter),
    /// since this is only a convenience.
    pub async fn list_models(
        &self,
        base_url: &str,
        api_key: Option<&str>,
    ) -> Result<Vec<String>, ClientError> {
        let url = api_url(base_url, "models")?;
        let mut request = self.http.get(url.clone()).timeout(self.list_timeout);
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            request = request.bearer_auth(key);
        }
        let map_err = |e: reqwest::Error| {
            if e.is_timeout() {
                ClientError::Timeout(self.list_timeout)
            } else {
                self.map_send_error(e, &url)
            }
        };
        let response = request.send().await.map_err(map_err)?;
        let status = response.status();
        let text = response.text().await.map_err(map_err)?;
        if status == StatusCode::NOT_FOUND {
            return Err(ClientError::Api {
                status: 404,
                message: "this server doesn't offer a model list".into(),
            });
        }
        if !status.is_success() {
            return Err(status_error(status, &text, &url, ""));
        }
        parse_model_list(&text)
    }

    /// `stream_images` with the images (tests use it).
    #[cfg(test)]
    pub async fn stream(
        &self,
        model: &ModelConfig,
        api_key: Option<&str>,
        history: &[Message],
        tools: &[serde_json::Value],
        on_delta: impl FnMut(Delta),
    ) -> Result<Answer, ClientError> {
        self.stream_images(model, api_key, history, tools, true, on_delta)
            .await
    }

    /// Send the conversation with `"stream": true` and call `on_delta` for
    /// each piece as it arrives: the model's thinking (reasoning models)
    /// and the answer text. Returns the answer, without the thinking, and
    /// any tool calls the model made.
    ///
    /// `tools` are tool definitions (OpenAI function calling); empty means
    /// none are offered. A server that rejects them gives
    /// `ClientError::ToolsUnsupported`. The messages' images are sent
    /// only with `images`; a model that rejects them gives
    /// `ClientError::ImagesUnsupported`.
    ///
    /// The model's `system_prompt` (if any) is prepended to `history`. A
    /// server that ignores `stream` and answers with plain JSON is handled
    /// too (`on_delta` is then called with the whole reply at once).
    pub async fn stream_images(
        &self,
        model: &ModelConfig,
        api_key: Option<&str>,
        history: &[Message],
        tools: &[serde_json::Value],
        images: bool,
        mut on_delta: impl FnMut(Delta),
    ) -> Result<Answer, ClientError> {
        let url = endpoint(&model.base_url)?;
        let images = images && history.iter().any(|m| !m.images.is_empty());
        let system = model
            .system_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| Message::new(Role::System, s));
        let messages: Vec<&Message> = system.iter().chain(history).collect();
        let started = Instant::now();
        let mut ask_usage = !self
            .no_usage
            .lock()
            .is_ok_and(|urls| urls.contains(&model.base_url));
        let (status, mut response) = loop {
            let body = ChatRequest {
                model: &model.model,
                messages: messages.iter().map(|m| Wire(m, images)).collect(),
                temperature: model.temperature,
                stream: true,
                tools,
                stream_options: ask_usage.then_some(StreamOptions {
                    include_usage: true,
                }),
            };
            let mut request = self.http.post(url.clone()).json(&body);
            if let Some(key) = api_key.filter(|k| !k.is_empty()) {
                request = request.bearer_auth(key);
            }
            let response = request
                .send()
                .await
                .map_err(|e| self.map_send_error(e, &url))?;
            let status = response.status();
            if status.is_success() || !ask_usage {
                break (status, response);
            }
            // Some servers reject the (optional) token counts: ask again
            // without them, and don't ask that server again.
            let text = response
                .text()
                .await
                .map_err(|e| self.map_send_error(e, &url))?;
            if !text.contains("stream_options") {
                return Err(failure(status, &text, tools, images, &url, &model.model));
            }
            if let Ok(mut urls) = self.no_usage.lock() {
                urls.insert(model.base_url.clone());
            }
            ask_usage = false;
        };
        let mut splitter = Splitter::new();
        let mut calls = ToolCalls::default();

        if !status.is_success() || is_json(&response) {
            let text = response
                .text()
                .await
                .map_err(|e| self.map_send_error(e, &url))?;
            if !status.is_success() {
                return Err(failure(status, &text, tools, images, &url, &model.model));
            }
            let (message, usage) = parse_full_response(&text)?;
            take(&mut splitter, &mut calls, &message, &mut on_delta);
            return Ok(Answer {
                text: splitter.finish(&mut on_delta),
                tool_calls: calls.finish(),
                usage,
                first_piece: None,
                elapsed: started.elapsed(),
            });
        }

        let mut parser = SseParser::new();
        let mut saw_event = false;
        let mut first_piece = None;
        let mut usage = None;
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|e| self.map_send_error(e, &url))?;
            // At the end, the server may have closed the stream without
            // [DONE]; accept what arrived.
            let (events, end) = match chunk {
                Some(chunk) => (parser.push(&chunk), false),
                None => (parser.finish().into_iter().collect(), true),
            };
            let mut done = false;
            for data in events {
                saw_event = true;
                if data.trim() == "[DONE]" {
                    done = true;
                    break;
                }
                let (delta, chunk_usage) = parse_stream_event(&data)?;
                if let Some(delta) = delta {
                    first_piece.get_or_insert_with(|| started.elapsed());
                    take(&mut splitter, &mut calls, &delta, &mut on_delta);
                }
                usage = chunk_usage.or(usage);
            }
            if end && !saw_event {
                return Err(ClientError::InvalidResponse(
                    "the server sent no reply data".into(),
                ));
            }
            if done || end {
                return Ok(Answer {
                    text: splitter.finish(&mut on_delta),
                    tool_calls: calls.finish(),
                    usage,
                    first_piece,
                    elapsed: started.elapsed(),
                });
            }
        }
    }

    fn map_send_error(&self, e: reqwest::Error, url: &Url) -> ClientError {
        if e.is_timeout() {
            ClientError::Timeout(self.read_timeout)
        } else if e.is_connect() {
            ClientError::Connect {
                url: url.to_string(),
                detail: root_cause(&e),
            }
        } else if e.is_builder() {
            ClientError::InvalidUrl {
                url: url.to_string(),
                reason: error_chain(&e),
            }
        } else {
            ClientError::Network(error_chain(&e))
        }
    }
}

/// `{base_url}/chat/completions`, tolerating a trailing slash.
pub fn endpoint(base_url: &str) -> Result<Url, ClientError> {
    api_url(base_url, "chat/completions")
}

/// `{base_url}/{path}` after checking that the base URL itself is usable.
fn api_url(base_url: &str, path: &str) -> Result<Url, ClientError> {
    let base = base_url.trim().trim_end_matches('/');
    let invalid = |reason: String| ClientError::InvalidUrl {
        url: base_url.to_string(),
        reason,
    };
    // Validate the base URL itself: "http://" + "/chat/completions" would
    // otherwise parse as host "chat".
    let parsed = Url::parse(base).map_err(|e| invalid(e.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid("must start with http:// or https://".into()));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(invalid("missing host".into()));
    }
    Url::parse(&format!("{base}/{path}")).map_err(|e| invalid(e.to_string()))
}

/// Model IDs from an OpenAI-style list: `{"data": [{"id": ".."}, ..]}`.
fn parse_model_list(text: &str) -> Result<Vec<String>, ClientError> {
    #[derive(Deserialize)]
    struct List {
        data: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        id: String,
    }
    let list: List = serde_json::from_str(text).map_err(|_| {
        ClientError::InvalidResponse(format!("not a model list: {}", truncate(text)))
    })?;
    let mut ids: Vec<String> = list
        .data
        .into_iter()
        .map(|e| e.id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn status_error(status: StatusCode, body: &str, url: &Url, model: &str) -> ClientError {
    let message = api_message(body).unwrap_or_else(|| {
        status
            .canonical_reason()
            .unwrap_or("no details")
            .to_string()
    });
    match status {
        StatusCode::UNAUTHORIZED => ClientError::Unauthorized(message),
        StatusCode::FORBIDDEN => ClientError::Forbidden(message),
        StatusCode::NOT_FOUND => ClientError::NotFound {
            url: url.to_string(),
            model: model.to_string(),
            message,
        },
        StatusCode::TOO_MANY_REQUESTS => ClientError::RateLimited(message),
        _ => ClientError::Api {
            status: status.as_u16(),
            message,
        },
    }
}

/// Extract a human-readable message from an error body. Handles
/// `{"error": {"message": ..}}`, `{"error": ".."}` and `{"message": ".."}`,
/// falling back to the (truncated) raw text.
fn api_message(body: &str) -> Option<String> {
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    let from_json = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("error"))
                .or_else(|| v.get("message"))
                .and_then(|m| m.as_str())
                .map(str::to_string)
        });
    Some(from_json.unwrap_or_else(|| truncate(body)))
}

fn truncate(text: &str) -> String {
    const MAX: usize = 200;
    let text = text.trim();
    match text.char_indices().nth(MAX) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

fn root_cause(e: &dyn std::error::Error) -> String {
    let mut current = e;
    while let Some(s) = current.source() {
        current = s;
    }
    current.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A streamed piece as text; thinking is marked.
    fn piece(d: Delta) -> String {
        match d {
            Delta::Text(t) => t.to_string(),
            Delta::Thinking(t) => format!("[thinking]{t}"),
            Delta::Tool(t) | Delta::Note(t) => format!("[note]{t}"),
        }
    }
    use crate::test_support::{DONE_EVENT, delta_event, streaming_server};
    use serde_json::{Value, json};
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn model(base_url: &str) -> ModelConfig {
        ModelConfig {
            name: "test".into(),
            base_url: base_url.into(),
            model: "test-model".into(),
            api_key: None,
            api_key_env: None,
            temperature: None,
            system_prompt: None,
            share_profile: None,
            tools: None,
            context_window: None,
        }
    }

    /// A complete event-stream body, as returned all at once by wiremock.
    fn sse_reply(parts: &[&str]) -> ResponseTemplate {
        let mut body = String::from(": comment\n\n");
        body.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n");
        for p in parts {
            body.push_str(&delta_event(p));
        }
        body.push_str("data: {\"choices\":[]}\n\n"); // e.g. a usage-only chunk
        body.push_str(DONE_EVENT);
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }

    fn json_reply(content: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "object": "chat.completion",
            "choices": [{"index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"}]
        }))
    }

    fn user(text: &str) -> Vec<Message> {
        vec![Message::new(Role::User, text)]
    }

    /// Stream and collect (deltas, full reply).
    async fn run(
        client: &Client,
        m: &ModelConfig,
        key: Option<&str>,
    ) -> Result<(Vec<String>, String), ClientError> {
        let mut deltas = Vec::new();
        let full = client
            .stream(m, key, &user("Hi"), &[], |d| deltas.push(piece(d)))
            .await?;
        Ok((deltas, full.text))
    }

    async fn run_against(template: ResponseTemplate) -> Result<(Vec<String>, String), ClientError> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&server)
            .await;
        run(&Client::new().unwrap(), &model(&server.uri()), Some("k")).await
    }

    async fn error_for(template: ResponseTemplate) -> ClientError {
        run_against(template).await.unwrap_err()
    }

    #[test]
    fn images_make_the_content_a_list_of_parts() {
        let wire = |m: &Message| serde_json::to_value(Wire(m, true)).unwrap();
        let plain = Message::new(Role::User, "Hi");
        assert_eq!(wire(&plain), json!({"role": "user", "content": "Hi"}));
        let with_images = Message {
            images: vec![
                "data:image/png;base64,AA==".into(),
                "data:image/gif;base64,R0".into(),
            ],
            typed: Some("never sent".into()),
            ..Message::new(Role::User, "What is this?")
        };
        assert_eq!(
            wire(&with_images),
            json!({"role": "user", "content": [
                {"type": "text", "text": "What is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}},
                {"type": "image_url", "image_url": {"url": "data:image/gif;base64,R0"}}
            ]})
        );
        // Only an image: no empty text part.
        let only = Message {
            images: vec!["data:image/png;base64,AA==".into()],
            ..Message::new(Role::User, "")
        };
        assert_eq!(wire(&only)["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn knows_when_a_model_rejects_images() {
        let url = Url::parse("http://x/v1/chat/completions").unwrap();
        let fail =
            |text: &str, images| failure(StatusCode::BAD_REQUEST, text, &[], images, &url, "m");
        for text in [
            r#"{"error": {"message": "image input is not supported - hint: … --mmproj"}}"#,
            r#"{"error": {"message": "m is not a multimodal model"}}"#,
            r#"{"error": {"message": "messages[0].content must be a string"}}"#,
        ] {
            assert!(
                matches!(fail(text, true), ClientError::ImagesUnsupported(_)),
                "{text}"
            );
            // Without images in the request it's another problem.
            assert!(
                matches!(fail(text, false), ClientError::Api { .. }),
                "{text}"
            );
        }
        assert!(matches!(
            fail(r#"{"error": {"message": "context too long"}}"#, true),
            ClientError::Api { .. }
        ));
        // Left out on request: the plain text only.
        let m = Message {
            images: vec!["data:image/png;base64,AA==".into()],
            ..Message::new(Role::User, "Hi")
        };
        assert_eq!(
            serde_json::to_value(Wire(&m, false)).unwrap(),
            json!({"role": "user", "content": "Hi"})
        );
    }

    #[tokio::test]
    async fn sends_openai_streaming_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer sk-test"))
            .and(body_json(json!({
                "model": "test-model",
                "messages": [
                    {"role": "system", "content": "Be brief."},
                    {"role": "user", "content": "Hi"},
                    {"role": "assistant", "content": "Hello!"},
                    {"role": "user", "content": "How are you?"}
                ],
                "temperature": 0.5,
                "stream": true,
                "stream_options": {"include_usage": true}
            })))
            .respond_with(sse_reply(&["Fi", "ne."]))
            .expect(1)
            .mount(&server)
            .await;

        let mut m = model(&format!("{}/v1/", server.uri()));
        m.temperature = Some(0.5);
        m.system_prompt = Some("Be brief.".into());
        let history = vec![
            Message::new(Role::User, "Hi"),
            Message::new(Role::Assistant, "Hello!"),
            Message::new(Role::User, "How are you?"),
        ];
        let mut deltas = Vec::new();
        let out = Client::new()
            .unwrap()
            .stream(&m, Some("sk-test"), &history, &[], |d| {
                deltas.push(piece(d))
            })
            .await
            .unwrap();
        assert_eq!(deltas, ["Fi", "ne."]);
        assert_eq!(out.text, "Fine.");
    }

    #[tokio::test]
    async fn omits_auth_header_and_optional_fields_without_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_json(json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "Hi"}],
                "stream": true,
                "stream_options": {"include_usage": true}
            })))
            .respond_with(sse_reply(&["ok"]))
            .mount(&server)
            .await;

        let (_, out) = run(&Client::new().unwrap(), &model(&server.uri()), Some(""))
            .await
            .unwrap();
        assert_eq!(out, "ok");
        let requests: Vec<Request> = server.received_requests().await.unwrap();
        assert!(requests[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn accepts_plain_json_when_server_ignores_stream() {
        let (deltas, out) = run_against(json_reply("whole reply")).await.unwrap();
        assert_eq!(deltas, ["whole reply"]);
        assert_eq!(out, "whole reply");
    }

    #[tokio::test]
    async fn accepts_stream_closed_without_done() {
        let body = format!("{}{}", delta_event("a"), delta_event("b").trim_end());
        let (deltas, out) =
            run_against(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
                .await
                .unwrap();
        assert_eq!(deltas, ["a", "b"]);
        assert_eq!(out, "ab");
    }

    #[tokio::test]
    async fn streams_pieces_as_they_arrive() {
        let ms = Duration::from_millis;
        let url = streaming_server(vec![
            (ms(0), delta_event("Hel")),
            (ms(50), delta_event("lo")),
            // Split one event (with a multi-byte character) over two writes.
            (
                ms(50),
                "data: {\"choices\":[{\"delta\":{\"content\":\" wö".into(),
            ),
            (ms(50), "rld\"}}]}\n\n".into()),
            (ms(0), DONE_EVENT.into()),
        ])
        .await;
        let (deltas, out) = run(&Client::new().unwrap(), &model(&url), None)
            .await
            .unwrap();
        assert_eq!(deltas, ["Hel", "lo", " wörld"]);
        assert_eq!(out, "Hello wörld");
    }

    fn event(delta: serde_json::Value) -> String {
        format!("data: {}\n\n", json!({"choices": [{"delta": delta}]}))
    }

    #[tokio::test]
    async fn separates_thinking_from_the_answer() {
        let ms = Duration::from_millis;
        let url = streaming_server(vec![
            // DeepSeek style; empty content next to it is ignored.
            (
                ms(0),
                event(json!({"reasoning_content": "Hmm", "content": ""})),
            ),
            // OpenRouter / Ollama style; an object form is ignored.
            (ms(0), event(json!({"reasoning": ", 4."}))),
            (ms(0), event(json!({"reasoning": {"text": "?"}}))),
            (ms(0), event(json!({"content": "\n\nFour."}))),
            (ms(0), DONE_EVENT.into()),
        ])
        .await;
        let (deltas, out) = run(&Client::new().unwrap(), &model(&url), None)
            .await
            .unwrap();
        assert_eq!(deltas, ["[thinking]Hmm", "[thinking], 4.", "Four."]);
        assert_eq!(out, "Four.", "the thinking is not part of the reply");
    }

    #[test]
    fn tool_calls_are_put_together_from_pieces() {
        let mut calls = ToolCalls::default();
        // OpenAI style: id and name first, the arguments in pieces.
        calls.add(&json!([{"index": 0, "id": "call_a", "type": "function",
            "function": {"name": "get_current_datetime", "arguments": ""}}]));
        calls.add(&json!([{"index": 0, "function": {"arguments": "{\"x\""}}]));
        calls.add(&json!([{"index": 0, "function": {"arguments": ": 1}"}}]));
        // A second call; this server leaves out ids and sends an object.
        calls.add(&json!([{"index": 1, "function": {"name": "other", "arguments": {"y": 2}}}]));
        // Without an index: a whole new call; without a name: ignored.
        calls.add(&json!([{"function": {"name": "third"}}, {"index": 7}]));
        let calls = calls.finish();
        let summary: Vec<(&str, &str, &str)> = calls
            .iter()
            .map(|c| {
                (
                    c.id.as_str(),
                    c.function.name.as_str(),
                    c.function.arguments.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("call_a", "get_current_datetime", "{\"x\": 1}"),
                ("call_1", "other", "{\"y\":2}"),
                ("call_2", "third", "{}"),
            ]
        );
        assert!(calls.iter().all(|c| c.kind == "function"));
    }

    #[tokio::test]
    async fn sends_tools_and_returns_tool_calls() {
        let server = MockServer::start().await;
        let sse = format!(
            "{}{}{DONE_EVENT}",
            event(
                json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                "function": {"name": "get_current_datetime", "arguments": "{}"}}]})
            ),
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n"
        );
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
            .mount(&server)
            .await;
        let tools = [json!({"type": "function", "function": {"name": "get_current_datetime"}})];
        let answer = Client::new()
            .unwrap()
            .stream(&model(&server.uri()), None, &user("date?"), &tools, |_| {})
            .await
            .unwrap();
        assert_eq!(answer.text, "");
        assert_eq!(answer.tool_calls[0].function.name, "get_current_datetime");
        let body: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(body["tools"][0]["function"]["name"], "get_current_datetime");

        // Without tools, the field is left out entirely.
        Client::new()
            .unwrap()
            .stream(&model(&server.uri()), None, &user("hi"), &[], |_| {})
            .await
            .unwrap();
        let body: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[1].body).unwrap();
        assert!(body.get("tools").is_none(), "{body}");
    }

    #[tokio::test]
    async fn reports_token_counts_and_timing() {
        let ms = Duration::from_millis;
        let usage =
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":2}}\n\n";
        let url = streaming_server(vec![
            (ms(50), delta_event("Hel")),
            (ms(50), delta_event("lo")),
            (ms(0), usage.into()),
            (ms(0), DONE_EVENT.into()),
        ])
        .await;
        let answer = Client::new()
            .unwrap()
            .stream(&model(&url), None, &user("Hi"), &[], |_| {})
            .await
            .unwrap();
        assert_eq!(answer.text, "Hello");
        assert_eq!(
            answer.usage,
            Some(Usage {
                prompt_tokens: Some(120),
                completion_tokens: Some(2)
            })
        );
        let first = answer.first_piece.unwrap();
        assert!(
            first >= ms(40) && answer.elapsed >= first + ms(40),
            "{answer:?}"
        );

        // Plain JSON: counts, but no streaming times.
        let template = ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1}
        }));
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&server)
            .await;
        let answer = Client::new()
            .unwrap()
            .stream(&model(&server.uri()), None, &user("Hi"), &[], |_| {})
            .await
            .unwrap();
        assert_eq!(answer.usage.unwrap().completion_tokens, Some(1));
        assert_eq!(answer.first_piece, None);
    }

    /// Rejects requests with `stream_options`, like some strict servers.
    struct NoStreamOptions;
    impl wiremock::Respond for NoStreamOptions {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            if body.get("stream_options").is_some() {
                return ResponseTemplate::new(422)
                    .set_body_string("extra fields not permitted: stream_options");
            }
            ResponseTemplate::new(200).set_body_raw(
                format!("{}{DONE_EVENT}", delta_event("ok")),
                "text/event-stream",
            )
        }
    }

    #[tokio::test]
    async fn servers_without_token_counts_still_work() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(NoStreamOptions)
            .mount(&server)
            .await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        for _ in 0..2 {
            let answer = client
                .stream(&m, None, &user("Hi"), &[], |_| {})
                .await
                .unwrap();
            assert_eq!(answer.text, "ok");
            assert_eq!(answer.usage, None);
        }
        // Asked once with, once without; then remembered.
        let asked: Vec<bool> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                serde_json::from_slice::<Value>(&r.body)
                    .unwrap()
                    .get("stream_options")
                    .is_some()
            })
            .collect();
        assert_eq!(asked, [true, false, false]);
    }

    /// A server answering `GET path` with `body`; the model's base URL
    /// is `{server}/v1`.
    async fn context_server(routes: &[(&str, Value)]) -> (MockServer, ModelConfig) {
        let server = MockServer::start().await;
        for (p, body) in routes {
            Mock::given(method("GET"))
                .and(path(*p))
                .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
                .mount(&server)
                .await;
        }
        let mut m = model(&format!("{}/v1", server.uri()));
        m.model = "gemma3".into();
        (server, m)
    }

    #[tokio::test]
    async fn finds_the_context_window_on_common_servers() {
        let client = Client::new().unwrap();
        let ask = |m: ModelConfig| {
            let client = &client;
            async move { client.context_window(&m, None).await }
        };
        // vLLM, OpenRouter, Groq: in the model list.
        for key in ["max_model_len", "context_length", "context_window"] {
            let list = json!({"data": [{"id": "other", key: 1}, {"id": "gemma3", key: 32768}]});
            let (_s, m) = context_server(&[("/v1/models", list)]).await;
            assert_eq!(ask(m).await, Some(32768), "{key}");
        }
        // llama.cpp: /props (the list has no size).
        let (_s, m) = context_server(&[
            ("/v1/models", json!({"data": [{"id": "gemma3"}]})),
            (
                "/props",
                json!({"default_generation_settings": {"n_ctx": 8192}}),
            ),
        ])
        .await;
        assert_eq!(ask(m).await, Some(8192));
        // Ollama: the loaded model in /api/ps ("gemma3" is "gemma3:latest").
        let (_s, m) = context_server(&[(
            "/api/ps",
            json!({"models": [{"name": "gemma3:latest", "model": "gemma3:latest", "context_length": 4096}]}),
        )])
        .await;
        assert_eq!(ask(m).await, Some(4096));
        // LM Studio.
        let (_s, m) = context_server(&[(
            "/api/v0/models",
            json!({"data": [{"id": "gemma3", "loaded_context_length": 16384, "max_context_length": 131072}]}),
        )])
        .await;
        assert_eq!(ask(m).await, Some(16384));
        // Nothing known (OpenAI): no limit.
        let (_s, m) = context_server(&[("/v1/models", json!({"data": [{"id": "gemma3"}]}))]).await;
        assert_eq!(ask(m).await, None);
        // Server down: no limit, quickly.
        let mut down = model("http://127.0.0.1:9/v1");
        down.model = "gemma3".into();
        assert_eq!(ask(down).await, None);
    }

    #[tokio::test]
    async fn finds_the_context_window_on_a_real_ollama() {
        // As reported by the user's Ollama 0.40.22.
        let ps = json!({"models":[{"name":"qwen4:latest","model":"qwen4:latest","size":24706478280_u64,
            "digest":"8669a5d1","details":{"parent_model":"","format":"safetensors","family":"",
            "families":null,"parameter_size":"","quantization_level":""},
            "expires_at":"2026-12-16T13:25:20.993149+01:00","size_vram":24706478280_u64,
            "context_length":262144,"runner":"mlx"}]});
        let list = json!({"object":"list","data":[{"id":"qwen4:latest","object":"model",
            "created":1781600000,"owned_by":"library"}]});
        // Ignoring case; and the only loaded model even by another name.
        for id in ["qwen4", "qwen4:latest", "Qwen4", "qwen4:27b-mlx"] {
            let (_s, mut m) =
                context_server(&[("/v1/models", list.clone()), ("/api/ps", ps.clone())]).await;
            m.model = id.into();
            assert_eq!(
                Client::new().unwrap().context_window(&m, None).await,
                Some(262144),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn rejected_tools_are_reported() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({"error": {"message": "registry.ollama.ai/library/tiny does not support tools"}}),
            ))
            .mount(&server)
            .await;
        let tools = [json!({"type": "function"})];
        let client = Client::new().unwrap();
        let err = client
            .stream(&model(&server.uri()), None, &user("hi"), &tools, |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::ToolsUnsupported(ref m) if m.contains("does not support tools")),
            "{err}"
        );
        // The same error without tools offered is a normal API error.
        let err = client
            .stream(&model(&server.uri()), None, &user("hi"), &[], |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::Api { status: 400, .. }), "{err}");
    }

    #[tokio::test]
    async fn separates_think_tags_in_plain_json() {
        let (deltas, out) = run_against(json_reply("<think>hmm</think>\nYes."))
            .await
            .unwrap();
        assert_eq!(deltas, ["[thinking]hmm", "Yes."]);
        assert_eq!(out, "Yes.");

        let template = ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"role": "assistant",
                "reasoning_content": "hmm", "content": "Yes."}}]
        }));
        let (deltas, out) = run_against(template).await.unwrap();
        assert_eq!(deltas, ["[thinking]hmm", "Yes."]);
        assert_eq!(out, "Yes.");
    }

    #[tokio::test]
    async fn times_out_when_stream_stalls() {
        let url = streaming_server(vec![
            (Duration::ZERO, delta_event("partial")),
            (Duration::from_secs(5), DONE_EVENT.into()),
        ])
        .await;
        let client =
            Client::with_timeouts(Duration::from_secs(1), Duration::from_millis(200)).unwrap();
        let mut deltas = Vec::new();
        let err = client
            .stream(&model(&url), None, &user("Hi"), &[], |d| {
                deltas.push(piece(d))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::Timeout(_)), "{err}");
        assert_eq!(deltas, ["partial"]);
    }

    #[tokio::test]
    async fn times_out_when_server_does_not_answer() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(sse_reply(&["late"]).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let client =
            Client::with_timeouts(Duration::from_secs(1), Duration::from_millis(200)).unwrap();
        let err = run(&client, &model(&server.uri()), None).await.unwrap_err();
        assert!(matches!(err, ClientError::Timeout(_)), "{err}");
    }

    #[tokio::test]
    async fn reports_error_event_inside_stream() {
        let body = format!(
            "{}data: {{\"error\": {{\"message\": \"overloaded\"}}}}\n\n",
            delta_event("x")
        );
        let err =
            error_for(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")).await;
        assert!(
            matches!(err, ClientError::StreamError(ref m) if m == "overloaded"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn maps_401_to_unauthorized_with_server_message() {
        let err = error_for(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": "Incorrect API key provided", "type": "invalid_request_error"}
        })))
        .await;
        assert!(
            matches!(err, ClientError::Unauthorized(ref m) if m == "Incorrect API key provided")
        );
        assert!(err.to_string().contains("api_key"));
    }

    #[tokio::test]
    async fn maps_404_unknown_model() {
        let err = error_for(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"message": "The model `nope` does not exist", "code": "model_not_found"}
        })))
        .await;
        let text = err.to_string();
        assert!(matches!(err, ClientError::NotFound { .. }));
        assert!(text.contains("does not exist"), "{text}");
        assert!(text.contains("test-model"), "{text}");
    }

    #[tokio::test]
    async fn maps_plain_string_error_and_other_statuses() {
        let err = error_for(
            ResponseTemplate::new(400).set_body_json(json!({"error": "model 'x' not found"})),
        )
        .await;
        assert!(
            matches!(err, ClientError::Api { status: 400, ref message } if message == "model 'x' not found")
        );

        let err = error_for(ResponseTemplate::new(500).set_body_string("upstream exploded")).await;
        assert!(
            matches!(err, ClientError::Api { status: 500, ref message } if message == "upstream exploded")
        );

        let err = error_for(ResponseTemplate::new(503)).await;
        assert!(
            matches!(err, ClientError::Api { status: 503, ref message } if message == "Service Unavailable")
        );

        let err =
            error_for(ResponseTemplate::new(429).set_body_json(json!({"message": "slow down"})))
                .await;
        assert!(matches!(err, ClientError::RateLimited(ref m) if m == "slow down"));
    }

    #[tokio::test]
    async fn rejects_malformed_success_responses() {
        // Not an event stream, no data events at all.
        let err = error_for(ResponseTemplate::new(200).set_body_string("<html>")).await;
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err}");

        // JSON content type but not a chat completion.
        let err = error_for(ResponseTemplate::new(200).set_body_json(json!({"choices": []}))).await;
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err}");

        // Event that is not JSON.
        let err = error_for(
            ResponseTemplate::new(200).set_body_raw("data: nope\n\n", "text/event-stream"),
        )
        .await;
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err}");
    }

    #[tokio::test]
    async fn reports_connection_refused() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let m = model(&format!("http://127.0.0.1:{port}/v1"));
        let err = run(&Client::new().unwrap(), &m, None).await.unwrap_err();
        assert!(matches!(err, ClientError::Connect { .. }), "{err}");
    }

    #[tokio::test]
    async fn reports_invalid_base_url() {
        for bad in [
            "not a url",
            "ftp://example.com",
            "http://",
            "http://exa mple.com",
        ] {
            let err = run(&Client::new().unwrap(), &model(bad), None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, ClientError::InvalidUrl { .. }),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn endpoint_handles_trailing_slashes() {
        for base in ["http://h:1/v1", "http://h:1/v1/", " http://h:1/v1// "] {
            assert_eq!(
                endpoint(base).unwrap().as_str(),
                "http://h:1/v1/chat/completions"
            );
        }
    }

    #[test]
    fn truncates_long_bodies_on_char_boundary() {
        let long = "ä".repeat(300);
        let t = truncate(&long);
        assert_eq!(t.chars().count(), 201);
        assert!(t.ends_with('…'));
    }

    #[tokio::test]
    async fn lists_models_sorted_with_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer sk-test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [
                    {"id": "llama3.1", "object": "model", "owned_by": "library"},
                    {"id": "gemma3"},
                    {"id": " "},
                    {"id": "gemma3"}
                ]
            })))
            .mount(&server)
            .await;
        let ids = Client::new()
            .unwrap()
            .list_models(&format!("{}/v1/", server.uri()), Some("sk-test"))
            .await
            .unwrap();
        assert_eq!(ids, ["gemma3", "llama3.1"]);
    }

    #[tokio::test]
    async fn list_models_errors_are_readable() {
        let server = MockServer::start().await;
        Mock::given(path("/auth/models"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"error": {"message": "Invalid API key"}})),
            )
            .mount(&server)
            .await;
        Mock::given(path("/odd/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
            .mount(&server)
            .await;
        let client = Client::new().unwrap();

        let err = client
            .list_models(&format!("{}/auth", server.uri()), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::Unauthorized(ref m) if m == "Invalid API key"),
            "{err}"
        );
        // Unmatched paths get wiremock's 404.
        let err = client
            .list_models(&format!("{}/none", server.uri()), None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("doesn't offer a model list"),
            "{err}"
        );
        let err = client
            .list_models(&format!("{}/odd", server.uri()), None)
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err}");
        let err = client
            .list_models("localhost:11434", None)
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::InvalidUrl { .. }), "{err}");
    }

    #[tokio::test]
    async fn list_models_times_out() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": []}))
                    .set_delay(Duration::from_secs(2)),
            )
            .mount(&server)
            .await;
        let client =
            Client::with_timeouts(Duration::from_secs(1), Duration::from_millis(200)).unwrap();
        let err = client.list_models(&server.uri(), None).await.unwrap_err();
        assert!(matches!(err, ClientError::Timeout(_)), "{err}");
    }
}

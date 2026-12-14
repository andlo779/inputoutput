//! Client for OpenAI-compatible `POST {base_url}/chat/completions`.

use std::time::Duration;

use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::ModelConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Max time without receiving data from the server.
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const USER_AGENT: &str = concat!("inputoutput/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
        }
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
    #[error("unexpected response from the server: {0}")]
    InvalidResponse(String),
    #[error("network error: {0}")]
    Network(String),
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<&'a Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    stream: bool,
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
}

pub struct Client {
    http: reqwest::Client,
    read_timeout: Duration,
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
            read_timeout: read,
        })
    }

    /// Send the conversation and return the assistant's full reply.
    ///
    /// The model's `system_prompt` (if any) is prepended to `history`.
    pub async fn complete(
        &self,
        model: &ModelConfig,
        api_key: Option<&str>,
        history: &[Message],
    ) -> Result<String, ClientError> {
        let url = endpoint(&model.base_url)?;
        let system = model
            .system_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| Message::new(Role::System, s));
        let body = ChatRequest {
            model: &model.model,
            messages: system.iter().chain(history).collect(),
            temperature: model.temperature,
            stream: false,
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
        let text = response
            .text()
            .await
            .map_err(|e| self.map_send_error(e, &url))?;

        if !status.is_success() {
            return Err(status_error(status, &text, &url, &model.model));
        }

        let parsed: ChatResponse = serde_json::from_str(&text)
            .map_err(|e| ClientError::InvalidResponse(format!("{e} in {}", truncate(&text))))?;
        parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .ok_or_else(|| ClientError::InvalidResponse("the reply contained no message".into()))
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
    Url::parse(&format!("{base}/chat/completions")).map_err(|e| invalid(e.to_string()))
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
    use serde_json::json;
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
        }
    }

    fn reply(content: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "x",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }]
        }))
    }

    fn user(text: &str) -> Vec<Message> {
        vec![Message::new(Role::User, text)]
    }

    #[tokio::test]
    async fn sends_openai_request_and_returns_reply() {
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
                "stream": false
            })))
            .respond_with(reply("Fine."))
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
        let out = Client::new()
            .unwrap()
            .complete(&m, Some("sk-test"), &history)
            .await
            .unwrap();
        assert_eq!(out, "Fine.");
    }

    #[tokio::test]
    async fn omits_auth_header_and_optional_fields_without_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_json(json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "Hi"}],
                "stream": false
            })))
            .respond_with(reply("ok"))
            .mount(&server)
            .await;

        let client = Client::new().unwrap();
        let out = client
            .complete(&model(&server.uri()), Some(""), &user("Hi"))
            .await
            .unwrap();
        assert_eq!(out, "ok");

        let requests: Vec<Request> = server.received_requests().await.unwrap();
        assert!(requests[0].headers.get("authorization").is_none());
    }

    async fn error_for(template: ResponseTemplate) -> ClientError {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&server)
            .await;
        Client::new()
            .unwrap()
            .complete(&model(&server.uri()), Some("bad"), &user("Hi"))
            .await
            .unwrap_err()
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
        let err = error_for(ResponseTemplate::new(200).set_body_string("<html>")).await;
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err}");

        let err = error_for(ResponseTemplate::new(200).set_body_json(json!({"choices": []}))).await;
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err}");
    }

    #[tokio::test]
    async fn times_out_when_server_is_slow() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(reply("late").set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let client =
            Client::with_timeouts(Duration::from_secs(1), Duration::from_millis(200)).unwrap();
        let err = client
            .complete(&model(&server.uri()), None, &user("Hi"))
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::Timeout(_)), "{err}");
    }

    #[tokio::test]
    async fn reports_connection_refused() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let err = Client::new()
            .unwrap()
            .complete(
                &model(&format!("http://127.0.0.1:{port}/v1")),
                None,
                &user("Hi"),
            )
            .await
            .unwrap_err();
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
            let err = Client::new()
                .unwrap()
                .complete(&model(bad), None, &user("Hi"))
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
}

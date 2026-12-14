//! Chat session (in-memory history) and the basic line-based REPL.

use std::io::{self, BufRead, Write};

use tokio::runtime::Runtime;

use crate::client::{Client, ClientError, Message, Role};
use crate::config::ModelConfig;

/// Conversation history for the current session only.
#[derive(Debug, Default)]
pub struct Session {
    history: Vec<Message>,
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn history(&self) -> &[Message] {
        &self.history
    }

    pub fn clear(&mut self) {
        self.history.clear();
    }

    /// Send `text` with the whole history. On success both the user message
    /// and the reply are kept; on failure the history is left unchanged.
    pub async fn send(
        &mut self,
        client: &Client,
        model: &ModelConfig,
        api_key: Option<&str>,
        text: &str,
    ) -> Result<String, ClientError> {
        self.history.push(Message::new(Role::User, text));
        match client.complete(model, api_key, &self.history).await {
            Ok(reply) => {
                self.history
                    .push(Message::new(Role::Assistant, reply.clone()));
                Ok(reply)
            }
            Err(e) => {
                self.history.pop();
                Err(e)
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Exit,
    Clear,
    Help,
    Unknown(String),
}

/// Parse a slash command. Returns `None` for normal chat input.
pub fn parse_command(line: &str) -> Option<Command> {
    let line = line.trim();
    let name = line
        .strip_prefix('/')?
        .split_whitespace()
        .next()
        .unwrap_or("");
    Some(match name {
        "exit" | "quit" => Command::Exit,
        "clear" => Command::Clear,
        "help" => Command::Help,
        _ => Command::Unknown(line.to_string()),
    })
}

pub const HELP: &str = "\
Commands:
  /clear   start a new conversation
  /help    show this help
  /exit    quit (or press Ctrl+D)";

pub fn prompt(model: &ModelConfig) -> String {
    format!("[{}] ❯ ", model.name)
}

pub struct Repl<'a> {
    pub rt: &'a Runtime,
    pub client: &'a Client,
    pub model: &'a ModelConfig,
    pub api_key: Option<String>,
    /// Show the "thinking…" indicator (only on a real terminal).
    pub interactive: bool,
}

impl Repl<'_> {
    /// Read lines from `input` until EOF or `/exit`.
    pub fn run(&self, mut input: impl BufRead, mut out: impl Write) -> io::Result<()> {
        let mut session = Session::new();
        let mut line = String::new();
        loop {
            write!(out, "{}", prompt(self.model))?;
            out.flush()?;

            line.clear();
            if input.read_line(&mut line)? == 0 {
                writeln!(out)?;
                return Ok(());
            }
            let text = line.trim();
            if text.is_empty() {
                continue;
            }

            match parse_command(text) {
                Some(Command::Exit) => return Ok(()),
                Some(Command::Clear) => {
                    session.clear();
                    writeln!(out, "Conversation cleared.")?;
                }
                Some(Command::Help) => writeln!(out, "{HELP}")?,
                Some(Command::Unknown(cmd)) => {
                    writeln!(out, "Unknown command: {cmd} (type /help)")?;
                }
                None => {
                    if self.interactive {
                        write!(out, "thinking…")?;
                        out.flush()?;
                    }
                    let result = self.rt.block_on(session.send(
                        self.client,
                        self.model,
                        self.api_key.as_deref(),
                        text,
                    ));
                    if self.interactive {
                        // Erase the indicator line.
                        write!(out, "\r\x1b[2K")?;
                    }
                    match result {
                        Ok(reply) => writeln!(out, "{reply}\n")?,
                        Err(e) => writeln!(out, "error: {e}\n")?,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    fn model(base_url: &str) -> ModelConfig {
        ModelConfig {
            name: "mock".into(),
            base_url: base_url.into(),
            model: "m".into(),
            api_key: None,
            api_key_env: None,
            temperature: None,
            system_prompt: None,
        }
    }

    /// Replies with "reply N" where N is the number of messages received;
    /// a user message "fail" yields a 500.
    struct Echo;
    impl Respond for Echo {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let messages = body["messages"].as_array().unwrap();
            if messages.last().unwrap()["content"] == "fail" {
                return ResponseTemplate::new(500).set_body_string("boom");
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"role": "assistant",
                    "content": format!("reply {}", messages.len())}}]
            }))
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

    #[test]
    fn parses_commands() {
        assert_eq!(parse_command("/exit"), Some(Command::Exit));
        assert_eq!(parse_command("  /quit  "), Some(Command::Exit));
        assert_eq!(parse_command("/clear"), Some(Command::Clear));
        assert_eq!(parse_command("/help me"), Some(Command::Help));
        assert_eq!(
            parse_command("/nope"),
            Some(Command::Unknown("/nope".into()))
        );
        assert_eq!(parse_command("hello /exit"), None);
    }

    #[tokio::test]
    async fn session_keeps_history_and_drops_failed_turns() {
        let server = echo_server().await;
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let mut s = Session::new();

        assert_eq!(s.send(&client, &m, None, "one").await.unwrap(), "reply 1");
        assert_eq!(s.send(&client, &m, None, "two").await.unwrap(), "reply 3");
        assert_eq!(s.history().len(), 4);

        assert!(s.send(&client, &m, None, "fail").await.is_err());
        assert_eq!(s.history().len(), 4);
        assert_eq!(s.history()[3], Message::new(Role::Assistant, "reply 3"));

        s.clear();
        assert_eq!(s.send(&client, &m, None, "again").await.unwrap(), "reply 1");
    }

    #[test]
    fn repl_runs_a_conversation() {
        let rt = Runtime::new().unwrap();
        let server = rt.block_on(echo_server());
        let client = Client::new().unwrap();
        let m = model(&server.uri());
        let repl = Repl {
            rt: &rt,
            client: &client,
            model: &m,
            api_key: None,
            interactive: false,
        };

        let input = "hi\n\nthere\nfail\n/clear\nfresh\n/bogus\n/exit\nnever sent\n";
        let mut out = Vec::new();
        repl.run(input.as_bytes(), &mut out).unwrap();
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
    fn repl_exits_on_eof() {
        let rt = Runtime::new().unwrap();
        let client = Client::new().unwrap();
        let m = model("http://127.0.0.1:9");
        let repl = Repl {
            rt: &rt,
            client: &client,
            model: &m,
            api_key: None,
            interactive: false,
        };
        let mut out = Vec::new();
        repl.run(&b""[..], &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "[mock] ❯ \n");
    }
}

//! Chat session (in-memory history), Ctrl+C handling and the line-based REPL.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::runtime::Runtime;
use tokio::sync::watch;

use crate::client::{Client, ClientError, Message, Role};
use crate::config::ModelConfig;
use crate::input::{Input, InputSource};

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

    /// Send `text` with the whole history, calling `on_delta` for each
    /// piece of the reply as it arrives. If `cancel` completes first, the
    /// reply is stopped.
    ///
    /// History afterwards:
    /// - complete reply: user message + reply are kept
    /// - cancelled: user message + the partial reply (what was shown) are
    ///   kept; if nothing arrived yet, the turn is dropped
    /// - error: the turn is dropped
    pub async fn send(
        &mut self,
        client: &Client,
        model: &ModelConfig,
        api_key: Option<&str>,
        text: &str,
        mut on_delta: impl FnMut(&str),
        cancel: impl Future<Output = ()>,
    ) -> Result<Reply, ClientError> {
        self.history.push(Message::new(Role::User, text));
        let mut partial = String::new();
        let result = {
            let stream = client.stream(model, api_key, &self.history, |d| {
                partial.push_str(d);
                on_delta(d);
            });
            tokio::select! {
                r = stream => Some(r),
                () = cancel => None,
            }
        };
        match result {
            Some(Ok(reply)) => {
                self.history
                    .push(Message::new(Role::Assistant, reply.clone()));
                Ok(Reply::Complete(reply))
            }
            Some(Err(e)) => {
                self.history.pop();
                Err(e)
            }
            None => {
                if partial.is_empty() {
                    self.history.pop();
                } else {
                    self.history
                        .push(Message::new(Role::Assistant, partial.clone()));
                }
                Ok(Reply::Cancelled(partial))
            }
        }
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
    pub fn install(rt: &Runtime) -> Self {
        let (tx, rx) = watch::channel(0u64);
        let replying = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&replying);
        rt.spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if flag.load(Ordering::SeqCst) {
                    tx.send_modify(|n| *n += 1);
                } else {
                    // At the prompt: behave like a normal Ctrl+C and quit.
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

    /// Start of a reply: forget earlier interrupts and route Ctrl+C here.
    fn begin(&mut self) {
        self.rx.borrow_and_update();
        self.replying.store(true, Ordering::SeqCst);
    }

    fn end(&self) {
        self.replying.store(false, Ordering::SeqCst);
    }

    /// Completes on the next interrupt.
    async fn next(&mut self) {
        if self.rx.changed().await.is_err() {
            std::future::pending::<()>().await;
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

/// Parse a slash command. Returns `None` for normal chat input, including
/// any multi-line text.
pub fn parse_command(line: &str) -> Option<Command> {
    let line = line.trim();
    if line.contains('\n') {
        return None;
    }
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
  /exit    quit (or press Ctrl+D)

Keys:
  Enter                 send
  Shift+Enter           new line (terminals with the kitty keyboard protocol)
  Alt+Enter, Ctrl+J     new line (every terminal)
  \\ then Enter          continue on the next line
  Up / Down             move between lines, recall earlier inputs
  Ctrl+C                stop the current reply / clear the input";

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
    pub interrupts: Interrupts,
}

impl Repl<'_> {
    /// Read inputs until end of input, Ctrl+D or `/exit`.
    pub fn run(&mut self, mut input: impl InputSource, mut out: impl Write) -> io::Result<()> {
        let mut session = Session::new();
        loop {
            let text = match input.read(&prompt(self.model), &mut out)? {
                Input::Text(text) => text,
                Input::Interrupted => continue,
                Input::Eof => return Ok(()),
            };
            let text = text.trim();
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
                None => self.reply(&mut session, text, &mut out)?,
            }
        }
    }

    /// Stream one reply to `out`; Ctrl+C stops it.
    fn reply(&mut self, session: &mut Session, text: &str, out: &mut impl Write) -> io::Result<()> {
        let mut indicator = self.interactive;
        if indicator {
            write!(out, "thinking…")?;
            out.flush()?;
        }

        let mut write_err = None;
        let mut ends_with_newline = true;
        self.interrupts.begin();
        let result = self.rt.block_on(session.send(
            self.client,
            self.model,
            self.api_key.as_deref(),
            text,
            |delta| {
                if write_err.is_some() {
                    return;
                }
                let r = (|| {
                    if indicator {
                        write!(out, "\r\x1b[2K")?;
                        indicator = false;
                    }
                    write!(out, "{delta}")?;
                    out.flush()
                })();
                ends_with_newline = delta.ends_with('\n');
                write_err = r.err();
            },
            self.interrupts.next(),
        ));
        self.interrupts.end();
        if let Some(e) = write_err {
            return Err(e);
        }

        if indicator {
            write!(out, "\r\x1b[2K")?;
        }
        if !ends_with_newline {
            writeln!(out)?;
        }
        match result {
            Ok(Reply::Complete(_)) => writeln!(out),
            Ok(Reply::Cancelled(_)) => writeln!(out, "[reply stopped]\n"),
            Err(e) => writeln!(out, "error: {e}\n"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::PlainInput;
    use crate::test_support::{DONE_EVENT, delta_event, streaming_server};
    use serde_json::Value;
    use std::time::Duration;
    use tokio::sync::Notify;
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
        s.send(client, m, None, text, |_| {}, std::future::pending())
            .await
    }

    fn complete(text: &str) -> Reply {
        Reply::Complete(text.into())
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
        assert_eq!(parse_command("/exit\nand more text"), None);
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
        assert_eq!(s.history()[3], Message::new(Role::Assistant, "reply 3"));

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
                |_| got_data.notify_one(),
                got_data.notified(),
            )
            .await
            .unwrap();
        assert_eq!(reply, Reply::Cancelled("Hel".into()));
        assert_eq!(
            s.history(),
            [
                Message::new(Role::User, "hi"),
                Message::new(Role::Assistant, "Hel")
            ]
        );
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
            model: m,
            api_key: None,
            interactive: false,
            interrupts,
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
        assert_eq!(out, format!("{p}Hel\n[reply stopped]\n\n{p}{HELP}\n{p}\n"));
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
}

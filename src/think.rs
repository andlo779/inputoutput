//! Separating a reasoning model's "thinking" from its answer.
//!
//! Servers send the thinking in one of three ways:
//! - a `reasoning_content` field next to `content` (DeepSeek, vLLM,
//!   llama.cpp),
//! - a `reasoning` field (OpenRouter, Ollama),
//! - inside `<think>…</think>` at the start of `content` (models whose
//!   server doesn't split it out).
//!
//! [`Splitter`] turns all of them into [`Delta::Thinking`] and
//! [`Delta::Text`] pieces. The thinking is never part of the reply that is
//! kept in the conversation.

/// A piece of a streamed reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delta<'a> {
    Thinking(&'a str),
    Text(&'a str),
    /// The model used a tool (a short label, e.g. "checked the date and
    /// time"); another round of the reply follows.
    Tool(&'a str),
    /// Something the user should know about this reply.
    Note(&'a str),
}

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

#[derive(Debug, Default, PartialEq, Eq)]
enum State {
    /// Nothing of `content` seen yet (or only whitespace / part of `<think>`).
    #[default]
    Start,
    /// Inside `<think>…</think>`.
    InTag,
    /// The answer.
    Answer,
}

/// Splits a reply into thinking and answer, piece by piece.
#[derive(Debug, Default)]
pub struct Splitter {
    state: State,
    /// Text held back because it may be the start of a tag.
    held: String,
    /// Some thinking was seen.
    thought: bool,
    /// Some answer text was passed on.
    answering: bool,
    /// The answer so far.
    answer: String,
}

impl Splitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Thinking from a `reasoning_content` / `reasoning` field.
    pub fn thinking(&mut self, text: &str, emit: &mut impl FnMut(Delta)) {
        if !text.is_empty() {
            self.thought = true;
            emit(Delta::Thinking(text));
        }
    }

    /// A piece of `content`, which may hold `<think>` tags.
    pub fn content(&mut self, text: &str, emit: &mut impl FnMut(Delta)) {
        self.held.push_str(text);
        loop {
            match self.state {
                State::Start => {
                    let trimmed = self.held.trim_start();
                    if trimmed.is_empty() || (OPEN.starts_with(trimmed) && trimmed != OPEN) {
                        return; // wait for more
                    }
                    if let Some(rest) = trimmed.strip_prefix(OPEN) {
                        self.held = rest.to_string();
                        self.state = State::InTag;
                        self.thought = true;
                    } else {
                        self.state = State::Answer;
                    }
                }
                State::InTag => {
                    if let Some(end) = self.held.find(CLOSE) {
                        let rest = self.held.split_off(end);
                        let thinking =
                            std::mem::replace(&mut self.held, rest[CLOSE.len()..].into());
                        self.thinking(&thinking, emit);
                        self.state = State::Answer;
                        continue;
                    }
                    // Pass on everything except a possible start of `</think>`.
                    let keep = partial_suffix(&self.held, CLOSE);
                    let rest = self.held.split_off(self.held.len() - keep);
                    let thinking = std::mem::replace(&mut self.held, rest);
                    self.thinking(&thinking, emit);
                    return;
                }
                State::Answer => {
                    let text = std::mem::take(&mut self.held);
                    self.answer_text(&text, emit);
                    return;
                }
            }
        }
    }

    /// The reply ended: pass on anything held back and return the answer.
    pub fn finish(mut self, emit: &mut impl FnMut(Delta)) -> String {
        let held = std::mem::take(&mut self.held);
        match self.state {
            State::InTag => self.thinking(&held, emit),
            State::Start | State::Answer => self.answer_text(&held, emit),
        }
        self.answer
    }

    fn answer_text(&mut self, text: &str, emit: &mut impl FnMut(Delta)) {
        // After thinking, the answer often starts with blank lines.
        let text = if self.thought && !self.answering {
            text.trim_start()
        } else {
            text
        };
        if !text.is_empty() {
            self.answering = true;
            self.answer.push_str(text);
            emit(Delta::Text(text));
        }
    }
}

/// Length of the longest end of `text` that is the start of `tag`.
fn partial_suffix(text: &str, tag: &str) -> usize {
    (1..tag.len())
        .rev()
        .find(|&n| text.ends_with(&tag[..n]))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `pieces` as content and collect what comes out, with
    /// neighbouring pieces of the same kind joined.
    fn split(pieces: &[&str]) -> (Vec<(bool, String)>, String) {
        let mut out: Vec<(bool, String)> = Vec::new();
        let mut emit = |d: Delta| {
            let (thinking, text) = match d {
                Delta::Thinking(t) => (true, t),
                Delta::Text(t) => (false, t),
                Delta::Tool(_) | Delta::Note(_) => unreachable!("not from the splitter"),
            };
            match out.last_mut() {
                Some((k, s)) if *k == thinking => s.push_str(text),
                _ => out.push((thinking, text.to_string())),
            }
        };
        let mut s = Splitter::new();
        for p in pieces {
            s.content(p, &mut emit);
        }
        let answer = s.finish(&mut emit);
        (out, answer)
    }

    fn t(s: &str) -> (bool, String) {
        (true, s.into())
    }
    fn a(s: &str) -> (bool, String) {
        (false, s.into())
    }

    #[test]
    fn plain_replies_pass_through() {
        assert_eq!(split(&["Hel", "lo"]), (vec![a("Hello")], "Hello".into()));
        // Leading whitespace is kept when there was no thinking.
        assert_eq!(split(&["  x"]).1, "  x");
        assert_eq!(split(&[]), (vec![], String::new()));
    }

    #[test]
    fn think_tags_are_split_off() {
        assert_eq!(
            split(&["<think>\nhmm</think>\n\nYes."]),
            (vec![t("\nhmm"), a("Yes.")], "Yes.".into())
        );
    }

    #[test]
    fn tags_split_across_pieces() {
        let pieces = ["\n<th", "ink>a", "b</th", "in", "k>", "\n", "Ans", "wer"];
        assert_eq!(
            split(&pieces),
            (vec![t("ab"), a("Answer")], "Answer".into())
        );
    }

    #[test]
    fn something_like_a_tag_is_text() {
        assert_eq!(split(&["<thin", "g>"]).1, "<thing>");
        assert_eq!(split(&["<b>bold</b>"]).1, "<b>bold</b>");
        // A tag later in the answer is left alone.
        assert_eq!(split(&["x <think>y</think>"]).1, "x <think>y</think>");
        // Unfinished start: kept as text at the end.
        assert_eq!(split(&["<thi"]).1, "<thi");
    }

    #[test]
    fn unclosed_thinking_stays_thinking() {
        assert_eq!(
            split(&["<think>still going</thi"]),
            (vec![t("still going</thi")], String::new())
        );
    }

    #[test]
    fn reasoning_fields_come_before_the_answer() {
        let mut out = Vec::new();
        let mut emit = |d: Delta| out.push(format!("{d:?}"));
        let mut s = Splitter::new();
        s.thinking("Let me", &mut emit);
        s.thinking("", &mut emit);
        s.thinking(" think.", &mut emit);
        s.content("\n\n", &mut emit);
        s.content("Four.", &mut emit);
        assert_eq!(s.finish(&mut emit), "Four.");
        assert_eq!(
            out,
            [
                "Thinking(\"Let me\")",
                "Thinking(\" think.\")",
                "Text(\"Four.\")"
            ]
        );
    }

    #[test]
    fn partial_suffixes() {
        assert_eq!(partial_suffix("abc</th", CLOSE), 4);
        assert_eq!(partial_suffix("abc<", CLOSE), 1);
        assert_eq!(partial_suffix("abc", CLOSE), 0);
        assert_eq!(partial_suffix("é", CLOSE), 0);
    }
}

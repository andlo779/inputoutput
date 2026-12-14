//! Minimal Server-Sent Events parser (only the `data` field is used).
//!
//! Bytes are buffered until a full line is available, so multi-byte UTF-8
//! characters split across network chunks are decoded correctly.

#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    data: Option<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of bytes; returns the `data` payloads of all events
    /// completed by this chunk.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
            line.pop(); // '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line(&String::from_utf8_lossy(&line), &mut events);
        }
        events
    }

    /// Flush a final event that was not terminated by a blank line.
    pub fn finish(&mut self) -> Option<String> {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            let mut events = Vec::new();
            self.line(&String::from_utf8_lossy(&rest), &mut events);
            if let Some(e) = events.pop() {
                return Some(e);
            }
        }
        self.data.take()
    }

    fn line(&mut self, line: &str, events: &mut Vec<String>) {
        if line.is_empty() {
            if let Some(data) = self.data.take() {
                events.push(data);
            }
            return;
        }
        if line.starts_with(':') {
            return; // comment / keep-alive
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        if field == "data" {
            match &mut self.data {
                Some(d) => {
                    d.push('\n');
                    d.push_str(value);
                }
                None => self.data = Some(value.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events_and_ignores_other_fields() {
        let mut p = SseParser::new();
        let events = p.push(b": keep-alive\nevent: x\nid: 1\ndata: one\n\ndata:two\r\n\r\n");
        assert_eq!(events, ["one", "two"]);
        assert_eq!(p.finish(), None);
    }

    #[test]
    fn joins_multi_line_data() {
        let mut p = SseParser::new();
        assert_eq!(p.push(b"data: a\ndata: b\n\n"), ["a\nb"]);
    }

    #[test]
    fn handles_events_split_across_chunks() {
        let mut p = SseParser::new();
        let text = "data: {\"c\":\"Grüße 👋\"}\n\ndata: [DONE]\n\n".as_bytes();
        let mut events = Vec::new();
        for byte in text {
            events.extend(p.push(std::slice::from_ref(byte)));
        }
        assert_eq!(events, ["{\"c\":\"Grüße 👋\"}", "[DONE]"]);
    }

    #[test]
    fn finish_flushes_unterminated_event() {
        let mut p = SseParser::new();
        assert!(p.push(b"data: last").is_empty());
        assert_eq!(p.finish().as_deref(), Some("last"));

        let mut p = SseParser::new();
        assert!(p.push(b"data: x\n").is_empty());
        assert_eq!(p.finish().as_deref(), Some("x"));
    }
}

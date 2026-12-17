//! Copying to the system clipboard through the terminal (OSC 52).
//!
//! The terminal itself puts the text on the clipboard, so this works over
//! SSH and in containers without tools like `xclip`. Terminals may ignore
//! or block the request; there is no way to tell from here.

/// The escape sequence that asks the terminal to put `text` on the
/// clipboard.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

/// The content of the last fenced code block (```` ``` ```` or `~~~`) in a
/// Markdown text, without the fences. A block that is still open at the
/// end (e.g. a stopped reply) counts too.
pub fn last_code_block(text: &str) -> Option<String> {
    let mut last = None;
    // The open fence (character and length) and the lines collected so far.
    let mut open: Option<(char, usize, Vec<&str>)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        match open.as_mut() {
            None => {
                if let Some((ch, len)) = fence(trimmed) {
                    open = Some((ch, len, Vec::new()));
                }
            }
            Some((ch, len, lines)) => {
                let closes = fence(trimmed).is_some_and(|(c, l)| c == *ch && l >= *len)
                    && trimmed.trim_start_matches(*ch).trim().is_empty();
                if closes {
                    last = Some(lines.join("\n"));
                    open = None;
                } else {
                    lines.push(line);
                }
            }
        }
    }
    if let Some((_, _, lines)) = open {
        last = Some(lines.join("\n"));
    }
    last
}

/// A line starting a fence: three or more backticks or tildes.
fn fence(line: &str) -> Option<(char, usize)> {
    let ch = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = line.chars().take_while(|c| *c == ch).count();
    (len >= 3).then_some((ch, len))
}

pub fn base64(bytes: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(CHARS[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        // Test vectors from RFC 4648.
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected, "{input:?}");
        }
        assert_eq!(base64("wörld ❯".as_bytes()), "d8O2cmxkIOKdrw==");
    }

    #[test]
    fn osc52_wraps_the_text() {
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn finds_the_last_code_block() {
        let text = "Intro\n```rust\nfn a() {}\n```\nthen\n  ~~~\n  b\n\n  c\n  ~~~\nend";
        assert_eq!(last_code_block(text).as_deref(), Some("  b\n\n  c"));
        assert_eq!(last_code_block("no code here"), None);
        assert_eq!(last_code_block("```\n```").as_deref(), Some(""));
    }

    #[test]
    fn fences_must_match_to_close() {
        // A shorter fence or one with text after it doesn't close the block.
        let text = "````md\n```js\nx\n```\n````";
        assert_eq!(last_code_block(text).as_deref(), Some("```js\nx\n```"));
        let text = "```\na\n``` not a fence\nb\n```";
        assert_eq!(
            last_code_block(text).as_deref(),
            Some("a\n``` not a fence\nb")
        );
    }

    #[test]
    fn open_block_at_the_end_counts() {
        assert_eq!(
            last_code_block("```py\nprint(1)\nprint(2").as_deref(),
            Some("print(1)\nprint(2")
        );
    }
}

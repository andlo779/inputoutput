//! Formatting Markdown replies for the terminal, one line at a time.
//!
//! Printed lines can't change once they scroll, so the reply is shown raw
//! while a line streams in and replaced by its formatted form when the line
//! is complete (see `chat::ReplyView`). This module turns complete lines
//! into styled text. It remembers whether a code block is open, and holds
//! back the rows of a table until the table is complete, so its columns can
//! be aligned.
//!
//! Supported: headings, bold, italic, strikethrough, inline code, fenced
//! code blocks (with syntax colours, see `highlight`), tables, bullet
//! lists, quotes, rules, links and backslash escapes.

use console::measure_text_width;

use crate::highlight::CodeHighlighter;

// SGR codes with their own "off" codes, so styles can nest.
const BOLD: (&str, &str) = ("\x1b[1m", "\x1b[22m");
const DIM: (&str, &str) = ("\x1b[2m", "\x1b[22m");
const ITALIC: (&str, &str) = ("\x1b[3m", "\x1b[23m");
const UNDERLINE: (&str, &str) = ("\x1b[4m", "\x1b[24m");
const STRIKE: (&str, &str) = ("\x1b[9m", "\x1b[29m");
const CODE: (&str, &str) = ("\x1b[36m", "\x1b[39m");

fn styled(style: (&str, &str), text: &str) -> String {
    format!("{}{text}{}", style.0, style.1)
}

/// What to do with a finished line.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Leave it as it is for now (a table row: the table isn't complete).
    Hold,
    /// Replace the held lines and this one by this text (lines separated
    /// by `\n`, no newline at the end).
    Show(String),
}

/// Formats the lines of one reply.
pub struct Renderer {
    /// Terminal width: wider tables are not aligned.
    width: usize,
    /// The open code fence: its character and length.
    fence: Option<(char, usize)>,
    /// Syntax colours for the open code block, if its language is known.
    code: Option<CodeHighlighter>,
    /// Lines held back: a possible table header, or a table's rows.
    held: Vec<String>,
    /// `held` is a table (its second line was the `|---|` separator).
    in_table: bool,
}

impl Renderer {
    pub fn new(width: usize) -> Self {
        Self {
            width,
            fence: None,
            code: None,
            held: Vec::new(),
            in_table: false,
        }
    }

    /// One complete line (without its newline).
    pub fn line(&mut self, line: &str) -> Step {
        if self.fence.is_none() {
            let row = is_row(line);
            if self.in_table && row {
                self.held.push(line.to_string());
                return Step::Hold;
            }
            if self.held.len() == 1 && is_separator(line) {
                self.held.push(line.to_string());
                self.in_table = true;
                return Step::Hold;
            }
            if !self.held.is_empty() {
                // The table ended (or the `|` line wasn't a table header).
                let block = self.flush();
                return Step::Show(format!("{block}\n{}", self.format(line)));
            }
            if row {
                self.held.push(line.to_string());
                return Step::Hold;
            }
        }
        Step::Show(self.format(line))
    }

    /// The reply ended; `line` is its last, unfinished line (maybe empty).
    /// Returns the text for the held lines and `line`.
    pub fn finish(&mut self, line: &str) -> String {
        let mut line = line;
        let continues = if self.in_table {
            is_row(line)
        } else {
            self.held.len() == 1 && is_separator(line)
        };
        if continues {
            self.held.push(line.to_string());
            self.in_table = true;
            line = "";
        }
        if self.held.is_empty() {
            return self.format(line);
        }
        let block = self.flush();
        if line.is_empty() {
            block
        } else {
            format!("{block}\n{}", self.format(line))
        }
    }

    /// The held lines, formatted: an aligned table, or (if it doesn't fit
    /// or isn't a table) each line on its own.
    fn flush(&mut self) -> String {
        let held = std::mem::take(&mut self.held);
        let in_table = std::mem::take(&mut self.in_table);
        if in_table && let Some(table) = table(&held, self.width) {
            return table;
        }
        held.iter()
            .map(|l| self.format(l))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// One line, formatted on its own.
    fn format(&mut self, line: &str) -> String {
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];

        if let Some((ch, len)) = self.fence {
            let closes = fence(trimmed).is_some_and(|(c, l)| c == ch && l >= len)
                && trimmed.trim_start_matches(ch).trim().is_empty();
            if closes {
                self.fence = None;
                self.code = None;
                return styled(DIM, line);
            }
            if let Some(highlighter) = self.code.as_mut() {
                match highlighter.line(line) {
                    Some(coloured) => return coloured,
                    // The grammar failed: the rest of the block is plain.
                    None => self.code = None,
                }
            }
            return styled(CODE, line);
        }
        if let Some(open) = fence(trimmed) {
            self.fence = Some(open);
            // The info string after the fence names the language.
            self.code = CodeHighlighter::new(trimmed.trim_start_matches(open.0));
            return styled(DIM, line);
        }

        // Headings: "# Title" … "###### Title".
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes)
            && let Some(title) = trimmed[hashes..].strip_prefix(' ')
        {
            let title = title.trim_end().trim_end_matches('#').trim_end();
            return format!("{indent}{}", styled(BOLD, &inline(title)));
        }

        if is_rule(trimmed) {
            return styled(DIM, &"─".repeat(40));
        }

        if let Some(quote) = trimmed.strip_prefix('>') {
            let quote = quote.strip_prefix(' ').unwrap_or(quote);
            return format!(
                "{indent}{}{}",
                styled(DIM, "│ "),
                styled(ITALIC, &inline(quote))
            );
        }

        // Bullet lists: "- item", "* item", "+ item".
        for marker in ["- ", "* ", "+ "] {
            if let Some(item) = trimmed.strip_prefix(marker) {
                // A task list keeps its box: "- [ ] todo".
                return format!("{indent}• {}", inline(item));
            }
        }

        format!("{indent}{}", inline(trimmed))
    }
}

/// A table row: starts with `|`.
fn is_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

/// The line under a table's header: `|---|:--:|--:|`.
fn is_separator(line: &str) -> bool {
    if !is_row(line) {
        return false;
    }
    let cells = cells(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim();
            let dashes = c.trim_start_matches(':').trim_end_matches(':');
            !dashes.is_empty() && dashes.chars().all(|ch| ch == '-')
        })
}

/// The cells of a table row. `\|` and `|` inside `code` don't split.
fn cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut in_code = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('|');
                chars.next();
            }
            '`' => {
                in_code = !in_code;
                cell.push(c);
            }
            '|' if !in_code => cells.push(std::mem::take(&mut cell)),
            _ => cell.push(c),
        }
    }
    // Text after the last `|` is a cell only if it isn't empty.
    if !cell.trim().is_empty() {
        cells.push(cell);
    }
    cells.iter().map(|c| c.trim().to_string()).collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

/// An aligned table from its lines (header, separator, rows), or `None` if
/// it is wider than `width`.
fn table(lines: &[String], width: usize) -> Option<String> {
    let aligns: Vec<Align> = cells(&lines[1])
        .iter()
        .map(|c| match (c.starts_with(':'), c.ends_with(':')) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        })
        .collect();
    let columns = cells(&lines[0]).len().max(1);
    let rows: Vec<Vec<String>> = std::iter::once(&lines[0])
        .chain(&lines[2..])
        .enumerate()
        .map(|(i, line)| {
            let mut row: Vec<String> = cells(line)
                .iter()
                .map(|c| {
                    if i == 0 {
                        styled(BOLD, &inline(c))
                    } else {
                        inline(c)
                    }
                })
                .collect();
            row.resize(columns, String::new());
            row
        })
        .collect();
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            rows.iter()
                .map(|r| measure_text_width(&r[c]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    // Cells, plus " │ " between them and "│ " / " │" at the sides.
    let total = widths.iter().sum::<usize>() + 3 * columns + 1;
    if total > width {
        return None;
    }
    let bar = styled(DIM, " │ ");
    let row_text = |row: &[String]| {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(c, (text, w))| {
                let pad = w - measure_text_width(text);
                match aligns.get(c).copied().unwrap_or(Align::Left) {
                    Align::Left => format!("{text}{}", " ".repeat(pad)),
                    Align::Right => format!("{}{text}", " ".repeat(pad)),
                    Align::Center => {
                        format!("{}{text}{}", " ".repeat(pad / 2), " ".repeat(pad - pad / 2))
                    }
                }
            })
            .collect();
        format!(
            "{}{}{}",
            styled(DIM, "│ "),
            cells.join(&bar),
            styled(DIM, " │")
        )
    };
    // A border line: left corner, the columns' width in "─", joints, right.
    let line = |left: &str, joint: &str, right: &str| {
        let parts: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        styled(DIM, &format!("{left}{}{right}", parts.join(joint)))
    };
    let mut out = vec![line("╭", "┬", "╮"), row_text(&rows[0]), line("├", "┼", "┤")];
    out.extend(rows[1..].iter().map(|r| row_text(r)));
    out.push(line("╰", "┴", "╯"));
    Some(out.join("\n"))
}

/// A line opening or closing a code fence: three or more backticks or tildes.
pub fn fence(line: &str) -> Option<(char, usize)> {
    let ch = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = line.chars().take_while(|c| *c == ch).count();
    (len >= 3).then_some((ch, len))
}

/// `---`, `***` or `___` (spaces allowed between).
fn is_rule(line: &str) -> bool {
    let chars: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
    chars.len() >= 3 && matches!(chars[0], '-' | '*' | '_') && chars.iter().all(|c| *c == chars[0])
}

/// Inline formatting of a piece of text.
pub fn inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let prev = i.checked_sub(1).map(|p| chars[p]);

        // \* and friends: the character itself.
        if c == '\\'
            && let Some(&next) = chars.get(i + 1)
            && next.is_ascii_punctuation()
        {
            out.push(next);
            i += 2;
            continue;
        }

        if c == '`' {
            let run = count(&chars, i, '`');
            if let Some(end) = find_run(&chars, i + run, '`', run) {
                let code: String = chars[i + run..end].iter().collect();
                // `` `x` `` keeps its inner spaces only when needed.
                let code = if code.starts_with(' ') && code.ends_with(' ') && code.trim() != "" {
                    &code[1..code.len() - 1]
                } else {
                    &code
                };
                out.push_str(&styled(CODE, code));
                i = end + run;
                continue;
            }
            // No closing run: the backticks are text.
            out.extend(&chars[i..i + run]);
            i += run;
            continue;
        }

        if c == '~'
            && chars.get(i + 1) == Some(&'~')
            && let Some((inner, next)) = delimited(&chars, i, '~', 2, false)
        {
            out.push_str(&styled(STRIKE, &inline(&inner)));
            i = next;
            continue;
        }

        if c == '*' || c == '_' {
            // `_` inside a word (snake_case) is not emphasis.
            let intraword = c == '_' && prev.is_some_and(char::is_alphanumeric);
            if !intraword {
                if chars.get(i + 1) == Some(&c)
                    && let Some((inner, next)) = delimited(&chars, i, c, 2, c == '_')
                {
                    out.push_str(&styled(BOLD, &inline(&inner)));
                    i = next;
                    continue;
                }
                if let Some((inner, next)) = delimited(&chars, i, c, 1, c == '_') {
                    out.push_str(&styled(ITALIC, &inline(&inner)));
                    i = next;
                    continue;
                }
            }
        }

        // [text](url) and ![alt](url).
        if c == '[' || (c == '!' && chars.get(i + 1) == Some(&'[')) {
            let start = if c == '!' { i + 1 } else { i };
            if let Some((label, url, next)) = link(&chars, start) {
                let label = if label.is_empty() { url.clone() } else { label };
                out.push_str(&styled(UNDERLINE, &inline(&label)));
                if label != url {
                    out.push_str(&styled(DIM, &format!(" ({url})")));
                }
                i = next;
                continue;
            }
        }

        out.push(c);
        i += 1;
    }
    out
}

/// Number of `ch` in a row starting at `i`.
fn count(chars: &[char], i: usize, ch: char) -> usize {
    chars[i..].iter().take_while(|c| **c == ch).count()
}

/// Start of the next run of exactly `len` `ch` at or after `from`.
fn find_run(chars: &[char], from: usize, ch: char, len: usize) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == ch {
            let run = count(chars, i, ch);
            if run == len {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// Text between a run of `n` × `ch` at `i` and its closing run. The
/// opening run must be followed by a non-space, the closing one preceded by
/// one. A closing run of 3 also closes (`***both***`, `*a **b***`): the
/// inner text then keeps the extra delimiters for the nested style. With
/// `word_bound`, the closing run can't be followed by a letter or digit
/// (for `_`). Returns the inner text and the index after the closing run.
fn delimited(
    chars: &[char],
    i: usize,
    ch: char,
    n: usize,
    word_bound: bool,
) -> Option<(String, usize)> {
    let start = i + n;
    if chars.get(start).is_none_or(|c| c.is_whitespace()) {
        return None;
    }
    let mut j = start + 1;
    while j < chars.len() {
        if chars[j] != ch {
            j += 1;
            continue;
        }
        let run = count(chars, j, ch);
        if run == n || run == 3 {
            let before_ok = !chars[j - 1].is_whitespace();
            let after_ok = !word_bound || chars.get(j + run).is_none_or(|c| !c.is_alphanumeric());
            if before_ok && after_ok {
                let close = j + run - n;
                return Some((chars[start..close].iter().collect(), j + run));
            }
        }
        j += run;
    }
    None
}

/// `[label](url)` starting at `i` (the `[`): label, url and the index after.
fn link(chars: &[char], i: usize) -> Option<(String, String, usize)> {
    let close = (i + 1..chars.len()).find(|&j| chars[j] == ']')?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = (close + 2..chars.len()).find(|&j| chars[j] == ')')?;
    let url: String = chars[close + 2..end].iter().collect();
    if url.is_empty() || url.contains(char::is_whitespace) {
        return None;
    }
    let label: String = chars[i + 1..close].iter().collect();
    Some((label, url, end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Readable form: styles as tags.
    fn show(s: &str) -> String {
        s.replace(BOLD.0, "<b>")
            .replace(DIM.0, "<dim>")
            .replace("\x1b[22m", "</b|dim>")
            .replace(ITALIC.0, "<i>")
            .replace(ITALIC.1, "</i>")
            .replace(UNDERLINE.0, "<u>")
            .replace(UNDERLINE.1, "</u>")
            .replace(STRIKE.0, "<s>")
            .replace(STRIKE.1, "</s>")
            .replace(CODE.0, "<c>")
            .replace(CODE.1, "</c>")
    }

    fn i(s: &str) -> String {
        show(&inline(s))
    }

    #[test]
    fn emphasis() {
        assert_eq!(i("a **b** c"), "a <b>b</b|dim> c");
        assert_eq!(i("a __b__ c"), "a <b>b</b|dim> c");
        assert_eq!(i("*it* and _it_"), "<i>it</i> and <i>it</i>");
        assert_eq!(i("***both***"), "<b><i>both</i></b|dim>");
        assert_eq!(i("**bold *and it***"), "<b>bold <i>and it</i></b|dim>");
        assert_eq!(i("~~gone~~"), "<s>gone</s>");
    }

    #[test]
    fn not_emphasis() {
        assert_eq!(i("snake_case_name"), "snake_case_name");
        assert_eq!(i("2 * 3 * 4"), "2 * 3 * 4");
        assert_eq!(i("a ** b"), "a ** b");
        assert_eq!(i("**open"), "**open");
        assert_eq!(i("\\*not\\*"), "*not*");
        assert_eq!(i("~one~"), "~one~");
    }

    #[test]
    fn code_spans() {
        assert_eq!(i("run `cargo test` now"), "run <c>cargo test</c> now");
        assert_eq!(i("``a ` b``"), "<c>a ` b</c>");
        assert_eq!(i("`` `x` ``"), "<c>`x`</c>");
        // Nothing inside code is formatted.
        assert_eq!(i("`**x**`"), "<c>**x**</c>");
        assert_eq!(i("a ` b"), "a ` b");
    }

    #[test]
    fn links() {
        assert_eq!(
            i("see [the docs](https://x.org) now"),
            "see <u>the docs</u><dim> (https://x.org)</b|dim> now"
        );
        assert_eq!(i("[https://x.org](https://x.org)"), "<u>https://x.org</u>");
        assert_eq!(i("![logo](a.png)"), "<u>logo</u><dim> (a.png)</b|dim>");
        assert_eq!(i("[not a link] (x)"), "[not a link] (x)");
        assert_eq!(i("arr[0](1)"), "arr<u>0</u><dim> (1)</b|dim>");
    }

    fn lines(text: &str) -> Vec<String> {
        let mut r = Renderer::new(80);
        text.lines()
            .map(|l| match r.line(l) {
                Step::Hold => "<hold>".to_string(),
                Step::Show(s) => show(&s),
            })
            .collect()
    }

    #[test]
    fn block_elements() {
        assert_eq!(
            lines(
                "# Title #\n### **Sub**\n#nope\n- one\n  * two\n+ three\n> quoted *it*\n---\n1. first"
            ),
            [
                "<b>Title</b|dim>",
                "<b><b>Sub</b|dim></b|dim>",
                "#nope",
                "• one",
                "  • two",
                "• three",
                "<dim>│ </b|dim><i>quoted <i>it</i></i>",
                &format!("<dim>{}</b|dim>", "─".repeat(40)),
                "1. first",
            ]
        );
    }

    #[test]
    fn code_blocks_are_left_alone() {
        assert_eq!(
            lines("```\nlet x = **y**;\n# not a heading\n```\n**after**"),
            [
                "<dim>```</b|dim>",
                "<c>let x = **y**;</c>",
                "<c># not a heading</c>",
                "<dim>```</b|dim>",
                "<b>after</b|dim>",
            ]
        );
        // A shorter fence doesn't close a longer one.
        assert_eq!(
            lines("````\n```\n````"),
            ["<dim>````</b|dim>", "<c>```</c>", "<dim>````</b|dim>"]
        );
    }

    #[test]
    fn known_languages_get_syntax_colours() {
        let out = lines("```rust\nlet x = **y**;\n```\n```nope\nlet x;\n```");
        // Highlighted: plain text plus colours, not all cyan, nothing
        // formatted as Markdown.
        assert!(out[1].starts_with("\x1b[35mlet</c>"), "{out:?}");
        assert!(!out[1].starts_with("<c>"), "{out:?}");
        assert!(out[1].contains("**y**"), "{out:?}");
        assert_eq!(out[2], "<dim>```</b|dim>");
        // Unknown language: cyan as before.
        assert_eq!(out[4], "<c>let x;</c>");
    }

    #[test]
    fn tables_are_aligned_when_complete() {
        let text = "| Name | Kind |  N |\n|:-----|:----:|--:|\n| **Rust** | sys | 1 |\n| Py | script | 22 |\nafter";
        let out = lines(text);
        assert_eq!(out[..4], ["<hold>", "<hold>", "<hold>", "<hold>"]);
        let bar = "<dim> │ </b|dim>";
        let (l, r) = ("<dim>│ </b|dim>", "<dim> │</b|dim>");
        assert_eq!(
            out[4].split('\n').collect::<Vec<_>>(),
            [
                "<dim>╭──────┬────────┬────╮</b|dim>".to_string(),
                // Centred: "Kind" and "sys" in a column 6 wide.
                format!("{l}<b>Name</b|dim>{bar} <b>Kind</b|dim> {bar}<b> N</b|dim>{r}")
                    .replace("<b> N</b|dim>", " <b>N</b|dim>"),
                "<dim>├──────┼────────┼────┤</b|dim>".to_string(),
                // Right-aligned numbers.
                format!("{l}<b>Rust</b|dim>{bar} sys  {bar} 1{r}"),
                format!("{l}Py  {bar}script{bar}22{r}"),
                "<dim>╰──────┴────────┴────╯</b|dim>".to_string(),
                "after".to_string(),
            ]
        );
    }

    #[test]
    fn table_at_the_end_of_the_reply() {
        let mut r = Renderer::new(80);
        assert_eq!(r.line("| a | b |"), Step::Hold);
        assert_eq!(r.line("|---|---|"), Step::Hold);
        // The last row arrives without a newline.
        let out = show(&r.finish("| 1 | 2 |"));
        assert_eq!(out.lines().count(), 5, "{out}");
        assert!(
            out.contains("<dim>│ </b|dim>1<dim> │ </b|dim>2<dim> │</b|dim>"),
            "{out}"
        );
        assert!(out.ends_with("╯</b|dim>"), "{out}");
        // Nothing held: just the line.
        assert_eq!(r.finish("plain"), "plain");
    }

    #[test]
    fn not_a_table_or_too_wide() {
        // A `|` line without a separator below is formatted on its own.
        let out = lines("| just **a** pipe\nnext");
        assert_eq!(out, ["<hold>", "| just <b>a</b|dim> pipe\nnext"]);
        // Wider than the terminal: each row on its own.
        let mut r = Renderer::new(10);
        r.line("| long header | x |");
        r.line("|---|---|");
        let Step::Show(out) = r.line("done") else {
            panic!()
        };
        assert_eq!(out, "| long header | x |\n|---|---|\ndone");
        // Rows inside a code block are code.
        assert_eq!(lines("```\n| a |\n```")[1], "<c>| a |</c>");
    }

    #[test]
    fn cells_split_on_unescaped_pipes() {
        assert_eq!(cells("| a | b \\| c | `x|y` |"), ["a", "b | c", "`x|y`"]);
        assert_eq!(cells("|a|b"), ["a", "b"]);
        assert!(is_separator("| --- | :-: | --: |"));
        assert!(!is_separator("| a | --- |"));
        assert!(!is_separator("---"));
    }

    #[test]
    fn rules() {
        assert!(is_rule("---"));
        assert!(is_rule("* * *"));
        assert!(is_rule("___"));
        assert!(!is_rule("--"));
        assert!(!is_rule("-*-"));
    }
}

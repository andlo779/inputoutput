//! Syntax colours for code blocks, in the terminal's own 16 colours.
//!
//! The grammars are Sublime Text's (via `syntect`), with the extra
//! languages `bat` uses (`two-face`). Instead of a theme with fixed RGB
//! colours, each kind of token gets one of the terminal's 16 colours, so the
//! result fits any light or dark terminal theme. Lines are highlighted one
//! at a time, as they arrive.

use std::sync::LazyLock;

use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color, ScopeSelectors, StyleModifier, Theme, ThemeItem, ThemeSettings,
};
use syntect::parsing::{SyntaxReference, SyntaxSet};

/// Loaded on the first code block (takes a moment), then kept.
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
static THEME: LazyLock<Theme> = LazyLock::new(terminal_theme);

/// The terminal's normal text colour.
const PLAIN: u8 = u8::MAX;

/// Token kinds (Sublime scope selectors) and their terminal colour
/// (0-15). The most specific selector wins, so `keyword.operator` beats
/// `keyword`.
const RULES: &[(&str, u8)] = &[
    ("comment, punctuation.definition.comment", 8), // bright black (grey)
    (
        "string, punctuation.definition.string, constant.other.symbol",
        2,
    ), // green
    (
        "constant.numeric, constant.language, constant.character, constant.other.color",
        3, // yellow
    ),
    ("keyword, storage, variable.language", 5), // magenta
    ("keyword.operator, punctuation, meta.brace", PLAIN),
    (
        "entity.name.function, support.function, variable.function, \
         entity.name.function.macro, support.macro, entity.name.tag",
        4, // blue
    ),
    (
        "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, \
         entity.name.trait, entity.name.interface, support.type, support.class, \
         storage.type.primitive, entity.other.inherited-class",
        6, // cyan
    ),
    (
        "entity.other.attribute-name, variable.parameter.function",
        3,
    ),
    ("markup.heading, entity.name.section, entity.name.table", 4),
    ("markup.inserted", 2),
    ("markup.deleted, invalid", 1), // red
    ("meta.diff.range, meta.diff.header", 6),
];

/// A colour that stands for terminal colour `index` (alpha 0 marks it; a
/// real theme never uses fully transparent text).
fn terminal_color(index: u8) -> Color {
    Color {
        r: index,
        g: 0,
        b: 0,
        a: if index == PLAIN { 1 } else { 0 },
    }
}

fn terminal_theme() -> Theme {
    Theme {
        settings: ThemeSettings {
            foreground: Some(terminal_color(PLAIN)),
            ..ThemeSettings::default()
        },
        scopes: RULES
            .iter()
            .map(|(selectors, index)| ThemeItem {
                scope: selectors.parse::<ScopeSelectors>().expect("valid selector"),
                style: StyleModifier {
                    foreground: Some(terminal_color(*index)),
                    background: None,
                    font_style: None,
                },
            })
            .collect(),
        ..Theme::default()
    }
}

/// The SGR colour code for a theme colour, `None` for normal text.
fn sgr(color: Color) -> Option<u8> {
    match (color.a, color.r) {
        (0, i @ 0..8) => Some(30 + i),
        (0, i @ 8..16) => Some(90 + i - 8),
        _ => None,
    }
}

/// The grammar for a code block's info string (```` ```rust ````,
/// ```` ```py title="x" ````), by name or file extension.
fn syntax_for(info: &str) -> Option<&'static SyntaxReference> {
    let lang = info
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{' | '}' | '.'))
        .find(|s| !s.is_empty())?
        .to_ascii_lowercase();
    // Names models use that aren't a grammar name or extension.
    let lang = match lang.as_str() {
        "shell" | "console" | "zsh" | "sh-session" => "bash",
        "golang" => "go",
        "c++" => "cpp",
        "jsonc" | "json5" => "json",
        "javascriptreact" => "jsx",
        "typescriptreact" => "tsx",
        other => other,
    };
    SYNTAXES.find_syntax_by_token(lang)
}

/// Colours the lines of one code block.
pub struct CodeHighlighter {
    lines: HighlightLines<'static>,
}

impl CodeHighlighter {
    /// `None` if the language is unknown (or not given).
    pub fn new(info: &str) -> Option<Self> {
        let syntax = syntax_for(info)?;
        Some(Self {
            lines: HighlightLines::new(syntax, &THEME),
        })
    }

    /// One line of code (without its newline), coloured. `None` if the
    /// grammar fails on it; the caller then stops highlighting the block.
    pub fn line(&mut self, line: &str) -> Option<String> {
        // The grammars expect each line to end with a newline.
        let with_newline = format!("{line}\n");
        let regions = self.lines.highlight_line(&with_newline, &SYNTAXES).ok()?;
        let mut out = String::new();
        for (style, text) in regions {
            let text = text.strip_suffix('\n').unwrap_or(text);
            if text.is_empty() {
                continue;
            }
            match sgr(style.foreground) {
                Some(code) => out.push_str(&format!("\x1b[{code}m{text}\x1b[39m")),
                None => out.push_str(text),
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Readable form: `{35:fn}` for "fn" in colour 35.
    fn show(s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(start) = rest.find("\x1b[") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let m = after.find('m').unwrap();
            let code = &after[..m];
            rest = &after[m + 1..];
            if code == "39" {
                out.push('}');
            } else {
                out.push_str(&format!("{{{code}:"));
            }
        }
        out.push_str(rest);
        out
    }

    fn colour(info: &str, lines: &[&str]) -> Vec<String> {
        let mut h = CodeHighlighter::new(info).expect(info);
        lines.iter().map(|l| show(&h.line(l).unwrap())).collect()
    }

    #[test]
    fn rust_tokens_get_terminal_colours() {
        let out = colour(
            "rust",
            &["fn main() {", "    let s = \"hi\"; // greet", "}"],
        );
        assert!(out[0].contains("{35:fn}"), "{out:?}");
        assert!(out[0].contains("{34:main}"), "{out:?}");
        assert!(out[1].contains("{35:let}"), "{out:?}");
        assert!(out[1].contains("{32:"), "string in green: {out:?}");
        assert!(out[1].contains("{90:"), "comment in grey: {out:?}");
        // The text itself is unchanged.
        assert_eq!(
            console::strip_ansi_codes(
                &CodeHighlighter::new("rust")
                    .unwrap()
                    .line("let x = 1;")
                    .unwrap()
            ),
            "let x = 1;"
        );
    }

    #[test]
    fn toml_table_headers_are_coloured() {
        let out = colour("toml", &["[package]", "name = \"x\""]);
        assert!(out[0].contains("{34:"), "{out:?}");
        assert!(out[1].contains("{32:"), "{out:?}");
    }

    #[test]
    fn state_carries_across_lines() {
        // The second line is inside the block comment opened on the first.
        let out = colour("c", &["/* start", "still comment */ int x;"]);
        assert!(out[1].starts_with("{90:still comment"), "{out:?}");
        assert!(
            out[1].contains("{35:int}") || out[1].contains("{36:int}"),
            "{out:?}"
        );
    }

    #[test]
    fn finds_languages_by_name_extension_and_alias() {
        for info in [
            "rust",
            "rs",
            "Python",
            "py",
            "js",
            "typescript",
            "ts",
            "toml",
            "yaml",
            "json",
            "jsonc",
            "bash",
            "sh",
            "shell",
            "zsh",
            "go",
            "golang",
            "c++",
            "dockerfile",
            "diff",
            "sql",
            "html",
            "css",
            "kotlin",
            "swift",
            "zig",
            "python title=\"x.py\"",
            "rust,ignore",
            "{.python}",
        ] {
            assert!(CodeHighlighter::new(info).is_some(), "{info}");
        }
        for info in ["", "text", "plaintext-nope", "   "] {
            assert!(CodeHighlighter::new(info).is_none(), "{info:?}");
        }
    }

    #[test]
    fn terminal_colours_map_to_sgr_codes() {
        assert_eq!(sgr(terminal_color(1)), Some(31));
        assert_eq!(sgr(terminal_color(8)), Some(90));
        assert_eq!(sgr(terminal_color(15)), Some(97));
        assert_eq!(sgr(terminal_color(PLAIN)), None);
        assert_eq!(
            sgr(Color {
                r: 200,
                g: 10,
                b: 10,
                a: 255
            }),
            None
        );
    }
}

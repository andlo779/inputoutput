//! The startup banner: a framed box with the version, the active model and
//! a short hint, followed by notices (warnings) in yellow.

use console::{Style, measure_text_width, truncate_str};
use reqwest::Url;

use crate::config::ModelConfig;

/// What the model line shows.
pub enum ModelLine<'a> {
    Active(&'a ModelConfig),
    /// The config has no models at all.
    NoModels,
    /// Models exist, but none is active (the picker follows).
    NoneSelected,
}

pub struct Banner<'a> {
    pub version: &'a str,
    pub model: ModelLine<'a>,
    /// Shown below the box, one line each.
    pub notices: Vec<String>,
}

/// Inner width of the box (between the side borders) if the content is short.
const MIN_INNER: usize = 42;
/// Width of the label column, e.g. "  model   ".
const LABEL: usize = 10;

impl Banner<'_> {
    /// The banner as text. `max_width` is the terminal width, if known;
    /// `color` turns styling on.
    pub fn render(&self, max_width: Option<usize>, color: bool) -> String {
        let s = |style: Style| style.force_styling(color);
        let dim = s(Style::new().dim());
        let bold = s(Style::new().bold());
        let accent = s(Style::new().cyan().bold());
        let yellow = s(Style::new().yellow());

        // (label, text, style) for each row.
        let mut rows: Vec<(&str, String, &Style)> = Vec::new();
        match &self.model {
            ModelLine::Active(m) => {
                rows.push(("model", m.name.clone(), &accent));
                rows.push((
                    "",
                    format!("{} · {}", m.model, short_url(&m.base_url)),
                    &dim,
                ));
            }
            ModelLine::NoModels => {
                rows.push(("model", "none yet · add one with /add-model".into(), &dim));
            }
            ModelLine::NoneSelected => rows.push(("model", "none selected".into(), &dim)),
        }
        rows.push(("help", "/help · Ctrl+D quits".into(), &dim));

        let title_plain = format!("inputoutput {}", self.version);
        let wanted = rows
            .iter()
            .map(|(_, text, _)| LABEL + measure_text_width(text) + 2)
            .chain([measure_text_width(&title_plain) + 4])
            .max()
            .unwrap_or(0)
            .max(MIN_INNER);
        // Keep the whole box (inner + 2 borders) within the terminal.
        let inner = match max_width {
            Some(w) => wanted.min(w.saturating_sub(2)).max(LABEL + 10),
            None => wanted,
        };

        let mut out = String::new();
        let title = truncate_str(&title_plain, inner.saturating_sub(4), "…");
        let (name, version) = title.split_once(' ').unwrap_or((&title, ""));
        let fill = inner.saturating_sub(3 + measure_text_width(&title));
        out.push_str(&format!(
            "{} {} {} {}\n",
            dim.apply_to("╭─"),
            bold.apply_to(name),
            dim.apply_to(version),
            dim.apply_to(format!("{}╮", "─".repeat(fill)))
        ));
        for (label, text, style) in &rows {
            let room = inner.saturating_sub(LABEL + 1);
            let text = truncate_str(text, room, "…");
            let pad = inner.saturating_sub(LABEL + measure_text_width(&text));
            out.push_str(&format!(
                "{}  {:<8}{}{}{}\n",
                dim.apply_to("│"),
                dim.apply_to(label),
                style.apply_to(text),
                " ".repeat(pad),
                dim.apply_to("│")
            ));
        }
        out.push_str(&format!(
            "{}\n",
            dim.apply_to(format!("╰{}╯", "─".repeat(inner)))
        ));
        for notice in &self.notices {
            out.push_str(&format!("{}\n", yellow.apply_to(format!("! {notice}"))));
        }
        out
    }
}

/// `https://api.openai.com/v1` → `api.openai.com`, keeping the port and any
/// path beyond a plain `/v1`. Unparsable URLs are shown as they are.
pub fn short_url(base_url: &str) -> String {
    let Ok(url) = Url::parse(base_url.trim()) else {
        return base_url.to_string();
    };
    let Some(host) = url.host_str() else {
        return base_url.to_string();
    };
    let mut out = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let path = url.path().trim_end_matches('/');
    if !path.is_empty() && path != "/v1" {
        out.push_str(path);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(name: &str, base_url: &str, id: &str) -> ModelConfig {
        ModelConfig {
            name: name.into(),
            base_url: base_url.into(),
            model: id.into(),
            api_key: None,
            api_key_env: None,
            temperature: None,
            system_prompt: None,
            share_profile: None,
            tools: None,
            context_window: None,
        }
    }

    #[test]
    fn shortens_urls() {
        assert_eq!(short_url("http://localhost:11434/v1"), "localhost:11434");
        assert_eq!(short_url("https://api.openai.com/v1/"), "api.openai.com");
        assert_eq!(
            short_url("https://openrouter.ai/api/v1"),
            "openrouter.ai/api/v1"
        );
        assert_eq!(short_url("http://10.0.0.5:8080"), "10.0.0.5:8080");
        assert_eq!(short_url("not a url"), "not a url");
    }

    #[test]
    fn renders_the_box() {
        let m = model("local", "http://localhost:11434/v1", "llama3.1");
        let banner = Banner {
            version: "0.2.0",
            model: ModelLine::Active(&m),
            notices: vec![],
        };
        let expected = "\
╭─ inputoutput 0.2.0 ──────────────────────╮
│  model   local                           │
│          llama3.1 · localhost:11434      │
│  help    /help · Ctrl+D quits            │
╰──────────────────────────────────────────╯
";
        assert_eq!(banner.render(Some(120), false), expected);
        assert_eq!(banner.render(None, false), expected);
    }

    #[test]
    fn grows_for_long_content_and_shows_notices() {
        let m = model(
            "cloud",
            "https://example.com/some/long/path/v1",
            "a-very-long-model-id",
        );
        let banner = Banner {
            version: "0.2.0",
            model: ModelLine::Active(&m),
            notices: vec!["OPENAI_API_KEY is not set".into()],
        };
        let text = banner.render(None, false);
        let widths: Vec<usize> = text.lines().take(5).map(measure_text_width).collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{text}");
        assert!(widths[0] > MIN_INNER + 2, "{text}");
        assert!(text.contains("a-very-long-model-id · example.com/some/long/path/v1"));
        assert!(text.ends_with("╯\n! OPENAI_API_KEY is not set\n"), "{text}");
    }

    #[test]
    fn fits_a_narrow_terminal() {
        let m = model(
            "local",
            "http://localhost:11434/v1",
            "llama3.1:70b-instruct-q4_K_M",
        );
        let banner = Banner {
            version: "0.2.0",
            model: ModelLine::Active(&m),
            notices: vec![],
        };
        let text = banner.render(Some(30), false);
        for line in text.lines() {
            assert_eq!(measure_text_width(line), 30, "{text}");
        }
        assert!(text.contains('…'), "{text}");
    }

    #[test]
    fn model_line_without_an_active_model() {
        for (line, expected) in [
            (ModelLine::NoModels, "none yet · add one with /add-model"),
            (ModelLine::NoneSelected, "none selected"),
        ] {
            let banner = Banner {
                version: "0.2.0",
                model: line,
                notices: vec![],
            };
            assert!(banner.render(None, false).contains(expected));
        }
    }

    #[test]
    fn color_only_when_asked() {
        let banner = Banner {
            version: "0.2.0",
            model: ModelLine::NoModels,
            notices: vec!["note".into()],
        };
        assert!(!banner.render(None, false).contains('\x1b'));
        let colored = banner.render(None, true);
        assert!(colored.contains('\x1b'));
        // Same layout once the colour codes are removed.
        assert_eq!(
            console::strip_ansi_codes(&colored),
            banner.render(None, false)
        );
    }
}

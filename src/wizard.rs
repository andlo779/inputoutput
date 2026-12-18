//! Interactive wizard for adding and editing model connections.
//!
//! The questions are asked through the [`Ui`] trait so the logic can be
//! tested with scripted answers; [`TerminalUi`] is the real implementation.
//! Every prompt can be cancelled (Ctrl+C, or Esc in lists); nothing is
//! saved then.

use std::io;

use console::{Key, Term};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Input, Select};

use crate::client;
use crate::config::{ModelConfig, Profile, Units};

/// `Ok(None)` means the user cancelled.
pub type Answer<T> = io::Result<Option<T>>;

pub trait Ui {
    /// Free text. `initial` is pre-filled and editable.
    fn text(&mut self, prompt: &str, initial: &str) -> Answer<String>;
    /// Hidden input (API keys).
    fn secret(&mut self, prompt: &str) -> Answer<String>;
    fn select(&mut self, prompt: &str, items: &[String], default: usize) -> Answer<usize>;
    fn confirm(&mut self, prompt: &str, default: bool) -> Answer<bool>;
    /// Print an informational line.
    fn note(&mut self, text: &str);
}

/// Default base URL offered for a new model (a local Ollama server).
pub const DEFAULT_BASE_URL: &str = "http://localhost:11434/v1";
const DEFAULT_KEY_VAR: &str = "OPENAI_API_KEY";

/// Ask for all fields of a model entry. `existing` pre-fills the answers
/// (edit mode); `taken` are the names already used by *other* entries.
/// Returns `None` if the user cancelled or chose not to save.
/// Asks the server which model IDs it offers, for the model being set up
/// (base URL and key settings are filled in). `Err` = no list, with a reason.
pub type ListModels<'a> = dyn FnMut(&ModelConfig) -> Result<Vec<String>, String> + 'a;

/// Last entry of the model list: type the ID by hand instead.
const TYPE_MODEL_ID: &str = "Type a model ID…";

#[cfg(test)]
pub fn ask_model(
    ui: &mut dyn Ui,
    existing: Option<&ModelConfig>,
    taken: &[&str],
    list_models: &mut ListModels,
) -> Answer<ModelConfig> {
    ask_model_sharing(ui, existing, taken, list_models, false)
}

/// Like `ask_model`; `ask_share`: also ask whether the model gets the
/// user's profile (only when there is one).
pub fn ask_model_sharing(
    ui: &mut dyn Ui,
    existing: Option<&ModelConfig>,
    taken: &[&str],
    list_models: &mut ListModels,
    ask_share: bool,
) -> Answer<ModelConfig> {
    let editing = existing.is_some();
    let mut m = existing.cloned().unwrap_or_else(|| ModelConfig {
        name: String::new(),
        base_url: DEFAULT_BASE_URL.into(),
        model: String::new(),
        api_key: None,
        api_key_env: None,
        temperature: None,
        system_prompt: None,
        share_profile: None,
        tools: None,
        context_window: None,
    });

    // Name
    let Some(name) = ask_valid(ui, "Name (shown in the prompt)", &m.name, |v| {
        if v.is_empty() {
            Err("the name must not be empty".into())
        } else if taken.contains(&v) {
            Err(format!("a model named \"{v}\" already exists"))
        } else {
            Ok(())
        }
    })?
    else {
        return Ok(None);
    };
    m.name = name;

    // Base URL
    if !editing {
        ui.note("Base URL examples: http://localhost:11434/v1 (Ollama), https://api.openai.com/v1");
    }
    let Some(url) = ask_valid(ui, "Base URL", &m.base_url, |v| {
        client::endpoint(v).map(|_| ()).map_err(|e| e.to_string())
    })?
    else {
        return Ok(None);
    };
    m.base_url = url;

    // API key (before the model ID: listing models may need it)
    if !ask_api_key(ui, &mut m, editing)? {
        return Ok(None);
    }

    // Model ID
    if !ask_model_id(ui, &mut m, list_models)? {
        return Ok(None);
    }

    // Temperature
    let current = m.temperature.map(|t| t.to_string()).unwrap_or_default();
    let Some(temp) = ask_valid(
        ui,
        "Temperature 0–2 (empty = server default)",
        &current,
        |v| parse_temperature(v).map(|_| ()),
    )?
    else {
        return Ok(None);
    };
    m.temperature = parse_temperature(&temp).expect("validated");

    // Instructions (`system_prompt`)
    if !ask_system_prompt(ui, &mut m)? {
        return Ok(None);
    }

    // Profile
    if ask_share {
        let Some(share) = ui.confirm(
            "Share your profile (name, language, …) with this model?",
            m.shares_profile(),
        )?
        else {
            return Ok(None);
        };
        m.share_profile = (!share).then_some(false);
    }

    ui.note("");
    for line in summary(&m) {
        ui.note(&line);
    }
    if ask_share {
        let shared = if m.shares_profile() {
            "shared"
        } else {
            "not shared"
        };
        ui.note(&format!("  Profile:       {shared}"));
    }
    match ui.confirm("Save this model?", true)? {
        Some(true) => Ok(Some(m)),
        _ => Ok(None),
    }
}

/// The answer to "set up a profile?" at startup.
#[derive(Debug, PartialEq, Eq)]
pub enum ProfileOffer {
    Yes,
    NotNow,
    Never,
}

/// Ask once at startup whether to set up a profile.
pub fn offer_profile(ui: &mut dyn Ui) -> Answer<ProfileOffer> {
    ui.note(
        "Models answer better when they know a little about you, like your \
         language, units and where you live (e.g. for holidays and formats).",
    );
    let items = [
        "Yes, set up a profile".to_string(),
        "Not now".to_string(),
        "No, and don't ask again".to_string(),
    ];
    Ok(ui
        .select("Set up a short profile?", &items, 0)?
        .map(|i| match i {
            0 => ProfileOffer::Yes,
            1 => ProfileOffer::NotNow,
            _ => ProfileOffer::Never,
        }))
}

/// The profile questions, pre-filled with `existing`. Every answer may be
/// empty.
pub fn ask_profile(ui: &mut dyn Ui, existing: Option<&Profile>) -> Answer<Profile> {
    let old = existing.cloned().unwrap_or_default();
    ui.note(
        "Everything is optional: leave a field empty to skip it. Only what you \
         fill in is sent, and only to models that share your profile.",
    );
    let mut text = |prompt: &str, current: &Option<String>| -> Answer<Option<String>> {
        let answer = ui.text(prompt, current.as_deref().unwrap_or(""))?;
        Ok(answer.map(|a| Some(a.trim().to_string()).filter(|a| !a.is_empty())))
    };
    let Some(name) = text("Your name", &old.name)? else {
        return Ok(None);
    };
    let Some(language) = text(
        "Language for answers (empty = the language you write in)",
        &old.language,
    )?
    else {
        return Ok(None);
    };
    let Some(region) = text("Where you live (country or region)", &old.region)? else {
        return Ok(None);
    };
    let mut items: Vec<String> = Units::ALL
        .iter()
        .map(|u| capitalized(u.describe()))
        .collect();
    items.push("No preference".into());
    let default = old
        .units
        .and_then(|u| Units::ALL.iter().position(|x| *x == u))
        .unwrap_or(0);
    let Some(i) = ui.select("Units", &items, default)? else {
        return Ok(None);
    };
    let units = Units::ALL.get(i).copied();
    let mut text = |prompt: &str, current: &Option<String>| -> Answer<Option<String>> {
        let answer = ui.text(prompt, current.as_deref().unwrap_or(""))?;
        Ok(answer.map(|a| Some(a.trim().to_string()).filter(|a| !a.is_empty())))
    };
    let Some(about) = text(
        "Anything else models should know (e.g. holidays, date format, your work)",
        &old.about,
    )?
    else {
        return Ok(None);
    };
    let profile = Profile {
        name,
        language,
        units,
        region,
        about,
    };

    ui.note("");
    let shown = |v: &Option<String>| v.clone().unwrap_or_else(|| "–".into());
    ui.note(&format!("  Name:      {}", shown(&profile.name)));
    ui.note(&format!("  Language:  {}", shown(&profile.language)));
    ui.note(&format!("  Lives in:  {}", shown(&profile.region)));
    ui.note(&format!(
        "  Units:     {}",
        profile.units.map_or("–", Units::describe)
    ));
    ui.note(&format!("  Other:     {}", shown(&profile.about)));
    match ui.confirm("Save this profile?", true)? {
        Some(true) => Ok(Some(profile)),
        _ => Ok(None),
    }
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Pick the model ID from the server's list, or type it. `false` = cancelled.
fn ask_model_id(
    ui: &mut dyn Ui,
    m: &mut ModelConfig,
    list_models: &mut ListModels,
) -> io::Result<bool> {
    ui.note("Asking the server for its models…");
    match list_models(m) {
        Ok(ids) if !ids.is_empty() => {
            let mut items = ids.clone();
            items.push(TYPE_MODEL_ID.into());
            // A current ID the server doesn't list is offered for typing.
            let default = match ids.iter().position(|id| *id == m.model) {
                Some(i) => i,
                None if !m.model.is_empty() => ids.len(),
                None => 0,
            };
            let Some(i) = ui.select("Model ID", &items, default)? else {
                return Ok(false);
            };
            if let Some(id) = ids.get(i) {
                m.model = id.clone();
                return Ok(true);
            }
        }
        Ok(_) => ui.note("The server lists no models; type the ID."),
        Err(reason) => ui.note(&format!(
            "Could not get the model list ({reason}); type the ID."
        )),
    }
    let Some(model) = ask_valid(ui, "Model ID (as the server expects it)", &m.model, |v| {
        if v.is_empty() {
            Err("the model ID must not be empty".into())
        } else {
            Ok(())
        }
    })?
    else {
        return Ok(false);
    };
    m.model = model;
    Ok(true)
}

/// Ask until `check` accepts the (trimmed) answer.
fn ask_valid(
    ui: &mut dyn Ui,
    prompt: &str,
    initial: &str,
    check: impl Fn(&str) -> Result<(), String>,
) -> Answer<String> {
    let mut initial = initial.to_string();
    loop {
        let Some(answer) = ui.text(prompt, &initial)? else {
            return Ok(None);
        };
        let answer = answer.trim().to_string();
        match check(&answer) {
            Ok(()) => return Ok(Some(answer)),
            Err(problem) => {
                ui.note(&format!("  ✗ {problem}"));
                initial = answer;
            }
        }
    }
}

fn parse_temperature(v: &str) -> Result<Option<f32>, String> {
    if v.is_empty() {
        return Ok(None);
    }
    match v.replace(',', ".").parse::<f32>() {
        Ok(t) if (0.0..=2.0).contains(&t) => Ok(Some(t)),
        _ => Err("enter a number between 0 and 2, or leave it empty".into()),
    }
}

/// Returns `false` if cancelled.
fn ask_api_key(ui: &mut dyn Ui, m: &mut ModelConfig, editing: bool) -> io::Result<bool> {
    const ENV: &str = "Read it from an environment variable";
    const STORE: &str = "Store it in the config file";
    const NONE: &str = "No API key (e.g. a local server)";

    let mut items = Vec::new();
    if editing {
        items.push(format!("Keep current ({})", key_description(m)));
    }
    items.extend([ENV, STORE, NONE].map(String::from));

    let Some(choice) = ui.select("API key", &items, 0)? else {
        return Ok(false);
    };
    match items[choice].as_str() {
        ENV => {
            let initial = m.api_key_env.as_deref().unwrap_or(DEFAULT_KEY_VAR);
            let Some(var) = ask_valid(ui, "Environment variable name", initial, |v| {
                if is_env_var_name(v) {
                    Ok(())
                } else {
                    Err("use letters, digits and _ only, not starting with a digit".into())
                }
            })?
            else {
                return Ok(false);
            };
            if std::env::var_os(&var).is_none() {
                ui.note(&format!("  Note: {var} is not set right now."));
            }
            m.api_key_env = Some(var);
            m.api_key = None;
        }
        STORE => loop {
            let Some(key) = ui.secret("API key (hidden)")? else {
                return Ok(false);
            };
            let key = key.trim().to_string();
            if key.is_empty() {
                ui.note("  ✗ the key must not be empty");
                continue;
            }
            ui.note("  The key is stored as plain text in the config file (readable only by you).");
            m.api_key = Some(key);
            m.api_key_env = None;
            break;
        },
        NONE => {
            m.api_key = None;
            m.api_key_env = None;
        }
        _ => {} // keep current
    }
    Ok(true)
}

/// Returns `false` if cancelled.
fn ask_system_prompt(ui: &mut dyn Ui, m: &mut ModelConfig) -> io::Result<bool> {
    let current = m.system_prompt.clone().unwrap_or_default();
    if current.contains('\n') {
        // Multi-line instructions can't be edited in a one-line field.
        let items = [
            "Keep the current multi-line instructions".to_string(),
            "Replace it".to_string(),
            "Remove it".to_string(),
        ];
        match ui.select("Instructions", &items, 0)? {
            None => return Ok(false),
            Some(0) => return Ok(true),
            Some(2) => {
                m.system_prompt = None;
                return Ok(true);
            }
            Some(_) => {}
        }
    }
    let initial = if current.contains('\n') { "" } else { &current };
    let Some(prompt) = ui.text("Instructions for the model (empty = none)", initial)? else {
        return Ok(false);
    };
    let prompt = prompt.trim();
    m.system_prompt = (!prompt.is_empty()).then(|| prompt.to_string());
    Ok(true)
}

fn is_env_var_name(v: &str) -> bool {
    let mut chars = v.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// How the API key is provided, without revealing it.
pub fn key_description(m: &ModelConfig) -> String {
    match (&m.api_key, &m.api_key_env) {
        (Some(k), _) if !k.is_empty() => "stored in the config file".into(),
        (_, Some(v)) if !v.is_empty() => {
            let state = if std::env::var_os(v).is_some() {
                "set"
            } else {
                "not set"
            };
            format!("environment variable {v}, currently {state}")
        }
        _ => "none".into(),
    }
}

/// Lines describing a model entry; never includes the key itself.
pub fn summary(m: &ModelConfig) -> Vec<String> {
    let temperature = m
        .temperature
        .map(|t| t.to_string())
        .unwrap_or_else(|| "server default".into());
    let system = match m.system_prompt.as_deref() {
        None => "none".to_string(),
        Some(s) => {
            let first = s.lines().next().unwrap_or("");
            let short: String = first.chars().take(60).collect();
            if short.len() < s.len() {
                format!("{short}…")
            } else {
                short
            }
        }
    };
    vec![
        format!("  Name:          {}", m.name),
        format!("  Base URL:      {}", m.base_url),
        format!("  Model ID:      {}", m.model),
        format!("  API key:       {}", key_description(m)),
        format!("  Temperature:   {temperature}"),
        format!("  Instructions:  {system}"),
    ]
}

/// The real terminal UI (dialoguer). Ctrl+C in any prompt cancels it; the
/// caller must make sure the app's Ctrl+C handler does not quit meanwhile.
pub struct TerminalUi {
    theme: ColorfulTheme,
    term: Term,
}

impl TerminalUi {
    pub fn new() -> Self {
        Self {
            theme: ColorfulTheme::default(),
            term: Term::stderr(),
        }
    }
}

/// dialoguer reports Ctrl+C as an `Interrupted` I/O error.
fn cancelled<T>(r: dialoguer::Result<T>) -> Answer<T> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(dialoguer::Error::IO(e)) if e.kind() == io::ErrorKind::Interrupted => Ok(None),
        Err(dialoguer::Error::IO(e)) => Err(e),
    }
}

impl Ui for TerminalUi {
    fn text(&mut self, prompt: &str, initial: &str) -> Answer<String> {
        cancelled(
            Input::<String>::with_theme(&self.theme)
                .with_prompt(prompt)
                .with_initial_text(initial)
                .allow_empty(true)
                .interact_text_on(&self.term),
        )
    }

    fn secret(&mut self, prompt: &str) -> Answer<String> {
        // Own loop instead of dialoguer::Password: that one reads a cooked
        // line, where Ctrl+C would neither cancel nor return.
        let term = &self.term;
        term.write_str(&format!("{prompt}: "))?;
        let mut key = String::new();
        loop {
            match term.read_key() {
                Ok(Key::Enter) => {
                    term.write_line("")?;
                    return Ok(Some(key));
                }
                Ok(Key::Escape) => {
                    term.write_line("")?;
                    return Ok(None);
                }
                Ok(Key::Backspace) => {
                    if key.pop().is_some() {
                        term.clear_chars(1)?;
                    }
                }
                Ok(Key::Char(c)) if !c.is_control() => {
                    key.push(c);
                    term.write_str("*")?;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    term.write_line("")?;
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn select(&mut self, prompt: &str, items: &[String], default: usize) -> Answer<usize> {
        Ok(cancelled(
            Select::with_theme(&self.theme)
                .with_prompt(prompt)
                .items(items)
                .default(default)
                .interact_on_opt(&self.term),
        )?
        .flatten())
    }

    fn confirm(&mut self, prompt: &str, default: bool) -> Answer<bool> {
        Ok(cancelled(
            Confirm::with_theme(&self.theme)
                .with_prompt(prompt)
                .default(default)
                .interact_on_opt(&self.term),
        )?
        .flatten())
    }

    fn note(&mut self, text: &str) {
        let _ = self.term.write_line(text);
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::collections::VecDeque;

    /// A scripted answer; `Cancel` simulates Esc/Ctrl+C.
    #[derive(Debug, Clone)]
    pub enum A {
        Text(&'static str),
        Pick(usize),
        Yes,
        No,
        Cancel,
    }

    /// Plays back answers in order and records prompts and notes.
    #[derive(Default)]
    pub struct ScriptedUi {
        pub answers: VecDeque<A>,
        pub log: Vec<String>,
    }

    impl ScriptedUi {
        pub fn new(answers: impl IntoIterator<Item = A>) -> Self {
            Self {
                answers: answers.into_iter().collect(),
                log: Vec::new(),
            }
        }

        fn next(&mut self, what: &str) -> A {
            self.answers
                .pop_front()
                .unwrap_or_else(|| panic!("no scripted answer for {what}; log: {:#?}", self.log))
        }
    }

    impl Ui for ScriptedUi {
        fn text(&mut self, prompt: &str, initial: &str) -> Answer<String> {
            self.log.push(format!("text {prompt} [{initial}]"));
            match self.next(prompt) {
                A::Text(t) => Ok(Some(t.to_string())),
                A::Cancel => Ok(None),
                other => panic!("{prompt}: expected text, got {other:?}"),
            }
        }

        fn secret(&mut self, prompt: &str) -> Answer<String> {
            self.log.push(format!("secret {prompt}"));
            self.text(prompt, "")
        }

        fn select(&mut self, prompt: &str, items: &[String], default: usize) -> Answer<usize> {
            self.log
                .push(format!("select {prompt} {items:?} default={default}"));
            match self.next(prompt) {
                A::Pick(i) => {
                    assert!(i < items.len(), "{prompt}: pick {i} of {items:?}");
                    Ok(Some(i))
                }
                A::Cancel => Ok(None),
                other => panic!("{prompt}: expected pick, got {other:?}"),
            }
        }

        fn confirm(&mut self, prompt: &str, default: bool) -> Answer<bool> {
            self.log.push(format!("confirm {prompt} default={default}"));
            match self.next(prompt) {
                A::Yes => Ok(Some(true)),
                A::No => Ok(Some(false)),
                A::Cancel => Ok(None),
                other => panic!("{prompt}: expected yes/no, got {other:?}"),
            }
        }

        fn note(&mut self, text: &str) {
            self.log.push(format!("note {text}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{A, ScriptedUi};
    use super::*;

    fn no_list(_: &ModelConfig) -> Result<Vec<String>, String> {
        Err("not supported".into())
    }

    #[test]
    fn profile_questions() {
        let mut ui = ScriptedUi::new([
            A::Text("Alex"),
            A::Text(""),
            A::Text(" Sweden "),
            A::Pick(0),
            A::Text("We celebrate Christmas on 24 December."),
            A::Yes,
        ]);
        let p = ask_profile(&mut ui, None).unwrap().unwrap();
        assert_eq!(p.name.as_deref(), Some("Alex"));
        assert_eq!(p.language, None, "empty = left out");
        assert_eq!(p.region.as_deref(), Some("Sweden"));
        assert_eq!(p.units, Some(Units::Metric));
        assert!(
            ui.log.iter().any(|l| l.contains("Name:      Alex")),
            "{:?}",
            ui.log
        );

        // Changing it: pre-filled; "No preference" removes the units.
        let mut ui = ScriptedUi::new([
            A::Text("Alex"),
            A::Text("Swedish"),
            A::Text("Sweden"),
            A::Pick(3),
            A::Text(""),
            A::Yes,
        ]);
        let changed = ask_profile(&mut ui, Some(&p)).unwrap().unwrap();
        assert!(
            ui.log.contains(&"text Your name [Alex]".to_string()),
            "{:?}",
            ui.log
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l.starts_with("select Units") && l.ends_with("default=0"))
        );
        assert_eq!(changed.units, None);
        assert_eq!(changed.language.as_deref(), Some("Swedish"));
        assert_eq!(changed.about, None);

        // Ctrl+C or "no" saves nothing.
        let mut ui = ScriptedUi::new([A::Cancel]);
        assert_eq!(ask_profile(&mut ui, None).unwrap(), None);
    }

    #[test]
    fn startup_offer_choices() {
        for (pick, want) in [
            (0, ProfileOffer::Yes),
            (1, ProfileOffer::NotNow),
            (2, ProfileOffer::Never),
        ] {
            let mut ui = ScriptedUi::new([A::Pick(pick)]);
            assert_eq!(offer_profile(&mut ui).unwrap(), Some(want));
        }
    }

    #[test]
    fn model_wizard_asks_about_sharing_only_with_a_profile() {
        let mut no_list = |_: &ModelConfig| Err("none".to_string());
        let answers = || {
            vec![
                A::Text("x"),
                A::Text("http://h/v1"),
                A::Pick(2), // no API key
                A::Text("m"),
                A::Text(""),
                A::Text(""),
            ]
        };
        let mut with = answers();
        with.extend([A::No, A::Yes]);
        let mut ui = ScriptedUi::new(with);
        let m = ask_model_sharing(&mut ui, None, &[], &mut no_list, true)
            .unwrap()
            .unwrap();
        assert_eq!(m.share_profile, Some(false));
        assert!(
            ui.log
                .iter()
                .any(|l| l.contains("Profile:       not shared")),
            "{:?}",
            ui.log
        );

        let mut without = answers();
        without.push(A::Yes);
        let mut ui = ScriptedUi::new(without);
        let m = ask_model_sharing(&mut ui, None, &[], &mut no_list, false)
            .unwrap()
            .unwrap();
        assert_eq!(m.share_profile, None);
        assert!(!ui.log.iter().any(|l| l.contains("Share your profile")));
    }

    fn existing() -> ModelConfig {
        ModelConfig {
            name: "old".into(),
            base_url: "http://h/v1".into(),
            model: "m".into(),
            api_key: Some("sk-secret-value".into()),
            api_key_env: None,
            temperature: Some(0.5),
            system_prompt: Some("Be kind.".into()),
            share_profile: None,
            tools: None,
            context_window: None,
        }
    }

    #[test]
    fn adds_a_local_model_without_key() {
        let mut ui = ScriptedUi::new([
            A::Text("local"),
            A::Text("http://localhost:11434/v1"),
            A::Pick(2), // no API key
            A::Text("llama3.1"),
            A::Text(""),
            A::Text(""),
            A::Yes,
        ]);
        let m = ask_model(&mut ui, None, &["other"], &mut no_list)
            .unwrap()
            .unwrap();
        assert_eq!(
            m,
            ModelConfig {
                name: "local".into(),
                base_url: "http://localhost:11434/v1".into(),
                model: "llama3.1".into(),
                api_key: None,
                api_key_env: None,
                temperature: None,
                system_prompt: None,
                share_profile: None,
                tools: None,
                context_window: None,
            }
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l == "text Base URL [http://localhost:11434/v1]")
        );
    }

    #[test]
    fn re_asks_until_answers_are_valid() {
        let mut ui = ScriptedUi::new([
            A::Text(""),
            A::Text("other"), // taken
            A::Text("  new  "),
            A::Text("localhost:11434"), // no scheme
            A::Text("http://localhost:11434/v1"),
            A::Pick(0), // env var
            A::Text("1BAD"),
            A::Text("MY_KEY"),
            A::Text(""),
            A::Text("m"),
            A::Text("3"),
            A::Text("0,7"),
            A::Text("  Be brief.  "),
            A::Yes,
        ]);
        let m = ask_model(&mut ui, None, &["other"], &mut no_list)
            .unwrap()
            .unwrap();
        assert_eq!(m.name, "new");
        assert_eq!(m.api_key_env.as_deref(), Some("MY_KEY"));
        assert_eq!(m.temperature, Some(0.7));
        assert_eq!(m.system_prompt.as_deref(), Some("Be brief."));
        let errors = ui.log.iter().filter(|l| l.starts_with("note   ✗")).count();
        assert_eq!(errors, 6, "{:#?}", ui.log);
        // The rejected value is offered again for correction.
        assert!(
            ui.log
                .iter()
                .any(|l| l == "text Base URL [localhost:11434]")
        );
    }

    #[test]
    fn stores_key_without_ever_showing_it() {
        let mut ui = ScriptedUi::new([
            A::Text("cloud"),
            A::Text("https://api.example.com/v1"),
            A::Pick(1), // store in config
            A::Text(""),
            A::Text("sk-very-secret"),
            A::Text("gpt"),
            A::Text(""),
            A::Text(""),
            A::Yes,
        ]);
        let m = ask_model(&mut ui, None, &[], &mut no_list)
            .unwrap()
            .unwrap();
        assert_eq!(m.api_key.as_deref(), Some("sk-very-secret"));
        assert_eq!(m.api_key_env, None);
        assert!(
            ui.log.iter().all(|l| !l.contains("sk-very-secret")),
            "{:#?}",
            ui.log
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l.contains("API key:       stored in the config file"))
        );
    }

    #[test]
    fn edit_prefills_and_keeps_unchanged_values() {
        let mut ui = ScriptedUi::new([
            A::Text("old"),
            A::Text("http://h/v1"),
            A::Pick(0), // keep current key
            A::Text("m2"),
            A::Text("0.5"),
            A::Text("Be kind."),
            A::Yes,
        ]);
        let m = ask_model(&mut ui, Some(&existing()), &["x"], &mut no_list)
            .unwrap()
            .unwrap();
        assert_eq!(
            m,
            ModelConfig {
                model: "m2".into(),
                ..existing()
            }
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l == "text Name (shown in the prompt) [old]")
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l == "text Instructions for the model (empty = none) [Be kind.]")
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l.contains("Keep current (stored in the config file)"))
        );
        assert!(ui.log.iter().all(|l| !l.contains("sk-secret-value")));
    }

    #[test]
    fn edit_can_switch_key_source_and_clear_fields() {
        let mut ui = ScriptedUi::new([
            A::Text("old"),
            A::Text("http://h/v1"),
            A::Pick(3), // no key
            A::Text("m"),
            A::Text(""),
            A::Text(""),
            A::Yes,
        ]);
        let m = ask_model(&mut ui, Some(&existing()), &[], &mut no_list)
            .unwrap()
            .unwrap();
        assert_eq!(
            (m.api_key, m.temperature, m.system_prompt),
            (None, None, None)
        );
    }

    #[test]
    fn multi_line_system_prompt_can_be_kept() {
        let mut old = existing();
        old.system_prompt = Some("line 1\nline 2".into());
        let mut ui = ScriptedUi::new([
            A::Text("old"),
            A::Text("http://h/v1"),
            A::Pick(0),
            A::Text("m"),
            A::Text("0.5"),
            A::Pick(0), // keep multi-line prompt
            A::Yes,
        ]);
        let m = ask_model(&mut ui, Some(&old), &[], &mut no_list)
            .unwrap()
            .unwrap();
        assert_eq!(m.system_prompt.as_deref(), Some("line 1\nline 2"));
    }

    #[test]
    fn cancel_or_decline_returns_none() {
        for script in [
            vec![A::Cancel],
            vec![A::Text("a"), A::Cancel],
            vec![A::Text("a"), A::Text("http://h/v1"), A::Cancel],
            vec![
                A::Text("a"),
                A::Text("http://h/v1"),
                A::Pick(1),
                A::Cancel, // secret
            ],
            vec![
                A::Text("a"),
                A::Text("http://h/v1"),
                A::Pick(2),
                A::Cancel, // model ID
            ],
            vec![
                A::Text("a"),
                A::Text("http://h/v1"),
                A::Pick(2),
                A::Text("m"),
                A::Text(""),
                A::Text(""),
                A::No, // don't save
            ],
        ] {
            let mut ui = ScriptedUi::new(script.clone());
            assert_eq!(
                ask_model(&mut ui, None, &[], &mut no_list).unwrap(),
                None,
                "{script:?}"
            );
        }
    }

    fn ids(list: &[&str]) -> impl FnMut(&ModelConfig) -> Result<Vec<String>, String> {
        let list: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        move |_| Ok(list.clone())
    }

    #[test]
    fn picks_model_id_from_the_server_list() {
        let mut seen = Vec::new();
        let mut list = |m: &ModelConfig| {
            seen.push((m.base_url.clone(), m.api_key_env.clone()));
            Ok(vec!["gemma3".to_string(), "llama3.1".to_string()])
        };
        let mut ui = ScriptedUi::new([
            A::Text("local"),
            A::Text("http://h/v1"),
            A::Pick(0), // env var
            A::Text("MY_KEY"),
            A::Pick(1), // llama3.1
            A::Text(""),
            A::Text(""),
            A::Yes,
        ]);
        let m = ask_model(&mut ui, None, &[], &mut list).unwrap().unwrap();
        assert_eq!(m.model, "llama3.1");
        // The lister sees the URL and key settings given so far.
        assert_eq!(
            seen,
            [("http://h/v1".to_string(), Some("MY_KEY".to_string()))]
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l
                    == r#"select Model ID ["gemma3", "llama3.1", "Type a model ID…"] default=0"#),
            "{:#?}",
            ui.log
        );
    }

    #[test]
    fn can_type_an_id_the_server_does_not_list() {
        let mut ui = ScriptedUi::new([
            A::Text("old"),
            A::Text("http://h/v1"),
            A::Pick(0), // keep key
            A::Pick(2), // "Type a model ID…" (pre-selected: "m" isn't listed)
            A::Text("m-custom"),
            A::Text("0.5"),
            A::Text("Be kind."),
            A::Yes,
        ]);
        let m = ask_model(&mut ui, Some(&existing()), &[], &mut ids(&["a", "b"]))
            .unwrap()
            .unwrap();
        assert_eq!(m.model, "m-custom");
        assert!(
            ui.log.iter().any(|l| l.ends_with("default=2")),
            "{:#?}",
            ui.log
        );
        assert!(
            ui.log
                .iter()
                .any(|l| l == "text Model ID (as the server expects it) [m]")
        );
    }

    #[test]
    fn current_id_is_preselected_and_list_can_be_cancelled() {
        let mut ui = ScriptedUi::new([
            A::Text("old"),
            A::Text("http://h/v1"),
            A::Pick(0),
            A::Cancel, // the model list
        ]);
        let answer = ask_model(&mut ui, Some(&existing()), &[], &mut ids(&["a", "m"])).unwrap();
        assert_eq!(answer, None);
        assert!(
            ui.log.iter().any(|l| l.ends_with("default=1")),
            "{:#?}",
            ui.log
        );
    }

    #[test]
    fn explains_why_there_is_no_list() {
        for (list, note) in [
            (vec![], "note The server lists no models; type the ID."),
            (
                vec!["unused"],
                "note Could not get the model list (not supported); type the ID.",
            ),
        ] {
            let mut ui = ScriptedUi::new([
                A::Text("a"),
                A::Text("http://h/v1"),
                A::Pick(2),
                A::Text("m"),
                A::Text(""),
                A::Text(""),
                A::Yes,
            ]);
            let m = if list.is_empty() {
                ask_model(&mut ui, None, &[], &mut ids(&[]))
            } else {
                ask_model(&mut ui, None, &[], &mut no_list)
            };
            assert_eq!(m.unwrap().unwrap().model, "m");
            assert!(ui.log.iter().any(|l| l == note), "{:#?}", ui.log);
        }
    }

    #[test]
    fn env_var_names() {
        assert!(is_env_var_name("OPENAI_API_KEY"));
        assert!(is_env_var_name("_x1"));
        assert!(!is_env_var_name("1X"));
        assert!(!is_env_var_name("A-B"));
        assert!(!is_env_var_name(""));
    }
}

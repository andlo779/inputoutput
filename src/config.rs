//! Config file location, loading, creation and validation.
//!
//! Location rules:
//! - `$HOME/.config/inputoutput/` if `$HOME/.config/` exists
//! - otherwise `$HOME/.inputoutput/`
//!
//! Inside that directory `config.jsonc` is preferred; an existing `config.json`
//! is used only if there is no `config.jsonc`. If neither exists, a commented
//! default `config.jsonc` is written with `0600` permissions.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const APP_DIR: &str = "inputoutput";
pub const JSONC_FILE: &str = "config.jsonc";
pub const JSON_FILE: &str = "config.json";

/// Default config written on first start.
pub const DEFAULT_TEMPLATE: &str = r#"{
  // Name of the model entry currently in use (must match a "name" below)
  "active_model": "gpt-4o-mini",
  "models": [
    {
      "name": "gpt-4o-mini",                 // your label, shown in the UI
      "base_url": "https://api.openai.com/v1",
      "model": "gpt-4o-mini",                // model ID sent to the API
      "api_key_env": "OPENAI_API_KEY",       // or "api_key": "sk-..."
      "temperature": 0.7,
      "system_prompt": "You are a helpful assistant."
    }
    // Example: a local Ollama server
    // ,{
    //   "name": "local-llama",
    //   "base_url": "http://localhost:11434/v1",
    //   "model": "llama3.1",
    //   "api_key": ""
    // }
  ]
}
"#;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not determine the home directory")]
    NoHome,
    #[error("{action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid config file {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("invalid config file {path}:\n  - {}", .problems.join("\n  - "))]
    Invalid {
        path: PathBuf,
        problems: Vec<String>,
    },
}

/// Inputs the history keeps unless `history_size` says otherwise.
pub const DEFAULT_HISTORY_SIZE: usize = 1000;
/// The whole history is read into memory (and re-read when saving), so
/// keep it within reason.
const MAX_HISTORY_SIZE: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Config {
    /// Name of the active model entry. Empty means "not chosen yet".
    #[serde(default)]
    pub active_model: String,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
    /// Show the thinking of reasoning models; `None` means no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_thinking: Option<bool>,
    /// Format Markdown in replies; `None` means yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_replies: Option<bool>,
    /// Keep the input history across sessions; `None` means yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_input_history: Option<bool>,
    /// How many inputs the history keeps; `None` means 1000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_size: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// User-facing label, shown in the UI.
    pub name: String,
    /// API base URL, e.g. `https://api.openai.com/v1`.
    pub base_url: String,
    /// Model ID sent to the API.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

impl Config {
    /// Whether to show the thinking of reasoning models (default: no).
    pub fn show_thinking(&self) -> bool {
        self.show_thinking.unwrap_or(false)
    }

    /// Whether to keep the input history across sessions (default: yes).
    pub fn save_input_history(&self) -> bool {
        self.save_input_history.unwrap_or(true)
    }

    /// How many inputs the history keeps (default: 1000).
    pub fn history_size(&self) -> usize {
        self.history_size.unwrap_or(DEFAULT_HISTORY_SIZE)
    }

    /// Whether to format Markdown in replies (default: yes).
    pub fn format_replies(&self) -> bool {
        self.format_replies.unwrap_or(true)
    }

    /// The active model entry, if `active_model` matches a configured model.
    pub fn active(&self) -> Option<&ModelConfig> {
        self.models.iter().find(|m| m.name == self.active_model)
    }

    /// Returns a list of human-readable problems; empty means valid.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen = HashSet::new();
        for (i, m) in self.models.iter().enumerate() {
            let label = if m.name.trim().is_empty() {
                format!("models[{i}]")
            } else {
                format!("model \"{}\"", m.name)
            };
            if m.name.trim().is_empty() {
                problems.push(format!("{label}: \"name\" must not be empty"));
            } else if !seen.insert(m.name.as_str()) {
                problems.push(format!("{label}: duplicate name"));
            }
            if m.model.trim().is_empty() {
                problems.push(format!("{label}: \"model\" must not be empty"));
            }
            let url = m.base_url.trim();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                problems.push(format!(
                    "{label}: \"base_url\" must start with http:// or https://"
                ));
            }
            if let Some(t) = m.temperature
                && !(0.0..=2.0).contains(&t)
            {
                problems.push(format!("{label}: \"temperature\" must be between 0 and 2"));
            }
        }
        if let Some(size) = self.history_size
            && !(1..=MAX_HISTORY_SIZE).contains(&size)
        {
            problems.push(format!(
                "\"history_size\" must be between 1 and {MAX_HISTORY_SIZE}"
            ));
        }
        problems
    }
}

impl ModelConfig {
    /// API key: a non-empty `api_key` wins, otherwise the variable named by
    /// `api_key_env` is looked up via `lookup`.
    pub fn api_key_with(&self, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
        if let Some(k) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            return Some(k.to_string());
        }
        self.api_key_env
            .as_deref()
            .filter(|v| !v.is_empty())
            .and_then(lookup)
            .filter(|k| !k.is_empty())
    }

    /// API key from the config or the process environment.
    pub fn api_key(&self) -> Option<String> {
        self.api_key_with(|var| std::env::var(var).ok())
    }
}

/// Result of [`load_or_create`].
#[derive(Debug)]
pub struct Loaded {
    pub config: Config,
    pub path: PathBuf,
    /// True if the file was just created from the default template.
    pub created: bool,
}

/// Directory that holds the config for the given home directory.
pub fn config_dir(home: &Path) -> PathBuf {
    let dot_config = home.join(".config");
    if dot_config.is_dir() {
        dot_config.join(APP_DIR)
    } else {
        home.join(format!(".{APP_DIR}"))
    }
}

/// The config file to read: existing `config.jsonc`, else existing
/// `config.json`, else the (not yet existing) `config.jsonc`.
pub fn config_file(dir: &Path) -> PathBuf {
    let jsonc = dir.join(JSONC_FILE);
    let json = dir.join(JSON_FILE);
    if !jsonc.exists() && json.exists() {
        json
    } else {
        jsonc
    }
}

pub fn home_dir() -> Result<PathBuf, ConfigError> {
    dirs::home_dir().ok_or(ConfigError::NoHome)
}

/// Load the config for `home`, creating the default file if none exists.
pub fn load_or_create(home: &Path) -> Result<Loaded, ConfigError> {
    let dir = config_dir(home);
    let path = config_file(&dir);
    let created = if path.exists() {
        false
    } else {
        create_default(&dir, &path)?;
        true
    };
    let config = load(&path)?;
    Ok(Loaded {
        config,
        path,
        created,
    })
}

/// Parse and validate a config file (JSON or JSONC).
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        action: "could not read",
        path: path.to_path_buf(),
        source,
    })?;
    validated(path, &text)
}

/// Parse JSON/JSONC text. An empty file is treated as an empty config.
pub fn parse(text: &str) -> Result<Config, String> {
    if text.trim().is_empty() {
        return Ok(Config::default());
    }
    jsonc_parser::parse_to_serde_value::<Config>(text, &Default::default())
        .map_err(|e| e.to_string())
}

fn create_default(dir: &Path, path: &Path) -> Result<(), ConfigError> {
    create_dir_private(dir).map_err(|source| ConfigError::Io {
        action: "could not create directory",
        path: dir.to_path_buf(),
        source,
    })?;
    write_private(path, DEFAULT_TEMPLATE.as_bytes()).map_err(|source| ConfigError::Io {
        action: "could not write",
        path: path.to_path_buf(),
        source,
    })
}

fn create_dir_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Create a new file readable and writable only by the owner (`0600`).
fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// A change to the config file made from inside the app.
#[derive(Debug, Clone, Copy)]
pub enum Edit<'a> {
    /// Set `active_model` (empty string = none).
    SetActive(&'a str),
    /// Append a model entry to `models`.
    AddModel(&'a ModelConfig),
    /// Replace the fields of the entry named `name` with `model`'s values.
    /// Fields that are `None` are removed; unknown properties are kept.
    UpdateModel {
        name: &'a str,
        model: &'a ModelConfig,
    },
    /// Remove the entry named `name`.
    RemoveModel(&'a str),
    /// Set a top-level on/off setting, e.g. `show_thinking`.
    SetFlag(&'a str, bool),
}

/// Apply `edits` to the file at `path` and return the new config.
///
/// The file is re-read first, so manual changes made while the app runs are
/// kept. Only the affected values change: comments, formatting and unknown
/// properties stay as they are. The result is validated before anything is
/// written, and the file is replaced atomically with `0600` permissions.
pub fn save_edits(path: &Path, edits: &[Edit]) -> Result<Config, ConfigError> {
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        action: "could not read",
        path: path.to_path_buf(),
        source,
    })?;
    let new_text = apply_edits(&text, edits).map_err(|message| ConfigError::Parse {
        path: path.to_path_buf(),
        message,
    })?;
    let config = validated(path, &new_text)?;
    replace_file(path, new_text.as_bytes()).map_err(|source| ConfigError::Io {
        action: "could not write",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(config)
}

/// Apply `edits` to config text, keeping comments and formatting.
pub fn apply_edits(text: &str, edits: &[Edit]) -> Result<String, String> {
    use jsonc_parser::cst::{CstInputValue, CstRootNode};

    let source = if text.trim().is_empty() { "{}\n" } else { text };
    let root = CstRootNode::parse(source, &Default::default()).map_err(|e| e.to_string())?;
    let obj = root
        .object_value()
        .ok_or("the config must be a JSON object")?;

    let models = || -> Result<jsonc_parser::cst::CstArray, String> {
        match obj.get("models") {
            Some(prop) => prop
                .array_value()
                .ok_or_else(|| "\"models\" must be a list".into()),
            None => {
                obj.append("models", CstInputValue::Array(Vec::new()));
                Ok(obj.array_value("models").expect("just added"))
            }
        }
    };
    let find = |name: &str| -> Result<jsonc_parser::cst::CstObject, String> {
        models()?
            .elements()
            .into_iter()
            .filter_map(|e| e.as_object())
            .find(|m| {
                m.get("name")
                    .and_then(|p| p.value())
                    .and_then(|v| v.as_string_lit())
                    .and_then(|s| s.decoded_value().ok())
                    .is_some_and(|n| n == name)
            })
            .ok_or_else(|| format!("no model named \"{name}\" in the config"))
    };

    for edit in edits {
        match *edit {
            Edit::SetActive(name) => match obj.get("active_model") {
                Some(prop) => prop.set_value(name.into()),
                None => {
                    obj.insert(0, "active_model", name.into());
                }
            },
            Edit::AddModel(model) => {
                let fields = model_fields(model)
                    .into_iter()
                    .filter_map(|(k, v)| Some((k.to_string(), v?)))
                    .collect();
                models()?.append(CstInputValue::Object(fields));
            }
            Edit::UpdateModel { name, model } => {
                let entry = find(name)?;
                for (key, value) in model_fields(model) {
                    match (entry.get(key), value) {
                        (Some(prop), Some(v)) => prop.set_value(v),
                        (Some(prop), None) => prop.remove(),
                        (None, Some(v)) => {
                            entry.append(key, v);
                        }
                        (None, None) => {}
                    }
                }
            }
            Edit::RemoveModel(name) => find(name)?.remove(),
            Edit::SetFlag(key, value) => match obj.get(key) {
                Some(prop) => prop.set_value(CstInputValue::Bool(value)),
                None => {
                    // Right after "active_model", where people look.
                    let at = obj
                        .properties()
                        .iter()
                        .position(|p| {
                            p.name()
                                .and_then(|n| n.decoded_value().ok())
                                .is_some_and(|n| n == "active_model")
                        })
                        .map_or(0, |i| i + 1);
                    obj.insert(at, key, CstInputValue::Bool(value));
                }
            },
        }
    }
    Ok(root.to_string())
}

/// The known fields of a model entry in file order; `None` = not set.
fn model_fields(m: &ModelConfig) -> Vec<(&'static str, Option<jsonc_parser::cst::CstInputValue>)> {
    use jsonc_parser::cst::CstInputValue;
    let s = |v: &Option<String>| v.as_deref().map(CstInputValue::from);
    vec![
        ("name", Some(m.name.as_str().into())),
        ("base_url", Some(m.base_url.as_str().into())),
        ("model", Some(m.model.as_str().into())),
        ("api_key", s(&m.api_key)),
        ("api_key_env", s(&m.api_key_env)),
        (
            "temperature",
            m.temperature.map(|t| CstInputValue::Number(t.to_string())),
        ),
        ("system_prompt", s(&m.system_prompt)),
    ]
}

fn validated(path: &Path, text: &str) -> Result<Config, ConfigError> {
    let config = parse(text).map_err(|message| ConfigError::Parse {
        path: path.to_path_buf(),
        message,
    })?;
    let problems = config.problems();
    if problems.is_empty() {
        Ok(config)
    } else {
        Err(ConfigError::Invalid {
            path: path.to_path_buf(),
            problems,
        })
    }
}

/// Atomically replace `path` (following symlinks) with `contents`: write a
/// private temp file next to it, then rename it over the original.
fn replace_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let target = fs::canonicalize(path)?;
    let dir = target.parent().unwrap_or(Path::new("."));
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{file_name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let result = write_private(&tmp, contents).and_then(|()| fs::rename(&tmp, &target));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn model(name: &str) -> ModelConfig {
        ModelConfig {
            name: name.into(),
            base_url: "http://localhost:1234/v1".into(),
            model: "m".into(),
            api_key: None,
            api_key_env: None,
            temperature: None,
            system_prompt: None,
        }
    }

    #[test]
    fn dir_uses_dot_config_when_it_exists() {
        let home = TempDir::new().unwrap();
        fs::create_dir(home.path().join(".config")).unwrap();
        assert_eq!(
            config_dir(home.path()),
            home.path().join(".config").join("inputoutput")
        );
    }

    #[test]
    fn dir_falls_back_to_dot_inputoutput() {
        let home = TempDir::new().unwrap();
        assert_eq!(config_dir(home.path()), home.path().join(".inputoutput"));
    }

    #[test]
    fn dot_config_as_a_file_is_ignored() {
        let home = TempDir::new().unwrap();
        fs::write(home.path().join(".config"), "").unwrap();
        assert_eq!(config_dir(home.path()), home.path().join(".inputoutput"));
    }

    #[test]
    fn creates_default_file_on_first_start() {
        let home = TempDir::new().unwrap();
        fs::create_dir(home.path().join(".config")).unwrap();

        let loaded = load_or_create(home.path()).unwrap();
        assert!(loaded.created);
        assert_eq!(
            loaded.path,
            home.path().join(".config/inputoutput/config.jsonc")
        );
        assert_eq!(fs::read_to_string(&loaded.path).unwrap(), DEFAULT_TEMPLATE);
        assert_eq!(loaded.config.active().unwrap().name, "gpt-4o-mini");

        let again = load_or_create(home.path()).unwrap();
        assert!(!again.created);
        assert_eq!(again.config, loaded.config);
    }

    #[test]
    fn creates_in_fallback_dir_without_dot_config() {
        let home = TempDir::new().unwrap();
        let loaded = load_or_create(home.path()).unwrap();
        assert_eq!(loaded.path, home.path().join(".inputoutput/config.jsonc"));
        assert!(!home.path().join(".config").exists());
    }

    #[cfg(unix)]
    #[test]
    fn created_file_and_dir_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let home = TempDir::new().unwrap();
        let loaded = load_or_create(home.path()).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&loaded.path), 0o600);
        assert_eq!(mode(loaded.path.parent().unwrap()), 0o700);
    }

    #[test]
    fn existing_config_json_is_used() {
        let home = TempDir::new().unwrap();
        let dir = home.path().join(".inputoutput");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("config.json"),
            r#"{"active_model": "", "models": []}"#,
        )
        .unwrap();

        let loaded = load_or_create(home.path()).unwrap();
        assert!(!loaded.created);
        assert_eq!(loaded.path, dir.join("config.json"));
        assert!(!dir.join("config.jsonc").exists());
    }

    #[test]
    fn jsonc_wins_over_json() {
        let home = TempDir::new().unwrap();
        let dir = home.path().join(".inputoutput");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("config.json"), r#"{"active_model": "from-json"}"#).unwrap();
        fs::write(
            dir.join("config.jsonc"),
            r#"{"active_model": "from-jsonc"}"#,
        )
        .unwrap();

        let loaded = load_or_create(home.path()).unwrap();
        assert_eq!(loaded.path, dir.join("config.jsonc"));
        assert_eq!(loaded.config.active_model, "from-jsonc");
    }

    #[test]
    fn parses_comments_and_trailing_commas() {
        let cfg = parse(
            r#"{
              // comment
              "active_model": "a", /* block */
              "models": [
                { "name": "a", "base_url": "https://x/v1", "model": "m", },
              ],
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.active().unwrap().model, "m");
    }

    #[test]
    fn empty_file_is_empty_config() {
        assert_eq!(parse("  \n").unwrap(), Config::default());
    }

    #[test]
    fn missing_required_field_is_a_parse_error() {
        let home = TempDir::new().unwrap();
        let path = home.path().join("config.jsonc");
        fs::write(&path, r#"{"models": [{"name": "a"}]}"#).unwrap();
        let err = load(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }), "{err}");
    }

    #[test]
    fn broken_syntax_is_a_parse_error() {
        assert!(parse(r#"{"active_model": "#).is_err());
    }

    #[test]
    fn show_thinking_is_saved_next_to_active_model() {
        let out = apply_edits(DEFAULT_TEMPLATE, &[Edit::SetFlag("show_thinking", false)]).unwrap();
        assert!(
            out.contains("\"active_model\": \"gpt-4o-mini\",\n  \"show_thinking\": false,"),
            "{out}"
        );
        assert!(!parse(&out).unwrap().show_thinking());
        let out = apply_edits(&out, &[Edit::SetFlag("show_thinking", true)]).unwrap();
        assert_eq!(out.matches("show_thinking").count(), 1, "{out}");
        assert!(parse(&out).unwrap().show_thinking());
        // Without "active_model" it goes first.
        let out =
            apply_edits("{\"models\": []}", &[Edit::SetFlag("show_thinking", false)]).unwrap();
        assert!(parse(&out).unwrap().show_thinking == Some(false), "{out}");
        assert!(!parse("{}").unwrap().show_thinking(), "hidden by default");
        assert!(
            parse("{}").unwrap().format_replies(),
            "formatted by default"
        );
    }

    #[test]
    fn history_size_has_a_default_and_limits() {
        assert_eq!(parse("{}").unwrap().history_size(), 1000);
        assert_eq!(
            parse(r#"{"history_size": 5000}"#).unwrap().history_size(),
            5000
        );
        for bad in ["0", "1000001"] {
            let cfg = parse(&format!(r#"{{"history_size": {bad}}}"#)).unwrap();
            assert_eq!(
                cfg.problems(),
                ["\"history_size\" must be between 1 and 1000000"]
            );
        }
        // Not a whole positive number: a parse error.
        assert!(parse(r#"{"history_size": "lots"}"#).is_err());
        assert!(parse(r#"{"history_size": -5}"#).is_err());
    }

    #[test]
    fn active_is_none_for_empty_or_unknown_name() {
        let mut cfg = Config {
            active_model: String::new(),
            models: vec![model("a")],
            ..Default::default()
        };
        assert!(cfg.active().is_none());
        cfg.active_model = "b".into();
        assert!(cfg.active().is_none());
        cfg.active_model = "a".into();
        assert_eq!(cfg.active().unwrap().name, "a");
    }

    #[test]
    fn validation_reports_problems() {
        let mut bad_url = model("b");
        bad_url.base_url = "localhost:1234".into();
        let mut bad_temp = model("c");
        bad_temp.temperature = Some(3.0);
        let mut no_model = model("d");
        no_model.model = " ".into();
        let cfg = Config {
            active_model: "a".into(),
            models: vec![
                model("a"),
                model("a"),
                bad_url,
                bad_temp,
                no_model,
                model(""),
            ],
            ..Default::default()
        };
        let problems = cfg.problems();
        assert_eq!(problems.len(), 5, "{problems:#?}");
        assert!(problems[0].contains("duplicate"));
        assert!(problems[1].contains("base_url"));
        assert!(problems[2].contains("temperature"));
        assert!(problems[3].contains("\"model\""));
        assert!(problems[4].contains("models[5]"));
    }

    #[test]
    fn invalid_file_is_rejected_with_all_problems() {
        let home = TempDir::new().unwrap();
        let path = home.path().join("config.jsonc");
        fs::write(
            &path,
            r#"{"models": [
                {"name": "a", "base_url": "ftp://x", "model": "m"},
                {"name": "a", "base_url": "http://x", "model": "m"}
            ]}"#,
        )
        .unwrap();
        match load(&path).unwrap_err() {
            ConfigError::Invalid { problems, .. } => assert_eq!(problems.len(), 2),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn default_template_is_valid() {
        let cfg = parse(DEFAULT_TEMPLATE).unwrap();
        assert!(cfg.problems().is_empty());
        let m = cfg.active().unwrap();
        assert_eq!(m.base_url, "https://api.openai.com/v1");
        assert_eq!(m.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
    }

    #[test]
    fn api_key_prefers_inline_then_env() {
        let lookup = |var: &str| (var == "KEY_VAR").then(|| "from-env".to_string());
        let mut m = model("a");
        assert_eq!(m.api_key_with(lookup), None);

        m.api_key_env = Some("KEY_VAR".into());
        assert_eq!(m.api_key_with(lookup).as_deref(), Some("from-env"));

        m.api_key = Some(String::new());
        assert_eq!(m.api_key_with(lookup).as_deref(), Some("from-env"));

        m.api_key = Some("inline".into());
        assert_eq!(m.api_key_with(lookup).as_deref(), Some("inline"));

        m.api_key = None;
        m.api_key_env = Some("UNSET_VAR".into());
        assert_eq!(m.api_key_with(lookup), None);
    }

    // ----- saving (edits that keep comments) -----

    /// Every `// ...` comment (ignoring the `//` in `http://`).
    fn comment_lines(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|l| {
                let i = l
                    .match_indices("//")
                    .map(|(i, _)| i)
                    .find(|&i| i == 0 || &l[i - 1..i] != ":")?;
                Some(l[i..].trim().to_string())
            })
            .collect()
    }

    fn full_model(name: &str) -> ModelConfig {
        ModelConfig {
            name: name.into(),
            base_url: "http://localhost:11434/v1".into(),
            model: "llama3.1".into(),
            api_key: None,
            api_key_env: None,
            temperature: Some(0.2),
            system_prompt: Some("Answer briefly.".into()),
        }
    }

    const HAND_EDITED: &str = r#"{
  // my settings
  "active_model": "a",
  "models": [
    {
      "name": "a",   // first
      "base_url": "http://h1/v1",
      "model": "m1",
      "x_custom": [1, 2, 3], /* unknown, must survive */
      "system_prompt": "old",
    },
    {
      "name": "b",
      "base_url": "http://h2/v1",
      "model": "m2"
    }
  ],
  // trailing comment
}
"#;

    #[test]
    fn set_active_keeps_everything_else() {
        let out = apply_edits(DEFAULT_TEMPLATE, &[Edit::SetActive("other")]).unwrap();
        assert_eq!(comment_lines(&out), comment_lines(DEFAULT_TEMPLATE));
        assert_eq!(
            out,
            DEFAULT_TEMPLATE.replacen(
                r#""active_model": "gpt-4o-mini""#,
                r#""active_model": "other""#,
                1
            )
        );
    }

    #[test]
    fn add_model_to_template_keeps_comments() {
        let new = full_model("local");
        let out = apply_edits(DEFAULT_TEMPLATE, &[Edit::AddModel(&new)]).unwrap();
        assert_eq!(comment_lines(&out), comment_lines(DEFAULT_TEMPLATE));
        let cfg = parse(&out).unwrap();
        assert_eq!(cfg.models.len(), 2);
        assert_eq!(cfg.models[1], new);
        // Lands before the commented-out example, not inside it.
        assert!(out.find("\"local\"").unwrap() < out.find("// Example").unwrap());
    }

    #[test]
    fn add_model_skips_unset_fields() {
        let mut new = full_model("x");
        new.temperature = None;
        new.system_prompt = None;
        let out = apply_edits("{}", &[Edit::AddModel(&new)]).unwrap();
        assert!(
            !out.contains("temperature") && !out.contains("system_prompt"),
            "{out}"
        );
        assert_eq!(parse(&out).unwrap().models, [new]);
    }

    #[test]
    fn update_model_changes_only_known_fields() {
        let mut changed = full_model("a");
        changed.base_url = "http://new/v1".into();
        changed.system_prompt = None; // remove
        changed.api_key_env = Some("A_KEY".into()); // add
        let out = apply_edits(
            HAND_EDITED,
            &[Edit::UpdateModel {
                name: "a",
                model: &changed,
            }],
        )
        .unwrap();

        assert_eq!(comment_lines(&out), comment_lines(HAND_EDITED));
        assert!(
            out.contains(r#""x_custom": [1, 2, 3], /* unknown, must survive */"#),
            "{out}"
        );
        assert!(!out.contains("system_prompt"), "{out}");
        let cfg = parse(&out).unwrap();
        assert_eq!(cfg.models[0], changed);
        assert_eq!(cfg.models[1].name, "b");
    }

    #[test]
    fn update_can_rename_and_set_active() {
        let renamed = ModelConfig {
            name: "b2".into(),
            ..parse(HAND_EDITED).unwrap().models[1].clone()
        };
        let out = apply_edits(
            HAND_EDITED,
            &[
                Edit::UpdateModel {
                    name: "b",
                    model: &renamed,
                },
                Edit::SetActive("b2"),
            ],
        )
        .unwrap();
        let cfg = parse(&out).unwrap();
        assert_eq!(cfg.active().unwrap(), &renamed);
    }

    #[test]
    fn remove_model_keeps_the_rest() {
        let out = apply_edits(HAND_EDITED, &[Edit::RemoveModel("a")]).unwrap();
        let cfg = parse(&out).unwrap();
        assert_eq!(cfg.models.len(), 1);
        assert_eq!(cfg.models[0].name, "b");
        assert!(out.contains("// my settings") && out.contains("// trailing comment"));

        let out = apply_edits(&out, &[Edit::RemoveModel("b"), Edit::SetActive("")]).unwrap();
        assert_eq!(parse(&out).unwrap(), Config::default());
    }

    #[test]
    fn special_characters_round_trip() {
        let mut m = full_model("ü \"quoted\" \\ name");
        m.system_prompt = Some("line 1\nline 2\t\"q\" \\ 👋 // not a comment".into());
        let out = apply_edits(DEFAULT_TEMPLATE, &[Edit::AddModel(&m)]).unwrap();
        assert_eq!(parse(&out).unwrap().models[1], m);
    }

    #[test]
    fn creates_missing_keys() {
        for text in ["", "{}", "{ // empty\n}"] {
            let m = full_model("x");
            let out = apply_edits(text, &[Edit::AddModel(&m), Edit::SetActive("x")]).unwrap();
            let cfg = parse(&out).unwrap();
            assert_eq!(cfg.active(), Some(&m), "{text:?} -> {out}");
        }
    }

    #[test]
    fn edit_errors() {
        let m = full_model("zzz");
        let update = Edit::UpdateModel {
            name: "zzz",
            model: &m,
        };
        assert!(
            apply_edits(HAND_EDITED, &[update])
                .unwrap_err()
                .contains("zzz")
        );
        assert!(apply_edits(HAND_EDITED, &[Edit::RemoveModel("zzz")]).is_err());
        assert!(apply_edits("[]", &[Edit::SetActive("a")]).is_err());
        assert!(apply_edits(r#"{"models": 1}"#, &[Edit::AddModel(&m)]).is_err());
    }

    #[test]
    fn save_writes_file_privately() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.jsonc");
        fs::write(&path, HAND_EDITED).unwrap();

        let cfg = save_edits(&path, &[Edit::SetActive("b")]).unwrap();
        assert_eq!(cfg.active().unwrap().name, "b");
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(load(&path).unwrap(), cfg);
        assert_eq!(comment_lines(&text), comment_lines(HAND_EDITED));
        // No temp files left behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn save_rejects_invalid_result_without_writing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.jsonc");
        fs::write(&path, HAND_EDITED).unwrap();

        let dup = full_model("b");
        let err = save_edits(&path, &[Edit::AddModel(&dup)]).unwrap_err();
        assert!(matches!(err, ConfigError::Invalid { .. }), "{err}");
        assert!(save_edits(&path, &[Edit::RemoveModel("nope")]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), HAND_EDITED);
    }

    #[test]
    fn save_keeps_manual_changes_made_while_running() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.jsonc");
        fs::write(&path, HAND_EDITED).unwrap();
        let _loaded_at_start = load(&path).unwrap();

        // The user edits the file by hand while the app is running ...
        let manual = HAND_EDITED.replace("http://h2/v1", "http://edited/v1");
        fs::write(&path, &manual).unwrap();
        // ... and then switches the model inside the app.
        let cfg = save_edits(&path, &[Edit::SetActive("b")]).unwrap();
        assert_eq!(cfg.active().unwrap().base_url, "http://edited/v1");
    }

    #[cfg(unix)]
    #[test]
    fn save_follows_symlinks() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real.jsonc");
        let link = dir.path().join("config.jsonc");
        fs::write(&real, HAND_EDITED).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        save_edits(&link, &[Edit::SetActive("b")]).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            parse(&fs::read_to_string(&real).unwrap())
                .unwrap()
                .active_model,
            "b"
        );
    }

    #[test]
    fn save_works_for_plain_json() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"active_model": "", "models": []}"#).unwrap();
        let m = full_model("x");
        save_edits(&path, &[Edit::AddModel(&m), Edit::SetActive("x")]).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        // Still strict JSON (no comments / trailing commas added).
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["active_model"], "x");
    }
}

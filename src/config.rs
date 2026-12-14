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

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Config {
    /// Name of the active model entry. Empty means "not chosen yet".
    #[serde(default)]
    pub active_model: String,
    #[serde(default)]
    pub models: Vec<ModelConfig>,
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
    let config = parse(&text).map_err(|message| ConfigError::Parse {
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
    fn active_is_none_for_empty_or_unknown_name() {
        let mut cfg = Config {
            active_model: String::new(),
            models: vec![model("a")],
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
}

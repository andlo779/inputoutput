mod attach;
mod banner;
mod chat;
mod cli;
mod client;
mod clipboard;
mod completions;
mod config;
mod highlight;
mod input;
mod markdown;
mod mcp;
mod resume;
mod save;
mod shell;
mod sse;
mod status;
#[cfg(test)]
mod test_support;
mod think;
mod tools;
mod wizard;
mod xdg;

use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

use anyhow::Context;

fn main() -> ExitCode {
    let (question, model, start) = match cli::parse(std::env::args_os().skip(1)) {
        Ok(cli::Action::Run {
            question,
            model,
            start,
        }) => (question, model, start),
        Ok(cli::Action::Version) => {
            println!("{}", cli::version());
            return ExitCode::SUCCESS;
        }
        Ok(cli::Action::Help) => {
            // Show where the config is without creating it.
            let path = config::home_dir()
                .ok()
                .map(|home| config::config_file(&config::config_dir(&home)));
            println!("{}", cli::help(path.as_deref()));
            return ExitCode::SUCCESS;
        }
        Ok(cli::Action::Completions(shell)) => {
            print!("{}", completions::script(shell));
            return ExitCode::SUCCESS;
        }
        Ok(cli::Action::ModelNames) => {
            model_names();
            return ExitCode::SUCCESS;
        }
        Err(problem) => return usage_error(&problem),
    };
    match run(question, model, start) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// The configured model names, one per line, for completion scripts.
/// Quiet: no config is created and problems print nothing, so pressing
/// Tab never writes to the screen or the disk.
fn model_names() {
    let Ok(home) = config::home_dir() else {
        return;
    };
    let path = config::config_file(&config::config_dir(&home));
    if let Ok(config) = config::load(&path) {
        for model in &config.models {
            println!("{}", model.name);
        }
    }
}

fn usage_error(problem: &str) -> ExitCode {
    eprintln!("{}", cli::usage_error(problem));
    ExitCode::from(cli::USAGE_ERROR)
}

/// `start`: the conversation the chat starts with.
fn run(
    question: Option<String>,
    model: Option<String>,
    start: cli::Start,
) -> anyhow::Result<ExitCode> {
    let home = config::home_dir()?;
    let mut loaded = config::load_or_create(&home)?;

    // -m NAME: use that model for this run (the config file isn't changed).
    if let Some(name) = model {
        if !loaded.config.models.iter().any(|m| m.name == name) {
            let names: Vec<&str> = loaded
                .config
                .models
                .iter()
                .map(|m| m.name.as_str())
                .collect();
            let known = if names.is_empty() {
                "no models are configured yet".to_string()
            } else {
                format!("models: {}", names.join(", "))
            };
            return Ok(usage_error(&format!("no model named \"{name}\" ({known})")));
        }
        loaded.config.active_model = name;
    }

    match question {
        Some(question) => answer(&loaded, &question),
        None => chat(&loaded, start).map(|()| ExitCode::SUCCESS),
    }
}

/// One-shot mode: print the answer to `question` and exit. Text piped in
/// is added below the question.
fn answer(loaded: &config::Loaded, question: &str) -> anyhow::Result<ExitCode> {
    if loaded.created {
        eprintln!("Created a default config: {}", loaded.path.display());
    }
    let Some(active) = loaded.config.active() else {
        anyhow::bail!(
            "no model selected. Use -m NAME, or choose one with /model in the chat (config: {})",
            loaded.path.display()
        );
    };
    // With the user's profile in its instructions, if it shares it.
    let model = loaded.config.request_model(active);
    let model = model.as_ref();

    // Files mentioned with @path go along with the question.
    let base = std::env::current_dir().context("could not read the current folder")?;
    let attach::Expanded {
        mut text, images, ..
    } = attach::expand(question, &base, dirs::home_dir().as_deref(), None)
        .map_err(anyhow::Error::msg)?;
    if !io::stdin().is_terminal() {
        let mut piped = String::new();
        io::stdin()
            .read_to_string(&mut piped)
            .context("could not read the text piped in")?;
        if !piped.trim().is_empty() {
            text = format!("{text}\n\n{}", piped.trim_end());
        }
    }

    let rt = tokio::runtime::Runtime::new().context("could not start async runtime")?;
    let client = client::Client::new()?;
    // Ctrl+C before the answer starts quits; during it, it stops the answer.
    let mut interrupts = chat::Interrupts::install(&rt, true);
    let mut out = io::stdout().lock();
    // Tell the terminal how it went (OSC 7501), unless the answer goes
    // into a pipe or file.
    let report = io::stdout().is_terminal() && loaded.config.status_reports();
    let status = |out: &mut io::StdoutLock, state, msg: &str| {
        if report {
            // Only a hint for the terminal: the answer matters more.
            let _ = write!(
                out,
                "{}",
                status::report(state, Some(&model.name), Some(msg))
            );
            let _ = out.flush();
        }
    };
    let has_images = !images.is_empty();
    status(&mut out, status::State::Working, "Writing a reply");
    let result = chat::answer_once(
        &rt,
        &client,
        model,
        &text,
        images,
        &mut interrupts,
        &mut out,
    );
    match &result {
        Ok(Ok(chat::Reply::Complete(_))) => status(&mut out, status::State::Done, "Reply finished"),
        Ok(Ok(chat::Reply::Cancelled(_))) => status(&mut out, status::State::Idle, "Reply stopped"),
        Ok(Err(e)) => status(&mut out, status::State::Error, &e.to_string()),
        Err(_) => {}
    }
    match result {
        Ok(Ok(chat::Reply::Complete(_))) => Ok(ExitCode::SUCCESS),
        Ok(Ok(chat::Reply::Cancelled(_))) => Ok(ExitCode::from(130)),
        Ok(Err(e)) => {
            eprintln!("error: {e}");
            match e {
                client::ClientError::ImagesUnsupported(_) => {
                    eprintln!("Use a model that can see images: -m NAME.");
                }
                client::ClientError::Api { .. } if has_images => {
                    eprintln!("If the model can't see images, use one that can: -m NAME.");
                }
                _ => {}
            }
            Ok(ExitCode::FAILURE)
        }
        // The reader went away (e.g. `| head`): nothing left to do.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(ExitCode::SUCCESS),
        Err(e) => Err(e).context("could not write the answer"),
    }
}

fn chat(loaded: &config::Loaded, start: cli::Start) -> anyhow::Result<()> {
    let config = &loaded.config;

    let mut notices = Vec::new();
    if loaded.created {
        notices.push(format!(
            "Created a default config: {}",
            loaded.path.display()
        ));
    }
    let model = match config.active() {
        Some(model) => {
            if let Some(var) = model.api_key_env.as_deref().filter(|v| !v.is_empty())
                && model.api_key().is_none()
            {
                notices.push(format!(
                    "{var} is not set; requests are sent without an API key."
                ));
            }
            banner::ModelLine::Active(model)
        }
        None if config.models.is_empty() => banner::ModelLine::NoModels,
        None => {
            if !config.active_model.is_empty() {
                notices.push(format!(
                    "The active model \"{}\" is not in the model list.",
                    config.active_model
                ));
            }
            banner::ModelLine::NoneSelected
        }
    };
    let stdout_terminal = io::stdout().is_terminal();
    let color = stdout_terminal && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let width = console::Term::stdout()
        .size_checked()
        .map(|(_, cols)| usize::from(cols));
    let banner = banner::Banner {
        version: env!("CARGO_PKG_VERSION"),
        model,
        notices,
    };
    println!("{}", banner.render(width, color));

    let rt = tokio::runtime::Runtime::new().context("could not start async runtime")?;
    let client = client::Client::new()?;
    let terminal = io::stdin().is_terminal();
    let interrupts = chat::Interrupts::install(&rt, !terminal);
    let mut repl = chat::Repl {
        rt: &rt,
        client: &client,
        config: loaded.config.clone(),
        config_path: loaded.path.clone(),
        interactive: terminal && stdout_terminal,
        color,
        interrupts,
        ui: terminal.then(|| Box::new(wizard::TerminalUi::new()) as Box<dyn wizard::Ui>),
        start,
        resume: resume::Resume::from_env(),
        conversations: dirs::home_dir().map(|home| {
            let xdg = std::env::var("XDG_DATA_HOME").ok();
            save::conversations_dir(&home, xdg.as_deref())
        }),
        env_editor: input::env_editor(),
        // Local servers' messages go to a log each, not the terminal.
        mcp: mcp::Mcp::start(&rt, &config.mcp_servers, xdg::mcp_log_dir().as_deref()),
        // Commands run in the folder the app was started in.
        shell: shell::Shell::from_env(),
    };
    if terminal {
        let file = loaded
            .config
            .save_input_history()
            .then(xdg::history_file)
            .flatten();
        let size = loaded.config.history_size();
        let editor = match input::EditorInput::new(file.clone(), size) {
            Ok(editor) => editor,
            // A history that can't be stored must not stop the chat.
            Err(e) if file.is_some() => {
                println!(
                    "! Input history is session-only: could not use the history file ({e}).\n"
                );
                input::EditorInput::new(None, size)?
            }
            Err(e) => return Err(e.into()),
        };
        repl.run(editor, io::stdout().lock())?;
    } else {
        repl.run(input::PlainInput(io::stdin().lock()), io::stdout().lock())?;
    }
    Ok(())
}

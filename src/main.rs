mod banner;
mod chat;
mod cli;
mod client;
mod clipboard;
mod config;
mod input;
mod sse;
#[cfg(test)]
mod test_support;
mod wizard;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use anyhow::Context;

fn main() -> ExitCode {
    match cli::parse(std::env::args_os().skip(1)) {
        Ok(cli::Action::Chat) => {}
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
        Err(problem) => {
            eprintln!("{}", cli::usage_error(&problem));
            return ExitCode::from(cli::USAGE_ERROR);
        }
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<()> {
    let home = config::home_dir()?;
    let loaded = config::load_or_create(&home)?;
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
        interrupts,
        ui: terminal.then(|| Box::new(wizard::TerminalUi::new()) as Box<dyn wizard::Ui>),
    };
    if terminal {
        repl.run(input::EditorInput::new()?, io::stdout().lock())?;
    } else {
        repl.run(input::PlainInput(io::stdin().lock()), io::stdout().lock())?;
    }
    Ok(())
}

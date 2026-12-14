mod chat;
mod client;
mod config;
mod input;
mod sse;
#[cfg(test)]
mod test_support;
mod wizard;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use anyhow::{Context, bail};

fn main() -> ExitCode {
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
    let path = loaded.path.display();

    if loaded.created {
        println!("Created default config: {path}");
    }

    match loaded.config.active() {
        Some(model) => {
            println!(
                "inputoutput · model: {} ({} @ {})",
                model.name, model.model, model.base_url
            );
            if let Some(var) = model.api_key_env.as_deref().filter(|v| !v.is_empty())
                && model.api_key().is_none()
            {
                println!(
                    "Note: environment variable {var} is not set; sending requests without an API key."
                );
            }
        }
        None if loaded.config.models.is_empty() => {
            println!("inputoutput · no models configured yet. Add one with /add-model.");
        }
        None => {
            let names: Vec<_> = loaded
                .config
                .models
                .iter()
                .map(|m| m.name.as_str())
                .collect();
            bail!(
                "no active model selected. Set \"active_model\" in {path} to one of: {}",
                names.join(", ")
            );
        }
    }
    println!("Type /help for commands and keys. /exit or Ctrl+D quits.\n");

    let rt = tokio::runtime::Runtime::new().context("could not start async runtime")?;
    let client = client::Client::new()?;
    let terminal = io::stdin().is_terminal();
    let interrupts = chat::Interrupts::install(&rt, !terminal);
    let mut repl = chat::Repl {
        rt: &rt,
        client: &client,
        config: loaded.config.clone(),
        config_path: loaded.path.clone(),
        interactive: terminal && io::stdout().is_terminal(),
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

mod chat;
mod client;
mod config;
mod sse;
#[cfg(test)]
mod test_support;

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

    let Some(model) = loaded.config.active() else {
        let names: Vec<_> = loaded
            .config
            .models
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        if names.is_empty() {
            bail!("no models configured. Add one to {path}");
        }
        bail!(
            "no active model selected. Set \"active_model\" in {path} to one of: {}",
            names.join(", ")
        );
    };

    let api_key = model.api_key();
    println!(
        "inputoutput · model: {} ({} @ {})",
        model.name, model.model, model.base_url
    );
    if api_key.is_none() {
        println!("Note: no API key found for this model (api_key / api_key_env).");
    }
    println!("Type /help for commands. Ctrl+C stops a reply; /exit or Ctrl+D quits.\n");

    let rt = tokio::runtime::Runtime::new().context("could not start async runtime")?;
    let client = client::Client::new()?;
    let interrupts = chat::Interrupts::install(&rt);
    let mut repl = chat::Repl {
        rt: &rt,
        client: &client,
        model,
        api_key,
        interactive: io::stdin().is_terminal() && io::stdout().is_terminal(),
        interrupts,
    };
    repl.run(io::stdin().lock(), io::stdout().lock())?;
    Ok(())
}

mod config;

use std::process::ExitCode;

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

    if loaded.created {
        println!("Created default config: {}", loaded.path.display());
    } else {
        println!("Config: {}", loaded.path.display());
    }

    match loaded.config.active() {
        Some(m) => {
            println!("Active model: {} ({} @ {})", m.name, m.model, m.base_url);
            if m.api_key().is_none() {
                println!("Note: no API key found for this model (api_key / api_key_env).");
            }
        }
        None => println!(
            "No active model selected ({} configured).",
            loaded.config.models.len()
        ),
    }
    Ok(())
}

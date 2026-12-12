//! Project initializer (`rgr init`) creating `.rgr/` with `.gitignore`,
//! `config.toml`, encrypted `secrets.enc`, and `agent.rb`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::{config, secrets};

/// Default `.rgr/.gitignore` keeping local keys, unlocked plaintext, and runtime state out of Git.
pub(crate) const RGR_GITIGNORE_TEMPLATE: &str = include_str!("../templates/rgr.gitignore.template");
/// Default `.rgr/config.toml` project configuration template.
pub(crate) const CONFIG_TEMPLATE: &str = include_str!("../templates/config.toml.template");
/// Default `.rgr/agent.rb` RSI `CodeAct` agent entrypoint.
pub(crate) const AGENT_TEMPLATE: &str = include_str!("../templates/agent.rb");

fn write_template(path: &Path, content: &str, force: bool) -> Result<bool, String> {
    if path.exists() && !force {
        return Ok(false);
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
    file.write_all(content.as_bytes())
        .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
    Ok(true)
}

/// Initialize `<root>/.rgr/` with `.gitignore`, `config.toml` (project defaults +
/// 5-digit port), encrypted `secrets.enc` (backed by `master.key`), and `agent.rb`.
///
/// # Errors
/// Returns an error string if creating `.rgr/`, ensuring `master.key`, or writing
/// any template file fails.
pub(crate) fn run_init(root: &Path, force: bool) -> Result<(), String> {
    let rgr_dir = root.join(".rgr");
    fs::create_dir_all(&rgr_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", rgr_dir.display()))?;

    let gitignore_path = rgr_dir.join(".gitignore");
    let config_path = config::project_config_file(&rgr_dir);
    let secrets_path = secrets::secrets_enc_path(&rgr_dir);
    let agent_path = rgr_dir.join("agent.rb");

    let gitignore_written = write_template(&gitignore_path, RGR_GITIGNORE_TEMPLATE, force)?;
    let (config_written, assigned_port) = if config_path.exists() && !force {
        (false, None)
    } else {
        let port = config::pick_project_port(root);
        let config_content = CONFIG_TEMPLATE.replace("{{WEB_PORT}}", &port.to_string());
        let written = write_template(&config_path, &config_content, force)?;
        (written, Some(port))
    };
    let secrets_outcome = secrets::init_project_secrets(&rgr_dir, force)?;
    let agent_written = write_template(&agent_path, AGENT_TEMPLATE, force)?;

    println!("Initialized rgr RSI workspace in `{}`:", rgr_dir.display());
    println!(
        "  {} {}",
        if gitignore_written {
            "created"
        } else {
            "kept   "
        },
        gitignore_path.display()
    );
    if config_written && let Some(port) = assigned_port {
        println!("  created {} (web port: {port})", config_path.display());
    } else {
        println!("  kept    {}", config_path.display());
    }
    match &secrets_outcome {
        secrets::InitSecretsOutcome::Created {
            key_source,
            key_created,
        } => {
            println!(
                "  created {} (encrypted with {key_source})",
                secrets_path.display()
            );
            if *key_created {
                println!("  created master key at {key_source}");
            }
        }
        secrets::InitSecretsOutcome::Kept { key_source } => {
            if let Some(src) = key_source {
                println!("  kept    {} (using {src})", secrets_path.display());
            } else {
                println!(
                    "  kept    {} (no master.key found yet — place your key in `~/.config/rgr/master.key` or set `RGR_MASTER_KEY`)",
                    secrets_path.display()
                );
            }
        }
    }
    println!(
        "  {} {}",
        if agent_written { "created" } else { "kept   " },
        agent_path.display()
    );
    println!();
    println!("Next steps:");
    println!("  1. Set your API key once globally (encrypted with master.key):");
    println!("       rgr secrets --global set DEEPSEEK_API_KEY sk-...");
    println!("     Or unlock & edit this project's secrets in your editor:");
    println!("       rgr secrets unlock  ->  edit .rgr/.secrets.unlocked  ->  rgr secrets lock");
    println!("  2. Launch the Web UI: rgr web  (or simply `rgr` inside this project)");
    println!("     Or ACP stdio:      rgr --acp");

    Ok(())
}

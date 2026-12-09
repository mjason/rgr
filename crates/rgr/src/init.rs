//! Project initializer (`rgr init`) creating `.rgr/` with `.env` and `agent.rb`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

/// Default `.rgr/.env` credentials template.
pub const ENV_TEMPLATE: &str = include_str!("../templates/env.template");
/// Default `.rgr/agent.rb` RSI `CodeAct` agent entrypoint.
pub const AGENT_TEMPLATE: &str = include_str!("../templates/agent.rb");
/// Embedded fallback TUI script used when neither `.rgr/tui.rb` nor `scripts/tui.rb` exists.
pub const DEFAULT_TUI_SCRIPT: &str = include_str!("../../../scripts/tui.rb");

fn write_template(path: &Path, content: &str, force: bool, secret: bool) -> Result<bool, String> {
    if path.exists() && !force {
        return Ok(false);
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);

    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = secret;

    let mut file = opts
        .open(path)
        .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
    file.write_all(content.as_bytes())
        .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
    Ok(true)
}

/// Initialize `<root>/.rgr/` with `.env` (credentials) and `agent.rb` (RSI agent entry).
///
/// # Errors
/// Returns an error string if creating `.rgr/` or writing either file fails.
pub fn run_init(root: &Path, force: bool) -> Result<(), String> {
    let rgr_dir = root.join(".rgr");
    fs::create_dir_all(&rgr_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", rgr_dir.display()))?;

    let env_path = rgr_dir.join(".env");
    let agent_path = rgr_dir.join("agent.rb");

    let env_written = write_template(&env_path, ENV_TEMPLATE, force, true)?;
    let agent_written = write_template(&agent_path, AGENT_TEMPLATE, force, false)?;

    println!("Initialized rgr RSI workspace in `{}`:", rgr_dir.display());
    println!(
        "  {} {}",
        if env_written { "created" } else { "kept   " },
        env_path.display()
    );
    println!(
        "  {} {}",
        if agent_written { "created" } else { "kept   " },
        agent_path.display()
    );
    println!();
    println!("Next steps:");
    println!(
        "  1. Add `.rgr/.env` to `.gitignore` and configure your API key in `{}`",
        env_path.display()
    );
    println!("  2. Launch the TUI:  rgr --tui");
    println!("     Or ACP stdio:    rgr --acp");

    Ok(())
}

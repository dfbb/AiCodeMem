use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "aicodemem", version, about = "Cross-AI-client memory hub")]
struct Cli {
    /// Override log level (crit|info|debug).
    #[arg(long, global = true)]
    log_level: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the resident daemon (background scheduling + web).
    Daemon,
    /// Foreground debug mode: full loop, forced debug logs to stdout.
    Debug,
    /// Trigger a single scan (--once) or wipe & rebuild (--reset).
    Scan {
        #[arg(long)]
        once: bool,
        #[arg(long)]
        reset: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        no_backup: bool,
    },
    /// Web key management.
    Web {
        #[command(subcommand)]
        action: WebAction,
    },
    /// Show daemon status, cursors, active projects.
    Status,
}

#[derive(Subcommand)]
enum WebAction {
    /// Regenerate and print the web login key.
    ResetKey,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let paths = aicodemem::paths::Paths::from_home()?;
    match cli.command {
        Command::Status => {
            paths.ensure_layout()?;
            let _settings = aicodemem::config::Settings::load_or_default(&paths.settings_toml())?;
            let _mk = aicodemem::crypto::MasterKey::load_or_create(&paths.master_key())?;
            let _token = aicodemem::webtoken::load_or_create(&paths.web_token())?;
            let _db = aicodemem::db::Db::open(&paths.db())?;
            println!("aicodemem initialized at {}", paths.root.display());
        }
        Command::Web { action: WebAction::ResetKey } => {
            paths.ensure_layout()?;
            let token = aicodemem::webtoken::reset(&paths.web_token())?;
            println!("New web login key: {token}");
        }
        _ => println!("command not yet implemented"),
    }
    Ok(())
}

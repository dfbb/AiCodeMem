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
    /// Store an encrypted LLM API key in settings.toml.
    KeySet {
        /// The API key to encrypt and store.
        key: String,
        /// Provider override (default: keeps existing provider).
        #[arg(long)]
        provider: Option<String>,
    },
    /// Show daemon status, cursors, active projects.
    Status,
}

#[derive(Subcommand)]
enum WebAction {
    /// Regenerate and print the web login key.
    ResetKey,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Guard scan --reset: TTY types "reset"; non-interactive needs --yes.
fn confirm_reset(yes: bool) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("scan --reset requires --yes in non-interactive mode");
    }
    println!("This wipes the entire memory store. Type 'reset' to confirm:");
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    if input.trim() != "reset" {
        anyhow::bail!("reset aborted");
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    use aicodemem::config::Settings;
    use aicodemem::crypto::MasterKey;
    use aicodemem::logging::{ColorPolicy, LogLevel};
    let paths = aicodemem::paths::Paths::from_home()?;
    paths.ensure_layout()?;
    let settings = Settings::load_or_default(&paths.settings_toml())?;

    // Resolve log level: CLI override > settings.
    let level = match &cli.log_level {
        Some(s) => LogLevel::parse(s)?,
        None => LogLevel::parse(&settings.logging.level)?,
    };
    let color = ColorPolicy::parse(&settings.logging.color)?;

    match cli.command {
        Command::Daemon => {
            aicodemem::logging::init(level, &color, &paths.log_file(), false)?;
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(aicodemem::daemon::run_daemon(paths, settings, false))?;
        }
        Command::Debug => {
            aicodemem::logging::init(LogLevel::Debug, &color, &paths.log_file(), true)?;
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(aicodemem::daemon::run_daemon(paths, settings, true))?;
        }
        Command::Scan { once, reset, yes, no_backup } => {
            aicodemem::logging::init(level, &color, &paths.log_file(), true)?;
            let now_ms = now_ms();
            if reset {
                confirm_reset(yes)?;
                let backup = aicodemem::daemon::reset::reset_all(&paths, now_ms, !no_backup)?;
                if let Some(b) = backup {
                    println!("Backup written to {}", b.display());
                }
                println!("Memory reset. Next scan will re-ingest all history.");
            } else if once {
                let mk = MasterKey::load_or_create(&paths.master_key())?;
                let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
                let use_color = color.enabled(is_tty);
                let started = std::time::Instant::now();
                let summary = aicodemem::daemon::run_once(&paths, &settings, &mk, now_ms)?;
                println!("{}", aicodemem::daemon::progress::render_summary(
                    summary.sessions, summary.ingested, summary.new, started.elapsed().as_secs_f64(), use_color));
            } else {
                anyhow::bail!("scan requires --once or --reset");
            }
        }
        Command::Web { action: WebAction::ResetKey } => {
            let token = aicodemem::webtoken::reset(&paths.web_token())?;
            println!("New web login key: {token}");
        }
        Command::KeySet { key, provider } => {
            let mk = MasterKey::load_or_create(&paths.master_key())?;
            let enc = aicodemem::crypto::encrypt_api_key(&mk, &key, "llm.api_key");
            let mut settings = aicodemem::config::Settings::load_or_default(&paths.settings_toml())?;
            settings.llm.api_key_enc = enc;
            if let Some(p) = provider {
                settings.llm.provider = p;
            }
            settings.save(&paths.settings_toml())?;
            println!("API key stored and encrypted.");
        }
        Command::Status => {
            let _mk = MasterKey::load_or_create(&paths.master_key())?;
            let _token = aicodemem::webtoken::load_or_create(&paths.web_token())?;
            let _db = aicodemem::db::Db::open(&paths.db())?;
            println!("aicodemem initialized at {}", paths.root.display());
        }
    }
    Ok(())
}

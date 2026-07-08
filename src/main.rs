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
        /// Real-machine dry run: read real history via <config.toml>, but write
        /// db/wiki/logs/projections under ~/.aicodemem-test only. Never touches
        /// ~/.aicodemem or real ~/.claude/CLAUDE.md etc.
        #[arg(long, value_name = "CONFIG")]
        testrun: Option<std::path::PathBuf>,
        /// (testrun only) Process ONLY sessions whose `client:session_id`
        /// identifier contains one of these comma-separated substrings — the
        /// exact strings the ingest warning logs (e.g. `claude_code:fd25abd8-...`
        /// or a bare session id). Bypasses retry backoff so shelved failures
        /// re-run immediately. Combine with `--clean` to force a fresh ingest.
        #[arg(long, value_name = "FILTER")]
        session: Option<String>,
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

/// Real-machine dry run. Reads real client history via `from_home()` readers,
/// but confines ALL writes to a fixed sandbox root (`~/.aicodemem-test`):
/// db, wiki, logs, master key, and projections. The real `~/.aicodemem` and
/// real per-client global files are never touched.
///
/// The sandbox lives under $HOME, not /tmp: a fixed path in the world-writable
/// /tmp could be pre-created as a symlink by another local user, redirecting
/// the master key and session-derived data to a location they control.
fn run_testrun(
    config_path: &std::path::Path,
    color: &aicodemem::logging::ColorPolicy,
    session_filter: Option<&str>,
) -> anyhow::Result<()> {
    use aicodemem::config::Settings;
    use aicodemem::crypto::MasterKey;
    use aicodemem::logging::LogLevel;
    use anyhow::Context;

    let home = std::env::var("HOME").context("HOME not set")?;
    let sandbox = std::path::PathBuf::from(home).join(".aicodemem-test");
    if let Ok(md) = std::fs::symlink_metadata(&sandbox) {
        if md.file_type().is_symlink() {
            anyhow::bail!("sandbox {} is a symlink — refusing to write through it", sandbox.display());
        }
    }
    let paths = aicodemem::paths::Paths::new(sandbox.clone());
    paths.ensure_layout()?;
    // Projection sandbox mirrors real per-client dirs under paths.root/projected.
    std::fs::create_dir_all(sandbox.join("projected"))?;

    aicodemem::logging::init(LogLevel::Debug, color, &paths.log_file(), true)?;

    // Load the caller-supplied test config strictly (no default-write).
    let mut settings = Settings::load_from(config_path)?;

    // Master key lives in the sandbox; encrypt the API key from $OPENROUTER_API_KEY.
    let mk = MasterKey::load_or_create(&paths.master_key())?;
    if let Ok(plaintext) = std::env::var("OPENROUTER_API_KEY") {
        if !plaintext.is_empty() {
            settings.llm.api_key_enc =
                aicodemem::crypto::encrypt_api_key(&mk, &plaintext, "llm.api_key");
            settings.retrieval.embedding_api_key_enc =
                aicodemem::crypto::encrypt_api_key(&mk, &plaintext, "retrieval.embedding_api_key");
        }
    }
    if settings.llm.api_key_enc.is_empty() {
        eprintln!("warning: OPENROUTER_API_KEY not set and config has no api_key_enc — LLM calls will fail auth.");
    }

    aicodemem::wiki::init_wiki(&paths)?;

    println!("== testrun ==");
    println!("  sandbox:    {}", sandbox.display());
    println!("  llm:        {} @ {}", settings.llm.model, settings.llm.base_url);
    println!("  embedding:  {} @ {}", settings.retrieval.embedding_model, settings.retrieval.embedding_base_url);
    println!("  reading real history from $HOME; writing only under sandbox");
    if let Some(f) = session_filter {
        println!("  session filter: only sessions matching '{f}' (backoff bypassed)");
    }

    let now_ms = now_ms();
    let started = std::time::Instant::now();
    let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let use_color = color.enabled(is_tty);

    // Live per-session progress: printed as each session finishes so a long run
    // (many sessions × slow LLM) shows steady output instead of one final dump.
    println!();
    println!("  scanning sessions (live):");
    let on_session = |s: &aicodemem::daemon::SessionScan, i: usize, n: usize,
                      d: &aicodemem::llm::LlmMetrics| {
        use aicodemem::daemon::SessionOutcome;
        let (mark, extra) = match &s.outcome {
            SessionOutcome::Ingested => ("ingested", String::new()),
            SessionOutcome::Skipped => ("skipped ", String::new()),
            SessionOutcome::Failed(why) => ("FAILED  ", format!("  reason: {why}")),
        };
        println!(
            "    [{i}/{n}] [{mark}] {}  {} msgs  tier={}  llm {:.1}s in {} out {}  {}{extra}",
            s.client, s.messages, s.tier,
            d.duration.as_secs_f64(), d.input_tokens, d.output_tokens, s.session_id);
    };
    let (summary, metrics) =
        aicodemem::daemon::run_once_testrun(&paths, &settings, &mk, now_ms, Some(&on_session), session_filter)?;
    if summary.scanned.is_empty() {
        println!("    (none — nothing new past the quiet period)");
    }

    // Which wiki pages this pass wrote (ingest upsert/append targets, in order).
    println!();
    if summary.pages_written.is_empty() {
        println!("  wiki pages written this pass: (none)");
    } else {
        println!("  wiki pages written this pass ({}):", summary.pages_written.len());
        for p in &summary.pages_written {
            println!("    {p}");
        }
    }

    // LLM cost: how many calls, tokens in/out, and wall-clock spent in the LLM.
    println!();
    println!("  llm calls:  {}", metrics.calls);
    println!("  llm tokens: input {}  ·  output {}  ·  total {}",
        metrics.input_tokens, metrics.output_tokens,
        metrics.input_tokens + metrics.output_tokens);
    // 并发下各 call 的墙钟时间重叠相加，故为累计值，可能超过真实 elapsed。
    println!("  llm time (cumulative): {:.1}s", metrics.duration.as_secs_f64());

    println!();
    println!("{}", aicodemem::daemon::progress::render_summary(
        summary.sessions, summary.ingested, summary.new, started.elapsed().as_secs_f64(), use_color));
    println!("  wiki:       {}", paths.wiki_dir().display());
    println!("  db:         {}", paths.db().display());
    println!("  projections:{}", sandbox.join("projected").display());
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    use aicodemem::config::Settings;
    use aicodemem::crypto::MasterKey;
    use aicodemem::logging::{ColorPolicy, LogLevel};

    // Intercept `scan --testrun` BEFORE any real-home side effects: the prelude
    // below (ensure_layout + load_or_default) would otherwise create the real
    // ~/.aicodemem tree, violating testrun's "never touch real dirs" contract.
    if let Command::Scan { testrun: Some(config_path), session, .. } = &cli.command {
        let color = ColorPolicy::parse("auto")?;
        return run_testrun(config_path, &color, session.as_deref());
    }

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
        Command::Scan { once, reset, yes, no_backup, testrun: _, session: _ } => {
            // testrun is intercepted at the top of main(); unreachable here.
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
            // Pre-computed display value so the web UI never decrypts the key.
            settings.llm.api_key_masked = aicodemem::web::routes::mask_key(&key);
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

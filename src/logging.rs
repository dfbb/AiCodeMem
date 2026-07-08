//! Three-tier logging (crit/info/debug) over `tracing`. File output is always
//! plain (no color); color applies only to TTY stdout. Credentials are never logged.
use anyhow::{anyhow, Result};
use std::path::Path;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum LogLevel {
    Crit,
    Info,
    Debug,
}

impl LogLevel {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "crit" => Ok(Self::Crit),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            other => Err(anyhow!("invalid log level: {other} (expected crit|info|debug)")),
        }
    }
    pub fn to_tracing(self) -> tracing::Level {
        match self {
            Self::Crit => tracing::Level::ERROR,
            Self::Info => tracing::Level::INFO,
            Self::Debug => tracing::Level::DEBUG,
        }
    }
}

pub enum ColorPolicy {
    Auto,
    Always,
    Never,
}

impl ColorPolicy {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            other => Err(anyhow!("invalid color policy: {other}")),
        }
    }
    pub fn enabled(&self, is_tty: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => is_tty,
        }
    }
}

pub fn init(level: LogLevel, color: &ColorPolicy, log_file: &Path, to_stdout: bool) -> Result<()> {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};
    // Suppress the HTTP stack's per-connection DEBUG spam (hyper/reqwest/h2/
    // rustls). It drowns real progress at debug level and carries no signal for
    // this tool. Capped at WARN even when our own level is Debug; RUST_LOG can
    // still override per-target if a network issue needs tracing.
    let filter = EnvFilter::builder()
        .with_default_directive(level.to_tracing().into())
        .from_env_lossy()
        .add_directive("hyper=warn".parse().expect("static directive"))
        .add_directive("hyper_util=warn".parse().expect("static directive"))
        .add_directive("reqwest=warn".parse().expect("static directive"))
        .add_directive("h2=warn".parse().expect("static directive"))
        .add_directive("rustls=warn".parse().expect("static directive"));
    if let Some(parent) = log_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Log files may carry paths/session ids: create 0600 like every other secret-adjacent file.
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(log_file)?;
    let file_layer = fmt::layer().with_ansi(false).with_writer(file);
    let registry = tracing_subscriber::registry().with(filter).with(file_layer);
    if to_stdout {
        let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        let stdout_layer = fmt::layer().with_ansi(color.enabled(is_tty));
        registry.with(stdout_layer).try_init().map_err(|e| anyhow!("init tracing: {e}"))?;
    } else {
        registry.try_init().map_err(|e| anyhow!("init tracing: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_parse_and_mapping() {
        assert_eq!(LogLevel::parse("crit").unwrap(), LogLevel::Crit);
        assert_eq!(LogLevel::parse("info").unwrap(), LogLevel::Info);
        assert_eq!(LogLevel::parse("debug").unwrap(), LogLevel::Debug);
        assert!(LogLevel::parse("trace").is_err());
        assert_eq!(LogLevel::Crit.to_tracing(), tracing::Level::ERROR);
        assert_eq!(LogLevel::Info.to_tracing(), tracing::Level::INFO);
        assert_eq!(LogLevel::Debug.to_tracing(), tracing::Level::DEBUG);
    }

    #[test]
    fn color_policy_respects_tty() {
        assert!(ColorPolicy::parse("always").unwrap().enabled(false));
        assert!(!ColorPolicy::parse("never").unwrap().enabled(true));
        assert!(ColorPolicy::parse("auto").unwrap().enabled(true));
        assert!(!ColorPolicy::parse("auto").unwrap().enabled(false));
    }
}

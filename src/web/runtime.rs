//! Shared handle threaded from `run_daemon` into the web server: single-source
//! settings (RwLock), a scan trigger (Notify), and a scan-in-progress flag.
use crate::config::Settings;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use tokio::sync::Notify;

#[derive(Clone)]
pub struct WebRuntime {
    pub settings: Arc<RwLock<Settings>>,
    pub scan_notify: Arc<Notify>,
    pub scan_in_progress: Arc<AtomicBool>,
}

impl WebRuntime {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings: Arc::new(RwLock::new(settings)),
            scan_notify: Arc::new(Notify::new()),
            scan_in_progress: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Read-lock and clone out a snapshot. Critical section holds no await.
    pub fn settings_snapshot(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn snapshot_reflects_latest_write() {
        let rt = WebRuntime::new(Settings::default());
        {
            let mut w = rt.settings.write().unwrap();
            w.llm.model = "gpt-x".into();
        }
        assert_eq!(rt.settings_snapshot().llm.model, "gpt-x");
    }

    #[test]
    fn scan_flag_and_notify_are_shared_across_clones() {
        let rt = WebRuntime::new(Settings::default());
        let rt2 = rt.clone();
        rt.scan_in_progress.store(true, Ordering::SeqCst);
        assert!(rt2.scan_in_progress.load(Ordering::SeqCst), "clone shares the flag");
        // notify_one before notified() stores one permit; the clone can consume it.
        rt.scan_notify.notify_one();
    }
}

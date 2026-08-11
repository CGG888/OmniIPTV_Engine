//! Configuration hot-reload module
//!
//! Uses the `notify` crate to watch config files and automatically
//! reload configuration without restarting the server.

use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher, Event};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;
use tracing::{info, warn, error};

/// Configuration file watcher
pub struct ConfigWatcher {
    watcher: RecommendedWatcher,
    receiver: Receiver<Result<Event, notify::Error>>,
    watched_paths: Vec<String>,
}

impl ConfigWatcher {
    /// Create a new config watcher
    pub fn new() -> Result<Self, notify::Error> {
        let (tx, rx) = channel();

        let watcher = RecommendedWatcher::new(
            move |res| {
                tx.send(res).ok();
            },
            Config::default()
                .with_poll_interval(Duration::from_secs(2)),
        )?;

        Ok(Self {
            watcher,
            receiver: rx,
            watched_paths: Vec::new(),
        })
    }

    /// Watch a config file or directory
    pub fn watch(&mut self, path: &str) -> Result<(), notify::Error> {
        let path = Path::new(path);

        if path.exists() {
            self.watcher.watch(path, RecursiveMode::NonRecursive)?;
            self.watched_paths.push(path.to_string_lossy().to_string());
            info!("Watching config file: {}", path.display());
        } else {
            warn!("Config file does not exist yet: {}", path.display());
        }

        Ok(())
    }

    /// Check if any config files have changed
    pub fn check_changes(&self) -> Vec<ConfigChange> {
        let mut changes = Vec::new();

        while let Ok(result) = self.receiver.try_recv() {
            match result {
                Ok(event) => {
                    for path in event.paths {
                        let change = ConfigChange {
                            path: path.to_string_lossy().to_string(),
                            kind: event.kind,
                        };
                        changes.push(change);
                    }
                }
                Err(e) => {
                    error!("Config watch error: {}", e);
                }
            }
        }

        changes
    }

    /// Get list of watched paths
    pub fn watched_paths(&self) -> &[String] {
        &self.watched_paths
    }
}

impl Default for ConfigWatcher {
    fn default() -> Self {
        Self::new().unwrap()
    }
}

/// Represents a configuration change
#[derive(Debug, Clone)]
pub struct ConfigChange {
    pub path: String,
    pub kind: notify::EventKind,
}

impl ConfigChange {
    /// Check if this is a modify event
    pub fn is_modify(&self) -> bool {
        matches!(
            self.kind,
            notify::EventKind::Modify(_)
        )
    }

    /// Check if this is a create event
    pub fn is_create(&self) -> bool {
        matches!(
            self.kind,
            notify::EventKind::Create(_)
        )
    }

    /// Check if this is a remove event
    pub fn is_remove(&self) -> bool {
        matches!(
            self.kind,
            notify::EventKind::Remove(_)
        )
    }
}

/// Background config watcher task
pub async fn watch_config_task(
    config_path: String,
    reload_callback: impl Fn(String) + Send + 'static,
) {
    let mut watcher = match ConfigWatcher::new() {
        Ok(w) => w,
        Err(e) => {
            error!("Failed to create config watcher: {}", e);
            return;
        }
    };

    if let Err(e) = watcher.watch(&config_path) {
        error!("Failed to watch config file: {}", e);
        return;
    }

    info!("Config watcher started for: {}", config_path);

    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;

        let changes = watcher.check_changes();
        for change in changes {
            if change.is_modify() || change.is_create() {
                info!("Config file changed: {}", change.path);
                reload_callback(change.path.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_change() {
        // This is a simplified test - actual notify events are complex
        let change = ConfigChange {
            path: "/etc/omniiptv/config.toml".to_string(),
            kind: notify::EventKind::Modify(notify::event::ModifyKind::Any),
        };

        assert!(change.is_modify());
        assert!(!change.is_create());
    }
}

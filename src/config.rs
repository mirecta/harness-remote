use std::path::PathBuf;

use serde::Deserialize;

/// Configuration shared by every subcommand (server, MCP over SSH, CLI).
/// Read from `$HARNESSR_CONFIG` or `/etc/harnessr/config.toml`; every field has a default.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Directory holding `harnessr.db` and uploaded files.
    pub data_dir: PathBuf,
    /// Address the web server binds to (behind nginx).
    pub bind: String,
    /// Public URL of the web UI, used in notifications and links.
    pub base_url: String,
    /// Minutes a claim lasts without a heartbeat.
    pub lease_minutes: i64,
    /// Long side (px) images are scaled down to before being handed to an agent.
    pub agent_image_max_px: u32,
    /// How agents reach this binary over SSH (shown to them in the MCP instructions).
    pub ssh_command: String,
    pub notify: NotifyConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    /// Full ntfy topic URL, e.g. https://ntfy.sh/my-secret-topic
    pub ntfy_url: Option<String>,
    pub ntfy_token: Option<String>,
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("/var/lib/harnessr"),
            bind: "127.0.0.1:8890".into(),
            base_url: "http://localhost:8890".into(),
            lease_minutes: 180,
            agent_image_max_px: 1568,
            ssh_command: "ssh server harnessr".into(),
            notify: NotifyConfig::default(),
        }
    }
}

impl Config {
    pub fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let explicit = path.is_some();
        let path = path.unwrap_or_else(|| PathBuf::from("/etc/harnessr/config.toml"));
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| anyhow::anyhow!("invalid config {}: {e}", path.display()))?,
            Err(e) if !explicit && e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(anyhow::anyhow!("cannot read config {}: {e}", path.display())),
        };
        if let Ok(dir) = std::env::var("HARNESS_DATA_DIR") {
            cfg.data_dir = dir.into();
        }
        if let Ok(bind) = std::env::var("HARNESS_BIND") {
            cfg.bind = bind;
        }
        cfg.base_url = cfg.base_url.trim_end_matches('/').to_string();
        Ok(cfg)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("harnessr.db")
    }

    pub fn files_dir(&self) -> PathBuf {
        self.data_dir.join("files")
    }
}

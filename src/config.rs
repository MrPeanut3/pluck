//! Settings in ~/.config/pluck/config.toml and file locations.

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Client ID of your own app from developer.spotify.com (not a secret).
    pub client_id: String,
    /// Loopback port for the login redirect: http://127.0.0.1:<port>/callback
    #[serde(default = "default_port")]
    pub port: u16,
    /// Spotify Connect device to use when nothing is playing (the librespot name).
    #[serde(default = "default_device")]
    pub device_name: String,
}

fn default_port() -> u16 {
    8898
}
fn default_device() -> String {
    "pluck".into()
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".config"));
    base.join("pluck")
}

pub fn token_path() -> PathBuf {
    config_dir().join("token.json")
}

pub fn socket_path() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("pluck.sock")
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let path = config_dir().join("config.toml");
        let text = std::fs::read_to_string(&path).map_err(|_| {
            format!(
                "No config yet. Create {} with: client_id = \"<your Spotify app's client ID>\"",
                path.display()
            )
        })?;
        let cfg: Config = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if cfg.client_id.trim().is_empty() {
            return Err(format!("{}: client_id is empty", path.display()));
        }
        Ok(cfg)
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }
}

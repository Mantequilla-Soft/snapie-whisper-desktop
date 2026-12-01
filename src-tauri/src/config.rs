use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Base URL of the snapie-whisper API, including `/v1`.
    pub api_base: String,
    /// `sk_` API key or a `tok_` token. Prototype only: stored in a local file.
    pub api_key: String,
    /// Empty = auto-detect.
    pub language: String,
    /// Words to bias towards (names, jargon).
    pub prompt: String,
    /// Global hotkey, e.g. "Alt+Space".
    pub hotkey: String,
    /// Put the previous clipboard text back after pasting.
    pub restore_clipboard: bool,
    /// Send audio in pieces at natural pauses while the user is still talking.
    pub chunking: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_base: "https://whisper.3speak.tv/v1".into(),
            api_key: String::new(),
            language: String::new(),
            prompt: "Hive, Snapie, 3Speak".into(),
            hotkey: default_hotkey().into(),
            restore_clipboard: true,
            chunking: false,
        }
    }
}

/// Alt+Space opens the window menu on Windows (and PowerToys Run), so other
/// platforms get a different default.
pub fn default_hotkey() -> &'static str {
    if cfg!(target_os = "macos") {
        "Alt+Space"
    } else {
        "Ctrl+Shift+Space"
    }
}

fn path(app: &AppHandle) -> anyhow::Result<PathBuf> {
    let dir = app.path().app_config_dir()?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("config.json"))
}

pub fn load(app: &AppHandle) -> Config {
    path(app)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(app: &AppHandle, cfg: &Config) -> anyhow::Result<()> {
    let p = path(app)?;
    std::fs::write(&p, serde_json::to_vec_pretty(cfg)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

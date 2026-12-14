use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub output_dir: PathBuf,
    pub fps: u32,
    pub codec: String,
    pub bitrate_mbps: Option<u32>,
    pub sender: Option<String>,
    pub audio_process: String,
    pub hotkey: String,
    pub ffmpeg: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        let videos = std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Videos"))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            output_dir: videos.join("VRChat"),
            fps: 60,
            codec: "hevc".into(),
            bitrate_mbps: None,
            sender: None,
            audio_process: "VRChat.exe".into(),
            hotkey: "Ctrl+Alt+R".into(),
            ffmpeg: "ffmpeg".into(),
        }
    }
}

pub fn path() -> PathBuf {
    crate::exe_dir().join("spout-recorder.toml")
}

pub fn load() -> Result<Config> {
    let path = path();
    if !path.exists() {
        let cfg = Config::default();
        std::fs::write(&path, toml::to_string_pretty(&cfg)?)
            .with_context(|| format!("write {}", path.display()))?;
        return Ok(cfg);
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let cfg: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    anyhow::ensure!(
        matches!(cfg.codec.as_str(), "hevc" | "h264" | "av1"),
        "codec must be \"hevc\", \"h264\" or \"av1\""
    );
    Ok(cfg)
}

use std::{env, fs, path::PathBuf};

use anyhow::Result;
use hanggang_core::domain::StreamPreset;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub nickname: String,
    pub preset: StreamPreset,
    pub share_game_audio: bool,
    pub window_width: u32,
    pub window_height: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            nickname: env::var("USERNAME").ok().filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Player".into()),
            preset: StreamPreset::P720Fps30,
            share_game_audio: true,
            window_width: 1180,
            window_height: 720,
        }
    }
}

fn path() -> PathBuf {
    env::var_os("APPDATA").filter(|p| !p.is_empty())
        .map(|dir| PathBuf::from(dir).join("HangGangView").join("config.json"))
        .unwrap_or_else(|| PathBuf::from("./hanggangview.json"))
}

impl Config {
    pub fn load() -> Self {
        let mut config: Self = fs::read(path()).ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        config.window_width = config.window_width.clamp(660, 16384);
        config.window_height = config.window_height.clamp(440, 16384);
        config.nickname = config.nickname.chars().take(24).collect();
        config
    }

    pub fn save(&self) -> Result<()> {
        let dest = path();
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, dest)?;
        Ok(())
    }
}

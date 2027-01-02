use std::{
    env, fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use hanggang_core::domain::StreamPreset;
use rand::RngCore;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSquad {
    pub id: String,
    pub name: String,
    pub ticket: String,
    pub is_host: bool,
    #[serde(default)]
    pub room_secret: Option<[u8; 16]>,
    #[serde(default)]
    pub last_used_unix: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub nickname: String,
    pub preset: StreamPreset,
    pub share_game_audio: bool,
    pub self_preview: bool,
    pub pip_opacity: u8,
    pub window_width: u32,
    pub window_height: u32,
    pub host_secret_key: Option<[u8; 32]>,
    pub saved_squads: Vec<SavedSquad>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            nickname: env::var("USERNAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Player".into()),
            preset: StreamPreset::P1080Fps60,
            share_game_audio: true,
            self_preview: true,
            pip_opacity: 95,
            window_width: 1220,
            window_height: 740,
            host_secret_key: None,
            saved_squads: Vec::new(),
        }
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn path() -> PathBuf {
    env::var_os("APPDATA")
        .filter(|p| !p.is_empty())
        .map(|dir| PathBuf::from(dir).join("HangGangView").join("config.json"))
        .unwrap_or_else(|| PathBuf::from("./hanggangview.json"))
}

impl Config {
    pub fn load() -> Self {
        let mut config: Self = fs::read(path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        config.window_width = config.window_width.clamp(660, 16384);
        config.window_height = config.window_height.clamp(440, 16384);
        config.pip_opacity = config.pip_opacity.clamp(45, 100);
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

    pub fn ensure_host_key(&mut self) -> [u8; 32] {
        if let Some(key) = self.host_secret_key {
            return key;
        }
        let mut key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        self.host_secret_key = Some(key);
        key
    }

    pub fn upsert_squad(&mut self, mut squad: SavedSquad) {
        squad.last_used_unix = now_unix();
        if let Some(existing) = self
            .saved_squads
            .iter_mut()
            .find(|s| s.id == squad.id || (!squad.ticket.is_empty() && s.ticket == squad.ticket))
        {
            existing.name = squad.name;
            existing.ticket = squad.ticket;
            existing.is_host = squad.is_host;
            if squad.room_secret.is_some() {
                existing.room_secret = squad.room_secret;
            }
            existing.last_used_unix = squad.last_used_unix;
        } else {
            self.saved_squads.insert(0, squad);
        }
        self.saved_squads.sort_by(|a, b| b.last_used_unix.cmp(&a.last_used_unix));
        self.saved_squads.truncate(8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_squad_upsert_deduplicates_and_orders_recent_first() {
        let mut cfg = Config::default();
        cfg.upsert_squad(SavedSquad {
            id: "a".into(),
            name: "타르코프".into(),
            ticket: "HGV1-aaa".into(),
            is_host: true,
            room_secret: Some([1; 16]),
            last_used_unix: 0,
        });
        cfg.upsert_squad(SavedSquad {
            id: "b".into(),
            name: "배그".into(),
            ticket: "HGV1-bbb".into(),
            is_host: false,
            room_secret: None,
            last_used_unix: 0,
        });
        cfg.upsert_squad(SavedSquad {
            id: "a".into(),
            name: "타르코프 고정팟".into(),
            ticket: "HGV1-aaa".into(),
            is_host: true,
            room_secret: Some([1; 16]),
            last_used_unix: 0,
        });
        assert_eq!(cfg.saved_squads.len(), 2);
        assert_eq!(cfg.saved_squads[0].name, "타르코프 고정팟");
    }
}

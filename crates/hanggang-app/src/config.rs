use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use hanggang_core::{domain::StreamPreset, protocol::RoomTicket};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VideoFit {
    #[default]
    Contain,
    Cover,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub nickname: String,
    pub preset: StreamPreset,
    pub share_game_audio: bool,
    pub self_preview: bool,
    pub pip_opacity: u8,
    pub view_layout: String,
    pub split_direction: String,
    pub video_fit: VideoFit,
    pub include_self_in_grid: bool,
    pub split_ratio: f32,
    pub spotlight_ratio: f32,
    pub minimal_hud: bool,
    pub dock_auto_hide: bool,
    pub window_width: u32,
    pub window_height: u32,
    pub host_secret_key: Option<[u8; 32]>,
    pub saved_squads: Vec<SavedSquad>,
    #[serde(skip)]
    save_blocked: bool,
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
            view_layout: "auto".into(),
            split_direction: "auto".into(),
            video_fit: VideoFit::Contain,
            include_self_in_grid: false,
            split_ratio: 0.5,
            spotlight_ratio: 0.74,
            minimal_hud: false,
            dock_auto_hide: true,
            window_width: 1220,
            window_height: 740,
            host_secret_key: None,
            saved_squads: Vec::new(),
            save_blocked: false,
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
        Self::load_from(&path())
    }

    fn load_from(path: &Path) -> Self {
        let result = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes).context("invalid config JSON"),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("could not read config"),
        };
        let mut config = result.unwrap_or_else(|error| {
            let backup = path.with_extension("json.corrupt.bak");
            tracing::warn!(?path, ?backup, %error, "config unavailable, using defaults");
            // Renaming also works when the file cannot be read. Never replace an earlier backup.
            let save_blocked = match backup.try_exists() {
                Ok(true) => {
                    tracing::warn!(?backup, "existing backup retained, disabling saves to protect both files");
                    true
                }
                Ok(false) if path.is_file() => {
                    if let Err(error) = fs::rename(path, &backup) {
                        tracing::warn!(%error, "config backup failed, disabling saves");
                        true
                    } else {
                        false
                    }
                }
                _ => true,
            };
            Self { save_blocked, ..Self::default() }
        });
        config.window_width = config.window_width.clamp(660, 16384);
        config.window_height = config.window_height.clamp(440, 16384);
        config.pip_opacity = config.pip_opacity.clamp(45, 100);
        config.normalize_view();
        config.nickname = config.nickname.chars().take(24).collect();
        config
    }

    pub fn normalize_view(&mut self) {
        if !matches!(self.view_layout.as_str(), "auto" | "quad" | "spotlight") {
            self.view_layout = "auto".into();
        }
        if !matches!(self.split_direction.as_str(), "auto" | "horizontal" | "vertical") {
            self.split_direction = "auto".into();
        }
        self.split_ratio = self.split_ratio.clamp(0.35, 0.65);
        self.spotlight_ratio = self.spotlight_ratio.clamp(0.55, 0.82);
    }

    pub fn save_error(&self) -> Option<&'static str> {
        self.save_blocked.then_some("기존 설정을 보호하기 위해 저장을 중단했습니다. 설정 파일과 백업을 확인하세요")
    }

    pub fn save(&self) -> Result<()> {
        if let Some(error) = self.save_error() {
            bail!("{error}");
        }
        let dest = path();
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, dest)?;
        Ok(())
    }

    pub fn ensure_host_key(&mut self) -> Result<[u8; 32]> {
        if let Some(key) = self.host_secret_key {
            return Ok(key);
        }
        let mut key = [0u8; 32];
        rand::rngs::OsRng.try_fill_bytes(&mut key).context("방장 키를 생성할 수 없습니다")?;
        self.host_secret_key = Some(key);
        Ok(key)
    }

    pub fn delete_squad(&mut self, id: &str) -> bool {
        let before = self.saved_squads.len();
        self.saved_squads.retain(|s| s.id != id);
        self.saved_squads.len() != before
    }

    pub fn update_guest_ticket(&mut self, id: &str, ticket: &str) {
        if let Some(squad) = self.saved_squads.iter_mut().find(|s| !s.is_host && s.id == id) {
            ticket.clone_into(&mut squad.ticket);
        }
    }

    pub fn upsert_squad(&mut self, mut squad: SavedSquad) -> String {
        squad.last_used_unix = now_unix();
        let identity = |ticket: &str| RoomTicket::decode(ticket).ok()
            .map(|t| (t.host.id, t.room_secret));
        let guest = if squad.is_host { None } else { identity(&squad.ticket) };
        let mut preserved = false;
        self.saved_squads.retain(|old| {
            let matches = old.is_host == squad.is_host && (old.id == squad.id
                || (!squad.ticket.is_empty() && old.ticket == squad.ticket)
                || (guest.is_some() && identity(&old.ticket) == guest));
            if matches && !preserved {
                squad.id.clone_from(&old.id);
                squad.room_secret = squad.room_secret.or(old.room_secret);
                preserved = true;
            }
            !matches
        });
        self.saved_squads.insert(0, squad);
        self.saved_squads.truncate(8);
        self.saved_squads[0].id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshed_guest_ticket_reuses_the_saved_entry() {
        let mut cfg = Config::default();
        let save = |id: &str, host: u8, secret: u8| SavedSquad {
            id: id.into(),
            name: id.into(),
            ticket: RoomTicket {
                host: iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&[host; 32]).public()),
                room_secret: [secret; 16],
                host_name: id.into(),
                squad_name: id.into(),
            }.encode().unwrap(),
            is_host: false,
            room_secret: None,
            last_used_unix: 0,
        };
        cfg.upsert_squad(save("first", 7, 1));
        cfg.upsert_squad(save("other host", 8, 1));
        cfg.upsert_squad(save("other room", 7, 2));
        let updated = save("renamed", 7, 1);
        let active_id = cfg.upsert_squad(updated.clone());
        assert_eq!(active_id, "first");
        assert_eq!(cfg.saved_squads.len(), 3);
        assert_eq!(cfg.saved_squads[0].id, "first");
        assert_eq!(cfg.saved_squads[0].ticket, updated.ticket);
    }

    #[test]
    fn migration_only_refreshes_the_active_guest_invitation() {
        let mut cfg = Config::default();
        for id in ["guest", "another", "host"] {
            cfg.upsert_squad(SavedSquad {
                id: id.into(), name: id.into(), ticket: format!("old-{id}"),
                is_host: id == "host", room_secret: (id == "host").then_some([7; 16]),
                last_used_unix: 0,
            });
        }
        cfg.update_guest_ticket("guest", "new-ticket");
        cfg.update_guest_ticket("host", "changed-host");
        cfg.update_guest_ticket("missing", "ignored");
        assert_eq!(cfg.saved_squads.len(), 3);
        assert_eq!(cfg.saved_squads[0].ticket, "old-host");
        assert_eq!(cfg.saved_squads[0].room_secret, Some([7; 16]));
        assert_eq!(cfg.saved_squads[1].ticket, "old-another");
        assert_eq!(cfg.saved_squads[2].ticket, "new-ticket");
    }

    #[test]
    fn missing_view_fields_and_ratio_limits() {
        let mut cfg: Config = serde_json::from_str(r#"{"split_ratio":0,"spotlight_ratio":1}"#).unwrap();
        cfg.normalize_view();
        assert!(cfg.dock_auto_hide);
        assert_eq!(cfg.video_fit, VideoFit::Contain);
        assert_eq!(cfg.view_layout, "auto");
        assert_eq!((cfg.split_ratio, cfg.spotlight_ratio), (0.35, 0.82));
    }

    #[test]
    fn corrupt_config_preserves_the_first_backup() {
        let dir = env::temp_dir().join(format!("hgv-config-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config.json");
        for bytes in ["{broken", "also broken"] {
            fs::write(&path, bytes).unwrap();
            let loaded = Config::load_from(&path);
            assert_eq!(loaded.preset, StreamPreset::default());
            assert_eq!(loaded.save_blocked, bytes == "also broken");
            assert_eq!(fs::read_to_string(dir.join("config.json.corrupt.bak")).unwrap(), "{broken");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "also broken");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delete_squad_removes_only_the_requested_id() {
        let mut cfg = Config::default();
        for id in ["a", "b"] {
            cfg.upsert_squad(SavedSquad {
                id: id.into(),
                name: "team".into(),
                ticket: format!("ticket-{id}"),
                is_host: false,
                room_secret: None,
                last_used_unix: 0,
            });
        }
        assert!(cfg.delete_squad("a"));
        assert!(!cfg.delete_squad("a"));
        assert_eq!(cfg.saved_squads.len(), 1);
        assert_eq!(cfg.saved_squads[0].id, "b");
    }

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

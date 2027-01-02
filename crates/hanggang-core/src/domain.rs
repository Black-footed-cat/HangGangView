use serde::{Deserialize, Serialize};

pub const MAX_ROOM_PEERS: usize = 4;
pub const ALPN: &[u8] = b"hanggangview/1";
pub const DEFAULT_ASPECT: f32 = 16.0 / 9.0;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PeerId(pub String);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamPreset {
    P720Fps30,
    P720Fps60,
    P1080Fps30,
    #[default]
    P1080Fps60,
    P1440Fps60,
}

impl StreamPreset {
    pub const ALL: [Self; 5] = [
        Self::P720Fps30,
        Self::P720Fps60,
        Self::P1080Fps30,
        Self::P1080Fps60,
        Self::P1440Fps60,
    ];

    pub const fn width(self) -> u32 {
        match self {
            Self::P720Fps30 | Self::P720Fps60 => 1280,
            Self::P1080Fps30 | Self::P1080Fps60 => 1920,
            Self::P1440Fps60 => 2560,
        }
    }

    pub const fn height(self) -> u32 {
        match self {
            Self::P720Fps30 | Self::P720Fps60 => 720,
            Self::P1080Fps30 | Self::P1080Fps60 => 1080,
            Self::P1440Fps60 => 1440,
        }
    }

    pub const fn fps(self) -> u32 {
        match self {
            Self::P720Fps30 | Self::P1080Fps30 => 30,
            Self::P720Fps60 | Self::P1080Fps60 | Self::P1440Fps60 => 60,
        }
    }

    pub const fn bitrate_kbps(self) -> u32 {
        match self {
            Self::P720Fps30 => 2500,
            Self::P720Fps60 => 4500,
            Self::P1080Fps30 => 5000,
            Self::P1080Fps60 => 8500,
            Self::P1440Fps60 => 14000,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::P720Fps30 => "720p30",
            Self::P720Fps60 => "720p60",
            Self::P1080Fps30 => "1080p30",
            Self::P1080Fps60 => "1080p60",
            Self::P1440Fps60 => "1440p60",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum RoomState {
    #[default]
    Lobby,
    Connecting,
    Active(ActiveRoom),
}

#[derive(Clone, Debug)]
pub struct ActiveRoom {
    pub is_host: bool,
    pub squad_name: String,
    pub ticket: String,
    pub self_id: PeerId,
    pub self_name: String,
    pub peers: Vec<RemotePeer>,
    pub layout: LayoutMode,
}

#[derive(Clone, Debug)]
pub struct RemotePeer {
    pub id: PeerId,
    pub name: String,
    pub connected: bool,
    pub video_live: bool,
    pub audio_live: bool,
    pub video_paused_by_me: bool,
    pub audio_muted_by_me: bool,
    pub audio_volume: f32,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub rtt_ms: u32,
    pub direct_p2p: Option<bool>,
}

impl RemotePeer {
    pub fn new(id: PeerId, name: String) -> Self {
        Self {
            id,
            name,
            connected: true,
            video_live: false,
            audio_live: false,
            video_paused_by_me: false,
            audio_muted_by_me: false,
            audio_volume: 0.8,
            width: 0,
            height: 0,
            fps: 0.0,
            rtt_ms: 0,
            direct_p2p: None,
        }
    }

    pub fn set_audio_volume(&mut self, volume: f32) {
        self.audio_volume = if volume.is_finite() {
            volume.clamp(0.0, 1.5)
        } else {
            0.8
        };
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LayoutMode {
    #[default]
    AutoGrid,
    Focused(PeerId),
}

impl ActiveRoom {
    /// Refresh identity without resetting local volume, mute, or pause controls.
    pub fn upsert_peer(&mut self, id: PeerId, name: String) {
        if id == self.self_id {
            return;
        }
        if let Some(peer) = self.peers.iter_mut().find(|p| p.id == id) {
            peer.name = name;
            peer.connected = true;
        } else if self.peers.len() < MAX_ROOM_PEERS - 1 {
            self.peers.push(RemotePeer::new(id, name));
        }
    }

    pub fn remove_peer(&mut self, id: &PeerId) {
        self.peers.retain(|peer| &peer.id != id);
        if matches!(&self.layout, LayoutMode::Focused(current) if current == id) {
            self.layout = LayoutMode::AutoGrid;
        }
    }

    pub fn toggle_focus(&mut self, id: PeerId) {
        self.layout = if matches!(&self.layout, LayoutMode::Focused(current) if current == &id) {
            LayoutMode::AutoGrid
        } else {
            LayoutMode::Focused(id)
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_720p30_round_trips_without_upgrading() {
        let preset = StreamPreset::P720Fps30;
        assert_eq!((preset.width(), preset.height()), (1280, 720));
        assert_eq!((preset.fps(), preset.bitrate_kbps()), (30, 2500));
        assert_eq!(preset.label(), "720p30");
        assert_eq!(StreamPreset::ALL[0], preset);
        let json = serde_json::to_string(&preset).unwrap();
        assert_eq!(json, r#""P720Fps30""#);
        assert_eq!(serde_json::from_str::<StreamPreset>(&json).unwrap(), preset);
    }

    #[test]
    fn room_limits_and_preferences() {
        let mut room = ActiveRoom {
            is_host: true,
            squad_name: String::new(),
            ticket: String::new(),
            self_id: PeerId("me".into()),
            self_name: "me".into(),
            peers: Vec::new(),
            layout: LayoutMode::AutoGrid,
        };
        for name in ["me", "a", "b", "c", "d"] {
            room.upsert_peer(PeerId(name.into()), name.into());
        }
        assert_eq!(room.peers.len(), 3);
        let id = PeerId("a".into());
        assert_eq!(room.peers[0].direct_p2p, None);
        room.peers[0].set_audio_volume(2.0);
        room.upsert_peer(id.clone(), "renamed".into());
        assert_eq!(room.peers[0].audio_volume, 1.5);
        room.toggle_focus(id.clone());
        room.remove_peer(&id);
        assert_eq!(room.layout, LayoutMode::AutoGrid);
        assert_eq!(room.peers.len(), 2);
    }
}

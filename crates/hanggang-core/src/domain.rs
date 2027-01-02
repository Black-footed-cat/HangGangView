use serde::{Deserialize, Serialize};

pub const MAX_ROOM_PEERS: usize = 4;
pub const ALPN: &[u8] = b"hanggangview/1";
const DEFAULT_ASPECT: f32 = 16.0 / 9.0;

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
    pub direct_p2p: bool,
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
            direct_p2p: false,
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

    pub fn visible_video_peers(&self) -> Vec<(PeerId, f32)> {
        self.peers
            .iter()
            .filter(|p| p.connected && p.video_live && !p.video_paused_by_me)
            .map(|p| {
                let aspect = if p.width == 0 || p.height == 0 {
                    DEFAULT_ASPECT
                } else {
                    p.width as f32 / p.height as f32
                };
                (p.id.clone(), aspect)
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedTile {
    pub peer_id: PeerId,
    pub rect: TileRect,
}

fn fit(cell: TileRect, (id, aspect): &(PeerId, f32)) -> PlacedTile {
    let aspect = if aspect.is_finite() && *aspect > 0.1 {
        *aspect
    } else {
        DEFAULT_ASPECT
    };
    let width = cell.width.min(cell.height * aspect);
    let height = cell.height.min(cell.width / aspect);
    PlacedTile {
        peer_id: id.clone(),
        rect: TileRect {
            x: cell.x + (cell.width - width) * 0.5,
            y: cell.y + (cell.height - height) * 0.5,
            width,
            height,
        },
    }
}

fn split_axis(length: f32, count: usize, gutter: f32) -> (f32, f32) {
    if count == 1 {
        return (length, 0.0);
    }
    let gaps = (count - 1) as f32;
    let mut gap = gutter.max(0.0);
    if gap * gaps >= length {
        gap = length / count as f32;
    }
    ((length - gap * gaps) / count as f32, gap)
}

pub fn compute_tile_layout(
    stage: TileRect,
    active_peers: &[(PeerId, f32)],
    mode: &LayoutMode,
    gutter: f32,
) -> Vec<PlacedTile> {
    if stage.width <= 0.0 || stage.height <= 0.0 || active_peers.is_empty() {
        return Vec::new();
    }
    let focused = match mode {
        LayoutMode::Focused(id) => active_peers.iter().find(|(peer_id, _)| peer_id == id),
        LayoutMode::AutoGrid => None,
    };
    if let Some(peer) = focused {
        return vec![fit(stage, peer)];
    }

    let count = active_peers.len().min(MAX_ROOM_PEERS - 1);
    let columns = match count {
        2 if stage.width >= stage.height => 2,
        3 if stage.width >= stage.height * 1.1 => 2,
        _ => 1,
    };
    let rows = count.div_ceil(columns);
    let (width, gap_x) = split_axis(stage.width, columns, gutter);
    let (height, gap_y) = split_axis(stage.height, rows, gutter);

    let mut tiles: Vec<_> = active_peers[..count]
        .iter()
        .enumerate()
        .map(|(i, peer)| {
            let y = stage.y + (i / columns) as f32 * (height + gap_y);
            // Avoid rounding a fractional last row past the stage edge.
            let cell = TileRect {
                x: stage.x + (stage.width - width) * 0.5,
                y,
                width,
                height: height.min(stage.y + stage.height - y),
            };
            fit(cell, peer)
        })
        .collect();

    if columns == 2 {
        // Pack the fitted video edges, leaving any spare space outside the pair.
        let (pair, rest) = tiles.split_at_mut(2);
        let total_width = pair[0].rect.width + gap_x + pair[1].rect.width;
        pair[0].rect.x = stage.x + (stage.width - total_width) * 0.5;
        pair[1].rect.x = pair[0].rect.x + pair[0].rect.width + gap_x;

        if let Some(bottom) = rest.first_mut() {
            // Align both lower edges to the gutter even for mixed aspect ratios.
            let top_height = pair[0].rect.height.max(pair[1].rect.height);
            let total_height = top_height + gap_y + bottom.rect.height;
            let top = stage.y + (stage.height - total_height) * 0.5;
            for tile in pair {
                tile.rect.y = top + (top_height - tile.rect.height);
            }
            bottom.rect.y = top + top_height + gap_y;
        }
    }
    tiles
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

    fn stage(width: f32, height: f32) -> TileRect {
        TileRect { x: 17.0, y: 23.0, width, height }
    }

    fn feeds() -> [(PeerId, f32); 3] {
        [(PeerId("a".into()), 0.0), (PeerId("b".into()), 1.0), (PeerId("c".into()), 1.5)]
    }

    fn check(stage: TileRect, tiles: &[PlacedTile], gap: f32) {
        for (i, tile) in tiles.iter().enumerate() {
            let a = tile.rect;
            assert!(a.width > 0.0 && a.height > 0.0);
            assert!(a.x >= stage.x && a.y >= stage.y);
            assert!(a.x + a.width <= stage.x + stage.width + 0.001);
            assert!(a.y + a.height <= stage.y + stage.height + 0.001);
            for other in &tiles[..i] {
                let b = other.rect;
                assert!(
                    a.x + a.width + gap <= b.x + 0.001
                        || b.x + b.width + gap <= a.x + 0.001
                        || a.y + a.height + gap <= b.y + 0.001
                        || b.y + b.height + gap <= a.y + 0.001
                );
            }
        }
    }

    #[test]
    fn grid_geometry() {
        for area in [stage(1920.0, 1080.0), stage(1080.0, 1920.0)] {
            for n in 0..=3 {
                let tiles = compute_tile_layout(area, &feeds()[..n], &LayoutMode::AutoGrid, 8.0);
                assert_eq!(tiles.len(), n);
                check(area, &tiles, 8.0);
                if n > 0 {
                    let a = tiles[0].rect;
                    assert!((a.width / a.height - DEFAULT_ASPECT).abs() < 0.001);
                }
                if n > 1 {
                    let (a, b) = (tiles[0].rect, tiles[1].rect);
                    if area.width >= area.height {
                        assert!((b.x - (a.x + a.width) - 8.0).abs() < 0.001);
                    } else {
                        assert!(a.y + a.height + 8.0 <= b.y);
                    }
                }
                if n == 3 {
                    let c = tiles[2].rect;
                    assert!(c.y > tiles[1].rect.y);
                    assert!((c.x + c.width * 0.5 - area.x - area.width * 0.5).abs() < 0.001);
                }
            }
        }
        let tiny = stage(3.0, 5.0);
        check(tiny, &compute_tile_layout(tiny, &feeds(), &LayoutMode::AutoGrid, 8.0), 0.0);
    }

    #[test]
    fn landscape_grid_centers_fitted_rows_with_exact_gutters() {
        let mixed = feeds();
        let widescreen = feeds().map(|(id, _)| (id, DEFAULT_ASPECT));
        for area in [stage(640., 318.), stage(1160., 598.), stage(900., 800.), stage(2000., 400.)] {
            for (peers, gap) in [(&widescreen, 8.), (&mixed, 5.)] {
                for count in [2, 3] {
                    let tiles = compute_tile_layout(area, &peers[..count], &LayoutMode::AutoGrid, gap);
                    check(area, &tiles, gap);
                    let (left, right) = (tiles[0].rect, tiles[1].rect);
                    let left_margin = left.x - area.x;
                    let right_margin = area.x + area.width - (right.x + right.width);
                    assert!((left_margin - right_margin).abs() < 0.001);
                    assert!((right.x - (left.x + left.width) - gap).abs() < 0.001);
                    if count == 3 {
                        let bottom = tiles[2].rect;
                        let top_margin = left.y.min(right.y) - area.y;
                        let bottom_margin = area.y + area.height - (bottom.y + bottom.height);
                        assert!((top_margin - bottom_margin).abs() < 0.001);
                        assert!((bottom.y - (left.y + left.height) - gap).abs() < 0.001);
                        assert!((bottom.y - (right.y + right.height) - gap).abs() < 0.001);
                    }
                }
            }
        }
    }

    #[test]
    fn focus_and_fallback() {
        let area = stage(1280.0, 720.0);
        let peers = feeds();
        let focus = LayoutMode::Focused(peers[1].0.clone());
        let tiles = compute_tile_layout(area, &peers, &focus, 8.0);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].peer_id, peers[1].0);
        assert_eq!(tiles[0].rect.width, 720.0);
        check(area, &tiles, 8.0);
        assert_eq!(
            compute_tile_layout(area, &peers[..1], &focus, 8.0),
            compute_tile_layout(area, &peers[..1], &LayoutMode::AutoGrid, 8.0)
        );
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
        room.peers[0].video_live = true;
        room.peers[0].set_audio_volume(2.0);
        room.upsert_peer(id.clone(), "renamed".into());
        assert_eq!(room.peers[0].audio_volume, 1.5);
        assert_eq!(room.visible_video_peers(), vec![(id.clone(), DEFAULT_ASPECT)]);
        room.toggle_focus(id.clone());
        room.remove_peer(&id);
        assert_eq!(room.layout, LayoutMode::AutoGrid);
        assert!(room.visible_video_peers().is_empty());
    }
}

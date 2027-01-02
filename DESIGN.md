# HangGangView v2 — Obsidian Studio

HangGangView v2 pairs a zero-copy Windows D3D11/WGC/Media Foundation/iroh P2P video engine with a transparent WebView2 (`wry`) Obsidian Studio UI layered via DirectComposition.

## Core Architecture

- **Zero-Copy Video Layer (`D3dRenderer`)**: DirectComposition (`IDCompositionDevice` + `CreateTargetForHwnd(hwnd, false)` + `CreateSwapChainForComposition`) renders up to four hardware-decoded NV12 streams (`720p60`, `1080p30`, `1080p60`, `1440p60`) plus zero-copy local self-preview directly underneath the transparent WebView2 child HWND.
- **Transparent UI Layer (`crates/hanggang-app/ui/index.html`)**: Served offline from embedded binary bytes via `hgv://localhost/` (`Pretendard` Regular/Medium/SemiBold bundled locally). Reports exact DOM bounding boxes for every video tile and self-preview card (`tileRects`) so D3D11 aligns video surfaces pixel-for-pixel behind transparent tile slots.
- **Serverless Persistent Squads**: Hosts generate and persist a deterministic `iroh::SecretKey` and per-squad `room_secret` in `config.json`. Invite codes (`HGV1-...`) are shared once; subsequent sessions reconnect with a single click from the Saved Squads lobby.
- **Tactical Ping**: Right-clicking (or `Alt+Click`) any teammate feed broadcasts normalized `(nx, ny)` coordinates over the P2P QUIC control stream (`ControlMessage::TacticalPing`) and displays an animated ring + caller tag across the squad.
- **Always-On-Top Mini-PIP (`F10`)**: Collapses the window to a borderless `440×248` always-on-top viewport with quick teammate switching and restores normal bounds on exit.
- **Visual Window Picker**: Captures on-demand `240×135` `PrintWindow` PNG thumbnails when opening the source picker.

## Palette & Motion

- Canvas `#07080A`, frosted top-lit glass `rgba(15, 18, 25, 0.76)` with `backdrop-filter: blur(26px)` and top specular hairline, monochrome primary actions `#F5F7FA`, muted obsidian mint `#3FCF8E`, refined coral `#FF453A`, WCAG AA muted text `#8A93A5`, minimum functional text `11px`.

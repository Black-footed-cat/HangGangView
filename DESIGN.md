# HangGangView — Obsidian Hardware

HangGangView is a lightweight Windows screen-sharing app for squads of one to four. Keep teammate feeds in the foreground. Use a single frameless title bar and a floating top-lit glass capsule dock, with no permanent sidebar. Keep idle CPU at zero: animate only short interaction transitions (140–160ms) and let input, network events, and video frames wake the UI.

## Palette and Typography

- **Canvas & Void**: `#07080A` across the window background, title bar, stage gutters, and D3D11 tile-edge SDF blend.
- **Top-Lit Glass Surfaces**: Cards (`#101217`), floating dock (`rgba(17, 20, 27, 95%)`), and popovers (`rgba(18, 21, 29, 97%)`) carry a faint top sheen gradient, thin perimeter hairline (`rgba(245, 247, 250, 7%)`), and a crisp top-edge specular hairline (`rgba(245, 247, 250, 12%)`).
- **Inputs & Controls**: Recessed wells use `#0B0D12`; raised pills use `#181C25` (`#1F2430` hover, `#282E3D` active). Dock secondary controls stay borderless at rest and elevate only on hover or active state.
- **Ink & Semantic Accents**: Primary text and solid primary CTAs use `#F5F7FA` (pressed `#DADFE8`); secondary labels use `#9CA3B2`; quiet hints use `#6E7585`. Muted mint `#3FCF8E` signals active connection and game audio; coral `#FF453A` marks live sharing and stop states (`rgba(255, 69, 58, 12%)` tint with `#FFD0CC` text).
- **Fonts**: Embed **Pretendard** (`Regular`, `Medium`, `SemiBold`) directly in the binary so typography renders identically on every Windows machine without relying on Malgun Gothic. Use `Consolas` (with monospace fallback) for `F9` keycaps, executable names, percentages, and FPS/RTT telemetry.

## Window and Lobby

- The frameless window defaults to `1180×720pt` and supports down to `660×440pt`, reserving `6pt` for DPI-scaled resize edges. Double-clicking the draggable title area toggles maximize.
- The `42pt` title bar starts with a minimal dual-pane vector brand mark and `HangGangView` wordmark. In an active room, show borderless status readouts (`5pt` dot + low-saturation text) for squad count and live sharing state, followed by hover-only ghost actions (`초대 복사` / `복사됨` with mint check, `나가기`) before the `44pt` window controls.
- Center a `404pt` top-lit glass card (`22pt` corners, `30pt` side padding) over a restrained obsidian top radial glow. No marketing subtitle copy. Inside: brand emblem + title, an animated sliding segmented control (`방 만들기` / `초대 코드 입장`), `44pt` nickname and optional invite fields, a solid `#F5F7FA` `46pt` primary CTA, and a `34pt` coral error pill when needed. Selecting Join focuses the invite field immediately for paste and Enter.

## Stage, Dock, and Popovers

- Leave `10pt` around the stage and `8pt` between tiles. Render D3D11 video tiles with `12pt` DPI-scaled SDF rounded corners. Until the first frame arrives, show a quiet `#0B0D12` tile with a `5pt` muted dot and `연결 중`.
- With no active video feeds, center four `108pt` squircle member cards (`16pt` corners) across up to `480pt`. Occupied cards show a ringed initial avatar, name, and `5pt` status dot; empty slots use soft recessed squircles with a centered `+` and `초대` action (no dashed borders). Below: one quiet title and one compact `F9` hint line.
- Inset tile badges and hover controls by `10pt`. Bottom-left frosted pills (`14pt` radius) show a `5pt` mint dot, name, and inline mute when audio is live. Top-right hover HUDs fade smoothly (`140ms`) and expose FPS/RTT telemetry, mute, mint-filled volume slider, pause/resume, and focus toggle.
- Center the **640×52pt floating glass capsule dock** (`548×52pt` below `820pt`, `16pt` corners) `16pt` above the bottom edge. Inside: monochrome/coral Share CTA with `F9` keycap, hairline divider, and borderless Source, Quality, Game Audio (mint-tinted when active), and Mixer controls.
- Source (`376pt`) and Quality (`156pt`) popovers float `8pt` above the dock as top-lit glass cards and consume outside clicks. In-place Mixer keeps the same bottom edge, expands to `64pt` tall (up to `760pt` wide), and hosts per-peer gain, mute, and pause controls alongside Share and Close. `Esc` closes popovers/mixer before leaving focus.

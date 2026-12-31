# HangGangView — Design & UX Contract

## Product Truth
- **Purpose**: Ultra-lightweight native Windows screen-sharing app for 1–4 friends (Tarkov / FPS squad) replacing Discord screen share without VRAM/RAM overhead.
- **Mode**: `Operate` — live teammate feeds are 100% the hero; UI chrome recedes completely until needed.
- **Zero-Slop Rule**: No neon glows, no rainbow gradients, no glassmorphism blur spam, no 1px gray table borders, no telemetry vomit on idle tiles, no fake animations.

## Color & Tonal Ladder (Dark Mode Native)
- `--void`: `#000000` (outer frame, 8px video tile gutters, canvas void)
- `--panel`: `#121212` (bottom control dock, lobby card, popover menus)
- `--elev`: `#1A1A1A` (input fields, segmented track, secondary buttons)
- `--hover`: `#242424` (hovered controls, active menu row)
- `--active`: `#2E2E2E` (pressed state)
- `--ink`: `#F2F2F2` (primary labels, active peer names)
- `--ink-2`: `#A3A3A3` (secondary labels, metadata, inactive controls)
- `--ink-3`: `#666666` (hints, placeholders, muted icons)
- `--accent`: `#E5E5E5` / `#10B981` (primary CTA uses crisp high-contrast light pill `#F2F2F2` with `#0A0A0A` ink; live status uses quiet emerald `#22C55E` 4px dot; live stop/danger uses muted crimson `#EF4444` only when actively broadcasting or disconnecting)

## Geometry & Spacing
- Window: Frameless Win32 (`decorations: false`), custom `36px` top bar with drag region and quiet window controls.
- Video Stage: Pure `#000000` background, `8px` outer margin, `8px` gutters between tiles, `8px` smooth SDF rounded corners on every video tile.
- Bottom Control Dock: Slim `52px` borderless tonal bar (`#121212`, `8px` radius, `8px` margin from bottom/sides).
- Typography: Windows native `Malgun Gothic` (Korean + Latin crispness) paired with `Segoe UI` fallback; tabular figures for FPS/ms readouts.

## Layout & Interaction Rules
1. **Lobby**: Single centered `#121212` card (`380px` wide) on `#000000` void. Nickname field + `방 만들기` primary button + 1-line invite code paste input (`Enter` to join). No onboarding carousel, no account/login.
2. **In-Room Stage (0–3 remote feeds)**:
   - Self preview is **OFF by default** so zero screen space or GPU decode is wasted.
   - 0 streams: Calm centered empty state (`공유 중인 팀원이 없습니다 · F9로 내 화면 공유`).
   - 1 stream: Full stage aspect-fitted tile.
   - 2 streams: Side-by-side (or stacked on vertical monitors) with `8px` void gutter.
   - 3 streams: Clean 2×2 / asymmetric Bento grid with `8px` void gutters.
   - Click any tile → smooth focus mode (100% stage); click again or `Esc` → return to `AutoGrid`.
3. **Tile HUD**:
   - Idle: Bottom-left quiet dark pill (`#0A0A0ACC`, `6px` radius) showing `4px` status dot + nickname only.
   - Hover: Top-right quiet pill revealing `[Audio Mute/Vol] [Pause] [Focus]` + subtle `30fps · 42ms` readout.
4. **Bottom Dock (`52px`)**:
   - Left: `[공유 시작 / 중지 (F9)]` + `[창 선택]` popover (auto-prioritizes fullscreen/game windows like `EscapeFromTarkov`).
   - Center: Quality segmented pill (`720p30` · `720p60` · `1080p30`) + `[게임음 ON/OFF]` toggle.
   - Right: `[초대 코드 복사]` (instant `"복사됨"` inline confirmation) + `[나가기]`.
5. **Tarkov VRAM-Saver Defaults**:
   - Minimizing the window pauses all incoming video decoding (`PauseVideo` signal) and releases unnecessary GPU pressure immediately.

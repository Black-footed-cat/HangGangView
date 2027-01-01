# HangGangView — Design & UX Contract (v2 — Obsidian Studio + Zero-Chrome Stage + In-Place Mixer)

## Product Truth
- **Purpose**: Ultra-lightweight native Windows screen-sharing app for 1–4 friends (Tarkov / FPS squad) replacing Discord screen share without VRAM/RAM overhead.
- **Mode**: `Operate` — live teammate feeds are 100% the hero; controls live cleanly in one compact title bar and one centered studio dock.
- **Zero-Slop Rule**: No neon glows, no rainbow gradients, no glassmorphism blur spam, no permanent sidebars, no fake animations (`animation_time = 0.0`), zero continuous idle repaints.

## Color & Tonal Ladder (Dark Mode Native, WCAG AA >= 4.5:1)
- `VOID`: `#000000` (outer canvas and `8pt` video tile gutters)
- `PANEL`: `#121212` (lobby card, centered dock capsule, popovers)
- `ELEV`: `#1A1A1A` (inputs, secondary buttons, vacant slot accents)
- `HOVER`: `#242424` (hovered controls and menu rows)
- `ACTIVE`: `#2E2E2E` (pressed / selected states)
- `HAIRLINE`: `rgba(255, 255, 255, 0.08)` (quiet 1px studio border on lobby card, dock capsule, popovers, titlebar divider — never on video tiles)
- `INK`: `#F2F2F2` (primary text, headings, peer names)
- `SECONDARY`: `#A3A3A3` (secondary labels, inactive buttons)
- `MUTED`: `#999999` (hints, placeholders, telemetry metadata — `>= 4.77:1` on `#2E2E2E`)
- `CTA_INK`: `#0A0A0A` (dark text on `#F2F2F2` primary CTA)
- `LIVE`: `#22C55E` (connected / receiving dot, active game-audio tint)
- `STOP_BG` / `STOP_INK`: `#281517` / `#FECACA` (active broadcast stop CTA, dismissible error pill)
- `HUD`: `#0A0A0ADB` (video overlay pills)

## Typography
- Primary Korean + Latin: `Malgun Gothic` (`malgun.ttf`) + `Malgun Gothic Bold` (`malgunbd.ttf`, font family `"primary"`), loaded from `%WINDIR%\Fonts` with `Segoe UI` fallback.
- Monospace: Keep genuine monospace font (`Consolas` / `Cascadia Mono` / built-in Hack) first in `FontFamily::Monospace` for crisp tabular FPS/RTT figures (never overridden by Malgun Gothic).
- Scale: Lobby title `24pt` Bold · Primary CTA `14pt` Bold · Peer name `13pt` Bold · Inputs/controls `13pt` Regular · Secondary `12pt` Regular · Telemetry `11pt` Monospace.

## Geometry & Layout
- Window: Frameless Win32 (`decorations: false`, min `660×440`, default `1180×720`), DPI-scaled `6pt` resize border on all edges/corners, custom `36pt` title bar.
- Title Bar (`36pt`):
  - Left: Geometric `H` mark (`18×18`, `#F2F2F2`/`#0A0A0A`, `4pt` radius) + `HangGangView` wordmark + (in room) subtle `● 스쿼드 N/4` pill + (when sharing) subtle `● 공유 중 · 720p30` pill.
  - Middle: Drag region (double-click toggles maximize; never overlaps buttons or resize edges).
  - Right: (in room) `[초대 코드 복사]` (in-place `"복사됨 ✓"` with stable widget ID) + `[나가기]` + native window controls (`—`, `□` / maximized `❐` restore icon, `×`).
- Video Stage:
  - Pure `#000000`, `8pt` outer margin, `8pt` gutters, DPI-scaled `8pt` smooth SDF rounded corners in D3D11 shader (`8px @ 100%`, `10px @ 125%`, `12px @ 150%`).
  - Empty room (0 streams): Calm 4-slot squad presence strip (avatar initial + name + status for joined peers, dashed vacant slot with 1-click invite copy) + concise F9 guidance.
  - Active video tiles:
    - If first decoded frame has not arrived yet, show quiet `"연결 중…"` overlay instead of a misleading green live dot.
    - Bottom-left quiet dark pill: status dot + **bold** peer name (measured ellipsis) + directly clickable speaker mute toggle when audio is active.
    - Top-right hover HUD (kept mounted during active slider drag!): optional monospace `30fps · 14ms` (suppressed first when narrow), mute toggle, quantized 1% volume slider, pause toggle, focus/grid toggle.
- Centered Studio Dock (`52pt` height, width `(screen_w - 16).min(864)`, `10pt` radius, `#121212` + `HAIRLINE`):
  - `DockMode::Share` (default): `[공유 시작 · F9]` / `[● 공유 중지 · F9]` · `[창 선택 ▾]` (flexible width, measured ellipsis) · `[720p30 ▾]` (quality dropdown) · `[게임음]` toggle · `[믹서]` button (shows subtle dot when any peer is paused/muted).
  - `DockMode::Mixer` (in-place swap, zero stage shift): compact `[공유/중지 F9]` left · up to 3 connected peers with name, `%`, `80pt+` slider, mute & pause/resume buttons · `[닫기]` right.
  - `DockMode::Source { start_after_select }` & `DockMode::Quality`: foreground popups clamped inside `screen.shrink(8.0)`, consuming outside clicks cleanly on dismissal.
  - Smart 1-click Share (`F9` or button): if no source is selected and exactly 1 priority game window (e.g., Tarkov) is running, auto-select and start immediately; otherwise open `DockMode::Source { start_after_select: true }` so selecting a window starts broadcasting right away.
- Lobby (`380pt` centered card, `#121212` + `HAIRLINE`):
  - Vertically centered `TextEdit::singleline` inputs with quiet focus outline (`닉네임`, `초대 코드 붙여넣기 (HGV1-...)`).
  - Full-width `#F2F2F2` primary `방 만들기` button + immediate invite input + `입장` (`Enter` submits).
  - Reserved error row at card bottom so validation messages never shift layout.

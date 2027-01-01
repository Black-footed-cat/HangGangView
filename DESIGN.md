# HangGangView — Concept A, Obsidian Studio

HangGangView is a lightweight Windows screen-sharing app for squads of one to four. Keep teammate feeds in the foreground. Use a single title bar and a floating dock, with no permanent sidebar. Keep animation time at zero and let input, network events and video frames wake the UI.

## Palette and type

- Use `#08080A` for the canvas, title bar, gutters and D3D11 tile-edge blend. The lobby card uses `#111115`, inputs use `#19191F`, and the tab track and active tab use `#18181E` and `#26262F`.
- Dock buttons use `#1B1B21`, with `#24242C` on hover and `#2E2E38` when pressed. Popovers use `#16161B` with `#24242D` for selected rows. Keep white borders thin and translucent.
- Use `#F4F4F6` for primary text and light actions, `#A6A6B2` for secondary text and `#8E8E9B` for hints. Green `#22C55E` signals connection or active audio. Red `#EF4444` marks local sharing. The stop button uses `#281517` with `#FECACA` text.
- Use Malgun Gothic and Malgun Gothic Bold with Segoe UI fallback. Use Consolas or the built-in monospace face for F9, executable names, percentages and telemetry.

## Window and lobby

- The frameless window defaults to 1180×720pt and supports 660×440pt. Reserve 6pt for DPI-scaled resizing. Double-clicking the draggable title area toggles maximize.
- The 40pt title bar starts with an 18pt H mark and wordmark. In a room, show measured squad and live pills, then two 26pt ghost buttons with copy and logout icons before the 44pt window controls. Shorten labels below 920pt. Keep the copy button in place and show a green vector checkmark beside `복사됨` after copying.
- Center a 420pt card with 14pt corners and 28pt padding below the title bar. A 20pt heading and subtitle lead into a 40pt nickname field and the `방 만들기` / `초대 코드로 입장` tabs. Use a full-width 42pt primary action. When an error is visible, add a 12pt gap and a 32pt error pill below the action.
- The host and join cards are 316pt and 366pt tall, respectively. Hosting copies the invite and shows confirmation for three seconds. On short windows, compress the join card’s section gaps to fit the error pill while preserving 28pt of bottom padding. Selecting Join focuses the invite field for paste and Enter.

## Stage and dock

- Leave 10pt around the stage and 8pt between tiles. Center side-by-side feeds as a pair and place the third feed 8pt below both. Scale the 8pt SDF corners with DPI. Until a decoded frame arrives, show `연결 중…` and a neutral dot.
- With no visible feeds, center four 96pt squad cards in a 560pt strip. Occupied cards show an initial, name and status. Dashed vacancies offer a text action to copy the invite.
- Inset the name badge and hover controls by 10pt. The speaker toggles mute. The HUD shows FPS and RTT, volume, pause and focus. Keep the slider mounted through release, lock its drag coordinates and quantize gain in 1% steps.
- Center the **631×48pt floating capsule** 14pt above the bottom, with 12pt corners, a 95% opaque `#121216` background and 6pt padding. Below 820pt it measures 537×48pt. The 36pt controls show start or stop with an F9 keycap, source, quality, game audio and mixer.
- On entry, preselect a single valid allowlisted game without starting capture. F9 starts or stops sharing. If there is no valid selection or unique game, F9 opens the source picker and selecting a window starts sharing. Opening the picker manually while idle only selects a source.
- Source and quality popovers stay above the dock and consume outside clicks. The in-place mixer keeps the same bottom edge, grows to 58pt tall with 46pt slots and uses up to 760pt of width. It retains sharing, up to three peer controls with gain, mute and pause/resume, and a close button. Escape closes the current panel before leaving focus.

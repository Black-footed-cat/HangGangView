# HangGangView v2 — Obsidian Studio

## Windows composition

The undecorated video window owns the DirectComposition swapchain. An owned WebView2 window tracks its client rectangle in screen coordinates. Only video-window resize events change the swapchain dimensions. The UI reports physical-pixel tile bounds and viewport dimensions through `tileRects`. A layout arriving before its matching swapchain resize stays pending.

The offline UI loads embedded HTML and Pretendard fonts from `hgv://localhost/`. The source picker lists all eligible windows and displays. A worker generates 240 × 135 GDI thumbnails for the first 24 entries. Monitor previews use the display rectangle in virtual desktop coordinates, including negative origins. Selection and thumbnail keys distinguish HWND from HMONITOR. Starting a monitor share invalidates outstanding thumbnail jobs, suppresses new ones and clears cached images.

When a maximized titlebar drag crosses the movement threshold, the owner restores under the pointer using the original horizontal anchor, clamped to the current work area. The overlay follows before native dragging starts. While sharing, a second click on the close button within three seconds confirms exit. A room-scoped message thread registers the configured share and PIP keys with repeat suppression. F9 and F10 are the defaults. Each unavailable shortcut falls back to polling independently. A zero key disables both paths for that action. Both paths pause while the user chooses a new key.

## Capture and playback

Available presets are 720p30, 720p60, 1080p30, 1080p60 and 1440p60. WGC supplies BGRA frames to a D3D11 video processor. If conversion is unavailable, the encoder reads a staging surface, converts to limited-range BT.709 NV12, and feeds a memory sample to Media Foundation. Decoded NV12 tiles use separate luma and chroma shader views. A peer is ready after its first successful draw and presentation.

WGC binds to the selected window or monitor. Only a window with a valid process ID can start WASAPI process loopback. Monitor sharing defaults to silence. Picking a window in the audio selector enables game audio and uses its process ID for the current monitor share. Switching to a window returns to that window’s process. The override is never saved to disk. Capture retries three times after transient audio failures. The mixer reopens the default output with a 400–2000 ms backoff and retains the same peer tracks. The M shortcut gates all received audio independently of individual volume and mute settings.

Preview and decoder workers coalesce frame events to wake the UI. The in-room watchdog and fallback hotkeys run every 50 ms. The last decoded picture stays visible during recovery. After 2.5 seconds without a new picture, the tile shows elapsed time if it is waiting for a keyframe or packets have continued for at least 2.5 seconds since the last frame. Continued packets with no decoded output trigger software decoder recovery and a keyframe request. A static desktop can remain unchanged without triggering recovery.

## Viewing

The titlebar switches feeds. Auto, quad and spotlight layouts use the same tile measurements. Contain preserves the complete picture with a `#11141C` matte. Cover crops around the center. Mini PIP opens at 440 × 248 logical pixels. Its saved physical position is clamped to the nearest monitor work area. Exiting restores the original monitor and logical size.

Zoom and pan adjust the existing UV scale and offset in the tile constant buffer. The UI coalesces pointer updates into one layout report per animation frame. The renderer keeps the full source texture available. Only a screenshot request creates a staging texture and reads back the full NV12 frame for conversion to a top-down 32-bit clipboard DIB.

The focus audio preference applies to mixer gain, packet admission and subscriptions. In spotlight mode the first tile in display order determines the main peer when there is no explicit focus. The stored volume and mute settings remain independent of the selected screen. Diagnostics count incoming video payload bytes over one second. The ten-second frame loss window counts network drops and frames rejected before entering the decoder queue.

The dock hides by default after 2.8 seconds of pointer inactivity outside it while video is visible. PIP, popovers and the mixer suspend this behavior. The bottom 84 px and keyboard input reveal the dock. Each transition adjusts the stage by 70 px and schedules a fresh tile measurement. The View menu persists this preference.

Minimizing the app or pausing a peer releases the affected decoders immediately. Switching focus or PIP keeps hidden feeds warm for two seconds. Returning to a suspended feed resumes video and requests a keyframe. Each connection negotiates audio pause support in Hello and Welcome. Effective mute changes suspend or resume audio datagrams independently of video. Legacy connections default to subscribed. The last listener leaving or muting stops WASAPI and ADPCM.

Local capture stops when no peer is watching and the local preview is disabled, minimized or replaced by a remote PIP feed. With only local preview active, WGC and NV12 conversion run at up to 30 fps. The first viewer opens the encoder and requests an IDR. The last viewer leaving releases the encoder. Preview and software encoding reuse two NV12 surfaces and their views. DXGI encoder inputs get new surfaces because the MFT can retain them.

## Upload budget

Each peer can have one frame in the writer and two waiting. A new keyframe replaces the waiting frames. Queue overflow discards queued deltas and requests a fresh keyframe. Connection setup has a separate concurrency limit.

The encoder targets the full preset bitrate for up to one receiver, 72% for two and 55% for three. The two reduced targets have a floor of 1.8 Mbps and caps of 7.5 and 5.5 Mbps respectively, without exceeding the original preset. These targets exclude transport overhead. When the driver rejects a live change, the worker reopens the encoder with the scaled output bitrate. Bitrate changes trigger at most one reopen every five seconds.

After 25 seconds without congestion, the encoder attempts one step toward the configured preset. Each attempt starts a new stability interval. A failed creation leaves the current encoder in service. Once per second, the room sums video payload bytes from completed QUIC stream writes across all recipients. The titlebar shows the average per active receiver, the receiver count and the aggregate when at least two are watching. These measurements exclude skipped frames, audio, headers and retransmissions.

## Room identity

Hosts persist a per-installation endpoint key and a separate secret for each saved squad. Guests keep one ephemeral identity through reconnects. Updated guest invitations replace saved entries with the same host endpoint ID and room secret.

On host departure, two or more connected survivors elect the lowest peer ID and refresh the active invitation. Migration also updates the active saved guest ticket, preserving saved host secrets. Unexpected loss first triggers a bounded reconnect probe when another teammate is still connected. In a two-person room the guest retries a lost connection and exits on an intentional host close.

Each pong samples the selected iroh path. The HUD shows direct IP in mint or relay in amber alongside round-trip time and delivered FPS. It omits the path label when no supported path is selected. An idle backup relay does not change the indicator.

## Palette

The `#0E1015` canvas supports dark glass controls, `#DCE2EC` primary text, `#A6B0C1` muted text, `#61DAA9` live status and `#E05D55` sharing status. The minimum functional text size is 11 px.

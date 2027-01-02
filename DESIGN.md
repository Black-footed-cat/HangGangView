# HangGangView v2 — Obsidian Studio

## Windows composition

The undecorated video window owns the DirectComposition swapchain. An owned WebView2 window tracks its client rectangle in screen coordinates. Only video-window resize events change the swapchain dimensions. The UI reports physical-pixel tile bounds and viewport dimensions through `tileRects`. A layout arriving before its matching swapchain resize stays pending.

The offline UI loads embedded HTML and Pretendard fonts from `hgv://localhost/`. The window picker uses on-demand GDI thumbnails scaled to 240 × 135 before PNG encoding.

## Capture and playback

Available presets are 720p30, 720p60, 1080p30, 1080p60 and 1440p60. WGC supplies BGRA frames to a D3D11 video processor. If conversion is unavailable, the encoder reads a staging surface, converts to limited-range BT.709 NV12, and feeds a memory sample to Media Foundation. Decoded NV12 tiles use separate luma and chroma shader views. A peer is ready after its first successful draw and presentation.

## Viewing

The titlebar switches feeds. Auto, quad and spotlight layouts use the same tile measurements. Contain preserves the complete picture with a `#11141C` matte. Cover crops around the center. Mini PIP opens at 440 × 248 logical pixels and restores the original monitor and logical size on exit.

Minimizing the app or pausing a peer releases the affected decoders immediately. Switching focus or PIP keeps hidden feeds warm for two seconds. Returning to a suspended feed resumes video and requests a keyframe. Audio subscriptions stay independent. Local capture stops when no peer is watching and the local preview is disabled, minimized or replaced by a remote PIP feed.

## Upload budget

Each peer can have one frame in the writer and two waiting. A new keyframe replaces the waiting frames. Queue overflow discards queued deltas and requests a fresh keyframe. Connection setup has a separate concurrency limit.

The encoder targets the full preset bitrate for up to one receiver, 72% for two and 55% for three. The two reduced targets have a floor of 1.8 Mbps and caps of 7.5 and 5.5 Mbps respectively, without exceeding the original preset. These targets exclude transport overhead and depend on the encoder accepting live rate changes.

## Room identity

Hosts persist a per-installation endpoint key and a separate secret for each saved squad. Guests keep one ephemeral identity through reconnects. Updated guest invitations replace saved entries with the same host endpoint ID and room secret.

## Palette

The `#0E1015` canvas supports dark glass controls, `#DCE2EC` primary text, `#A6B0C1` muted text, `#61DAA9` live status and `#E05D55` sharing status. The minimum functional text size is 11 px.

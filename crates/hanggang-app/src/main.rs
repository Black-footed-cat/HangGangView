#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(non_snake_case)] // CI publishes the binary crate as HangGangView.exe.

mod audio_io;
mod config;
mod renderer;
mod video_codec;
mod windows_capture;
mod worker;

use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    mem::size_of,
    path::PathBuf,
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use hanggang_core::{
    domain::{ActiveRoom, LayoutMode, PeerId, RemotePeer, RoomState, StreamPreset, TileRect},
    network::{spawn_network, NetCommand, NetEvent},
    protocol::{RoomTicket, VideoFramePacket},
};
use rand::{rngs::OsRng, RngCore};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use windows::core::w;
use windows::Win32::{
    Foundation::{
        CloseHandle, GetLastError, GlobalFree, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM,
        POINT, RECT, WPARAM,
    },
    Graphics::{
        Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D},
        Dwm::{
            DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
            DWMWCP_DONOTROUND, DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
        },
        Gdi::{
            ClientToScreen, CreateRectRgn, DeleteObject, GetWindowRgn, MonitorFromPoint,
            MonitorFromWindow, BITMAPINFOHEADER, BI_RGB, GDI_REGION_TYPE, MONITOR_DEFAULTTONEAREST,
            MONITOR_DEFAULTTONULL,
        },
    },
    System::{
        Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
        Threading::{CreateMutexW, GetCurrentProcessId, GetCurrentThreadId},
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT, VK_CONTROL,
            VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
        },
        WindowsAndMessaging::{
            FindWindowW, GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindow,
            GetWindowLongW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, MessageBoxW, PeekMessageW,
            GWL_EXSTYLE, GW_HWNDNEXT, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
            PostThreadMessageW, SetForegroundWindow, SetWindowPos, ShowWindow, MB_ICONERROR,
            MB_OK, MSG, PM_NOREMOVE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER,
            SW_RESTORE, WM_HOTKEY, WM_QUIT,
        },
    },
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    platform::windows::WindowAttributesExtWindows,
    window::{ResizeDirection, Window, WindowAttributes, WindowId, WindowLevel},
};
use wry::{
    dpi::{PhysicalPosition as WryPos, PhysicalSize as WrySize},
    http::Response,
    Rect as WryRect, WebContext, WebView, WebViewBuilder,
};

use audio_io::{GameAudioCapturer, SquadAudioMixer};
use config::{now_unix, Config, SavedSquad, VideoFit};
use renderer::{D3dRenderer, TileView};
use video_codec::{
    fallback_preset, scaled_bitrate_kbps, DecodedFrame, FrameConverter, MediaFoundation, VideoDecoder,
    VideoEncoder,
};
use windows_capture::{
    capture_monitor_thumbnail, capture_window_thumbnail, enumerate_windows, is_auto_share_game_exe,
    monitor_info, uncloaked, valid_target,
    AcquireOutcome, CaptureTarget, WgcCapturer,
};
use worker::{DecoderOutput, Worker};

const HIDE_PAUSE_GRACE: Duration = Duration::from_secs(2);
const OCCLUSION_INTERVAL: Duration = Duration::from_millis(250);
const MIN_PRESENT_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const KEYFRAME_RETRY: Duration = Duration::from_millis(750);
const STALE_THRESHOLD: Duration = Duration::from_millis(2500);
const PIP_SIZE: LogicalSize<u32> = LogicalSize { width: 440, height: 248 };
const DEFAULT_DPI: u32 = 96;
const HOTKEY_SHARE: i32 = 1;
const HOTKEY_PIP: i32 = 2;
const HOTKEY_INTERVAL: Duration = Duration::from_millis(50);
const LOBBY_INTERVAL: Duration = Duration::from_millis(250);
const DECODE_POLL_INTERVAL: Duration = Duration::from_millis(5);
const VIDEO_ACTIVITY: Duration = Duration::from_millis(250);
const TELEMETRY_PUSH: Duration = Duration::from_millis(500);

const UI_INDEX_HTML: &[u8] = include_bytes!("../ui/index.html");
const FONT_REGULAR: &[u8] = include_bytes!("../assets/fonts/Pretendard-Regular.ttf");
const FONT_MEDIUM: &[u8] = include_bytes!("../assets/fonts/Pretendard-Medium.ttf");
const FONT_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Pretendard-SemiBold.ttf");

struct Clipboard;

impl Clipboard {
    fn open(hwnd: isize) -> Option<Self> {
        if hwnd == 0 {
            return None;
        }
        for attempt in 0..=3 {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(10));
            }
            if unsafe { OpenClipboard(HWND(hwnd as _)) }.is_ok() {
                return Some(Self);
            }
        }
        None
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn copy_to_clipboard(hwnd: isize, text: &str) -> bool {
    let utf16: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let bytes = utf16.len() * size_of::<u16>();
    write_clipboard(hwnd, 13, bytes, |dst| unsafe {
        ptr::copy_nonoverlapping(utf16.as_ptr(), dst.cast::<u16>(), utf16.len());
    })
}

fn copy_image_to_clipboard(hwnd: isize, width: u32, height: u32, bgra: &[u8]) -> bool {
    const CF_DIB: u32 = 8;
    let header_size = size_of::<BITMAPINFOHEADER>();
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32
        || width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(bgra.len() as u32)
        || bgra.len() > u32::MAX as usize - header_size
    {
        return false;
    }
    let header = BITMAPINFOHEADER {
        biSize: header_size as u32,
        biWidth: width as i32,
        biHeight: -(height as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: bgra.len() as u32,
        ..Default::default()
    };
    write_clipboard(hwnd, CF_DIB, header_size + bgra.len(), |dst| unsafe {
        dst.cast::<BITMAPINFOHEADER>().write(header);
        ptr::copy_nonoverlapping(bgra.as_ptr(), dst.add(header_size), bgra.len());
    })
}

fn write_clipboard(hwnd: isize, format: u32, bytes: usize, fill: impl FnOnce(*mut u8)) -> bool {
    let Some(_clipboard) = Clipboard::open(hwnd) else {
        return false;
    };
    unsafe {
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return false;
        }
        fill(ptr.cast());
        let _ = GlobalUnlock(hmem);
        // Only successful SetClipboardData transfers ownership of the allocation.
        let ok = EmptyClipboard().is_ok() && SetClipboardData(format, HANDLE(hmem.0)).is_ok();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        ok
    }
}

#[derive(Default)]
struct PreviewSignals {
    demand: AtomicBool,
    visible: AtomicBool,
    wake_queued: AtomicBool,
}

type PreviewSlot = Arc<Mutex<Option<Arc<ID3D11Texture2D>>>>;

struct CaptureWorker {
    active_receivers: Arc<AtomicUsize>,
    worker: Worker,
    reduce_quality: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    preview: PreviewSlot,
    preview_seq: Arc<AtomicU64>,
    first_frame: Arc<AtomicBool>,
    last_preview_seq: u64,
    preset: StreamPreset,
    preset_changes: std::sync::mpsc::Receiver<StreamPreset>,
}

impl CaptureWorker {
    fn start(
        renderer: &D3dRenderer,
        target: CaptureTarget,
        preset: StreamPreset,
        tx: mpsc::Sender<NetCommand>,
        preview_signals: Arc<PreviewSignals>,
        initial_mode: CaptureMode,
        proxy: EventLoopProxy<AppWake>,
    ) -> Result<Self> {
        let keyframe = Arc::new(AtomicBool::new(true));
        let reduce_quality = Arc::new(AtomicBool::new(false));
        let preview = Arc::new(Mutex::new(None));
        let preview_seq = Arc::new(AtomicU64::new(0));
        let first_frame = Arc::new(AtomicBool::new(false));
        // sync_share publishes the receiver count after queuing stream metadata.
        let active_receivers = Arc::new(AtomicUsize::new(0));
        let (preset_tx, preset_changes) = std::sync::mpsc::channel();
        let pump = CapturePump {
            reduce_quality: reduce_quality.clone(),
            preview_seq: preview_seq.clone(),
            first_frame: first_frame.clone(),
            wait_for_restore: initial_mode == CaptureMode::AwaitRestore,
            preview_signals,
            active_receivers: active_receivers.clone(),
            proxy,
            preset_tx,
            keyframe: keyframe.clone(),
            preview: preview.clone(),
            target,
            preset,
            tx,
            device: renderer.device().clone(),
            context: renderer.context().clone(),
        };
        let worker = Worker::video("wgc-h264", move |stop| pump.run(stop))?;
        Ok(Self {
            worker,
            active_receivers,
            reduce_quality,
            keyframe,
            preview,
            preview_seq,
            last_preview_seq: 0,
            first_frame,
            preset,
            preset_changes,
        })
    }

    fn preview_changed(&mut self) -> bool {
        let seq = self.preview_seq.load(Ordering::Acquire);
        std::mem::replace(&mut self.last_preview_seq, seq) != seq
    }

    fn preset_changed(&mut self) -> bool {
        let Some(preset) = self.preset_changes.try_iter().last() else {
            return false;
        };
        std::mem::replace(&mut self.preset, preset) != preset
    }

    fn preview_texture(&self) -> Option<Arc<ID3D11Texture2D>> {
        self.preview.lock().ok().and_then(|g| g.clone())
    }
}

struct CapturePump {
    active_receivers: Arc<AtomicUsize>,
    reduce_quality: Arc<AtomicBool>,
    preview_seq: Arc<AtomicU64>,
    first_frame: Arc<AtomicBool>,
    wait_for_restore: bool,
    preview_signals: Arc<PreviewSignals>,
    proxy: EventLoopProxy<AppWake>,
    preset_tx: std::sync::mpsc::Sender<StreamPreset>,
    keyframe: Arc<AtomicBool>,
    preview: PreviewSlot,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    target: CaptureTarget,
    preset: StreamPreset,
    tx: mpsc::Sender<NetCommand>,
}

fn step_up_preset(current: StreamPreset, target: StreamPreset) -> Option<StreamPreset> {
    let presets = StreamPreset::ALL;
    let current = presets.iter().position(|&p| p == current)?;
    let target = presets.iter().position(|&p| p == target)?;
    (current < target).then(|| presets[current + 1])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureMode {
    Idle,
    AwaitRestore,
    PreviewOnly(u32),
    EncodeAndPreview(u32),
}

impl CaptureMode {
    fn select(
        receivers: usize, preview_demand: bool, waiting_for_restore: bool, preset: StreamPreset,
    ) -> Self {
        if waiting_for_restore {
            Self::AwaitRestore
        } else if receivers > 0 {
            Self::EncodeAndPreview(preset.fps())
        } else if preview_demand {
            Self::PreviewOnly(preset.fps().min(30))
        } else {
            Self::Idle
        }
    }

    fn needs_audio(self, listeners: usize, failed: bool) -> bool {
        self != Self::AwaitRestore && listeners > 0 && !failed
    }

    fn encoder_receivers(self, receivers: usize) -> usize {
        if matches!(self, Self::EncodeAndPreview(_)) { receivers } else { 0 }
    }
}

fn stream_metadata(
    preset: StreamPreset, video_live: bool, audio_live: bool, waiting_for_restore: bool,
) -> NetCommand {
    NetCommand::UpdateLocalStreamMeta {
        video_live: video_live && !waiting_for_restore,
        audio_live: audio_live && !waiting_for_restore,
        width: preset.width(),
        height: preset.height(),
        fps: preset.fps(),
    }
}

// Retry rejected live changes at the cooldown boundary, even if the viewer
// count stays constant. A different count can still be applied live immediately.
#[derive(Default)]
struct BitrateUpdates {
    next_reopen: Option<Instant>,
    retry: bool,
}

impl BitrateUpdates {
    fn needs_reopen(&mut self, now: Instant, changed: bool, apply: impl FnOnce() -> bool) -> bool {
        let cooling_down = self.next_reopen.is_some_and(|deadline| now < deadline);
        if !changed && (!self.retry || cooling_down) {
            return false;
        }
        let rejected = !apply();
        self.retry = rejected && cooling_down;
        if rejected && !cooling_down {
            self.next_reopen = Some(now + Duration::from_secs(5));
            return true;
        }
        false
    }
}

impl CapturePump {
    fn publish_preview(&self, texture: Option<Arc<ID3D11Texture2D>>) {
        if let Ok(mut slot) = self.preview.lock() {
            *slot = texture;
            drop(slot);
            self.preview_seq.fetch_add(1, Ordering::Release);
            if self.preview_signals.visible.load(Ordering::Acquire)
                && !self.preview_signals.wake_queued.swap(true, Ordering::AcqRel)
            {
                let _ = self.proxy.send_event(AppWake::PreviewFrame);
            }
        }
    }

    fn open_encoder(
        &self, mut preset: StreamPreset, cpu: bool, receivers: usize,
    ) -> Result<(VideoEncoder, StreamPreset)> {
        loop {
            let target_kbps = scaled_bitrate_kbps(preset, receivers);
            match VideoEncoder::new(&self.device, &self.context, preset, cpu, target_kbps) {
                Ok(encoder) => {
                    if preset != self.preset {
                        let _ = self.preset_tx.send(preset);
                    }
                    return Ok((encoder, preset));
                }
                Err(error) => {
                    let Some(next) = fallback_preset(preset) else {
                        return Err(error);
                    };
                    tracing::warn!(%error, ?preset, ?next, "retrying at a lower video preset");
                    preset = next;
                }
            }
        }
    }

    fn run(&self, stop: &AtomicBool) -> Result<()> {
        ensure!(valid_target(&self.target), "선택한 공유 대상을 찾을 수 없습니다");
        let mut capture = WgcCapturer::new(
            &self.device, &self.context, self.target.hwnd, self.target.is_monitor,
        )?;
        let mut encoder: Option<VideoEncoder> = None;
        let mut preview_only = None;
        let mut preset = self.preset;
        let mut cpu = false;
        let start = Instant::now();
        let mut deadline = start;
        let mut keyframe_at = start;
        let mut can_reduce_at = start;
        let mut bitrate = BitrateUpdates::default();
        let mut last_congestion_at = start;
        let mut last = None;
        let mut pending_fresh = false;
        let mut previous_receivers = 0;
        let mut previous_preview = false;
        let mut waiting_for_restore = self.wait_for_restore;
        while !stop.load(Ordering::Acquire) {
            let now = Instant::now();
            let receivers = self.active_receivers.load(Ordering::Acquire);
            let preview_needed = self.preview_signals.demand.load(Ordering::Acquire);
            let receivers_changed = receivers != previous_receivers;
            if receivers_changed {
                previous_receivers = receivers;
                deadline = now;
            }
            if preview_needed != previous_preview {
                previous_preview = preview_needed;
                if preview_needed {
                    pending_fresh = last.is_some();
                    deadline = now;
                } else {
                    self.publish_preview(None);
                }
            }

            if receivers == 0 {
                // Dropping the transform flushes it and releases the hardware session.
                if encoder.take().is_some() {
                    pending_fresh = last.is_some();
                    self.reduce_quality.store(false, Ordering::Release);
                }
            } else if encoder.is_none() {
                preview_only = None;
                let (mut opened, actual) = self.open_encoder(preset, cpu, receivers)?;
                preset = actual;
                opened.request_keyframe();
                encoder = Some(opened);
                keyframe_at = now;
                last_congestion_at = now;
            }

            if stop.load(Ordering::Acquire) || self.active_receivers.load(Ordering::Acquire) != receivers {
                continue;
            }
            let mode = CaptureMode::select(receivers, preview_needed, waiting_for_restore, preset);
            let fps = match mode {
                CaptureMode::Idle => {
                    thread::park();
                    continue;
                }
                CaptureMode::AwaitRestore => 30,
                CaptureMode::PreviewOnly(fps) | CaptureMode::EncodeAndPreview(fps) => fps,
            };
            let poll_only = now < deadline;
            if poll_only {
                let remaining = deadline - now;
                if !encoder.as_ref().is_some_and(VideoEncoder::output_pending) {
                    thread::park_timeout(remaining);
                    continue;
                }
                thread::park_timeout(remaining.min(Duration::from_millis(2)));
                if stop.load(Ordering::Acquire) || self.active_receivers.load(Ordering::Acquire) == 0 {
                    continue;
                }
            } else {
                ensure!(valid_target(&self.target), "공유 대상을 더 이상 사용할 수 없습니다");
                match capture.acquire()? {
                    AcquireOutcome::Frame(frame) => {
                        if waiting_for_restore {
                            waiting_for_restore = false;
                            self.first_frame.store(true, Ordering::Release);
                            let _ = self.proxy.send_event(AppWake::DecodedFrame);
                        }
                        if last.is_none() {
                            self.keyframe.store(true, Ordering::Release);
                            keyframe_at = now;
                        }
                        last = Some(frame);
                        pending_fresh = true;
                    }
                    AcquireOutcome::Empty if capture.pending() => {
                        // Never encode a cached pre-minimize frame for a new viewer.
                        // The next fresh frame will also trigger an IDR.
                        last = None;
                        pending_fresh = false;
                    }
                    AcquireOutcome::Empty => {}
                    AcquireOutcome::Resized => {
                        last = None;
                        pending_fresh = false;
                        self.publish_preview(None);
                    }
                    AcquireOutcome::Closed => bail!("공유 대상을 더 이상 사용할 수 없습니다"),
                }
                let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
                if mode == CaptureMode::AwaitRestore {
                    // Poll at 30 Hz until a frame arrives, then recheck demand immediately.
                    deadline = if waiting_for_restore { now + interval } else { now };
                    continue;
                }
                if matches!(mode, CaptureMode::PreviewOnly(_)) {
                    deadline = now + interval;
                    if let Some(frame) = last.as_ref().filter(|_| pending_fresh) {
                        let converter = preview_only.get_or_insert_with(|| {
                            FrameConverter::new(&self.device, &self.context, preset)
                        });
                        if let Some(texture) = converter.preview(&frame.texture, (frame.width, frame.height))? {
                            self.publish_preview(Some(texture));
                            pending_fresh = false;
                        }
                    }
                    continue;
                }
                deadline = (deadline + interval).max(now);
            }

            let Some(active) = &mut encoder else { continue };
            let result = if poll_only {
                active.poll()
            } else {
                if self.reduce_quality.swap(false, Ordering::AcqRel) {
                    last_congestion_at = now;
                    if let Some(next) = fallback_preset(preset).filter(|_| now >= can_reduce_at) {
                        can_reduce_at = now + Duration::from_secs(5);
                        match self.open_encoder(next, cpu, receivers) {
                            Ok(replacement) => (*active, preset) = replacement,
                            Err(error) => tracing::warn!(%error, "keeping current encoder"),
                        }
                    }
                } else if preset != self.preset && now >= can_reduce_at
                    && now.duration_since(last_congestion_at) >= Duration::from_secs(25)
                {
                    last_congestion_at = now;
                    if let Some(next) = step_up_preset(preset, self.preset) {
                        let kbps = scaled_bitrate_kbps(next, receivers);
                        match VideoEncoder::new(&self.device, &self.context, next, cpu, kbps) {
                            Ok(replacement) => {
                                *active = replacement;
                                preset = next;
                                let _ = self.preset_tx.send(next);
                            }
                            Err(error) => tracing::warn!(%error, ?next, "keeping current encoder"),
                        }
                    }
                }
                let target_kbps = scaled_bitrate_kbps(preset, receivers);
                if bitrate.needs_reopen(now, receivers_changed, || {
                    active.set_target_bitrate_kbps(target_kbps)
                }) {
                    tracing::warn!(target_kbps, "reopening encoder after rejected bitrate update");
                    // Release before reopening, including on devices with just one encoder slot.
                    drop(encoder.take());
                    deadline = now;
                    continue;
                }
                if now >= keyframe_at && self.keyframe.swap(false, Ordering::AcqRel) {
                    active.request_keyframe();
                    keyframe_at = now + Duration::from_millis(250);
                }
                if stop.load(Ordering::Acquire) || self.active_receivers.load(Ordering::Acquire) == 0 {
                    continue;
                }
                if let Some(frame) = last.as_ref().filter(|_| pending_fresh || active.needs_keyframe()) {
                    let stamp = start.elapsed().as_micros() as u64;
                    let res = active.encode(&frame.texture, frame.width, frame.height, stamp, preview_needed);
                    if let Some(tex) = active.take_preview() {
                        self.publish_preview(Some(tex));
                    }
                    res.map(|(accepted, packet)| {
                        if accepted {
                            pending_fresh = false;
                        }
                        packet
                    })
                } else {
                    active.poll()
                }
            };
            if stop.load(Ordering::Acquire) || self.active_receivers.load(Ordering::Acquire) == 0 {
                continue;
            }
            match result {
                Ok(Some(packet)) => {
                    if self.tx.try_send(NetCommand::SendVideoFrame(packet)).is_err() {
                        active.request_keyframe();
                    }
                }
                Ok(None) => {}
                Err(error) if renderer::is_device_lost(&error) => return Err(error),
                Err(error) if active.needs_lower_preset() => {
                    let Some(next) = fallback_preset(preset) else {
                        return Err(error);
                    };
                    tracing::warn!(%error, ?preset, ?next, "lowering video preset");
                    last_congestion_at = Instant::now();
                    (*active, preset) = self.open_encoder(next, cpu, receivers)?;
                }
                Err(error) if !cpu => {
                    tracing::warn!(%error, "retrying with CPU H.264 encoder");
                    last_congestion_at = Instant::now();
                    cpu = true;
                    (*active, preset) = self.open_encoder(preset, true, receivers)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

struct PeerPrefs {
    audio_muted: bool,
    audio_volume: f32,
    video_paused_by_me: bool,
}

impl From<&RemotePeer> for PeerPrefs {
    fn from(peer: &RemotePeer) -> Self {
        Self {
            audio_muted: peer.audio_muted_by_me,
            audio_volume: peer.audio_volume,
            video_paused_by_me: peer.video_paused_by_me,
        }
    }
}

// VideoDecoder and all MFT calls stay on one MTA thread per active feed.
// The UI only enqueues compressed packets and takes the most recent completed frame.
struct DecodeWorker {
    input: std::sync::mpsc::SyncSender<VideoFramePacket>,
    overflowed: bool,
    output: Arc<DecoderOutput>,
    worker: Worker,
}

impl DecodeWorker {
    fn start(
        renderer: &D3dRenderer, preset: StreamPreset, cpu: bool,
        decoded_wake_queued: Arc<AtomicBool>, proxy: EventLoopProxy<AppWake>,
    ) -> Result<Self> {
        use std::sync::mpsc::{sync_channel, RecvTimeoutError};

        let device = renderer.device().clone();
        let context = renderer.context().clone();
        let (input, rx) = sync_channel::<VideoFramePacket>(VideoDecoder::INPUT_CAPACITY);
        let output = Arc::new(DecoderOutput::default());
        let latest = output.clone();
        let worker = Worker::video("h264-decode", move |stop| {
            let mut decoder = VideoDecoder::new(&device, &context, preset, cpu)?;
            latest.opened(decoder.is_hardware());
            let mut last_input = Instant::now();
            while !stop.load(Ordering::Acquire) {
                let wait = if last_input.elapsed() < VIDEO_ACTIVITY {
                    DECODE_POLL_INTERVAL
                } else {
                    HOTKEY_INTERVAL
                };
                let frame = match rx.recv_timeout(wait) {
                    Ok(packet) => {
                        if decoder.has_gap(&packet) {
                            // A clean exit requests a new IDR without downgrading the decoder.
                            return Ok(());
                        }
                        last_input = Instant::now();
                        decoder.decode(&packet)?
                    }
                    Err(RecvTimeoutError::Timeout) => decoder.poll()?,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                if let Some(frame) = frame {
                    if let Ok(mut slot) = latest.frame.lock() {
                        *slot = Some(frame);
                        drop(slot);
                        if !decoded_wake_queued.swap(true, Ordering::AcqRel) {
                            let _ = proxy.send_event(AppWake::DecodedFrame);
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(Self { input, overflowed: false, output, worker })
    }
}

// Bitrate covers the last second. A longer frame window keeps isolated
// drops visible across several of the 500 ms telemetry pushes.
#[derive(Default)]
struct ReceiveStats {
    rx_bytes: u64,
    bytes: VecDeque<(Instant, u64)>,
    received_frames: VecDeque<Instant>,
    dropped_frames: VecDeque<Instant>,
}

impl ReceiveStats {
    fn record(&mut self, now: Instant, bytes: usize, delivered: bool) {
        if bytes > 0 {
            self.rx_bytes += bytes as u64;
            self.bytes.push_back((now, bytes as u64));
        }
        if delivered {
            self.received_frames.push_back(now);
        } else {
            self.dropped_frames.push_back(now);
        }
        self.expire(now);
    }

    fn expire(&mut self, now: Instant) {
        while let Some(&(time, size)) = self.bytes.front() {
            if now.duration_since(time) < Duration::from_secs(1) {
                break;
            }
            self.rx_bytes -= size;
            self.bytes.pop_front();
        }
        for frames in [&mut self.received_frames, &mut self.dropped_frames] {
            while frames.front().is_some_and(|&t| now.duration_since(t) >= Duration::from_secs(10)) {
                frames.pop_front();
            }
        }
    }

    fn mbps(&self) -> f64 {
        self.rx_bytes as f64 * 8.0 / 1_000_000.0
    }

    fn drop_pct(&self) -> f64 {
        let total = self.received_frames.len() + self.dropped_frames.len();
        100.0 * self.dropped_frames.len() as f64 / total.max(1) as f64
    }
}

// Keep the subscription state for the whole connection, even while the
// sender has stopped sharing and there is no negotiated video preset.
struct Feed {
    remote_paused: bool,
    audio_remote_paused: bool,
    hide_pause_at: Option<Instant>,
    decoder: Option<DecodeWorker>,
    awaiting_keyframe: bool,
    force_cpu: bool,
    frame: Option<DecodedFrame>,
    rendered: bool,
    preset: Option<StreamPreset>,
    last_kf_request: Option<Instant>,
    last_frame_at: Option<Instant>,
    pending_input_since: Option<Instant>,
    delivered: VecDeque<Instant>,
    stats: ReceiveStats,
    updated: bool,
}

impl Feed {
    fn new(preset: Option<StreamPreset>) -> Self {
        Self {
            remote_paused: false,
            audio_remote_paused: false,
            hide_pause_at: None,
            decoder: None,
            awaiting_keyframe: true,
            force_cpu: false,
            frame: None,
            rendered: false,
            preset,
            last_kf_request: None,
            last_frame_at: None,
            pending_input_since: None,
            delivered: VecDeque::new(),
            stats: ReceiveStats::default(),
            updated: false,
        }
    }

    fn update_audio_subscription(&mut self, paused: bool) -> Option<bool> {
        let previous = std::mem::replace(&mut self.audio_remote_paused, paused);
        (previous != paused).then_some(paused)
    }

    fn update_subscription(
        &mut self, now: Instant, immediate_pause: bool, live: bool, visible: bool,
    ) -> Option<bool> {
        let hidden = live && !visible;
        if hidden && !immediate_pause && !self.remote_paused {
            let deadline = *self.hide_pause_at.get_or_insert(now + HIDE_PAUSE_GRACE);
            if now < deadline {
                return None;
            }
        }
        let pause = immediate_pause || hidden;
        self.hide_pause_at = None;
        if pause == self.remote_paused {
            return None;
        }
        self.remote_paused = pause;
        if pause {
            self.reset();
        }
        // SetVideoPaused(false) already triggers an IDR at the sender. Only
        // request another after the normal recovery deadline if it is lost.
        self.last_kf_request = (!pause && live).then_some(now);
        Some(pause)
    }

    fn accept(&mut self, frame: Option<DecodedFrame>) {
        if let Some(decoded) = frame {
            // Output queued before an overflow cannot repair the missing reference.
            self.awaiting_keyframe = self.decoder.as_ref().is_some_and(|d| d.overflowed);
            self.frame = Some(decoded);
            let now = Instant::now();
            self.last_frame_at = Some(now);
            self.pending_input_since = None;
            self.delivered.push_back(now);
            self.updated = true;
        }
    }

    fn note_decoder_input(&mut self, now: Instant) {
        self.pending_input_since.get_or_insert(now);
    }

    fn decoder_stalled(&self, now: Instant) -> bool {
        self.pending_input_since.is_some_and(|t| now.duration_since(t) >= STALE_THRESHOLD)
    }

    fn stale_ms(&self, now: Instant) -> u32 {
        if self.frame.is_none() {
            return 0;
        }
        self.last_frame_at
            .filter(|_| self.awaiting_keyframe)
            .into_iter()
            .chain(self.pending_input_since)
            .min()
            .map(|t| now.duration_since(t))
            .filter(|age| *age >= STALE_THRESHOLD)
            .map_or(0, |age| age.as_millis().min(u128::from(u32::MAX)) as u32)
    }

    fn delivered_fps(&mut self, now: Instant) -> f32 {
        while self
            .delivered
            .front()
            .is_some_and(|&t| now.duration_since(t) >= Duration::from_secs(1))
        {
            self.delivered.pop_front();
        }
        self.delivered.len() as f32
    }

    fn begin_recovery(&mut self) {
        self.pending_input_since = None;
        self.decoder = None;
        self.wait_for_keyframe();
    }

    fn wait_for_keyframe(&mut self) {
        if !self.awaiting_keyframe {
            self.last_kf_request = None;
        }
        self.awaiting_keyframe = true;
    }

    fn reset(&mut self) {
        self.begin_recovery();
        self.frame = None;
        self.rendered = false;
        self.last_frame_at = None;
        self.delivered.clear();
        self.stats = ReceiveStats::default();
        self.updated = false;
    }

    fn request_due(&self, now: Instant) -> bool {
        !self.remote_paused && self.preset.is_some()
            && (self.awaiting_keyframe || self.frame.is_none())
            && self
                .last_kf_request
                .is_none_or(|last| now.duration_since(last) >= KEYFRAME_RETRY)
    }

    fn receive(
        &mut self, renderer: &D3dRenderer, packet: VideoFramePacket,
        decoded_wake_queued: &Arc<AtomicBool>, proxy: &EventLoopProxy<AppWake>,
    ) -> Result<bool> {
        let Some(preset) = self.preset else { return Ok(false) };
        if preset.width() != u32::from(packet.width)
            || preset.height() != u32::from(packet.height)
        {
            return Ok(false);
        }
        let decoder = match self.decoder {
            Some(ref mut decoder) => decoder,
            None if !packet.is_keyframe() => return Ok(false),
            None => self.decoder.insert(DecodeWorker::start(
                renderer, preset, self.force_cpu, decoded_wake_queued.clone(), proxy.clone(),
            )?),
        };
        if decoder.overflowed && !packet.is_keyframe() {
            return Ok(false);
        }
        match decoder.input.try_send(packet) {
            Ok(()) => {
                decoder.overflowed = false;
                self.note_decoder_input(Instant::now());
                return Ok(true);
            }
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                decoder.overflowed = true;
                self.wait_for_keyframe();
            }
            // Poll collects the worker's exit reason through try_finish.
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
        }
        Ok(false)
    }

    fn poll(&mut self) -> Result<()> {
        if let Some(decoder) = &mut self.decoder {
            let finished = decoder.worker.try_finish();
            let frame = decoder.output.frame.try_lock().ok().and_then(|mut slot| slot.take());
            self.accept(frame);
            if let Some(result) = finished {
                self.begin_recovery();
                result?;
            }
        }
        Ok(())
    }

    fn recover(&mut self, error: anyhow::Error) {
        tracing::warn!(%error, "recovering remote video with software decoding");
        self.force_cpu = true;
        self.begin_recovery();
    }
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WebAction {
    Ready,
    #[serde(rename_all = "camelCase")]
    DragWindow {
        #[serde(default)]
        anchor_ratio: Option<f32>,
    },
    DragResize { dir: String },
    Minimize,
    Maximize,
    Close,
    UpdateNickname { nickname: String },
    #[serde(rename_all = "camelCase")]
    HostNew { squad_name: String },
    RejoinSquad { id: String },
    DeleteSquad { id: String },
    Join { ticket: String },
    Leave,
    CopyInvite,
    #[serde(rename_all = "camelCase")]
    CopyTileSnapshot { peer_id: String },
    #[serde(rename_all = "camelCase")]
    SetHotkeys { share_vk: u16, pip_vk: u16 },
    ListenHotkeys { enabled: bool },
    StartShare,
    StopShare,
    ToggleAudio,
    SelectAudioSource { pid: u32 },
    ToggleMasterMute,
    ToggleSelfPreview,
    TogglePip { enabled: bool },
    #[serde(rename_all = "camelCase")]
    SetPipPeer { peer_id: Option<String> },
    SetPipOpacity { opacity: u8 },
    RefreshWindows,
    CancelPendingShare,
    #[serde(rename_all = "camelCase")]
    SelectWindow {
        hwnd: isize,
        #[serde(default)]
        is_monitor: bool,
    },
    SetQuality { preset: StreamPreset },
    #[serde(rename_all = "camelCase")]
    ToggleFocus { peer_id: String },
    ClearFocus,
    #[serde(rename_all = "camelCase")]
    Pause { peer_id: String },
    #[serde(rename_all = "camelCase")]
    Mute { peer_id: String },
    #[serde(rename_all = "camelCase")]
    Gain { peer_id: String, gain: f32 },
    #[serde(rename_all = "camelCase")]
    SetViewPrefs {
        view_layout: Option<String>,
        split_direction: Option<String>,
        video_fit: Option<VideoFit>,
        include_self_in_grid: Option<bool>,
        split_ratio: Option<f32>,
        spotlight_ratio: Option<f32>,
        minimal_hud: Option<bool>,
        dock_auto_hide: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    TileRects {
        #[serde(default)]
        viewport_width: u32,
        #[serde(default)]
        viewport_height: u32,
        rects: Vec<DomTileRect>,
    },
    DismissError,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct DomTileRect {
    peer_id: String,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    #[serde(flatten)]
    view: TileView,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiStatePatch {
    self_id: String,
    is_maximized: bool,
    select_source_request: u64,
    mode: &'static str,
    squad_name: String,
    nickname: String,
    error: String,
    notice: String,
    live: bool,
    preset: StreamPreset,
    bitrate_mbps: String,
    upload_mbps: String,
    active_receivers: usize,
    game_audio: bool,
    audio_source_pid: u32,
    audio_source_title: String,
    master_muted: bool,
    self_preview: bool,
    copied: bool,
    focused_peer_id: Option<String>,
    pip_mode: bool,
    pip_opacity: u8,
    view_layout: String,
    split_direction: String,
    video_fit: VideoFit,
    include_self_in_grid: bool,
    split_ratio: f32,
    spotlight_ratio: f32,
    minimal_hud: bool,
    dock_auto_hide: bool,
    share_hotkey_vk: u16,
    pip_hotkey_vk: u16,
    selected_window_id: isize,
    selected_is_monitor: bool,
    selected_window_title: String,
    saved_squads: Vec<UiSavedSquad>,
    windows: Vec<UiWindow>,
    peers: Vec<UiPeer>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiSavedSquad {
    id: String,
    name: String,
    role: &'static str,
    last_used: String,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiWindow {
    id: isize,
    pid: u32,
    title: String,
    exe: String,
    game: bool,
    is_monitor: bool,
    is_minimized: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiTelemetryPatch {
    bitrate_mbps: String,
    upload_mbps: String,
    active_receivers: usize,
    peers: Vec<UiPeerTelemetry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiPeerTelemetry {
    id: String,
    rtt: u32,
    path: &'static str,
    stale_ms: u32,
    recovering: bool,
    fps: u32,
    res: String,
    ready: bool,
    rx_mbps: String,
    drop_pct: String,
    decoder: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiPeer {
    #[serde(flatten)]
    telemetry: UiPeerTelemetry,
    name: String,
    volume: u32,
    muted: bool,
    paused: bool,
    video_live: bool,
}

fn new_squad_id(saved: &[SavedSquad]) -> String {
    let mut bytes = [0; 16];
    let mut value = match OsRng.try_fill_bytes(&mut bytes) {
        Ok(()) => u128::from_le_bytes(bytes),
        Err(_) => u128::from(now_unix()),
    };
    loop {
        let id = format!("sq-{value:032x}");
        if !saved.iter().any(|s| s.id == id) {
            return id;
        }
        value = value.wrapping_add(1);
    }
}

fn format_relative_time(unix: u64) -> String {
    if unix == 0 {
        return "사용 기록 없음".into();
    }
    let now = now_unix();
    let diff = now.saturating_sub(unix);
    if diff < 120 {
        "방금 전".into()
    } else if diff < 3600 {
        format!("{}분 전", diff / 60)
    } else if diff < 86400 {
        format!("{}시간 전", diff / 3600)
    } else {
        format!("{}일 전", diff / 86400)
    }
}

fn is_app_document(url: &str) -> bool {
    // Wry maps a custom protocol to an HTTP(S) subdomain on WebView2.
    matches!(url, "hgv://localhost/index.html" | "http://hgv.localhost/index.html"
        | "https://hgv.localhost/index.html")
}

fn serve_asset(path: &str) -> Response<Cow<'static, [u8]>> {
    let (mime, body): (&str, &'static [u8]) = match path {
        "/" | "/index.html" => ("text/html; charset=utf-8", UI_INDEX_HTML),
        "/fonts/Pretendard-Regular.ttf" => ("font/ttf", FONT_REGULAR),
        "/fonts/Pretendard-Medium.ttf" => ("font/ttf", FONT_MEDIUM),
        "/fonts/Pretendard-SemiBold.ttf" => ("font/ttf", FONT_SEMIBOLD),
        _ => ("text/plain", b"not found"),
    };
    let status = if body == b"not found" { 404 } else { 200 };
    Response::builder()
        .status(status)
        .header("Content-Type", mime)
        .header(
            "Content-Security-Policy",
            concat!(
                "default-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'; ",
                "script-src 'unsafe-inline'; script-src-attr 'none'; style-src 'self' 'unsafe-inline'; ",
                "font-src 'self'; img-src 'self' data:",
            ),
        )
        .body(Cow::Borrowed(body))
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"")))
}

fn window_hwnd(window: &Window) -> Result<isize> {
    let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
        bail!("expected a Win32 window")
    };
    Ok(handle.hwnd.get())
}

fn configure_dwm_window(hwnd: isize, rounded: bool) {
    let hwnd = HWND(hwnd as _);
    let corners = if rounded { DWMWCP_ROUND } else { DWMWCP_DONOTROUND };
    // Older Windows versions may not support either visual preference.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            ptr::from_ref(&BOOL(1)).cast(),
            size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            ptr::from_ref(&corners).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
}

fn client_bounds(hwnd: isize) -> Option<RECT> {
    let hwnd = HWND(hwnd as _);
    let mut rect = RECT::default();
    let mut origin = POINT::default();
    unsafe {
        GetClientRect(hwnd, &mut rect).ok()?;
        if !ClientToScreen(hwnd, &mut origin).as_bool() {
            return None;
        }
    }
    rect.left += origin.x;
    rect.right += origin.x;
    rect.top += origin.y;
    rect.bottom += origin.y;
    Some(rect)
}

fn fullscreen_coverage(fg: RECT, video: RECT, monitor: RECT) -> bool {
    if video.left >= video.right || video.top >= video.bottom
        || fg.left > video.left || fg.top > video.top
        || fg.right < video.right || fg.bottom < video.bottom
    {
        return false;
    }
    // Only the intersection counts, even for a window spanning multiple displays.
    let width = fg.right.min(monitor.right) - fg.left.max(monitor.left);
    let height = fg.bottom.min(monitor.bottom) - fg.top.max(monitor.top);
    let area = i64::from(monitor.right - monitor.left) * i64::from(monitor.bottom - monitor.top);
    width > 0 && height > 0 && i64::from(width) * i64::from(height) * 100 >= area * 98
}

fn has_explicit_region(kind: GDI_REGION_TYPE) -> bool {
    // GetWindowRgn returns ERROR (0) for ordinary windows without a clip region.
    // Even a rectangular region can leave part of the viewer exposed.
    kind.0 != 0
}

fn fullscreen_above(video_hwnd: isize) -> bool {
    let video = HWND(video_hwnd as _);
    unsafe {
        let fg = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let excluded = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_TOOLWINDOW.0;
        if pid == 0 || pid == GetCurrentProcessId() || !IsWindowVisible(fg).as_bool()
            || IsIconic(fg).as_bool() || !uncloaked(fg)
            || GetWindowLongW(fg, GWL_EXSTYLE) as u32 & excluded != 0
        {
            return false;
        }
        let monitor = MonitorFromWindow(video, MONITOR_DEFAULTTONULL);
        if monitor.0.is_null() || MonitorFromWindow(fg, MONITOR_DEFAULTTONULL) != monitor {
            return false;
        }
        let (Some(display), Some(front), Some(back)) = (
            monitor_info(monitor), client_bounds(fg.0 as isize), client_bounds(video_hwnd),
        ) else { return false };
        if !fullscreen_coverage(front, back, display.monitorInfo.rcMonitor) {
            return false;
        }

        let region = CreateRectRgn(0, 0, 0, 0);
        if region.is_invalid() {
            return false;
        }
        let kind = GetWindowRgn(fg, region);
        let _ = DeleteObject(region);
        if has_explicit_region(kind) {
            return false;
        }

        // Bound the walk in case the desktop's Z order changes during enumeration.
        let mut window = fg;
        for _ in 0..512 {
            let Ok(next) = GetWindow(window, GW_HWNDNEXT) else { return false };
            if next == video {
                return GetForegroundWindow() == fg;
            }
            window = next;
        }
        false
    }
}

#[derive(Default)]
struct OcclusionTracker {
    occluded_since: Option<Instant>,
    next_poll: Option<Instant>,
}

impl OcclusionTracker {
    fn update(&mut self, now: Instant, covered: bool, pip_mode: bool) -> bool {
        if pip_mode || !covered {
            self.occluded_since = None;
            return false;
        }
        now.duration_since(*self.occluded_since.get_or_insert(now)) >= HIDE_PAUSE_GRACE
    }
}

fn webview_data_dir() -> PathBuf {
    for variable in ["LOCALAPPDATA", "APPDATA"] {
        if let Some(base) = std::env::var_os(variable).filter(|path| !path.is_empty()) {
            let path = PathBuf::from(base).join("HangGangView").join("WebView2");
            if std::fs::create_dir_all(&path).is_ok() {
                return path;
            }
        }
    }
    let path = std::env::temp_dir().join("HangGangView-WebView2");
    if let Err(error) = std::fs::create_dir_all(&path) {
        tracing::warn!(%error, ?path, "WebView2 data directory unavailable");
    }
    path
}

fn sync_hwnd_rect(src: isize, dst: isize) -> Option<(u32, u32)> {
    let src_rect = client_bounds(src)?;
    let dst_rect = client_bounds(dst)?;
    let width = src_rect.right - src_rect.left;
    let height = src_rect.bottom - src_rect.top;
    if width <= 0 || height <= 0 {
        return None;
    }
    // Compare live screen coordinates so the reciprocal move/resize event is a no-op.
    if src_rect != dst_rect {
        unsafe {
            SetWindowPos(
                HWND(dst as _),
                HWND::default(),
                src_rect.left,
                src_rect.top,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            ).ok()?;
        }
    }
    Some((width as u32, height as u32))
}

fn pip_bounds(point: POINT, dpi: u32, work: RECT) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    let size = PIP_SIZE.to_physical::<u32>(f64::from(dpi) / f64::from(DEFAULT_DPI));
    let position = PhysicalPosition::new(
        point.x.clamp(work.left, (work.right - size.width as i32).max(work.left)),
        point.y.clamp(work.top, (work.bottom - size.height as i32).max(work.top)),
    );
    (position, size)
}

fn saved_pip_bounds(config: &Config) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>)> {
    let point = POINT { x: config.pip_x?, y: config.pip_y? };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let work = monitor_info(monitor)?.monitorInfo.rcWork;
    let (mut x, mut y) = (0, 0);
    let result = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) };
    let dpi = if result.is_ok() && x > 0 { x } else { DEFAULT_DPI };
    Some(pip_bounds(point, dpi, work))
}

struct Desktop {
    // Fields drop in order. Release each surface before its HWND and the overlay before its owner.
    webview: WebView,
    _web_context: WebContext,
    ui_window: Window,
    renderer: Option<D3dRenderer>,
    video_window: Window,
    video_hwnd: isize,
    ui_hwnd: isize,
    shown: bool,
    show_deadline: Instant,
    was_maximized: bool,
    is_maximized: bool,
    normal_bounds: Option<(PhysicalPosition<i32>, LogicalSize<u32>)>,
}

impl Desktop {
    fn new(events: &ActiveEventLoop, config: &Config, proxy: EventLoopProxy<AppWake>) -> Result<Self> {
        let size = LogicalSize::new(config.window_width.max(660), config.window_height.max(440));
        let attributes = || {
            WindowAttributes::default()
                .with_title("HangGangView")
                .with_decorations(false)
                .with_visible(false)
                .with_theme(Some(winit::window::Theme::Dark))
                .with_min_inner_size(LogicalSize::new(660, 440))
                .with_inner_size(size)
                .with_no_redirection_bitmap(true)
        };
        let video_window = events.create_window(attributes())?;
        let video_hwnd = window_hwnd(&video_window)?;
        let is_maximized = video_window.is_maximized();
        configure_dwm_window(video_hwnd, !is_maximized);
        let phys = video_window.inner_size();
        let mut renderer = D3dRenderer::new(video_hwnd, phys.width, phys.height)?;
        let scale = video_window.scale_factor() as f32;
        if let Err(error) = renderer.render_video_tiles(&[], scale, config.video_fit) {
            tracing::warn!(%error, "initial video clear failed");
        }

        let ui_window = events.create_window(
            attributes()
                // A distinct title lets FindWindowW restore the taskbar owner.
                .with_title("HangGangView UI")
                .with_transparent(true)
                .with_owner_window(video_hwnd)
                .with_skip_taskbar(true),
        )?;
        let ui_hwnd = window_hwnd(&ui_window)?;
        configure_dwm_window(ui_hwnd, !is_maximized);
        let _ = sync_hwnd_rect(video_hwnd, ui_hwnd);

        let mut web_context = WebContext::new(Some(webview_data_dir()));
        let webview = WebViewBuilder::with_web_context(&mut web_context)
            .with_transparent(true)
            .with_custom_protocol("hgv".into(), |_id, req| serve_asset(req.uri().path()))
            .with_navigation_handler(|url| is_app_document(&url))
            .with_ipc_handler(move |req| {
                if is_app_document(&req.uri().to_string()) {
                    let _ = proxy.send_event(AppWake::Ipc(req.body().clone()));
                }
            })
            .with_url("hgv://localhost/index.html")
            .build(&ui_window)
            .inspect_err(|error| {
                tracing::error!(%error, "WebView2 initialization failed");
                let message = windows::core::HSTRING::from(format!(
                    "화면을 열 수 없습니다. Microsoft Edge WebView2 Runtime을 설치하거나 복구한 뒤 다시 실행하세요.\n\n{error}"
                ));
                unsafe {
                    let _ = MessageBoxW(
                        HWND(video_hwnd as _),
                        &message,
                        windows::core::w!("HangGangView"),
                        MB_OK | MB_ICONERROR,
                    );
                }
            })?;

        Ok(Self {
            webview,
            _web_context: web_context,
            ui_window,
            renderer: Some(renderer),
            video_window,
            video_hwnd,
            ui_hwnd,
            shown: false,
            show_deadline: Instant::now() + Duration::from_millis(1200),
            was_maximized: false,
            is_maximized,
            normal_bounds: None,
        })
    }

    fn reveal(&mut self) {
        if self.shown {
            return;
        }
        self.shown = true;
        self.sync_ui_to_video();
        self.video_window.set_visible(true);
        self.ui_window.set_visible(true);
        self.ui_window.focus_window();
        self.video_window.request_redraw();
    }

    fn sync_ui_to_video(&self) {
        if let Some((width, height)) = sync_hwnd_rect(self.video_hwnd, self.ui_hwnd) {
            self.resize_webview(width, height);
        }
    }

    fn sync_video_to_ui(&self) {
        // A maximized owner can have negative non-client insets. Never move
        // it in response to its overlay catching up during maximize or DPI changes.
        if self.video_window.is_maximized() {
            self.sync_ui_to_video();
        } else {
            let _ = sync_hwnd_rect(self.ui_hwnd, self.video_hwnd);
        }
    }

    fn resize_video(&mut self, size: PhysicalSize<u32>, config: &mut Config, pip: bool) -> Result<()> {
        if !self.is_maximized && !pip {
            let logical = size.to_logical::<u32>(self.video_window.scale_factor());
            config.window_width = logical.width;
            config.window_height = logical.height;
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.resize(size.width, size.height)?;
        }
        self.video_window.request_redraw();
        Ok(())
    }

    fn resize_webview(&self, width: u32, height: u32) {
        if let Err(error) = self.webview.set_bounds(WryRect {
            position: WryPos::new(0, 0).into(),
            size: WrySize::new(width.max(1), height.max(1)).into(),
        }) {
            tracing::warn!(%error, "WebView resize failed");
        }
    }

    fn eval_js(&self, script: &str) {
        if let Err(error) = self.webview.evaluate_script(script) {
            tracing::warn!(%error, "WebView script dispatch failed");
        }
    }

    fn request_layout(&self) {
        self.eval_js("window.__hgv?.requestLayout?.()");
    }

    fn drag_window(&self, anchor_ratio: Option<f32>) {
        if self.is_maximized {
            self.video_window.set_maximized(false);
            let size = self.video_window.outer_size();
            let mut cursor = POINT::default();
            if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
                let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
                if let Some(info) = monitor_info(monitor) {
                    let work = info.monitorInfo.rcWork;
                    let ratio = anchor_ratio.unwrap_or(0.5).clamp(0.1, 0.9);
                    let x = cursor.x - (size.width as f32 * ratio).round() as i32;
                    let y = cursor.y - (20.0 * self.video_window.scale_factor()).round() as i32;
                    self.video_window.set_outer_position(PhysicalPosition::new(
                        x.clamp(work.left, (work.right - size.width as i32).max(work.left)),
                        y.clamp(work.top, (work.bottom - size.height as i32).max(work.top)),
                    ));
                }
            }
            self.sync_ui_to_video();
            self.request_layout();
        }
        let _ = self.ui_window.drag_window();
    }

    fn remember_pip(&self, config: &mut Config) {
        if !self.video_window.is_minimized().unwrap_or(false) {
            if let Ok(pos) = self.video_window.outer_position() {
                config.pip_x = Some(pos.x);
                config.pip_y = Some(pos.y);
            }
        }
    }

    fn set_pip(&mut self, enabled: bool, config: &mut Config) {
        if enabled {
            self.was_maximized = self.video_window.is_maximized();
            // Read the restored bounds so leaving PIP preserves the normal window size too.
            self.video_window.set_maximized(false);
            let scale = self.video_window.scale_factor();
            self.normal_bounds = self.video_window.outer_position().ok()
                .map(|pos| (pos, self.video_window.inner_size().to_logical(scale)));
            let min = Some(LogicalSize::new(320, 180));
            self.video_window.set_min_inner_size(min);
            self.ui_window.set_min_inner_size(min);
            if let Some((position, size)) = saved_pip_bounds(config) {
                self.video_window.set_outer_position(position);
                let _ = self.video_window.request_inner_size(size);
            } else {
                let _ = self.video_window.request_inner_size(PIP_SIZE);
            }
            self.video_window.set_window_level(WindowLevel::AlwaysOnTop);
            self.ui_window.set_window_level(WindowLevel::AlwaysOnTop);
        } else {
            self.remember_pip(config);
            self.ui_window.set_window_level(WindowLevel::Normal);
            self.video_window.set_window_level(WindowLevel::Normal);
            let min = Some(LogicalSize::new(660, 440));
            self.video_window.set_min_inner_size(min);
            self.ui_window.set_min_inner_size(min);
            if let Some((pos, size)) = self.normal_bounds.take() {
                self.video_window.set_outer_position(pos);
                let _ = self.video_window.request_inner_size(size);
            }
            if std::mem::take(&mut self.was_maximized) {
                self.video_window.set_maximized(true);
            }
        }
        self.sync_ui_to_video();
        self.request_layout();
    }
}

fn thumbnail_targets(
    live: bool, selected: Option<&CaptureTarget>, windows: &[CaptureTarget],
) -> Option<Vec<CaptureTarget>> {
    if live && selected.is_some_and(|s| s.is_monitor) {
        return None;
    }
    Some(windows.iter().take(24).cloned().collect())
}

fn single_game(windows: &[CaptureTarget]) -> Option<&CaptureTarget> {
    let mut games = windows.iter().filter(|w| is_auto_share_game_exe(&w.exe_name));
    let game = games.next()?;
    games.next().is_none().then_some(game)
}

fn auto_share_target(windows: &[CaptureTarget]) -> Option<CaptureTarget> {
    single_game(windows).filter(|target| valid_target(target)).cloned()
}

fn viewport_matches((width, height): (u32, u32), (w, h): (u32, u32)) -> bool {
    width == 0 || height == 0 || (width.abs_diff(w) <= 4 && height.abs_diff(h) <= 4)
}

fn parse_resize_dir(dir: &str) -> Option<ResizeDirection> {
    use ResizeDirection::*;
    Some(match dir {
        "n" => North,
        "s" => South,
        "w" => West,
        "e" => East,
        "nw" => NorthWest,
        "ne" => NorthEast,
        "sw" => SouthWest,
        "se" => SouthEast,
        _ => return None,
    })
}

enum AppWake {
    Hotkey(i32, u16),
    ThumbsReady {
        generation: u64,
        thumbs: HashMap<String, String>,
    },
    Network,
    PreviewFrame,
    DecodedFrame,
    Ipc(String),
}

struct NetworkInbox {
    rx: mpsc::Receiver<NetEvent>,
    wake_queued: Arc<AtomicBool>,
}

impl NetworkInbox {
    fn spawn(proxy: &EventLoopProxy<AppWake>) -> (mpsc::Sender<NetCommand>, Self) {
        let (commands, mut events) = spawn_network();
        let (tx, rx) = mpsc::channel(64);
        let inbox = Self {
            rx,
            wake_queued: Arc::new(AtomicBool::new(false)),
        };
        let wake_queued = inbox.wake_queued.clone();
        let proxy = proxy.clone();
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    _ = tx.closed() => break,
                    event = events.recv() => event,
                };
                let Some(event) = event else { break };
                if tx.send(event).await.is_err() {
                    break;
                }
                if !wake_queued.swap(true, Ordering::AcqRel)
                    && proxy.send_event(AppWake::Network).is_err()
                {
                    break;
                }
            }
        });
        (commands, inbox)
    }
}

struct GlobalHotkeys {
    thread: Option<thread::JoinHandle<()>>,
    thread_id: u32,
    share_registered: bool,
    pip_registered: bool,
}

impl GlobalHotkeys {
    fn start(proxy: EventLoopProxy<AppWake>, share_vk: u16, pip_vk: u16) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let thread = thread::Builder::new().name("global-hotkeys".into()).spawn(move || unsafe {
            let mut msg = MSG::default();
            // Ensure Drop can post WM_QUIT even before the first GetMessageW.
            let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
            let register = |id, vk: u16| {
                vk != 0 && RegisterHotKey(HWND::default(), id, MOD_NOREPEAT, u32::from(vk))
                    .inspect_err(|error| tracing::warn!(%error, id, "using hotkey polling"))
                    .is_ok()
            };
            let share = register(HOTKEY_SHARE, share_vk);
            let pip = register(HOTKEY_PIP, pip_vk);
            if tx.send((GetCurrentThreadId(), share, pip)).is_ok() && (share || pip) {
                while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                    if msg.message == WM_HOTKEY
                        && proxy.send_event(AppWake::Hotkey(msg.wParam.0 as i32, (msg.lParam.0 >> 16) as u16)).is_err()
                    {
                        break;
                    }
                }
            }
            for (id, registered) in [(HOTKEY_SHARE, share), (HOTKEY_PIP, pip)] {
                if registered {
                    let _ = UnregisterHotKey(HWND::default(), id);
                }
            }
        })?;
        let (thread_id, share_registered, pip_registered) = rx.recv()?;
        Ok(Self { thread: Some(thread), thread_id, share_registered, pip_registered })
    }
}

impl Drop for GlobalHotkeys {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else { return };
        if (self.share_registered || self.pip_registered) && !thread.is_finished() {
            let result = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            if let Err(error) = result {
                // Never block the UI joining a thread that might still be in GetMessageW.
                tracing::warn!(%error, "could not signal hotkey thread");
                return;
            }
        }
        let _ = thread.join();
    }
}

fn key_state(vk: u16) -> i16 {
    if vk == 0 { 0 } else { unsafe { GetAsyncKeyState(i32::from(vk)) } }
}

fn hotkey_pressed(state: i16, modified: bool, hotkey_down: &mut bool) -> bool {
    // Consume modified presses too, even if the modifier is released first.
    let pressed = !*hotkey_down && (state < 0 || (state & 1) != 0);
    *hotkey_down = state < 0;
    pressed && !modified
}

// None means request a redraw now. Only ordinary frame updates may wait.
fn present_deadline(now: Instant, last: Option<Instant>, structural: bool) -> Option<Instant> {
    if structural {
        return None;
    }
    last.map(|at| at + MIN_PRESENT_INTERVAL).filter(|deadline| now < *deadline)
}

fn eligible_remote(peer: &RemotePeer) -> bool {
    peer.video_live && !peer.video_paused_by_me
}

fn focused_remote(room: &ActiveRoom) -> Option<&PeerId> {
    let LayoutMode::Focused(id) = &room.layout else { return None };
    if id.0 == "__self__" {
        return None;
    }
    room.peers.iter().find(|p| &p.id == id && eligible_remote(p)).map(|p| &p.id)
}

fn visible_in_room(
    room: &ActiveRoom,
    peer_id: &PeerId,
    pip_mode: bool,
    pip_peer_id: Option<&PeerId>,
    spotlight: bool,
    self_available: bool,
) -> bool {
    let eligible = |id: &PeerId| room.peers.iter().any(|p| &p.id == id && eligible_remote(p));
    if !eligible(peer_id) {
        return false;
    }
    if pip_mode {
        let selected = pip_peer_id.filter(|id| eligible(id))
            .or_else(|| focused_remote(room))
            .or_else(|| room.peers.iter().find(|p| eligible_remote(p)).map(|p| &p.id));
        return selected == Some(peer_id);
    }
    if spotlight {
        return true;
    }
    if matches!(&room.layout, LayoutMode::Focused(id) if id.0 == "__self__") {
        return !self_available;
    }
    focused_remote(room).is_none_or(|id| id == peer_id)
}

struct App {
    config: Config,
    saved: Config,
    save_at: Option<Instant>,
    room: RoomState,
    pending_squad_id: Option<String>,
    active_squad_id: Option<String>,
    pending_room_secret: Option<[u8; 16]>,
    last_error: Option<String>,
    notice: Option<(String, Instant)>,
    waiting_for_restore: bool,
    live: bool,
    master_muted: bool,
    audio_failed: bool,
    copied: bool,
    pip_mode: bool,
    pip_peer_id: Option<PeerId>,
    windows: Vec<CaptureTarget>,
    thumbs: HashMap<String, String>,
    thumb_generation: Arc<AtomicU64>,
    start_after_select: bool,
    select_source_request: u64,
    selected: Option<CaptureTarget>,
    audio_source: Option<CaptureTarget>,
    tile_rects: Vec<DomTileRect>,
    tile_viewport: (u32, u32),
    pending_tile_layout: Option<((u32, u32), Vec<DomTileRect>)>,
    tx: mpsc::Sender<NetCommand>,
    inbox: NetworkInbox,
    proxy: EventLoopProxy<AppWake>,
    preview_signals: Arc<PreviewSignals>,
    decoded_wake_queued: Arc<AtomicBool>,
    controls: VecDeque<NetCommand>,
    receivers: usize,
    audio_receivers: usize,
    capture: Option<CaptureWorker>,
    audio: Option<GameAudioCapturer>,
    audio_seq: Arc<AtomicU32>,
    mixer: Option<SquadAudioMixer>,
    feeds: HashMap<PeerId, Feed>,
    peer_prefs: HashMap<PeerId, PeerPrefs>,
    desktop: Option<Desktop>,
    graphics_retry_at: Option<Instant>,
    ui_ready: bool,
    ui_dirty: bool,
    last_telemetry_push: Instant,
    upload_mbps: f32,
    minimized: bool,
    occluded: bool,
    occlusion: OcclusionTracker,
    video_dirty: bool,
    last_present: Option<Instant>,
    hotkeys: Option<GlobalHotkeys>,
    listening_hotkeys: bool,
    share_down: bool,
    pip_down: bool,
    next_tick: Instant,
    copied_until: Option<Instant>,
    fatal: Option<anyhow::Error>,
}

impl App {
    fn new(proxy: EventLoopProxy<AppWake>) -> Self {
        let (tx, inbox) = NetworkInbox::spawn(&proxy);
        let saved = Config::load();
        let config_error = saved.save_error().map(str::to_owned);
        let now = Instant::now();
        Self {
            config: saved.clone(),
            saved,
            save_at: None,
            room: RoomState::Lobby,
            pending_squad_id: None,
            active_squad_id: None,
            pending_room_secret: None,
            last_error: config_error,
            notice: None,
            waiting_for_restore: false,
            live: false,
            master_muted: false,
            audio_failed: false,
            copied: false,
            pip_mode: false,
            pip_peer_id: None,
            windows: Vec::new(),
            thumbs: HashMap::new(),
            thumb_generation: Arc::new(AtomicU64::new(0)),
            start_after_select: false,
            select_source_request: 0,
            selected: None,
            audio_source: None,
            tile_rects: Vec::new(),
            tile_viewport: (0, 0),
            pending_tile_layout: None,
            tx,
            inbox,
            proxy,
            preview_signals: Arc::default(),
            decoded_wake_queued: Arc::default(),
            controls: VecDeque::new(),
            receivers: 0,
            audio_receivers: 0,
            capture: None,
            audio: None,
            audio_seq: Arc::default(),
            mixer: None,
            feeds: HashMap::new(),
            peer_prefs: HashMap::new(),
            desktop: None,
            graphics_retry_at: None,
            ui_ready: false,
            ui_dirty: true,
            last_telemetry_push: now,
            upload_mbps: 0.0,
            minimized: false,
            occluded: false,
            occlusion: OcclusionTracker::default(),
            video_dirty: false,
            last_present: None,
            hotkeys: None,
            listening_hotkeys: false,
            share_down: false,
            pip_down: false,
            next_tick: now,
            copied_until: None,
            fatal: None,
        }
    }

    fn mark_ui_dirty(&mut self) {
        self.ui_dirty = true;
    }

    fn video_suspended(&self) -> bool {
        self.minimized || (self.occluded && !self.pip_mode)
    }

    fn schedule_present(&self, now: Instant, structural: bool) -> Option<Instant> {
        let desktop = self.desktop.as_ref()?;
        if self.video_suspended() {
            return None;
        }
        let deadline = present_deadline(now, self.last_present, structural);
        if deadline.is_none() {
            desktop.video_window.request_redraw();
        }
        deadline
    }

    fn redraw_video(&self) {
        // Geometry, visibility and other structural changes bypass frame pacing.
        let _ = self.schedule_present(Instant::now(), true);
    }

    fn save(&mut self) {
        if self.saved != self.config && self.config.save_error().is_none() {
            match self.config.save() {
                Ok(()) => self.saved = self.config.clone(),
                Err(error) => {
                    tracing::warn!(%error, "config save failed");
                    if self.last_error.is_none() {
                        self.last_error = Some("설정을 저장할 수 없습니다".into());
                        self.mark_ui_dirty();
                    }
                }
            }
        }
        self.save_at = None;
    }

    fn fail(&mut self, events: &ActiveEventLoop, error: anyhow::Error) {
        self.fatal = Some(error);
        events.exit();
    }

    fn control(&mut self, command: NetCommand) {
        self.controls.push_back(command);
        self.flush_controls();
    }

    fn flush_controls(&mut self) {
        while let Some(command) = self.controls.pop_front() {
            match self.tx.try_send(command) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(command)) => {
                    self.controls.push_front(command);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.last_error = Some("네트워크 연결이 종료되었습니다".into());
                    self.mark_ui_dirty();
                    break;
                }
            }
        }
    }

    fn active_preset(&self) -> StreamPreset {
        self.capture.as_ref().map_or(self.config.preset, |worker| worker.preset)
    }

    fn metadata(&mut self) {
        self.control(stream_metadata(
            self.active_preset(), self.live && self.graphics_retry_at.is_none(),
            self.audio.is_some(), self.waiting_for_restore,
        ));
    }

    fn has_eligible_remote_peer(&self) -> bool {
        matches!(&self.room, RoomState::Active(room) if room.peers.iter().any(eligible_remote))
    }

    fn preview_demand(&self) -> bool {
        if self.video_suspended() || !self.config.self_preview {
            return false;
        }
        if self.pip_mode {
            return !self.has_eligible_remote_peer();
        }
        let solo_remote = self.config.view_layout != "spotlight"
            && matches!(&self.room, RoomState::Active(room) if focused_remote(room).is_some());
        !(self.config.include_self_in_grid && solo_remote)
    }

    fn sync_preview_visibility(&self) {
        let demand = self.live && self.preview_demand();
        let visible = demand && self.tile_rects.iter().any(|r| r.peer_id == "__self__");
        self.preview_signals.visible.store(visible, Ordering::Release);
        if self.preview_signals.demand.swap(demand, Ordering::AcqRel) != demand {
            if let Some(capture) = &self.capture {
                capture.worker.wake();
            }
        }
    }

    fn stop(&mut self) {
        self.start_after_select = false;
        self.live = false;
        self.waiting_for_restore = false;
        if let RoomState::Active(room) = &mut self.room {
            if matches!(&room.layout, LayoutMode::Focused(id) if id.0 == "__self__") {
                room.layout = LayoutMode::AutoGrid;
            }
        }
        self.sync_preview_visibility();
        self.audio_failed = false;
        self.capture = None;
        self.audio = None;
        self.audio_source = None;
        self.upload_mbps = 0.0;
        self.metadata();
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn active_audio_target(&self) -> Option<&CaptureTarget> {
        let target = self.selected.as_ref()?;
        if target.is_monitor {
            self.audio_source.as_ref().filter(|source| valid_target(source))
        } else {
            (self.config.share_game_audio && target.pid != 0).then_some(target)
        }
    }

    fn select_audio_source(&mut self, pid: u32) {
        if !self.selected.as_ref().is_some_and(|w| w.is_monitor) {
            return;
        }
        self.audio_source = if pid == 0 {
            None
        } else {
            let Some(source) = self.windows.iter()
                .find(|w| !w.is_monitor && w.pid == pid && valid_target(w))
            else {
                self.last_error = Some("선택한 게임 소리의 창을 찾을 수 없습니다".into());
                self.refresh_windows(true);
                return;
            };
            Some(source.clone())
        };
        self.audio = None;
        self.audio_failed = false;
        self.last_error = None;
        self.share_changed();
    }

    fn sync_share(&mut self) -> Result<()> {
        if !self.live {
            return Ok(());
        }
        let target = self.selected.as_ref().context("공유할 창이나 모니터를 선택하세요")?;
        ensure!(valid_target(target), "선택한 공유 대상을 찾을 수 없습니다");
        let mode = CaptureMode::select(
            self.receivers, self.preview_demand(), self.waiting_for_restore, self.config.preset,
        );
        let renderer = self.desktop.as_ref().and_then(|d| d.renderer.as_ref());
        if mode == CaptureMode::Idle {
            self.capture = None;
            self.upload_mbps = 0.0;
        } else if let (None, Some(renderer)) = (&self.capture, renderer) {
            self.capture = Some(CaptureWorker::start(
                renderer,
                target.clone(),
                self.config.preset,
                self.tx.clone(),
                self.preview_signals.clone(),
                mode,
                self.proxy.clone(),
            )?);
            self.upload_mbps = 0.0;
        }
        let audio_pid = self.active_audio_target().map_or(0, |source| source.pid);
        if audio_pid == 0 || !mode.needs_audio(self.audio_receivers, self.audio_failed) {
            self.audio = None;
        } else if self.audio.is_none() {
            self.audio = Some(GameAudioCapturer::start(
                audio_pid, self.tx.clone(), self.audio_seq.clone(),
            )?);
        }
        self.metadata();
        // The network counts unpaused peers even while video_live is false. Keep
        // the encoder gated until the restored source has been announced.
        if let Some(capture) = &self.capture {
            let receivers = mode.encoder_receivers(self.receivers);
            if capture.active_receivers.swap(receivers, Ordering::AcqRel) != receivers {
                capture.worker.wake();
            }
        }
        Ok(())
    }

    fn share_changed(&mut self) {
        self.sync_preview_visibility();
        if let Err(err) = self.sync_share() {
            self.stop();
            self.last_error = Some(err.to_string());
        }
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn set_sharing(&mut self, start: bool) {
        self.start_after_select = false;
        if self.live == start || !matches!(self.room, RoomState::Active(_)) {
            return;
        }
        self.last_error = None;
        if !start {
            self.stop();
            return;
        }
        if !self.selected.as_ref().is_some_and(valid_target) {
            self.refresh_windows(false);
            self.selected = auto_share_target(&self.windows);
        }
        if self.selected.is_some() {
            self.live = true;
            self.waiting_for_restore = self.selected.as_ref().is_some_and(CaptureTarget::minimized_now);
            if self.selected.as_ref().is_some_and(|w| w.is_monitor) {
                self.invalidate_thumbnails();
            }
            self.share_changed();
        } else {
            self.start_after_select = true;
            self.select_source_request = self.select_source_request.wrapping_add(1);
            self.load_thumbnails();
            self.mark_ui_dirty();
        }
    }

    fn select_window(&mut self, hwnd: isize, is_monitor: bool) {
        let start_after_select = std::mem::take(&mut self.start_after_select);
        let Some(target) = self.windows.iter()
            .find(|w| w.hwnd == hwnd && w.is_monitor == is_monitor && valid_target(w)).cloned()
        else {
            self.refresh_windows(true);
            self.last_error = Some("선택한 공유 대상을 찾을 수 없습니다".into());
            self.mark_ui_dirty();
            return;
        };
        self.capture = None;
        self.audio = None;
        self.audio_failed = false;
        if self.selected.as_ref().is_none_or(|old| old.hwnd != hwnd || old.is_monitor != is_monitor) {
            self.audio_source = None;
        }
        if start_after_select {
            self.live = matches!(self.room, RoomState::Active(_));
        }
        self.waiting_for_restore = self.live && target.minimized_now();
        self.selected = Some(target);
        if self.live && is_monitor {
            self.invalidate_thumbnails();
        }
        self.last_error = None;
        self.share_changed();
    }

    fn refresh_windows(&mut self, with_thumbs: bool) {
        let Some(d) = &self.desktop else { return };
        self.windows = enumerate_windows(d.video_hwnd);
        self.invalidate_thumbnails();
        self.mark_ui_dirty();
        if with_thumbs {
            self.load_thumbnails();
        }
    }

    fn invalidate_thumbnails(&mut self) {
        self.thumb_generation.fetch_add(1, Ordering::AcqRel);
        self.thumbs.clear();
    }

    fn load_thumbnails(&self) {
        let Some(targets) = thumbnail_targets(self.live, self.selected.as_ref(), &self.windows) else {
            return;
        };
        let current = self.thumb_generation.clone();
        let generation = current.load(Ordering::Acquire);
        let proxy = self.proxy.clone();
        let result = thread::Builder::new().name("window-thumbs".into()).spawn(move || {
            let mut thumbs = HashMap::new();
            for target in targets {
                if current.load(Ordering::Acquire) != generation {
                    return;
                }
                if valid_target(&target) {
                    let (key, url) = if target.is_monitor {
                        (format!("m{}", target.hwnd), capture_monitor_thumbnail(target.hwnd))
                    } else {
                        (target.hwnd.to_string(), capture_window_thumbnail(target.hwnd))
                    };
                    if let Some(url) = url {
                        thumbs.insert(key, url);
                    }
                }
            }
            let _ = proxy.send_event(AppWake::ThumbsReady { generation, thumbs });
        });
        if let Err(error) = result {
            tracing::warn!(%error, "could not start thumbnail worker");
        }
    }

    fn clear_session(&mut self) {
        self.clear_occlusion();
        self.video_dirty = false;
        self.hotkeys = None;
        self.listening_hotkeys = false;
        self.notice = None;
        self.start_after_select = false;
        self.pending_squad_id = None;
        self.active_squad_id = None;
        self.pending_room_secret = None;
        self.selected = None;
        self.audio_source = None;
        self.windows.clear();
        self.invalidate_thumbnails();
        self.capture = None;
        self.audio = None;
        // An exiting worker may still hold the previous session's counter.
        self.audio_seq = Arc::default();
        self.mixer = None;
        self.feeds.clear();
        self.receivers = 0;
        self.audio_receivers = 0;
        self.pip_peer_id = None;
        self.controls.clear();
        self.tile_rects.clear();
        self.pending_tile_layout = None;
        self.live = false;
        self.waiting_for_restore = false;
        self.sync_preview_visibility();
        self.audio_failed = false;
        self.upload_mbps = 0.0;
        self.copied = false;
        self.copied_until = None;
        if self.pip_mode {
            self.pip_mode = false;
            if let Some(d) = &mut self.desktop {
                d.set_pip(false, &mut self.config);
            }
        }
        if let Some(renderer) = self.desktop.as_mut().and_then(|d| d.renderer.as_mut()) {
            renderer.release_tiles();
        }
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn leave(&mut self) {
        self.master_muted = false;
        self.clear_session();
        self.peer_prefs.clear();
        let _ = self.tx.try_send(NetCommand::LeaveRoom);
        (self.tx, self.inbox) = NetworkInbox::spawn(&self.proxy);
        self.room = RoomState::Lobby;
    }

    fn peer_is_visible(&self, peer_id: &PeerId) -> bool {
        let RoomState::Active(room) = &self.room else { return false };
        !self.video_suspended() && visible_in_room(
            room, peer_id, self.pip_mode, self.pip_peer_id.as_ref(),
            self.config.view_layout == "spotlight",
            self.live,
        )
    }

    fn apply_gains(&self) {
        let (Some(mixer), RoomState::Active(room)) = (&self.mixer, &self.room) else { return };
        for peer in room.peers.iter().filter(|peer| peer.audio_live) {
            apply_gain(mixer, peer, self.master_muted);
        }
    }

    fn sync_audio(&mut self) {
        self.apply_gains();
        self.sync_audio_subscriptions();
    }

    fn sync_audio_subscriptions(&mut self) {
        let RoomState::Active(room) = &self.room else { return };
        for peer in &room.peers {
            let Some(feed) = self.feeds.get_mut(&peer.id) else { continue };
            let muted = effective_muted(peer, self.master_muted);
            if let Some(paused) = feed.update_audio_subscription(muted) {
                self.controls.push_back(NetCommand::SetPeerAudioPaused {
                    peer_id: peer.id.clone(), paused,
                });
            }
        }
        self.flush_controls();
    }

    fn sync_video_subscriptions(&mut self, now: Instant) {
        let RoomState::Active(room) = &self.room else { return };
        let mut changed = false;
        for peer in &room.peers {
            let id = &peer.id;
            let visible = self.peer_is_visible(id);
            let immediate = self.video_suspended() || peer.video_paused_by_me;
            let Some(feed) = self.feeds.get_mut(id) else { continue };
            let Some(paused) = feed.update_subscription(now, immediate, peer.video_live, visible)
            else { continue };

            changed = true;
            self.controls.push_back(NetCommand::SetPeerVideoPaused { peer_id: id.clone(), paused });
        }
        if changed {
            self.flush_controls();
            self.mark_ui_dirty();
            self.redraw_video();
        }
    }

    fn peer_visibility_changed(&mut self, previous_demand: bool) {
        self.sync_video_subscriptions(Instant::now());
        if self.live && previous_demand != self.preview_demand() {
            self.share_changed();
        }
    }

    fn set_pip(&mut self, enabled: bool) {
        if self.pip_mode == enabled {
            return;
        }
        self.pip_mode = enabled;
        self.pip_peer_id = None;
        self.clear_occlusion();
        if let Some(d) = &mut self.desktop {
            d.set_pip(enabled, &mut self.config);
        }
        self.sync_suspension();
    }

    fn minimize(&mut self, minimized: bool) {
        if self.minimized == minimized {
            return;
        }
        self.minimized = minimized;
        self.clear_occlusion();
        self.sync_suspension();
    }

    fn clear_occlusion(&mut self) -> bool {
        self.occlusion = OcclusionTracker::default();
        std::mem::take(&mut self.occluded)
    }

    fn poll_occlusion(&mut self, now: Instant) {
        if self.minimized || self.pip_mode || self.occlusion.next_poll.is_some_and(|at| now < at) {
            return;
        }
        self.occlusion.next_poll = Some(now + OCCLUSION_INTERVAL);
        let covered = self.desktop.as_ref().is_some_and(|d| fullscreen_above(d.video_hwnd));
        let occluded = self.occlusion.update(now, covered, self.pip_mode);
        if self.occluded != occluded {
            self.occluded = occluded;
            self.sync_suspension();
        }
    }

    fn sync_suspension(&mut self) {
        self.sync_video_subscriptions(Instant::now());
        self.video_dirty = false;
        if self.video_suspended() {
            if let Some(renderer) = self.desktop.as_mut().and_then(|d| d.renderer.as_mut()) {
                renderer.release_tiles();
            }
        }
        if self.live && self.preview_signals.demand.load(Ordering::Acquire) != self.preview_demand() {
            self.share_changed();
        } else {
            self.mark_ui_dirty();
            self.redraw_video();
        }
    }

    fn gain(&mut self, id: &PeerId, volume: Option<f32>) {
        if let RoomState::Active(room) = &mut self.room {
            if let Some(peer) = room.peers.iter_mut().find(|p| &p.id == id) {
                if let Some(value) = volume {
                    peer.set_audio_volume(value);
                } else {
                    peer.audio_muted_by_me = !peer.audio_muted_by_me;
                }
                self.peer_prefs.insert(id.clone(), PeerPrefs::from(&*peer));
            }
        }
        if let (Some(mixer), Some(peer)) = (&self.mixer, self.peer(id).filter(|p| p.audio_live)) {
            apply_gain(mixer, peer, self.master_muted);
        }
        // The slider already owns its current value. Avoid a structural push on every drag step.
        if volume.is_none() {
            self.sync_audio_subscriptions();
            self.mark_ui_dirty();
        }
    }

    fn start_host(&mut self, squad_name: String, squad_id: Option<String>, fixed_secret: Option<[u8; 16]>) {
        let nickname = self.config.nickname.trim().to_owned();
        if nickname.is_empty() {
            self.last_error = Some("닉네임을 입력하세요".into());
            self.mark_ui_dirty();
            return;
        }
        self.config.nickname = nickname.clone();
        let secret_key = match self.config.ensure_host_key() {
            Ok(key) => key,
            Err(error) => {
                self.last_error = Some(error.to_string());
                self.mark_ui_dirty();
                return;
            }
        };
        // Room::open already generates a fresh secret with fallible OS randomness.
        self.pending_squad_id = squad_id;
        self.peer_prefs.clear();
        self.pending_room_secret = fixed_secret;
        self.last_error = None;
        self.room = RoomState::Connecting;
        self.control(NetCommand::HostRoom {
            nickname,
            squad_name,
            secret_key: Some(secret_key),
            room_secret: fixed_secret,
        });
        self.mark_ui_dirty();
    }

    fn start_join(&mut self, ticket: String, squad_id: Option<String>) {
        let nickname = self.config.nickname.trim().to_owned();
        if nickname.is_empty() {
            self.last_error = Some("닉네임을 입력하세요".into());
            self.mark_ui_dirty();
            return;
        }
        self.config.nickname = nickname.clone();
        self.peer_prefs.clear();
        self.pending_squad_id = squad_id;
        self.pending_room_secret = None;
        self.last_error = None;
        self.room = RoomState::Connecting;
        self.control(NetCommand::JoinRoom {
            nickname,
            ticket: ticket.trim().to_owned(),
        });
        self.mark_ui_dirty();
    }

    fn copy_tile_snapshot(&self, peer_id: String) -> Result<String> {
        let desktop = self.desktop.as_ref().context("no desktop")?;
        let renderer = desktop.renderer.as_ref().context("no renderer")?;
        let (name, texture) = if peer_id == "__self__" {
            let frame = self.capture.as_ref().filter(|_| self.live && self.config.self_preview)
                .and_then(CaptureWorker::preview_texture);
            ("내", frame)
        } else {
            let id = PeerId(peer_id);
            let peer = self.peer(&id).context("unknown peer")?;
            let frame = self.feeds.get(&id).and_then(|feed| feed.frame.as_ref());
            (peer.name.as_str(), frame.map(|f| f.texture.clone()))
        };
        let Some(texture) = texture else {
            return Ok("아직 복사할 화면이 없습니다".into());
        };
        let (width, height, bgra) = renderer.copy_nv12_to_bgra(&texture)?;
        ensure!(copy_image_to_clipboard(desktop.ui_hwnd, width, height, &bgra), "clipboard unavailable");
        Ok(format!("{name} 화면을 클립보드에 복사했습니다"))
    }

    fn copy_invite(&mut self, duration: Duration) {
        if let RoomState::Active(room) = &self.room {
            if self.desktop.as_ref().is_some_and(|d| copy_to_clipboard(d.ui_hwnd, &room.ticket)) {
                self.copied = true;
                self.copied_until = Some(Instant::now() + duration);
            } else {
                self.copied = false;
                self.copied_until = None;
                self.last_error = Some("클립보드 복사에 실패했습니다".into());
            }
            self.mark_ui_dirty();
        }
    }

    fn register_hotkeys(&mut self) {
        // Drop joins the old thread before we try to claim any of its keys.
        self.hotkeys = None;
        self.listening_hotkeys = false;
        let (share, pip) = (self.config.share_hotkey_vk, self.config.pip_hotkey_vk);
        self.share_down = key_state(share) < 0;
        self.pip_down = key_state(pip) < 0;
        if share != 0 || pip != 0 {
            self.hotkeys = GlobalHotkeys::start(self.proxy.clone(), share, pip)
                .inspect_err(|error| tracing::warn!(%error, "hotkey thread unavailable")).ok();
        }
    }

    fn enter_room(&mut self, self_id: PeerId, ticket: String, squad_name: String, is_host: bool) {
        self.feeds.clear();
        self.register_hotkeys();
        self.next_tick = Instant::now() + HOTKEY_INTERVAL;
        let saved_id = self
            .pending_squad_id
            .take()
            .or_else(|| {
                self.config.saved_squads.iter()
                    .find(|s| s.is_host == is_host && s.ticket == ticket)
                    .map(|s| s.id.clone())
            })
            .unwrap_or_else(|| new_squad_id(&self.config.saved_squads));
        let room_secret = self.pending_room_secret.take().or_else(|| {
            if is_host {
                RoomTicket::decode(&ticket).ok().map(|t| t.room_secret)
            } else {
                None
            }
        });
        self.active_squad_id = Some(self.config.upsert_squad(SavedSquad {
            id: saved_id,
            name: squad_name.clone(),
            ticket: ticket.clone(),
            is_host,
            room_secret: if is_host { room_secret } else { None },
            last_used_unix: now_unix(),
        }));
        self.room = RoomState::Active(ActiveRoom {
            is_host,
            squad_name,
            ticket,
            self_id,
            self_name: self.config.nickname.clone(),
            peers: Vec::new(),
            layout: LayoutMode::AutoGrid,
        });
        if is_host {
            self.copy_invite(Duration::from_secs(3));
        }
        self.refresh_windows(false);
        if self.selected.is_none() {
            self.selected = auto_share_target(&self.windows);
        }
        self.metadata();
        self.mark_ui_dirty();
    }

    fn handle_ipc(&mut self, events: &ActiveEventLoop, raw: &str) {
        let Ok(action) = serde_json::from_str::<WebAction>(raw) else {
            tracing::debug!("ignored unknown IPC message");
            return;
        };
        match action {
            WebAction::Ready => {
                self.ui_ready = true;
                self.mark_ui_dirty();
                self.push_ui_state();
                self.redraw_video();
                if let Some(d) = &mut self.desktop {
                    d.reveal();
                }
            }
            WebAction::DragWindow { anchor_ratio } => {
                if let Some(d) = &self.desktop {
                    d.drag_window(anchor_ratio);
                }
            }
            WebAction::DragResize { dir } => {
                if let (Some(d), Some(edge)) = (&self.desktop, parse_resize_dir(&dir)) {
                    if !d.is_maximized && !self.pip_mode {
                        let _ = d.ui_window.drag_resize_window(edge);
                    }
                }
            }
            WebAction::Minimize => {
                if let Some(d) = &self.desktop {
                    d.video_window.set_minimized(true);
                }
            }
            WebAction::Maximize => {
                if let Some(d) = &self.desktop {
                    d.video_window.set_maximized(!d.video_window.is_maximized());
                    d.request_layout();
                }
            }
            WebAction::Close => events.exit(),
            WebAction::UpdateNickname { nickname } => {
                self.config.nickname = nickname.chars().take(24).collect();
            }
            WebAction::HostNew { squad_name } => self.start_host(squad_name, None, None),
            WebAction::RejoinSquad { id } => {
                if let Some(sq) = self.config.saved_squads.iter().find(|s| s.id == id).cloned() {
                    if sq.is_host {
                        self.start_host(sq.name, Some(sq.id), sq.room_secret);
                    } else {
                        self.start_join(sq.ticket, Some(sq.id));
                    }
                }
            }
            WebAction::DeleteSquad { id } => {
                if self.config.delete_squad(&id) {
                    self.mark_ui_dirty();
                }
            }
            WebAction::Join { ticket } => self.start_join(ticket, None),
            WebAction::Leave => self.leave(),
            WebAction::CopyInvite => self.copy_invite(Duration::from_secs(2)),
            WebAction::ListenHotkeys { enabled } => {
                if matches!(self.room, RoomState::Active(_)) {
                    if enabled {
                        self.listening_hotkeys = true;
                        self.hotkeys = None;
                    } else {
                        self.register_hotkeys();
                    }
                }
            }
            WebAction::SetHotkeys { share_vk, pip_vk } => {
                self.config.set_hotkeys(share_vk, pip_vk);
                if matches!(self.room, RoomState::Active(_)) {
                    self.register_hotkeys();
                }
                self.mark_ui_dirty();
            }
            WebAction::CopyTileSnapshot { peer_id } => {
                let text = self.copy_tile_snapshot(peer_id).unwrap_or_else(|error| {
                    tracing::warn!(%error, "snapshot unavailable");
                    "화면을 복사하지 못했습니다. 다시 시도해 주세요".into()
                });
                self.notice = Some((text, Instant::now() + Duration::from_secs(3)));
                self.mark_ui_dirty();
            }
            WebAction::StartShare => self.set_sharing(true),
            WebAction::StopShare => self.set_sharing(false),
            WebAction::SelectAudioSource { pid } => self.select_audio_source(pid),
            WebAction::ToggleAudio => {
                if self.selected.as_ref().is_some_and(|w| w.is_monitor) {
                    return;
                }
                self.config.share_game_audio = self.audio_failed || !self.config.share_game_audio;
                self.audio_failed = false;
                self.last_error = None;
                self.share_changed();
            }
            WebAction::ToggleSelfPreview => {
                self.config.self_preview = !self.config.self_preview;
                self.share_changed();
            }
            WebAction::TogglePip { enabled } => self.set_pip(enabled),
            WebAction::SetPipPeer { peer_id } => {
                if self.pip_mode {
                    self.pip_peer_id = peer_id.map(PeerId);
                    self.sync_video_subscriptions(Instant::now());
                }
            }
            WebAction::SetPipOpacity { opacity } => {
                self.config.pip_opacity = opacity.clamp(45, 100);
            }
            WebAction::RefreshWindows => self.refresh_windows(true),
            WebAction::CancelPendingShare => self.start_after_select = false,
            WebAction::SelectWindow { hwnd, is_monitor } => self.select_window(hwnd, is_monitor),
            WebAction::SetQuality { preset } => {
                if preset != self.config.preset || preset != self.active_preset() {
                    self.config.preset = preset;
                    self.capture = None;
                    self.share_changed();
                }
            }
            WebAction::ToggleFocus { peer_id } => {
                let previous_demand = self.preview_demand();
                if let RoomState::Active(room) = &mut self.room {
                    room.toggle_focus(PeerId(peer_id));
                    self.peer_visibility_changed(previous_demand);
                    self.mark_ui_dirty();
                }
            }
            WebAction::ClearFocus => {
                let previous_demand = self.preview_demand();
                if let RoomState::Active(room) = &mut self.room {
                    room.layout = LayoutMode::AutoGrid;
                    self.peer_visibility_changed(previous_demand);
                    self.mark_ui_dirty();
                }
            }
            WebAction::Pause { peer_id } => {
                let previous_demand = self.preview_demand();
                let id = PeerId(peer_id);
                if let RoomState::Active(room) = &mut self.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == id) {
                        let paused = !peer.video_paused_by_me;
                        peer.video_paused_by_me = paused;
                        self.peer_prefs.insert(id.clone(), PeerPrefs::from(&*peer));
                        if matches!(&room.layout, LayoutMode::Focused(current) if current == &id) {
                            room.layout = LayoutMode::AutoGrid;
                        }
                        self.peer_visibility_changed(previous_demand);
                        self.mark_ui_dirty();
                        self.redraw_video();
                    }
                }
            }
            WebAction::ToggleMasterMute => {
                if matches!(self.room, RoomState::Active(_)) {
                    self.master_muted = !self.master_muted;
                    self.sync_audio();
                    self.mark_ui_dirty();
                }
            }
            WebAction::Mute { peer_id } => self.gain(&PeerId(peer_id), None),
            WebAction::Gain { peer_id, gain } => self.gain(&PeerId(peer_id), Some(gain)),
            WebAction::SetViewPrefs {
                view_layout, split_direction, video_fit, include_self_in_grid,
                split_ratio, spotlight_ratio, minimal_hud, dock_auto_hide,
            } => {
                let previous_demand = self.preview_demand();
                let c = &mut self.config;
                if let Some(value) = view_layout {
                    c.view_layout = value;
                }
                if let Some(value) = split_direction {
                    c.split_direction = value;
                }
                c.include_self_in_grid = include_self_in_grid.unwrap_or(c.include_self_in_grid);
                c.split_ratio = split_ratio.unwrap_or(c.split_ratio);
                c.spotlight_ratio = spotlight_ratio.unwrap_or(c.spotlight_ratio);
                c.minimal_hud = minimal_hud.unwrap_or(c.minimal_hud);
                c.dock_auto_hide = dock_auto_hide.unwrap_or(c.dock_auto_hide);
                c.normalize_view();
                if let Some(fit) = video_fit.filter(|fit| *fit != c.video_fit) {
                    c.video_fit = fit;
                    self.redraw_video();
                }
                // pump() coalesces config writes while dragging a divider.
                self.peer_visibility_changed(previous_demand);
                self.mark_ui_dirty();
            }
            WebAction::TileRects { viewport_width, viewport_height, rects } => {
                self.pending_tile_layout = Some(((viewport_width, viewport_height), rects));
                self.apply_pending_layout();
            }
            WebAction::DismissError => {
                self.last_error = None;
                if self.mixer.as_ref().is_some_and(SquadAudioMixer::failed) {
                    self.mixer = None;
                }
                self.mark_ui_dirty();
            }
        }
    }

    fn apply_pending_layout(&mut self) {
        let Some(renderer) = self.desktop.as_ref().and_then(|d| d.renderer.as_ref()) else {
            return;
        };
        let size = renderer.dimensions();
        if let Some((_, rects)) = self.pending_tile_layout.take_if(|(vp, _)| viewport_matches(*vp, size)) {
            self.tile_rects = rects;
            self.tile_viewport = size;
            self.sync_preview_visibility();
            self.redraw_video();
        }
    }

    fn peer_telemetry(&self, peer: &RemotePeer) -> UiPeerTelemetry {
        let feed = self.feeds.get(&peer.id);
        let stale_ms = feed
            .filter(|f| eligible_remote(peer) && !f.remote_paused)
            .map_or(0, |f| f.stale_ms(Instant::now()));
        UiPeerTelemetry {
            path: match peer.direct_p2p {
                Some(true) => "direct",
                Some(false) => "relay",
                None => "",
            },
            stale_ms,
            recovering: stale_ms > 0,
            id: peer.id.0.clone(),
            rtt: peer.rtt_ms,
            fps: if feed.is_some_and(|feed| feed.remote_paused) {
                0
            } else {
                peer.fps.round() as u32
            },
            res: if peer.height > 0 { format!("{}p", peer.height) } else { String::new() },
            ready: feed.is_some_and(|feed| feed.rendered),
            rx_mbps: format!("{:.1}", feed.map_or(0.0, |f| f.stats.mbps())),
            drop_pct: format!("{:.1}", feed.map_or(0.0, |f| f.stats.drop_pct())),
            decoder: feed.and_then(|f| f.decoder.as_ref()).map_or("", |d| d.output.backend()),
        }
    }

    fn push_telemetry(&self) {
        let (Some(desktop), RoomState::Active(room)) = (&self.desktop, &self.room) else {
            return;
        };
        let patch = UiTelemetryPatch {
            bitrate_mbps: format!("{:.1}", self.upload_mbps / self.receivers.max(1) as f32),
            upload_mbps: format!("{:.1}", self.upload_mbps),
            active_receivers: self.receivers,
            peers: room.peers.iter().map(|peer| self.peer_telemetry(peer)).collect(),
        };
        if let Ok(json) = serde_json::to_string(&patch) {
            desktop.eval_js(&format!(
                "window.__hgv?.updateTelemetry && window.__hgv.updateTelemetry({json});"
            ));
        }
    }

    fn push_ui_state(&mut self) {
        if !self.ui_ready || !self.ui_dirty {
            return;
        }
        let Some(desktop) = &self.desktop else { return };
        let (mode, self_id, squad_name, focused_peer_id, peers) = match &self.room {
            RoomState::Lobby => ("lobby", String::new(), String::new(), None, Vec::new()),
            RoomState::Connecting => ("connecting", String::new(), String::new(), None, Vec::new()),
            RoomState::Active(room) => {
                let focused = match &room.layout {
                    LayoutMode::Focused(id) => Some(id.0.clone()),
                    LayoutMode::AutoGrid => None,
                };
                let peers = room
                    .peers
                    .iter()
                    .map(|p| UiPeer {
                        telemetry: self.peer_telemetry(p),
                        name: p.name.clone(),
                        volume: (p.audio_volume * 100.0).round() as u32,
                        muted: p.audio_muted_by_me,
                        paused: p.video_paused_by_me,
                        video_live: p.video_live,
                    })
                    .collect();
                ("room", room.self_id.0.clone(), room.squad_name.clone(), focused, peers)
            }
        };
        let saved_squads = self
            .config
            .saved_squads
            .iter()
            .map(|s| UiSavedSquad {
                id: s.id.clone(),
                name: s.name.clone(),
                role: if s.is_host { "방장" } else { "팀원" },
                last_used: format_relative_time(s.last_used_unix),
            })
            .collect();
        let windows = self
            .windows
            .iter()
            .map(|w| UiWindow {
                id: w.hwnd,
                pid: w.pid,
                title: w.title.clone(),
                exe: w.exe_name.clone(),
                game: w.is_game_priority,
                is_monitor: w.is_monitor,
                is_minimized: w.is_minimized,
            })
            .collect();
        let active_audio = self.active_audio_target();
        let audio_source = active_audio.filter(|_| self.selected.as_ref().is_some_and(|w| w.is_monitor));
        let patch = UiStatePatch {
            self_id,
            is_maximized: desktop.is_maximized,
            select_source_request: self.select_source_request,
            mode,
            squad_name,
            nickname: self.config.nickname.clone(),
            error: self.last_error.clone().unwrap_or_default(),
            notice: if let Some((text, _)) = &self.notice {
                text.clone()
            } else if self.waiting_for_restore {
                "최소화된 창입니다 · 게임으로 돌아가면 공유가 시작됩니다".into()
            } else {
                String::new()
            },
            live: self.live,
            preset: self.active_preset(),
            bitrate_mbps: format!("{:.1}", self.upload_mbps / self.receivers.max(1) as f32),
            upload_mbps: format!("{:.1}", self.upload_mbps),
            active_receivers: self.receivers,
            master_muted: self.master_muted,
            game_audio: !self.audio_failed && active_audio.is_some(),
            audio_source_pid: audio_source.map_or(0, |w| w.pid),
            audio_source_title: audio_source.map(|w| {
                if w.exe_name.is_empty() { w.title.clone() } else { w.exe_name.clone() }
            }).unwrap_or_default(),
            self_preview: self.config.self_preview,
            copied: self.copied,
            focused_peer_id,
            pip_mode: self.pip_mode,
            pip_opacity: self.config.pip_opacity,
            view_layout: self.config.view_layout.clone(),
            split_direction: self.config.split_direction.clone(),
            video_fit: self.config.video_fit,
            include_self_in_grid: self.config.include_self_in_grid,
            split_ratio: self.config.split_ratio,
            spotlight_ratio: self.config.spotlight_ratio,
            minimal_hud: self.config.minimal_hud,
            dock_auto_hide: self.config.dock_auto_hide,
            share_hotkey_vk: self.config.share_hotkey_vk,
            pip_hotkey_vk: self.config.pip_hotkey_vk,
            selected_is_monitor: self.selected.as_ref().is_some_and(|w| w.is_monitor),
            selected_window_id: self.selected.as_ref().map_or(0, |w| w.hwnd),
            selected_window_title: self.selected.as_ref().filter(|w| valid_target(w))
                .map(|w| w.title.clone()).unwrap_or_default(),
            saved_squads,
            windows,
            peers,
        };
        if let Ok(json) = serde_json::to_string(&patch) {
            desktop.eval_js(&format!("window.__hgv && window.__hgv.update({json});"));
        }
        self.ui_dirty = false;
    }

    fn peer(&self, id: &PeerId) -> Option<&RemotePeer> {
        let RoomState::Active(room) = &self.room else {
            return None;
        };
        room.peers.iter().find(|peer| &peer.id == id)
    }

    fn network(&mut self, event: NetEvent) {
        match event {
            NetEvent::RoomHosted { self_id, ticket, squad_name } => {
                self.enter_room(self_id, ticket, squad_name, true);
            }
            NetEvent::RoomJoined { self_id, ticket, squad_name } => {
                self.enter_room(self_id, ticket, squad_name, false);
            }
            NetEvent::HostMigrated { host_id: _, host_name, ticket, is_self } => {
                if let RoomState::Active(room) = &mut self.room {
                    room.ticket = ticket;
                    room.is_host = is_self;
                    // Our promoted guest endpoint is ephemeral and cannot be rejoined later.
                    if !is_self {
                        if let Some(id) = &self.active_squad_id {
                            self.config.update_guest_ticket(id, &room.ticket);
                        }
                    }
                    self.copied = false;
                    self.copied_until = None;
                    let message = if is_self {
                        "방장이 나가 내가 새 방장이 되었습니다 · 초대 코드가 갱신됨".into()
                    } else {
                        format!("방장이 나가 {host_name}님이 새 방장이 되었습니다")
                    };
                    self.notice = Some((message, Instant::now() + Duration::from_millis(4500)));
                    self.mark_ui_dirty();
                }
            }
            NetEvent::Reconnecting => {
                // Keep per-peer preferences, but do not restart private capture automatically.
                let saved_id = self.active_squad_id.take();
                self.clear_session();
                self.pending_squad_id = saved_id;
                self.room = RoomState::Connecting;
            }
            NetEvent::RoomError(error) => {
                self.leave();
                self.last_error = Some(error);
                self.mark_ui_dirty();
            }
            NetEvent::PeerConnected { peer_id, name } => {
                if let RoomState::Active(room) = &mut self.room {
                    room.upsert_peer(peer_id.clone(), name.chars().take(24).collect());
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        peer.direct_p2p = None;
                        peer.rtt_ms = 0;
                        if let Some(prefs) = self.peer_prefs.get(&peer_id) {
                            peer.set_audio_volume(prefs.audio_volume);
                            peer.audio_muted_by_me = prefs.audio_muted;
                            peer.video_paused_by_me = prefs.video_paused_by_me;
                        }
                        self.feeds.insert(peer_id, Feed::new(None));
                    }
                }
                self.sync_audio();
                self.sync_video_subscriptions(Instant::now());
                self.mark_ui_dirty();
            }
            NetEvent::PeerDisconnected { peer_id } => {
                let previous_demand = self.preview_demand();
                if let RoomState::Active(room) = &mut self.room {
                    room.remove_peer(&peer_id);
                }
                self.feeds.remove(&peer_id);
                if self.pip_peer_id.as_ref() == Some(&peer_id) {
                    self.pip_peer_id = None;
                }
                self.sync_audio();
                self.peer_visibility_changed(previous_demand);
                if let Some(mixer) = &self.mixer {
                    mixer.remove_peer(&peer_id);
                }
                self.release_idle_mixer();
                self.mark_ui_dirty();
                self.redraw_video();
            }
            NetEvent::PeerStreamMeta { peer_id, video_live, audio_live, width, height, fps } => {
                let previous_demand = self.preview_demand();
                if let RoomState::Active(room) = &mut self.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        peer.width = width;
                        peer.height = height;
                        peer.video_live = video_live;
                        peer.audio_live = audio_live;
                        if let Some(mixer) = &self.mixer {
                            if !audio_live {
                                mixer.remove_peer(&peer_id);
                            }
                        }
                        if !video_live
                            && matches!(&room.layout, LayoutMode::Focused(id) if id == &peer_id)
                        {
                            room.layout = LayoutMode::AutoGrid;
                        }
                        let preset = StreamPreset::ALL.into_iter().find(|p| {
                            video_live && p.width() == width && p.height() == height && p.fps() == fps
                        });
                        let feed = self.feeds.entry(peer_id).or_insert_with(|| Feed::new(None));
                        if feed.preset != preset {
                            peer.fps = 0.0;
                            feed.reset();
                            feed.preset = preset;
                            feed.last_kf_request = None;
                        }
                    }
                }
                self.sync_audio();
                self.peer_visibility_changed(previous_demand);
                self.release_idle_mixer();
                self.mark_ui_dirty();
                self.redraw_video();
            }
            NetEvent::PeerRtt { peer_id, rtt_ms, direct_p2p } => {
                if let RoomState::Active(room) = &mut self.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        peer.rtt_ms = rtt_ms;
                        peer.direct_p2p = direct_p2p;
                    }
                }
            }
            NetEvent::VideoFrameDropped { peer_id } => {
                if let Some(feed) = self.feeds.get_mut(&peer_id).filter(|f| !f.remote_paused) {
                    feed.stats.record(Instant::now(), 0, false);
                    // Invalidate queued output too. poll_video retries until an IDR arrives.
                    feed.begin_recovery();
                }
            }
            NetEvent::VideoCongested => {
                if let Some(capture) = &self.capture {
                    capture.reduce_quality.store(true, Ordering::Release);
                }
            }
            NetEvent::KeyframeRequested => {
                if let Some(capture) = &self.capture {
                    capture.keyframe.store(true, Ordering::Release);
                }
            }
            NetEvent::VideoUploadMbps(mbps) => {
                if self.live && self.receivers > 0 {
                    self.upload_mbps = mbps;
                }
            }
            NetEvent::ActiveAudioReceiversChanged(count) => {
                let changed = (self.audio_receivers == 0) != (count == 0);
                self.audio_receivers = count;
                if changed && self.live {
                    self.share_changed();
                }
            }
            NetEvent::ActiveVideoReceiversChanged(count) => {
                if count != self.receivers {
                    self.upload_mbps = 0.0;
                }
                self.receivers = count;
                self.share_changed();
            }
            NetEvent::VideoFrameReceived { peer_id, frame } => {
                if self.video_suspended() || self.peer(&peer_id).is_none_or(|p| p.video_paused_by_me) {
                    return;
                }
                let Some(feed) = self.feeds.get_mut(&peer_id) else {
                    return;
                };
                if feed.remote_paused {
                    return;
                }
                let Some(renderer) = self.desktop.as_ref().and_then(|d| d.renderer.as_ref()) else {
                    return;
                };
                let bytes = frame.payload.len();
                let result = feed.receive(renderer, frame, &self.decoded_wake_queued, &self.proxy);
                feed.stats.record(Instant::now(), bytes, matches!(result, Ok(true)));
                if let Err(error) = result {
                    feed.recover(error);
                }
            }
            NetEvent::AudioPacketReceived { peer_id, packet } => {
                if self.peer(&peer_id).is_some_and(|p| p.audio_live
                    && !effective_muted(p, self.master_muted))
                {
                    if self.mixer.is_none() {
                        match SquadAudioMixer::start() {
                            Ok(mixer) => {
                                self.mixer = Some(mixer);
                                self.apply_gains();
                            }
                            Err(err) => tracing::warn!(%err, "mixer unavailable"),
                        }
                    }
                    if let Some(mixer) = &self.mixer {
                        mixer.push_packet(&peer_id, &packet);
                    }
                }
            }
        }
    }

    fn release_idle_mixer(&mut self) {
        if let RoomState::Active(room) = &self.room {
            if !room.peers.iter().any(|p| p.audio_live) {
                self.mixer = None;
            }
        }
    }

    fn workers(&mut self) {
        if self.selected.as_ref().is_some_and(|target| !valid_target(target)) {
            if self.live {
                self.stop();
                self.last_error = Some("공유 대상을 더 이상 사용할 수 없습니다".into());
            }
            self.selected = None;
            self.audio_source = None;
            self.mark_ui_dirty();
        }
        // A closed process must never leave a reusable PID armed for capture.
        if self.audio_source.as_ref().is_some_and(|source| !valid_target(source)) {
            self.audio_source = None;
            self.audio = None;
            self.audio_failed = false;
            self.metadata();
            self.mark_ui_dirty();
        }
        if self.capture.as_mut().is_some_and(CaptureWorker::preset_changed) {
            self.metadata();
            self.mark_ui_dirty();
        }
        if let Some(result) = self.capture.as_mut().and_then(|c| c.worker.try_finish()) {
            if let Err(err) = result {
                if renderer::is_device_lost(&err) {
                    self.recover_graphics();
                    return;
                }
                self.last_error = Some(err.to_string());
            }
            self.stop();
        }
        if self.audio.as_ref().is_some_and(GameAudioCapturer::failed) {
            self.audio = None;
            self.audio_failed = true;
            self.last_error = Some("게임음 캡처를 시작할 수 없습니다".into());
            self.metadata();
            self.mark_ui_dirty();
        }
        const OUTPUT_ERROR: &str = "기본 오디오 출력 장치를 확인하세요";
        let unavailable = self.mixer.as_ref().is_some_and(|m| m.failed() || m.degraded());
        if unavailable && self.last_error.is_none() {
            self.last_error = Some(OUTPUT_ERROR.into());
            self.mark_ui_dirty();
        } else if !unavailable && self.last_error.as_deref() == Some(OUTPUT_ERROR) {
            self.last_error = None;
            self.mark_ui_dirty();
        }
    }

    fn poll_video(&mut self, now: Instant) -> bool {
        if self.video_suspended() || self.graphics_retry_at.is_some() {
            return false;
        }
        let RoomState::Active(room) = &mut self.room else {
            return false;
        };
        let mut changed = false;
        for peer in &mut room.peers {
            if !eligible_remote(peer) {
                continue;
            }
            let id = &peer.id;
            let Some(feed) = self.feeds.get_mut(id) else {
                continue;
            };
            if feed.remote_paused || feed.preset.is_none() {
                continue;
            }
            if let Err(error) = feed.poll() {
                if renderer::is_device_lost(&error) {
                    self.recover_graphics();
                    return false;
                }
                feed.recover(error);
            }
            if feed.decoder_stalled(now) {
                feed.recover(anyhow::anyhow!("decoder stalled"));
                feed.last_kf_request = None;
            }
            feed.stats.expire(now);
            peer.fps = feed.delivered_fps(now);
            // Decode through the grace period, but don't repaint a hidden feed.
            changed |= std::mem::take(&mut feed.updated) && feed.hide_pause_at.is_none();
            if self.controls.is_empty() && feed.request_due(now)
                && self.tx.try_send(NetCommand::RequestKeyframe { peer_id: id.clone() }).is_ok()
            {
                feed.last_kf_request = Some(now);
            }
        }
        if self.preview_signals.visible.load(Ordering::Acquire) {
            changed |= self.capture.as_mut().is_some_and(CaptureWorker::preview_changed);
        }
        changed
    }

    fn graphics_error(&mut self, events: &ActiveEventLoop, error: anyhow::Error) {
        if renderer::is_device_lost(&error) {
            tracing::warn!(%error, "rebuilding graphics after DXGI device loss");
            self.recover_graphics();
        } else {
            self.fail(events, error);
        }
    }

    fn recover_graphics(&mut self) {
        const NOTICE: &str = "그래픽 장치를 복구하고 있습니다. 잠시 후 화면이 다시 표시됩니다";
        let Some(desktop) = &mut self.desktop else { return };
        self.capture = None;
        self.upload_mbps = 0.0;
        for feed in self.feeds.values_mut() {
            // Textures created by the removed device cannot be reused on another device.
            feed.reset();
            feed.force_cpu = false;
            feed.last_kf_request = None;
        }
        // Drop the old DirectComposition target before binding the same HWND again.
        self.video_dirty = false;
        self.last_present = None;
        desktop.renderer = None;
        let size = desktop.video_window.inner_size();
        match D3dRenderer::new(desktop.video_hwnd, size.width, size.height) {
            Ok(renderer) => {
                desktop.renderer = Some(renderer);
                self.graphics_retry_at = None;
                if self.last_error.as_deref() == Some(NOTICE) {
                    self.last_error = None;
                }
                desktop.request_layout();
                self.apply_pending_layout();
            }
            Err(error) => {
                tracing::warn!(%error, "graphics device unavailable, retrying");
                let deadline = Instant::now() + Duration::from_secs(1);
                if self.graphics_retry_at.replace(deadline).is_none() {
                    self.last_error = Some(NOTICE.into());
                    self.metadata();
                    self.mark_ui_dirty();
                }
                return;
            }
        }
        // The next poll requests IDRs for every live, unpaused feed. Keep the room,
        // audio and saved pause preferences intact while the video pipeline restarts.
        if self.live {
            self.share_changed();
        }
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn draw_video(&mut self) -> Result<()> {
        let Some(desktop) = &mut self.desktop else {
            return Ok(());
        };
        let Some(renderer) = &mut desktop.renderer else {
            return Ok(());
        };
        let scale = desktop.video_window.scale_factor() as f32;
        let self_tex = if self.preview_signals.visible.load(Ordering::Acquire) {
            self.capture.as_ref().and_then(CaptureWorker::preview_texture)
        } else {
            None
        };
        // Stretch the last accepted layout with the swapchain until WebView2 measures again.
        let (width, height) = renderer.dimensions();
        let (old_width, old_height) = self.tile_viewport;
        let (sx, sy) = if old_width > 0 && old_height > 0 {
            (width as f32 / old_width as f32, height as f32 / old_height as f32)
        } else {
            (1.0_f32, 1.0_f32)
        };
        let mut tiles = Vec::with_capacity(self.tile_rects.len());
        let mut ids = Vec::with_capacity(self.tile_rects.len());
        for dom in &self.tile_rects {
            let rect = TileRect {
                x: dom.x * sx,
                y: dom.y * sy,
                width: dom.width * sx,
                height: dom.height * sy,
            };
            if dom.peer_id == "__self__" {
                if let Some(tex) = self_tex.as_ref() {
                    tiles.push((rect, tex, dom.view));
                    ids.push(None);
                }
            } else {
                let id = PeerId(dom.peer_id.clone());
                let Some(feed) = self.feeds.get(&id) else { continue };
                if let Some(frame) = feed.frame.as_ref() {
                    debug_assert!(feed.awaiting_keyframe
                        || feed.preset.is_some_and(|preset|
                            (frame.width, frame.height) == (preset.width(), preset.height())));
                    tiles.push((rect, &frame.texture, dom.view));
                    ids.push(Some(id));
                }
            }
        }
        let rendered = renderer.render_video_tiles(&tiles, scale, self.config.video_fit)?;
        self.last_present = Some(Instant::now());
        self.video_dirty = false;
        for (i, id) in ids.into_iter().enumerate() {
            if let Some(feed) = id.and_then(|id| self.feeds.get_mut(&id)) {
                let ready = rendered.contains(&i);
                self.ui_dirty |= feed.rendered != ready;
                feed.rendered = ready;
            }
        }
        Ok(())
    }

    fn poll_hotkeys(&mut self) {
        let share = self.config.share_hotkey_vk;
        let pip = self.config.pip_hotkey_vk;
        let poll_share = share != 0 && !self.hotkeys.as_ref().is_some_and(|h| h.share_registered);
        let poll_pip = pip != 0 && !self.hotkeys.as_ref().is_some_and(|h| h.pip_registered);
        if !poll_share && !poll_pip {
            return;
        }
        let modified = [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
            .into_iter().any(|vk| key_state(vk.0) < 0);
        let toggle_share = poll_share && hotkey_pressed(key_state(share), modified, &mut self.share_down);
        let toggle_pip = poll_pip && hotkey_pressed(key_state(pip), modified, &mut self.pip_down);
        if toggle_share {
            self.set_sharing(!self.live);
        }
        if toggle_pip {
            self.set_pip(!self.pip_mode);
        }
    }

    fn pump(&mut self, events: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_tick {
            let in_room = matches!(self.room, RoomState::Active(_));
            self.next_tick = now + if in_room { HOTKEY_INTERVAL } else { LOBBY_INTERVAL };
            if in_room && !self.listening_hotkeys {
                self.poll_hotkeys();
            }
            if let Some(d) = &self.desktop {
                self.minimize(d.video_window.is_minimized().unwrap_or(false));
            }
            if in_room {
                self.poll_occlusion(now);
            }
            if self.graphics_retry_at.is_some_and(|deadline| now >= deadline) {
                self.recover_graphics();
            }
            self.workers();
            if self.notice.as_ref().is_some_and(|(_, end)| now >= *end) {
                self.notice = None;
                self.mark_ui_dirty();
            }
            if self.copied_until.is_some_and(|end| now >= end) {
                self.copied_until = None;
                self.copied = false;
                self.mark_ui_dirty();
            }
            if self.save_at.is_none() && self.config.save_error().is_none() && self.config != self.saved {
                self.save_at = Some(now + Duration::from_millis(450));
            }
            if self.save_at.is_some_and(|end| now >= end) {
                self.save();
            }
        }

        // Check on frame wakes, independently of the watchdog tick and local
        // video suspension. A wake from a retired worker cannot arm a new share.
        if self.waiting_for_restore
            && self.capture.as_ref().is_some_and(|c| c.first_frame.load(Ordering::Acquire))
        {
            self.waiting_for_restore = false;
            self.share_changed();
        }
        self.sync_video_subscriptions(now);
        self.flush_controls();
        if self.poll_video(now) {
            self.video_dirty = true;
        }
        let in_room = matches!(self.room, RoomState::Active(_));
        self.push_ui_state();
        if self.ui_ready
            && in_room
            && !self.video_suspended()
            && now.duration_since(self.last_telemetry_push) >= TELEMETRY_PUSH
        {
            self.push_telemetry();
            self.last_telemetry_push = now;
        }
        let mut wake = self.next_tick;
        if self.video_dirty {
            if let Some(deadline) = self.schedule_present(now, false) {
                wake = wake.min(deadline);
            }
        }
        if let Some(deadline) = self.feeds.values().filter_map(|f| f.hide_pause_at).min() {
            wake = wake.min(deadline);
        }
        if let Some(d) = &mut self.desktop {
            if !d.shown && now >= d.show_deadline {
                d.reveal();
            }
            if !d.shown {
                wake = wake.min(d.show_deadline);
            }
        }
        events.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

fn effective_muted(peer: &RemotePeer, master_muted: bool) -> bool {
    master_muted || peer.audio_muted_by_me
}

fn apply_gain(mixer: &SquadAudioMixer, peer: &RemotePeer, master_muted: bool) {
    mixer.set_peer_gain(&peer.id, effective_muted(peer, master_muted), peer.audio_volume);
}

impl ApplicationHandler<AppWake> for App {
    fn user_event(&mut self, events: &ActiveEventLoop, event: AppWake) {
        match event {
            AppWake::Hotkey(id, vk) => {
                if !self.listening_hotkeys && matches!(self.room, RoomState::Active(_)) {
                    match id {
                        HOTKEY_SHARE if vk == self.config.share_hotkey_vk => self.set_sharing(!self.live),
                        HOTKEY_PIP if vk == self.config.pip_hotkey_vk => self.set_pip(!self.pip_mode),
                        _ => {}
                    }
                }
            }
            AppWake::PreviewFrame => {
                self.preview_signals.wake_queued.store(false, Ordering::Release);
            }
            AppWake::DecodedFrame => {
                self.decoded_wake_queued.store(false, Ordering::Release);
            }
            AppWake::Network => {
                self.inbox.wake_queued.store(false, Ordering::Release);
                for _ in 0..self.inbox.rx.len() {
                    let Ok(ev) = self.inbox.rx.try_recv() else {
                        break;
                    };
                    self.network(ev);
                }
            }
            AppWake::ThumbsReady { generation, thumbs } => {
                if self.thumb_generation.load(Ordering::Acquire) != generation {
                    return;
                }
                // A fast worker (including an empty list) may beat about_to_wait.
                // Queue the matching window list before its single thumbnail patch.
                self.push_ui_state();
                self.thumbs = thumbs;
                if let (Some(desktop), Ok(json)) = (&self.desktop, serde_json::to_string(&self.thumbs)) {
                    desktop.eval_js(&format!(
                        "window.__hgv?.updateThumbs && window.__hgv.updateThumbs({json});"
                    ));
                }
            }
            AppWake::Ipc(msg) => {
                self.handle_ipc(events, &msg);
            }
        }
    }

    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.desktop.is_none() {
            match Desktop::new(events, &self.config, self.proxy.clone()) {
                Ok(d) => {
                    self.desktop = Some(d);
                    self.refresh_windows(false);
                }
                Err(error) => self.fail(events, error),
            }
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let suspended = self.video_suspended();
        let Some(d) = &mut self.desktop else { return };
        let video = id == d.video_window.id();
        if !video && id != d.ui_window.id() {
            return;
        }
        match (video, event) {
            (_, WindowEvent::CloseRequested) => events.exit(),
            (false, WindowEvent::Moved(_)) if !self.minimized => d.sync_video_to_ui(),
            (false, WindowEvent::Resized(size)) => {
                if d.ui_window.is_minimized().unwrap_or(false) {
                    d.video_window.set_minimized(true);
                    return;
                }
                if d.ui_window.is_maximized() {
                    d.ui_window.set_maximized(false);
                    d.video_window.set_maximized(true);
                    return;
                }
                if self.minimized || size.width == 0 || size.height == 0 {
                    return;
                }
                d.sync_video_to_ui();
                let size = d.ui_window.inner_size();
                d.resize_webview(size.width, size.height);
            }
            (true, WindowEvent::ScaleFactorChanged { .. }) => {
                d.sync_ui_to_video();
                d.request_layout();
            }
            (true, WindowEvent::Moved(_)) if !self.minimized => {
                if self.pip_mode {
                    d.remember_pip(&mut self.config);
                }
                d.sync_ui_to_video();
            }
            (true, WindowEvent::Resized(size)) => {
                let minimized = d.video_window.is_minimized().unwrap_or(false)
                    || size.width == 0
                    || size.height == 0;
                if !minimized {
                    let maximized = d.video_window.is_maximized();
                    if d.is_maximized != maximized {
                        d.is_maximized = maximized;
                        self.ui_dirty = true;
                        configure_dwm_window(d.video_hwnd, !maximized);
                        configure_dwm_window(d.ui_hwnd, !maximized);
                        d.request_layout();
                    }
                    d.sync_ui_to_video();
                    let current = d.video_window.inner_size();
                    if let Err(err) = d.resize_video(current, &mut self.config, self.pip_mode) {
                        self.minimize(false);
                        self.graphics_error(events, err);
                        return;
                    }
                    self.apply_pending_layout();
                }
                self.minimize(minimized);
            }
            (_, WindowEvent::Focused(true)) if d.shown && !self.minimized => {
                if video {
                    d.ui_window.focus_window();
                }
                // Alt+Tab back to either owned window needn't wait for the next poll.
                if self.clear_occlusion() {
                    self.sync_suspension();
                }
            }
            (true, WindowEvent::RedrawRequested) if !suspended => {
                if let Err(err) = self.draw_video() {
                    self.graphics_error(events, err);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        self.pump(events);
    }

    fn exiting(&mut self, _events: &ActiveEventLoop) {
        if self.pip_mode {
            if let Some(desktop) = &self.desktop {
                desktop.remember_pip(&mut self.config);
            }
        }
        self.save();
        self.capture = None;
        self.audio = None;
        self.mixer = None;
        let _ = self.tx.try_send(NetCommand::LeaveRoom);
    }
}

struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

fn main() -> Result<()> {
    let _instance = unsafe {
        let mutex = InstanceGuard(CreateMutexW(None, false, w!("Local\\HangGangView_SingleInstance"))?);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(hwnd) = FindWindowW(None, w!("HangGangView")) {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
            }
            return Ok(());
        }
        mutex
    };

    // Set before building the runtime or starting any worker threads.
    std::env::set_var("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "00000000");
    tracing_subscriber::fmt().with_target(false).init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let guard = runtime.enter();
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let result = run();
    unsafe { CoUninitialize() };
    drop(guard);
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

fn run() -> Result<()> {
    let events = EventLoop::<AppWake>::with_user_event().build()?;
    let _media = MediaFoundation::start()?;
    let mut app = App::new(events.create_proxy());
    events.run_app(&mut app)?;
    if let Some(error) = app.fatal {
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_modes_follow_preview_demand_and_viewers() {
        use CaptureMode::*;
        for preset in StreamPreset::ALL {
            let mode = |count, preview| CaptureMode::select(count, preview, false, preset);
            assert_eq!(mode(0, false), Idle);
            assert_eq!(mode(0, true), PreviewOnly(30));
            assert_eq!(mode(1, true), EncodeAndPreview(preset.fps()));
            assert_eq!(mode(3, false), EncodeAndPreview(preset.fps()));
            assert_eq!(mode(0, true), PreviewOnly(30));
            assert_eq!(mode(0, false), Idle);
        }
    }

    #[test]
    fn waiting_for_restore_polls_without_encoding_or_loopback() {
        let preset = StreamPreset::P1080Fps60;
        for viewers in [0, 1, 3] {
            for preview in [false, true] {
                let waiting = CaptureMode::select(viewers, preview, true, preset);
                assert_eq!(waiting, CaptureMode::AwaitRestore);
                assert_eq!(waiting.encoder_receivers(viewers), 0);
                assert!(!waiting.needs_audio(1, false));

                let restored = CaptureMode::select(viewers, preview, false, preset);
                assert_eq!(restored.encoder_receivers(viewers), viewers);
                assert_eq!(restored == CaptureMode::Idle, viewers == 0 && !preview);
                // Audio-only listeners are independent of video and local preview.
                assert!(restored.needs_audio(1, false));
                assert!(!restored.needs_audio(0, false));
                assert!(!restored.needs_audio(1, true));
            }
        }
    }

    #[test]
    fn minimized_source_retracts_both_streams_until_the_first_frame() {
        let flags = |video, audio, waiting| {
            let preset = StreamPreset::P1080Fps60;
            let NetCommand::UpdateLocalStreamMeta { video_live, audio_live, .. } =
                stream_metadata(preset, video, audio, waiting)
            else { panic!("expected stream metadata") };
            (video_live, audio_live)
        };
        assert_eq!(flags(true, true, false), (true, true));
        assert_eq!(flags(true, true, true), (false, false));
        assert_eq!(flags(true, false, true), (false, false));
        assert_eq!(flags(true, false, false), (true, false));
        // Graphics recovery alone does not interrupt audio.
        assert_eq!(flags(false, true, false), (false, true));
    }

    #[test]
    fn bitrate_reopens_are_throttled_without_losing_the_last_change() {
        let mut updates = BitrateUpdates::default();
        let now = Instant::now();
        assert!(updates.needs_reopen(now, true, || false));
        assert!(!updates.needs_reopen(now, true, || false));
        let before = now + Duration::from_millis(4999);
        assert!(!updates.needs_reopen(before, false, || panic!("retried too early")));
        let deadline = now + Duration::from_secs(5);
        assert!(updates.needs_reopen(deadline, false, || false));
        assert!(!updates.needs_reopen(deadline, true, || false));
        assert!(!updates.needs_reopen(deadline, true, || true));
        assert!(!updates.needs_reopen(deadline + Duration::from_secs(5), false, || false));
    }

    #[test]
    fn quality_step_up_moves_one_level_and_stops_at_target() {
        let presets = StreamPreset::ALL;
        for (i, &current) in presets.iter().enumerate() {
            for (j, &target) in presets.iter().enumerate() {
                let expected = if i < j { Some(presets[i + 1]) } else { None };
                assert_eq!(step_up_preset(current, target), expected);
            }
        }
    }

    #[test]
    fn static_desktop_wake_starts_a_fresh_decode_deadline() {
        let mut feed = Feed::new(Some(StreamPreset::P1080Fps60));
        let start = Instant::now();
        feed.last_frame_at = Some(start);
        feed.awaiting_keyframe = false;
        let wake = start + Duration::from_secs(10);
        feed.note_decoder_input(wake);
        assert!(!feed.decoder_stalled(wake));
        assert!(!feed.decoder_stalled(wake + Duration::from_millis(2499)));
    }

    #[test]
    fn queued_packets_without_output_stall_before_and_after_first_frame() {
        let start = Instant::now();
        for last in [None, Some(start)] {
            let mut feed = Feed::new(Some(StreamPreset::P1080Fps60));
            feed.last_frame_at = last;
            feed.awaiting_keyframe = last.is_none();
            for ms in [0, 1000, 2000, 2499] {
                let now = start + Duration::from_millis(ms);
                feed.note_decoder_input(now);
                assert!(!feed.decoder_stalled(now));
            }
            let deadline = start + Duration::from_millis(2500);
            assert!(feed.decoder_stalled(deadline));
            feed.begin_recovery();
            assert!(!feed.decoder_stalled(deadline));
            feed.note_decoder_input(deadline);
            feed.reset();
            assert_eq!(feed.pending_input_since, None);
            assert_eq!(feed.last_frame_at, None);
        }
    }

    #[test]
    fn live_monitor_suppresses_thumbnail_jobs_even_if_missing_from_refresh() {
        let monitor = CaptureTarget {
            hwnd: 42, pid: 0, is_monitor: true, is_minimized: false, is_game_priority: false,
            title: "Monitor".into(), exe_name: String::new(),
        };
        let window = CaptureTarget { pid: 7, is_monitor: false, ..monitor.clone() };
        let windows = vec![window.clone(); 30];
        assert!(thumbnail_targets(true, Some(&monitor), &windows).is_none());
        assert_eq!(thumbnail_targets(false, Some(&monitor), &windows).unwrap().len(), 24);
        assert_eq!(thumbnail_targets(true, Some(&window), &windows).unwrap().len(), 24);
    }

    #[test]
    fn smart_share_requires_exactly_one_allowlisted_window() {
        let target = |hwnd, exe_name: &str, is_game_priority| CaptureTarget {
            hwnd,
            pid: 1,
            is_monitor: false,
            is_minimized: false,
            title: String::new(),
            exe_name: exe_name.into(),
            is_game_priority,
        };
        let mut windows = vec![target(1, "Code.exe", true)];
        assert!(single_game(&windows).is_none());
        windows.push(target(2, "EscapeFromTarkov.exe", false));
        windows.push(target(3, "explorer.exe", false));
        assert_eq!(single_game(&windows).map(|w| w.hwnd), Some(2));
        windows.push(target(4, "CS2.EXE", true));
        assert!(single_game(&windows).is_none());
    }

    #[test]
    fn modified_polling_consumes_taps_and_held_keys_until_release() {
        let mut down = false;
        assert!(!hotkey_pressed(1, true, &mut down));
        assert!(!down);
        assert!(!hotkey_pressed(i16::MIN | 1, true, &mut down));
        assert!(down);
        // Ctrl is released while the action key remains down.
        assert!(!hotkey_pressed(i16::MIN, false, &mut down));
        assert!(!hotkey_pressed(0, false, &mut down));
        assert!(hotkey_pressed(i16::MIN | 1, false, &mut down));
        assert!(!hotkey_pressed(0, true, &mut down));
        assert!(hotkey_pressed(1, false, &mut down));
    }

    #[test]
    fn hotkey_accepts_short_taps_and_ignores_repeats_until_release() {
        let mut down = true;
        assert!(!hotkey_pressed(i16::MIN | 1, false, &mut down));
        assert!(!hotkey_pressed(0, false, &mut down));
        assert!(hotkey_pressed(1, false, &mut down));
        assert!(hotkey_pressed(i16::MIN, false, &mut down));
        assert!(!hotkey_pressed(i16::MIN | 1, false, &mut down));
        assert!(!hotkey_pressed(0, false, &mut down));
        assert!(hotkey_pressed(i16::MIN | 1, false, &mut down));
    }

    #[test]
    fn presentation_coalesces_frames_but_not_structural_changes() {
        let first = Instant::now();
        let due = first + MIN_PRESENT_INTERVAL;
        assert_eq!(present_deadline(first, None, false), None);
        for elapsed in [0, 3, 12, 16] {
            let now = first + Duration::from_millis(elapsed);
            assert_eq!(present_deadline(now, Some(first), false), Some(due));
            assert_eq!(present_deadline(now, Some(first), true), None);
        }
        assert_eq!(present_deadline(due, Some(first), false), None);
        assert_eq!(present_deadline(due, Some(due), false), Some(due + MIN_PRESENT_INTERVAL));
    }

    #[test]
    fn occlusion_needs_continuous_coverage_and_resumes_without_grace() {
        let mut tracker = OcclusionTracker::default();
        let start = Instant::now();
        let almost = start + Duration::from_millis(1999);
        assert!(!tracker.update(start, true, false));
        assert!(!tracker.update(almost, true, false));
        assert!(!tracker.update(almost, false, false));
        let restart = start + HIDE_PAUSE_GRACE;
        assert!(!tracker.update(restart, true, false));
        let confirmed = restart + HIDE_PAUSE_GRACE;
        assert!(tracker.update(confirmed, true, false));
        assert!(!tracker.update(confirmed, false, false));
        assert!(!tracker.update(confirmed, true, false));
        let later = confirmed + HIDE_PAUSE_GRACE;
        assert!(tracker.update(later, true, false));
        assert!(!tracker.update(later, true, true));
        assert!(!tracker.update(later, true, false));
    }

    #[test]
    fn explicit_clip_regions_never_suspend_video() {
        use windows::Win32::Graphics::Gdi::{COMPLEXREGION, NULLREGION, SIMPLEREGION};

        assert!(!has_explicit_region(GDI_REGION_TYPE(0)));
        for kind in [NULLREGION, SIMPLEREGION, COMPLEXREGION] {
            assert!(has_explicit_region(kind));
        }
    }

    #[test]
    fn partial_coverage_never_suspends_video() {
        let display = RECT { left: -1920, top: 0, right: 0, bottom: 1000 };
        let video = RECT { left: -1600, top: 40, right: -100, bottom: 900 };
        assert!(fullscreen_coverage(display, video, display));
        assert!(fullscreen_coverage(RECT { bottom: 980, ..display }, video, display));
        assert!(!fullscreen_coverage(RECT { bottom: 979, ..display }, video, display));
        assert!(!fullscreen_coverage(RECT { left: -1919, ..display }, display, display));
        assert!(!fullscreen_coverage(video, video, display));
        assert!(!fullscreen_coverage(RECT { top: 41, bottom: 1041, ..display }, video, display));
    }

    #[test]
    fn audio_subscription_tracks_effective_mute_across_video_resets() {
        let mut feed = Feed::new(None);
        assert_eq!(feed.update_audio_subscription(false), None);
        assert_eq!(feed.update_audio_subscription(true), Some(true));
        feed.reset();
        assert_eq!(feed.update_audio_subscription(true), None);
        assert_eq!(feed.update_audio_subscription(false), Some(false));
        assert_eq!(feed.update_audio_subscription(true), Some(true));
        assert_eq!(feed.update_audio_subscription(true), None);
        assert!(!feed.remote_paused);
    }

    #[test]
    fn hidden_feed_keeps_its_frame_until_two_uninterrupted_seconds() {
        let mut feed = Feed::new(Some(StreamPreset::P1080Fps60));
        let start = Instant::now();
        feed.note_decoder_input(start);
        feed.rendered = true;
        assert_eq!(feed.update_subscription(start, false, true, false), None);
        assert_eq!(feed.hide_pause_at, Some(start + Duration::from_secs(2)));
        let quick = start + Duration::from_millis(1999);
        assert_eq!(feed.update_subscription(quick, false, true, false), None);
        assert_eq!(feed.update_subscription(quick, false, true, true), None);
        assert!(feed.hide_pause_at.is_none());
        assert!(feed.rendered);

        assert_eq!(feed.update_subscription(quick, false, true, false), None);
        let end = quick + Duration::from_secs(2);
        assert_eq!(feed.hide_pause_at, Some(end));
        assert_eq!(feed.update_subscription(end, false, true, false), Some(true));
        assert!(feed.remote_paused && !feed.rendered);
        assert!(feed.hide_pause_at.is_none());
        assert!(feed.pending_input_since.is_none());
        assert!(!feed.request_due(end));
        assert_eq!(feed.update_subscription(end, false, true, false), None);
        assert_eq!(feed.update_subscription(end, false, true, true), Some(false));
        assert!(!feed.request_due(end));
        assert!(!feed.request_due(end + Duration::from_millis(749)));
        assert!(feed.request_due(end + KEYFRAME_RETRY));
        assert_eq!(feed.update_subscription(end, false, true, true), None);
    }

    #[test]
    fn manual_pause_or_minimize_overrides_grace_even_between_streams() {
        let mut feed = Feed::new(Some(StreamPreset::P720Fps30));
        let now = Instant::now();
        assert_eq!(feed.update_subscription(now, false, true, false), None);
        assert_eq!(feed.update_subscription(now, true, true, false), Some(true));
        assert!(feed.hide_pause_at.is_none());
        assert_eq!(feed.update_subscription(now, true, false, false), None);
        assert_eq!(feed.update_subscription(now, false, false, false), Some(false));
        assert_eq!(feed.update_subscription(now, true, false, false), Some(true));
        assert_eq!(feed.update_subscription(now, false, true, true), Some(false));
        assert_eq!(feed.update_subscription(now, false, true, false), None);
        assert_eq!(feed.update_subscription(now, false, false, false), None);
        assert!(feed.hide_pause_at.is_none());
    }

    #[test]
    fn stale_focus_falls_back_to_grid() {
        let a = PeerId("a".into());
        let mut room = viewing_room();
        for id in ["gone", "__self__", "b"] {
            room.layout = LayoutMode::Focused(PeerId(id.into()));
            room.peers[1].video_live = false;
            assert!(visible_in_room(&room, &a, false, None, false, false));
        }
        room.peers[1].video_live = true;
        room.peers[1].video_paused_by_me = true;
        assert!(visible_in_room(&room, &a, false, None, false, true));
    }

    fn viewing_room() -> ActiveRoom {
        let a = PeerId("a".into());
        let b = PeerId("b".into());
        let mut room = ActiveRoom {
            is_host: true,
            squad_name: String::new(),
            ticket: String::new(),
            self_id: PeerId("me".into()),
            self_name: String::new(),
            peers: Vec::new(),
            layout: LayoutMode::AutoGrid,
        };
        for id in [&a, &b] {
            room.upsert_peer(id.clone(), String::new());
        }
        for peer in &mut room.peers {
            peer.video_live = true;
        }
        room
    }

    #[test]
    fn individual_mix_is_independent_of_focus_and_master_mute() {
        let mut room = viewing_room();
        room.peers[0].audio_muted_by_me = true;
        room.peers[1].set_audio_volume(0.75);
        for screen in ["a", "b", "__self__"] {
            room.toggle_focus(PeerId(screen.into()));
            assert!(effective_muted(&room.peers[0], false));
            assert!(effective_muted(&room.peers[1], true));
            assert!(!effective_muted(&room.peers[1], false));
            assert_eq!(room.peers[1].audio_volume, 0.75);
        }
    }

    #[test]
    fn grid_focus_spotlight_and_pip_select_only_eligible_streams() {
        let a = PeerId("a".into());
        let b = PeerId("b".into());
        let mut room = viewing_room();
        assert!(visible_in_room(&room, &a, false, None, false, true));
        assert!(visible_in_room(&room, &b, false, None, false, true));
        assert!(visible_in_room(&room, &a, true, None, false, true));
        room.toggle_focus(b.clone());
        assert!(!visible_in_room(&room, &a, false, None, false, true));
        assert!(visible_in_room(&room, &a, false, None, true, true));
        assert!(visible_in_room(&room, &b, true, None, false, true));
        assert!(!visible_in_room(&room, &b, true, Some(&a), true, true));
        room.peers[0].video_paused_by_me = true;
        assert!(visible_in_room(&room, &b, true, Some(&a), true, true));
        assert!(!visible_in_room(&room, &a, false, None, true, true));
        room.peers[0].video_paused_by_me = false;
        room.toggle_focus(PeerId("__self__".into()));
        for id in [&a, &b] {
            // The self placeholder also occupies the entire stage when preview is off.
            assert!(!visible_in_room(&room, id, false, None, false, true));
            assert!(visible_in_room(&room, id, false, None, false, false));
        }
        assert!(visible_in_room(&room, &a, true, None, false, true));
        room.peers[0].video_live = false;
        assert!(visible_in_room(&room, &b, true, None, false, true));
    }

    #[test]
    fn receive_rate_and_frame_loss_age_out_when_idle() {
        let now = Instant::now();
        let mut stats = ReceiveStats::default();
        stats.record(now, 500_000, true);
        stats.record(now + Duration::from_millis(500), 0, false);
        assert_eq!(stats.mbps(), 4.0);
        assert_eq!(stats.drop_pct(), 50.0);
        stats.expire(now + Duration::from_secs(1));
        assert_eq!(stats.mbps(), 0.0);
        assert_eq!(stats.drop_pct(), 50.0);
        stats.expire(now + Duration::from_secs(11));
        assert_eq!(stats.drop_pct(), 0.0);
    }

    #[test]
    fn frame_count_expires_without_changing_the_negotiated_preset() {
        let mut feed = Feed::new(Some(StreamPreset::P1440Fps60));
        let start = Instant::now();
        feed.delivered
            .extend([start, start + Duration::from_millis(500)]);
        assert_eq!(feed.delivered_fps(start + Duration::from_millis(999)), 2.0);
        assert_eq!(feed.delivered_fps(start + Duration::from_secs(1)), 1.0);
        feed.reset();
        assert_eq!(feed.delivered_fps(start + Duration::from_secs(1)), 0.0);
        assert_eq!(feed.preset, Some(StreamPreset::P1440Fps60));
    }

    #[test]
    fn waiting_feed_limits_requests_across_decoder_resets() {
        let mut feed = Feed::new(Some(StreamPreset::P1080Fps60));
        let now = Instant::now();
        assert!(feed.request_due(now));
        feed.last_kf_request = Some(now);
        feed.reset();
        assert!(!feed.request_due(now + Duration::from_millis(749)));
        assert!(feed.request_due(now + Duration::from_millis(750)));
    }

    #[test]
    fn tile_views_default_each_omitted_coordinate() {
        let rect: DomTileRect = serde_json::from_str(
            r#"{"peerId":"b","x":0,"y":0,"width":640,"height":360,"zoom":2.5,"cx":0.75}"#,
        ).unwrap();
        assert_eq!(rect.view, TileView { zoom: 2.5, cx: 0.75, cy: 0.5 });
    }

    #[test]
    fn web_ipc_actions_deserialize_cleanly() {
        let cases = [
            (r#"{"type":"ready"}"#, WebAction::Ready),
            (r#"{"type":"dragWindow"}"#, WebAction::DragWindow { anchor_ratio: None }),
            (r#"{"type":"dragWindow","anchorRatio":0.8}"#,
                WebAction::DragWindow { anchor_ratio: Some(0.8) }),
            (r#"{"type":"dragResize","dir":"se"}"#, WebAction::DragResize { dir: "se".into() }),
            (r#"{"type":"minimize"}"#, WebAction::Minimize),
            (r#"{"type":"maximize"}"#, WebAction::Maximize),
            (r#"{"type":"close"}"#, WebAction::Close),
            (
                r#"{"type":"updateNickname","nickname":"player"}"#,
                WebAction::UpdateNickname { nickname: "player".into() },
            ),
            (
                r#"{"type":"hostNew","squadName":"team"}"#,
                WebAction::HostNew { squad_name: "team".into() },
            ),
            (r#"{"type":"rejoinSquad","id":"sq-1"}"#, WebAction::RejoinSquad { id: "sq-1".into() }),
            (r#"{"type":"deleteSquad","id":"sq-1"}"#, WebAction::DeleteSquad { id: "sq-1".into() }),
            (
                r#"{"type":"join","ticket":"HGV1-abc"}"#,
                WebAction::Join { ticket: "HGV1-abc".into() },
            ),
            (r#"{"type":"leave"}"#, WebAction::Leave),
            (r#"{"type":"copyInvite"}"#, WebAction::CopyInvite),
            (r#"{"type":"startShare"}"#, WebAction::StartShare),
            (r#"{"type":"stopShare"}"#, WebAction::StopShare),
            (r#"{"type":"toggleAudio"}"#, WebAction::ToggleAudio),
            (r#"{"type":"selectAudioSource","pid":456}"#, WebAction::SelectAudioSource { pid: 456 }),
            (r#"{"type":"selectAudioSource","pid":0}"#, WebAction::SelectAudioSource { pid: 0 }),
            (r#"{"type":"toggleMasterMute"}"#, WebAction::ToggleMasterMute),
            (r#"{"type":"toggleSelfPreview"}"#, WebAction::ToggleSelfPreview),
            (r#"{"type":"togglePip","enabled":true}"#, WebAction::TogglePip { enabled: true }),
            (
                r#"{"type":"setPipPeer","peerId":"p1"}"#,
                WebAction::SetPipPeer { peer_id: Some("p1".into()) },
            ),
            (r#"{"type":"setPipPeer","peerId":null}"#, WebAction::SetPipPeer { peer_id: None }),
            (r#"{"type":"setPipOpacity","opacity":75}"#, WebAction::SetPipOpacity { opacity: 75 }),
            (r#"{"type":"refreshWindows"}"#, WebAction::RefreshWindows),
            (r#"{"type":"cancelPendingShare"}"#, WebAction::CancelPendingShare),
            (r#"{"type":"selectWindow","hwnd":42,"isMonitor":true}"#,
                WebAction::SelectWindow { hwnd: 42, is_monitor: true }),
            (r#"{"type":"selectWindow","hwnd":42}"#, WebAction::SelectWindow { hwnd: 42, is_monitor: false }),
            (
                r#"{"type":"setQuality","preset":"P720Fps30"}"#,
                WebAction::SetQuality { preset: StreamPreset::P720Fps30 },
            ),
            (
                r#"{"type":"setQuality","preset":"P1440Fps60"}"#,
                WebAction::SetQuality { preset: StreamPreset::P1440Fps60 },
            ),
            (
                r#"{"type":"toggleFocus","peerId":"p1"}"#,
                WebAction::ToggleFocus { peer_id: "p1".into() },
            ),
            (r#"{"type":"clearFocus"}"#, WebAction::ClearFocus),
            (r#"{"type":"pause","peerId":"p1"}"#, WebAction::Pause { peer_id: "p1".into() }),
            (r#"{"type":"mute","peerId":"p1"}"#, WebAction::Mute { peer_id: "p1".into() }),
            (
                r#"{"type":"gain","peerId":"p1","gain":1.25}"#,
                WebAction::Gain { peer_id: "p1".into(), gain: 1.25 },
            ),
            (
                r#"{"type":"setViewPrefs","videoFit":"Cover","minimalHud":true,"dockAutoHide":false}"#,
                WebAction::SetViewPrefs {
                    view_layout: None, split_direction: None, video_fit: Some(VideoFit::Cover),
                    include_self_in_grid: None, split_ratio: None, spotlight_ratio: None,
                    minimal_hud: Some(true), dock_auto_hide: Some(false),
                },
            ),
            (r#"{"type":"copyTileSnapshot","peerId":"p"}"#, WebAction::CopyTileSnapshot { peer_id: "p".into() }),
            (r#"{"type":"listenHotkeys","enabled":true}"#, WebAction::ListenHotkeys { enabled: true }),
            (r#"{"type":"setHotkeys","shareVk":0,"pipVk":113}"#, WebAction::SetHotkeys { share_vk: 0, pip_vk: 113 }),
            (r#"{"type":"dismissError"}"#, WebAction::DismissError),
            (
                r#"{"type":"tileRects","viewportWidth":1920,"viewportHeight":1080,"rects":[{"peerId":"p1","x":10,"y":50,"width":640,"height":360}]}"#,
                WebAction::TileRects {
                    viewport_width: 1920,
                    viewport_height: 1080,
                    rects: vec![DomTileRect {
                        peer_id: "p1".into(),
                        x: 10.0,
                        y: 50.0,
                        width: 640.0,
                        height: 360.0,
                        view: TileView::default(),
                    }],
                },
            ),
            (
                r#"{"type":"tileRects","rects":[]}"#,
                WebAction::TileRects {
                    viewport_width: 0,
                    viewport_height: 0,
                    rects: Vec::new(),
                },
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(serde_json::from_str::<WebAction>(raw).unwrap(), expected, "{raw}");
        }
    }

    #[test]
    fn only_the_bundled_document_may_send_ipc() {
        assert!(is_app_document("http://hgv.localhost/index.html"));
        assert!(is_app_document("hgv://localhost/index.html"));
        assert!(!is_app_document("https://hgv.localhost.example.com/index.html"));
        assert!(!is_app_document("http://hgv.localhost/other.html"));
    }

    #[test]
    fn pip_bounds_use_destination_dpi_at_the_right_and_bottom_edges() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let point = POINT { x: 1480, y: 792 };
        for (dpi, x, y, width, height) in [
            (96, 1480, 792, 440, 248),
            (120, 1370, 730, 550, 310),
            (144, 1260, 668, 660, 372),
        ] {
            assert_eq!(pip_bounds(point, dpi, work),
                (PhysicalPosition::new(x, y), PhysicalSize::new(width, height)));
        }
    }

    #[test]
    fn pip_position_respects_negative_monitors_and_work_area() {
        let work = RECT { left: -1920, top: 0, right: 0, bottom: 1040 };
        let position = |x, y| pip_bounds(POINT { x, y }, DEFAULT_DPI, work).0;
        assert_eq!(position(-800, 40), PhysicalPosition::new(-800, 40));
        assert_eq!(position(1440, 1200), PhysicalPosition::new(-440, 792));
        assert_eq!(position(-5000, -77), PhysicalPosition::new(-1920, 0));
    }

    #[test]
    fn viewport_uses_physical_pixels_and_tolerates_rounding() {
        let current = (1920, 1080);
        assert!(viewport_matches((0, 0), current));
        assert!(viewport_matches((1916, 1084), current));
        assert!(!viewport_matches((1915, 1080), current));
        assert!(!viewport_matches((1920, 1085), current));
    }

    #[test]
    fn recovery_requests_an_immediate_idr_then_rate_limits_retries() {
        let mut feed = Feed::new(Some(StreamPreset::P720Fps30));
        let now = Instant::now();
        feed.awaiting_keyframe = false;
        feed.last_kf_request = Some(now);
        feed.begin_recovery();
        assert!(feed.awaiting_keyframe);
        assert!(feed.request_due(now));
        feed.last_kf_request = Some(now);
        feed.begin_recovery();
        assert!(!feed.request_due(now + Duration::from_millis(749)));
        assert!(feed.request_due(now + KEYFRAME_RETRY));
    }

    #[test]
    fn reverse_ipc_payloads_use_distinct_camel_case_contracts() {
        use serde_json::{json, to_value};

        let telemetry = || UiPeerTelemetry {
            id: "p1".into(), rtt: 28, fps: 30, res: "720p".into(), ready: true,
            path: "direct", stale_ms: 0, recovering: false,
            rx_mbps: "6.2".into(), drop_pct: "0.2".into(), decoder: "hw",
        };
        let patch = UiStatePatch {
            self_id: "me".into(),
            is_maximized: true,
            select_source_request: 7,
            mode: "room",
            squad_name: "team".into(),
            nickname: "player".into(),
            error: String::new(),
            notice: "방장 변경".into(),
            live: true,
            preset: StreamPreset::P720Fps30,
            bitrate_mbps: "2.5".into(),
            upload_mbps: "5.0".into(),
            game_audio: true,
            audio_source_pid: 0,
            audio_source_title: String::new(),
            master_muted: true,
            active_receivers: 2,
            dock_auto_hide: true,
            share_hotkey_vk: 120,
            pip_hotkey_vk: 0,
            selected_is_monitor: false,
            self_preview: false,
            copied: false,
            focused_peer_id: None,
            pip_mode: false,
            pip_opacity: 95,
            view_layout: "auto".into(),
            split_direction: "auto".into(),
            video_fit: VideoFit::Contain,
            include_self_in_grid: false,
            split_ratio: 0.5,
            spotlight_ratio: 0.75,
            minimal_hud: false,
            selected_window_id: 42,
            selected_window_title: "game".into(),
            saved_squads: vec![UiSavedSquad {
                id: "s".into(), name: "team".into(), role: "방장",
                last_used: "now".into(),
            }],
            windows: vec![UiWindow {
                id: 42, pid: 456, title: "game".into(), exe: "x.exe".into(),
                game: true, is_monitor: false, is_minimized: true,
            }],
            peers: vec![UiPeer {
                telemetry: telemetry(), name: "a".into(), volume: 80,
                muted: false, paused: false, video_live: true,
            }],
        };
        let expected_window = json!({
            "id":42, "pid":456, "title":"game", "exe":"x.exe", "game":true, "isMonitor":false, "isMinimized":true
        });
        let expected_peer = json!({
            "id":"p1","rtt":28,"fps":30,"res":"720p","ready":true,"name":"a",
            "path":"direct","staleMs":0,"recovering":false,"rxMbps":"6.2","dropPct":"0.2","decoder":"hw",
            "volume":80,"muted":false,"paused":false,"videoLive":true
        });
        let mut expected = json!({
            "selfId":"me", "isMaximized":true, "selectSourceRequest":7, "mode":"room",
            "squadName":"team", "nickname":"player", "error":"", "notice":"방장 변경", "live":true,
            "preset":"P720Fps30", "bitrateMbps":"2.5","uploadMbps":"5.0", "gameAudio":true,
            "audioSourcePid":0, "audioSourceTitle":"",
            "masterMuted":true, "activeReceivers":2, "dockAutoHide":true, "selectedIsMonitor":false,
            "selfPreview":false, "copied":false, "focusedPeerId":null, "pipMode":false,
            "pipOpacity":95, "selectedWindowId":42, "selectedWindowTitle":"game",
            "viewLayout":"auto", "splitDirection":"auto", "videoFit":"Contain",
            "includeSelfInGrid":false, "splitRatio":0.5, "spotlightRatio":0.75, "minimalHud":false,
            "savedSquads":[{"id":"s","name":"team","role":"방장","lastUsed":"now"}],
            "windows":[expected_window],
            "peers":[expected_peer]
        });
        expected["shareHotkeyVk"] = json!(120);
        expected["pipHotkeyVk"] = json!(0);
        assert_eq!(to_value(patch).unwrap(), expected);
        let stats = UiTelemetryPatch {
            bitrate_mbps: "2.5".into(), upload_mbps: "5.0".into(),
            active_receivers: 2, peers: vec![telemetry()],
        };
        assert_eq!(to_value(stats).unwrap(), json!({
            "bitrateMbps":"2.5","uploadMbps":"5.0","activeReceivers":2,
            "peers":[{"id":"p1","rtt":28,"fps":30,"res":"720p","ready":true,
                "path":"direct","staleMs":0,"recovering":false,"rxMbps":"6.2","dropPct":"0.2","decoder":"hw"}]
        }));
        let url = "data:image/png;base64,AA==";
        let thumbs = HashMap::from([("42".to_owned(), url.to_owned())]);
        assert_eq!(to_value(thumbs).unwrap(), json!({"42":url}));
    }
}

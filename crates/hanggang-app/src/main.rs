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
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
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
use windows::Win32::{
    Foundation::{GlobalFree, BOOL, HANDLE, HWND, RECT},
    Graphics::{
        Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D},
        Dwm::{
            DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
            DWMWCP_DONOTROUND, DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
        },
    },
    System::{
        Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
    },
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F10, VK_F9},
        WindowsAndMessaging::{
            GetWindowRect, MessageBoxW, SetWindowPos, MB_ICONERROR, MB_OK, SWP_NOACTIVATE,
            SWP_NOOWNERZORDER, SWP_NOZORDER,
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
    Rect as WryRect, WebView, WebViewBuilder,
};

use audio_io::{GameAudioCapturer, SquadAudioMixer};
use config::{now_unix, Config, SavedSquad};
use renderer::D3dRenderer;
use video_codec::{fallback_preset, DecodedFrame, MediaFoundation, VideoDecoder, VideoEncoder};
use windows_capture::{
    capture_window_thumbnail, enumerate_windows, is_auto_share_game_exe, valid_target,
    CaptureTarget, WgcCapturer,
};
use worker::Worker;

const KEYFRAME_RETRY: Duration = Duration::from_millis(750);
const HOTKEY_INTERVAL: Duration = Duration::from_millis(25);
const LOBBY_INTERVAL: Duration = Duration::from_millis(250);
const VIDEO_INTERVAL: Duration = Duration::from_millis(5);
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
    let Some(_clipboard) = Clipboard::open(hwnd) else {
        return false;
    };
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let bytes = utf16.len() * size_of::<u16>();
    unsafe {
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return false;
        }
        ptr::copy_nonoverlapping(utf16.as_ptr(), ptr.cast::<u16>(), utf16.len());
        let _ = GlobalUnlock(hmem);
        // Only successful SetClipboardData transfers ownership of the allocation.
        let ok = EmptyClipboard().is_ok() && SetClipboardData(13, HANDLE(hmem.0)).is_ok();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        ok
    }
}

struct CaptureWorker {
    worker: Worker,
    reduce_quality: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    encoding: Arc<AtomicBool>,
    bytes_sent: Arc<AtomicU64>,
    preview: Arc<Mutex<Option<ID3D11Texture2D>>>,
    preview_seq: Arc<AtomicU64>,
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
        preview_visible: Arc<AtomicBool>,
        preview_wake_queued: Arc<AtomicBool>,
        proxy: EventLoopProxy<AppWake>,
    ) -> Result<Self> {
        let keyframe = Arc::new(AtomicBool::new(true));
        let reduce_quality = Arc::new(AtomicBool::new(false));
        let encoding = Arc::new(AtomicBool::new(false));
        let bytes_sent = Arc::new(AtomicU64::new(0));
        let preview = Arc::new(Mutex::new(None));
        let preview_seq = Arc::new(AtomicU64::new(0));
        let (preset_tx, preset_changes) = std::sync::mpsc::channel();
        let pump = CapturePump {
            reduce_quality: reduce_quality.clone(),
            preview_seq: preview_seq.clone(),
            preview_visible,
            preview_wake_queued,
            proxy,
            preset_tx,
            keyframe: keyframe.clone(),
            encoding: encoding.clone(),
            bytes_sent: bytes_sent.clone(),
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
            reduce_quality,
            keyframe,
            encoding,
            bytes_sent,
            preview,
            preview_seq,
            last_preview_seq: 0,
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

    fn preview_texture(&self) -> Option<ID3D11Texture2D> {
        self.preview.lock().ok().and_then(|g| g.clone())
    }

    fn take_bytes_sent(&self) -> u64 {
        self.bytes_sent.swap(0, Ordering::Relaxed)
    }
}

struct CapturePump {
    reduce_quality: Arc<AtomicBool>,
    preview_seq: Arc<AtomicU64>,
    preview_visible: Arc<AtomicBool>,
    preview_wake_queued: Arc<AtomicBool>,
    proxy: EventLoopProxy<AppWake>,
    preset_tx: std::sync::mpsc::Sender<StreamPreset>,
    keyframe: Arc<AtomicBool>,
    encoding: Arc<AtomicBool>,
    bytes_sent: Arc<AtomicU64>,
    preview: Arc<Mutex<Option<ID3D11Texture2D>>>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    target: CaptureTarget,
    preset: StreamPreset,
    tx: mpsc::Sender<NetCommand>,
}

impl CapturePump {
    fn open_encoder(&self, mut preset: StreamPreset, cpu: bool) -> Result<(VideoEncoder, StreamPreset)> {
        loop {
            match VideoEncoder::new(&self.device, &self.context, preset, cpu) {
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
        ensure!(valid_target(&self.target), "선택한 창이 닫혔습니다");
        let mut capture = WgcCapturer::new(&self.device, &self.context, self.target.hwnd)?;
        let (mut encoder, mut preset) = self.open_encoder(self.preset, false)?;
        let mut cpu = false;
        let start = Instant::now();
        let mut deadline = start;
        let mut keyframe_at = start;
        let mut can_reduce_at = start;
        let mut last = None;
        while !stop.load(Ordering::Acquire) {
            let now = Instant::now();
            let result = if now < deadline {
                let remaining = deadline - now;
                if !encoder.output_pending() {
                    thread::park_timeout(remaining);
                    continue;
                }
                thread::park_timeout(remaining.min(Duration::from_millis(2)));
                encoder.poll()
            } else {
                ensure!(valid_target(&self.target), "공유하던 창이 닫혔습니다");
                if self.reduce_quality.swap(false, Ordering::AcqRel) && now >= can_reduce_at {
                    if let Some(next) = fallback_preset(preset) {
                        can_reduce_at = now + Duration::from_secs(5);
                        match self.open_encoder(next, cpu) {
                            Ok(replacement) => (encoder, preset) = replacement,
                            Err(error) => tracing::warn!(%error, "keeping current encoder"),
                        }
                    }
                }
                let interval = Duration::from_secs_f64(1.0 / f64::from(preset.fps()));
                deadline = (deadline + interval).max(now);
                if now >= keyframe_at && self.keyframe.swap(false, Ordering::AcqRel) {
                    encoder.request_keyframe();
                    keyframe_at = now + Duration::from_millis(250);
                }
                let frame = capture.try_acquire_frame();
                if let Some(err) = capture.error.take() {
                    return Err(err);
                }
                let fresh = frame.is_some();
                if fresh {
                    last = frame;
                }
                let input = last.as_ref().filter(|_| fresh || encoder.needs_keyframe());
                self.encoding
                    .store(input.is_some() || encoder.output_pending(), Ordering::Relaxed);
                if let Some(frame) = input {
                    let stamp = start.elapsed().as_micros() as u64;
                    let res = encoder.encode(&frame.texture, frame.width, frame.height, stamp);
                    if let Some(tex) = encoder.take_preview() {
                        if let Ok(mut guard) = self.preview.lock() {
                            *guard = Some(tex);
                            drop(guard);
                            self.preview_seq.fetch_add(1, Ordering::Release);
                            if self.preview_visible.load(Ordering::Acquire)
                                && !self.preview_wake_queued.swap(true, Ordering::AcqRel)
                            {
                                let _ = self.proxy.send_event(AppWake::PreviewFrame);
                            }
                        }
                    }
                    res
                } else {
                    encoder.poll()
                }
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            match result {
                Ok(Some(packet)) => {
                    let len = packet.payload.len() as u64;
                    if self.tx.try_send(NetCommand::SendVideoFrame(packet)).is_ok() {
                        self.bytes_sent.fetch_add(len, Ordering::Relaxed);
                    } else {
                        encoder.request_keyframe();
                    }
                }
                Ok(None) => {}
                Err(error) if renderer::is_device_lost(&error) => return Err(error),
                Err(error) if encoder.needs_lower_preset() => {
                    let Some(next) = fallback_preset(preset) else {
                        return Err(error);
                    };
                    tracing::warn!(%error, ?preset, ?next, "lowering video preset");
                    (encoder, preset) = self.open_encoder(next, cpu)?;
                }
                Err(error) if !cpu => {
                    tracing::warn!(%error, "retrying with CPU H.264 encoder");
                    cpu = true;
                    (encoder, preset) = self.open_encoder(preset, true)?;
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
    output: Arc<Mutex<Option<DecodedFrame>>>,
    worker: Worker,
}

impl DecodeWorker {
    fn start(renderer: &D3dRenderer, preset: StreamPreset, cpu: bool) -> Result<Self> {
        use std::sync::mpsc::{sync_channel, RecvTimeoutError};

        let device = renderer.device().clone();
        let context = renderer.context().clone();
        let (input, rx) = sync_channel::<VideoFramePacket>(VideoDecoder::INPUT_CAPACITY);
        let output = Arc::new(Mutex::new(None));
        let latest = output.clone();
        let worker = Worker::video("h264-decode", move |stop| {
            let mut decoder = VideoDecoder::new(&device, &context, preset, cpu)?;
            let mut last_input = Instant::now();
            while !stop.load(Ordering::Acquire) {
                let wait = if last_input.elapsed() < VIDEO_ACTIVITY {
                    VIDEO_INTERVAL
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
                    if let Ok(mut slot) = latest.lock() {
                        *slot = Some(frame);
                    }
                }
            }
            Ok(())
        })?;
        Ok(Self { input, overflowed: false, output, worker })
    }
}

struct Feed {
    decoder: Option<DecodeWorker>,
    awaiting_keyframe: bool,
    cpu: bool,
    frame: Option<DecodedFrame>,
    preset: StreamPreset,
    last_kf_request: Option<Instant>,
    last_packet: Option<Instant>,
    delivered: VecDeque<Instant>,
    updated: bool,
}

impl Feed {
    fn new(preset: StreamPreset) -> Self {
        Self {
            decoder: None,
            awaiting_keyframe: true,
            cpu: false,
            frame: None,
            preset,
            last_kf_request: None,
            last_packet: None,
            delivered: VecDeque::new(),
            updated: false,
        }
    }

    fn accept(&mut self, frame: Option<DecodedFrame>) {
        if let Some(decoded) = frame {
            // Output queued before an overflow cannot repair the missing reference.
            self.awaiting_keyframe = self.decoder.as_ref().is_some_and(|d| d.overflowed);
            self.frame = Some(decoded);
            self.delivered.push_back(Instant::now());
            self.updated = true;
        }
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
        self.last_packet = None;
        self.delivered.clear();
        self.updated = false;
    }

    fn request_due(&self, now: Instant) -> bool {
        (self.awaiting_keyframe || self.frame.is_none())
            && self
                .last_kf_request
                .is_none_or(|last| now.duration_since(last) >= KEYFRAME_RETRY)
    }

    fn receive(&mut self, renderer: &D3dRenderer, packet: VideoFramePacket) -> Result<()> {
        if self.preset.width() != u32::from(packet.width)
            || self.preset.height() != u32::from(packet.height)
        {
            return Ok(());
        }
        self.last_packet = Some(Instant::now());
        let decoder = match self.decoder {
            Some(ref mut decoder) => decoder,
            None if !packet.is_keyframe() => return Ok(()),
            None => self.decoder.insert(DecodeWorker::start(renderer, self.preset, self.cpu)?),
        };
        if decoder.overflowed && !packet.is_keyframe() {
            return Ok(());
        }
        match decoder.input.try_send(packet) {
            Ok(()) => decoder.overflowed = false,
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                decoder.overflowed = true;
                self.wait_for_keyframe();
            }
            // Poll collects the worker's exit reason through try_finish.
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<()> {
        if let Some(decoder) = &mut self.decoder {
            let finished = decoder.worker.try_finish();
            let frame = decoder.output.try_lock().ok().and_then(|mut slot| slot.take());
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
        self.cpu = true;
        self.begin_recovery();
    }
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WebAction {
    Ready,
    DragWindow,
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
    StartShare,
    StopShare,
    ToggleAudio,
    ToggleSelfPreview,
    TogglePip { enabled: bool },
    SetPipOpacity { opacity: u8 },
    RefreshWindows,
    CancelPendingShare,
    SelectWindow { hwnd: isize },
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
    Ping { peer_id: String, nx: f32, ny: f32 },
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
    live: bool,
    preset: StreamPreset,
    bitrate_mbps: String,
    game_audio: bool,
    self_preview: bool,
    copied: bool,
    focused_peer_id: Option<String>,
    pip_mode: bool,
    pip_opacity: u8,
    selected_window_id: isize,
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
    members_online: usize,
    last_used: String,
    live: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiWindow {
    id: isize,
    title: String,
    exe: String,
    game: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiTelemetryPatch {
    bitrate_mbps: String,
    peers: Vec<UiPeerTelemetry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiPeerTelemetry {
    id: String,
    rtt: u32,
    fps: u32,
    res: String,
    ready: bool,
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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiPingEvent {
    peer_id: String,
    nx: f32,
    ny: f32,
    author: String,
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

fn hwnd_rect(hwnd: isize) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as _), &mut rect).ok()? };
    Some(rect)
}

fn sync_hwnd_rect(src: isize, dst: isize) -> Option<(u32, u32)> {
    let src_rect = hwnd_rect(src)?;
    let dst_rect = hwnd_rect(dst)?;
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

struct Desktop {
    // Fields drop in order. Release each surface before its HWND and the overlay before its owner.
    webview: WebView,
    ui_window: Window,
    renderer: Option<D3dRenderer>,
    video_window: Window,
    video_hwnd: isize,
    ui_hwnd: isize,
    shown: bool,
    show_deadline: Instant,
    was_maximized: bool,
    is_maximized: bool,
    normal_bounds: Option<(PhysicalPosition<i32>, PhysicalSize<u32>)>,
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
        if let Err(error) = renderer.render_video_tiles(&[], video_window.scale_factor() as f32) {
            tracing::warn!(%error, "initial video clear failed");
        }

        let ui_window = events.create_window(
            attributes()
                .with_transparent(true)
                .with_owner_window(video_hwnd)
                .with_skip_taskbar(true),
        )?;
        let ui_hwnd = window_hwnd(&ui_window)?;
        configure_dwm_window(ui_hwnd, !is_maximized);
        let _ = sync_hwnd_rect(video_hwnd, ui_hwnd);

        let webview = WebViewBuilder::new()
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
                unsafe {
                    let _ = MessageBoxW(
                        HWND(video_hwnd as _),
                        windows::core::w!("화면을 열 수 없습니다. Microsoft Edge WebView2 Runtime을 설치하거나 복구한 뒤 다시 실행하세요."),
                        windows::core::w!("HangGangView"),
                        MB_OK | MB_ICONERROR,
                    );
                }
            })?;

        Ok(Self {
            webview,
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
        let _ = sync_hwnd_rect(self.ui_hwnd, self.video_hwnd);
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

    fn set_pip(&mut self, enabled: bool) {
        if enabled {
            self.was_maximized = self.video_window.is_maximized();
            // Read the restored bounds so leaving PIP preserves the normal window size too.
            self.video_window.set_maximized(false);
            self.normal_bounds = self.video_window.outer_position().ok()
                .map(|pos| (pos, self.video_window.inner_size()));
            let min = Some(LogicalSize::new(320, 180));
            self.video_window.set_min_inner_size(min);
            self.ui_window.set_min_inner_size(min);
            let _ = self.video_window.request_inner_size(LogicalSize::new(440, 248));
            self.video_window.set_window_level(WindowLevel::AlwaysOnTop);
            self.ui_window.set_window_level(WindowLevel::AlwaysOnTop);
        } else {
            self.ui_window.set_window_level(WindowLevel::Normal);
            self.video_window.set_window_level(WindowLevel::Normal);
            let min = Some(LogicalSize::new(660, 440));
            self.video_window.set_min_inner_size(min);
            self.ui_window.set_min_inner_size(min);
            if let Some((pos, size)) = self.normal_bounds.take() {
                let _ = self.video_window.request_inner_size(size);
                self.video_window.set_outer_position(pos);
            }
            if std::mem::take(&mut self.was_maximized) {
                self.video_window.set_maximized(true);
            }
        }
        self.sync_ui_to_video();
    }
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
    ThumbsReady {
        generation: u64,
        thumbs: HashMap<isize, String>,
    },
    Network,
    PreviewFrame,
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

fn key_state(vk: u16) -> i16 {
    unsafe { GetAsyncKeyState(i32::from(vk)) }
}

fn f9_pressed(state: i16, hotkey_down: &mut bool) -> bool {
    let pressed = !*hotkey_down && (state < 0 || (state & 1) != 0);
    *hotkey_down = state < 0;
    pressed
}

struct App {
    config: Config,
    saved: Config,
    save_at: Option<Instant>,
    room: RoomState,
    pending_squad_id: Option<String>,
    pending_room_secret: Option<[u8; 16]>,
    last_error: Option<String>,
    live: bool,
    audio_failed: bool,
    copied: bool,
    pip_mode: bool,
    windows: Vec<CaptureTarget>,
    thumbs: HashMap<isize, String>,
    thumb_generation: Arc<AtomicU64>,
    start_after_select: bool,
    select_source_request: u64,
    selected: Option<CaptureTarget>,
    tile_rects: Vec<DomTileRect>,
    tile_viewport: (u32, u32),
    tx: mpsc::Sender<NetCommand>,
    inbox: NetworkInbox,
    proxy: EventLoopProxy<AppWake>,
    preview_visible: Arc<AtomicBool>,
    preview_wake_queued: Arc<AtomicBool>,
    controls: VecDeque<NetCommand>,
    receivers: usize,
    capture: Option<CaptureWorker>,
    audio: Option<GameAudioCapturer>,
    mixer: Option<SquadAudioMixer>,
    feeds: HashMap<PeerId, Feed>,
    peer_prefs: HashMap<PeerId, PeerPrefs>,
    desktop: Option<Desktop>,
    graphics_retry_at: Option<Instant>,
    ui_ready: bool,
    ui_dirty: bool,
    last_telemetry_push: Instant,
    last_bitrate_at: Instant,
    bitrate_mbps: f32,
    minimized: bool,
    f9_down: bool,
    f10_down: bool,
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
            pending_room_secret: None,
            last_error: config_error,
            live: false,
            audio_failed: false,
            copied: false,
            pip_mode: false,
            windows: Vec::new(),
            thumbs: HashMap::new(),
            thumb_generation: Arc::new(AtomicU64::new(0)),
            start_after_select: false,
            select_source_request: 0,
            selected: None,
            tile_rects: Vec::new(),
            tile_viewport: (0, 0),
            tx,
            inbox,
            proxy,
            preview_visible: Arc::new(AtomicBool::new(false)),
            preview_wake_queued: Arc::new(AtomicBool::new(false)),
            controls: VecDeque::new(),
            receivers: 0,
            capture: None,
            audio: None,
            mixer: None,
            feeds: HashMap::new(),
            peer_prefs: HashMap::new(),
            desktop: None,
            graphics_retry_at: None,
            ui_ready: false,
            ui_dirty: true,
            last_telemetry_push: now,
            last_bitrate_at: now,
            bitrate_mbps: 0.0,
            minimized: false,
            f9_down: false,
            f10_down: false,
            next_tick: now,
            copied_until: None,
            fatal: None,
        }
    }

    fn mark_ui_dirty(&mut self) {
        self.ui_dirty = true;
    }

    fn redraw_video(&self) {
        if let Some(desktop) = &self.desktop {
            if !self.minimized {
                desktop.video_window.request_redraw();
            }
        }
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
        let preset = self.active_preset();
        self.control(NetCommand::UpdateLocalStreamMeta {
            video_live: self.live,
            audio_live: self.audio.is_some(),
            width: preset.width(),
            height: preset.height(),
            fps: preset.fps(),
        });
    }

    fn sync_preview_visibility(&self) {
        let visible = !self.minimized
            && self.live
            && self.config.self_preview
            && self.tile_rects.iter().any(|r| r.peer_id == "__self__");
        self.preview_visible.store(visible, Ordering::Release);
    }

    fn stop(&mut self) {
        self.start_after_select = false;
        self.live = false;
        self.sync_preview_visibility();
        self.audio_failed = false;
        self.capture = None;
        self.audio = None;
        self.bitrate_mbps = 0.0;
        self.metadata();
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn sync_share(&mut self) -> Result<()> {
        if !self.live {
            return Ok(());
        }
        let target = self.selected.as_ref().context("공유할 창을 선택하세요")?;
        ensure!(valid_target(target), "선택한 창이 닫혔습니다");
        let need_capture = self.receivers > 0 || self.config.self_preview;
        let renderer = self.desktop.as_ref().and_then(|d| d.renderer.as_ref());
        if !need_capture {
            self.capture = None;
        } else if let (None, Some(renderer)) = (&self.capture, renderer) {
            self.capture = Some(CaptureWorker::start(
                renderer,
                target.clone(),
                self.config.preset,
                self.tx.clone(),
                self.preview_visible.clone(),
                self.preview_wake_queued.clone(),
                self.proxy.clone(),
            )?);
            self.last_bitrate_at = Instant::now();
        }
        let listeners = matches!(&self.room, RoomState::Active(room) if !room.peers.is_empty());
        if !self.config.share_game_audio || self.audio_failed || !listeners {
            self.audio = None;
        } else if self.audio.is_none() {
            self.audio = Some(GameAudioCapturer::start(target.pid, self.tx.clone())?);
        }
        self.metadata();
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
            self.share_changed();
        } else {
            self.start_after_select = true;
            self.select_source_request = self.select_source_request.wrapping_add(1);
            self.load_thumbnails();
            self.mark_ui_dirty();
        }
    }

    fn select_window(&mut self, hwnd: isize) {
        let start_after_select = std::mem::take(&mut self.start_after_select);
        let Some(target) = self.windows.iter().find(|w| w.hwnd == hwnd && valid_target(w)).cloned() else {
            self.refresh_windows(true);
            self.last_error = Some("선택한 창이 닫혔습니다".into());
            self.mark_ui_dirty();
            return;
        };
        self.capture = None;
        self.audio = None;
        self.audio_failed = false;
        self.selected = Some(target);
        if start_after_select {
            self.live = matches!(self.room, RoomState::Active(_));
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
        let targets: Vec<_> = self.windows.iter().take(12).cloned().collect();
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
                    if let Some(url) = capture_window_thumbnail(target.hwnd) {
                        thumbs.insert(target.hwnd, url);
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
        self.start_after_select = false;
        self.pending_squad_id = None;
        self.pending_room_secret = None;
        self.selected = None;
        self.windows.clear();
        self.invalidate_thumbnails();
        self.capture = None;
        self.audio = None;
        self.mixer = None;
        self.feeds.clear();
        self.receivers = 0;
        self.controls.clear();
        self.tile_rects.clear();
        self.live = false;
        self.sync_preview_visibility();
        self.audio_failed = false;
        self.bitrate_mbps = 0.0;
        self.copied = false;
        self.copied_until = None;
        if self.pip_mode {
            self.pip_mode = false;
            if let Some(d) = &mut self.desktop {
                d.set_pip(false);
            }
        }
        if let Some(renderer) = self.desktop.as_mut().and_then(|d| d.renderer.as_mut()) {
            renderer.release_tiles();
        }
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn leave(&mut self) {
        self.clear_session();
        self.peer_prefs.clear();
        let _ = self.tx.try_send(NetCommand::LeaveRoom);
        (self.tx, self.inbox) = NetworkInbox::spawn(&self.proxy);
        self.room = RoomState::Lobby;
    }

    fn pause_peer_net(&mut self, id: &PeerId, paused: bool) {
        self.control(NetCommand::SetPeerVideoPaused { peer_id: id.clone(), paused });
        if let Some(feed) = self.feeds.get_mut(id) {
            feed.reset();
            feed.last_kf_request = None;
        }
        if let RoomState::Active(room) = &mut self.room {
            if let Some(peer) = room.peers.iter_mut().find(|p| &p.id == id) {
                peer.fps = 0.0;
            }
        }
    }

    fn minimize(&mut self, minimized: bool) {
        if self.minimized == minimized {
            return;
        }
        self.minimized = minimized;
        self.sync_preview_visibility();
        if minimized {
            if let Some(renderer) = self.desktop.as_mut().and_then(|d| d.renderer.as_mut()) {
                renderer.release_tiles();
            }
        } else {
            self.mark_ui_dirty();
        }
        if let RoomState::Active(room) = &self.room {
            let peers: Vec<_> = room
                .peers
                .iter()
                .filter(|p| !p.video_paused_by_me)
                .map(|p| p.id.clone())
                .collect();
            for id in peers {
                self.pause_peer_net(&id, minimized);
            }
        }
        self.redraw_video();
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
                if let Some(mixer) = &self.mixer {
                    apply_gain(mixer, peer);
                }
            }
        }
        // The slider already owns its current value. Avoid a structural push on every drag step.
        if volume.is_none() {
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

    fn enter_room(&mut self, self_id: PeerId, ticket: String, squad_name: String, is_host: bool) {
        self.feeds.clear();
        self.f9_down = key_state(VK_F9.0) < 0;
        self.f10_down = key_state(VK_F10.0) < 0;
        self.next_tick = Instant::now() + HOTKEY_INTERVAL;
        let saved_id = self
            .pending_squad_id
            .take()
            .or_else(|| self.config.saved_squads.iter().find(|s| s.ticket == ticket).map(|s| s.id.clone()))
            .unwrap_or_else(|| new_squad_id(&self.config.saved_squads));
        let room_secret = self
            .pending_room_secret
            .take()
            .or_else(|| RoomTicket::decode(&ticket).ok().map(|t| t.room_secret));
        self.config.upsert_squad(SavedSquad {
            id: saved_id,
            name: squad_name.clone(),
            ticket: ticket.clone(),
            is_host,
            room_secret: if is_host { room_secret } else { None },
            last_used_unix: now_unix(),
        });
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
            WebAction::DragWindow => {
                if let Some(d) = &self.desktop {
                    if d.is_maximized {
                        d.video_window.set_maximized(false);
                        d.sync_ui_to_video();
                    }
                    let _ = d.ui_window.drag_window();
                }
            }
            WebAction::DragResize { dir } => {
                if let (Some(d), Some(edge)) = (&self.desktop, parse_resize_dir(&dir)) {
                    if !d.is_maximized {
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
            WebAction::StartShare => self.set_sharing(true),
            WebAction::StopShare => self.set_sharing(false),
            WebAction::ToggleAudio => {
                self.config.share_game_audio = self.audio_failed || !self.config.share_game_audio;
                self.audio_failed = false;
                self.last_error = None;
                self.share_changed();
            }
            WebAction::ToggleSelfPreview => {
                self.config.self_preview = !self.config.self_preview;
                self.share_changed();
            }
            WebAction::TogglePip { enabled } => {
                if self.pip_mode == enabled {
                    return;
                }
                self.pip_mode = enabled;
                if let Some(d) = &mut self.desktop {
                    d.set_pip(enabled);
                }
                self.mark_ui_dirty();
            }
            WebAction::SetPipOpacity { opacity } => {
                self.config.pip_opacity = opacity.clamp(45, 100);
            }
            WebAction::RefreshWindows => {
                self.start_after_select = false;
                self.refresh_windows(true);
            }
            WebAction::CancelPendingShare => self.start_after_select = false,
            WebAction::SelectWindow { hwnd } => self.select_window(hwnd),
            WebAction::SetQuality { preset } => {
                if preset != self.config.preset || preset != self.active_preset() {
                    self.config.preset = preset;
                    self.capture = None;
                    self.share_changed();
                }
            }
            WebAction::ToggleFocus { peer_id } => {
                if let RoomState::Active(room) = &mut self.room {
                    room.toggle_focus(PeerId(peer_id));
                    self.mark_ui_dirty();
                }
            }
            WebAction::ClearFocus => {
                if let RoomState::Active(room) = &mut self.room {
                    room.layout = LayoutMode::AutoGrid;
                    self.mark_ui_dirty();
                }
            }
            WebAction::Pause { peer_id } => {
                let id = PeerId(peer_id);
                if let RoomState::Active(room) = &mut self.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == id) {
                        let paused = !peer.video_paused_by_me;
                        peer.video_paused_by_me = paused;
                        self.peer_prefs.insert(id.clone(), PeerPrefs::from(&*peer));
                        if matches!(&room.layout, LayoutMode::Focused(current) if current == &id) {
                            room.layout = LayoutMode::AutoGrid;
                        }
                        self.pause_peer_net(&id, paused || self.minimized);
                        self.mark_ui_dirty();
                        self.redraw_video();
                    }
                }
            }
            WebAction::Mute { peer_id } => self.gain(&PeerId(peer_id), None),
            WebAction::Gain { peer_id, gain } => self.gain(&PeerId(peer_id), Some(gain)),
            WebAction::Ping { peer_id, nx, ny } => {
                self.control(NetCommand::SendTacticalPing {
                    target_peer: PeerId(peer_id),
                    nx,
                    ny,
                });
            }
            WebAction::TileRects { viewport_width, viewport_height, rects } => {
                if let Some(renderer) = self.desktop.as_ref().and_then(|d| d.renderer.as_ref()) {
                    if !viewport_matches((viewport_width, viewport_height), renderer.dimensions()) {
                        return;
                    }
                    self.tile_viewport = renderer.dimensions();
                } else {
                    self.tile_viewport = (viewport_width, viewport_height);
                }
                self.tile_rects = rects;
                self.sync_preview_visibility();
                self.redraw_video();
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

    fn peer_telemetry(&self, peer: &RemotePeer) -> UiPeerTelemetry {
        UiPeerTelemetry {
            id: peer.id.0.clone(),
            rtt: peer.rtt_ms,
            fps: peer.fps.round() as u32,
            res: if peer.height > 0 { format!("{}p", peer.height) } else { String::new() },
            ready: self.feeds.get(&peer.id).is_some_and(|feed| feed.frame.is_some()),
        }
    }

    fn push_telemetry(&self) {
        let (Some(desktop), RoomState::Active(room)) = (&self.desktop, &self.room) else {
            return;
        };
        let patch = UiTelemetryPatch {
            bitrate_mbps: format!("{:.1}", self.bitrate_mbps),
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
                members_online: 0,
                last_used: format_relative_time(s.last_used_unix),
                live: false,
            })
            .collect();
        let windows = self
            .windows
            .iter()
            .take(20)
            .map(|w| UiWindow {
                id: w.hwnd,
                title: w.title.clone(),
                exe: w.exe_name.clone(),
                game: w.is_game_priority,
            })
            .collect();
        let patch = UiStatePatch {
            self_id,
            is_maximized: desktop.is_maximized,
            select_source_request: self.select_source_request,
            mode,
            squad_name,
            nickname: self.config.nickname.clone(),
            error: self.last_error.clone().unwrap_or_default(),
            live: self.live,
            preset: self.active_preset(),
            bitrate_mbps: format!("{:.1}", self.bitrate_mbps),
            game_audio: self.config.share_game_audio && !self.audio_failed,
            self_preview: self.config.self_preview,
            copied: self.copied,
            focused_peer_id,
            pip_mode: self.pip_mode,
            pip_opacity: self.config.pip_opacity,
            selected_window_id: self.selected.as_ref().map_or(0, |w| w.hwnd),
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
            NetEvent::Reconnecting => {
                // Keep per-peer preferences, but do not restart private capture automatically.
                self.clear_session();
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
                        if let Some(prefs) = self.peer_prefs.get(&peer_id) {
                            peer.set_audio_volume(prefs.audio_volume);
                            peer.audio_muted_by_me = prefs.audio_muted;
                            peer.video_paused_by_me = prefs.video_paused_by_me;
                        }
                        if let Some(mixer) = &self.mixer {
                            apply_gain(mixer, peer);
                        }
                        if self.minimized || peer.video_paused_by_me {
                            self.pause_peer_net(&peer_id, true);
                        }
                    }
                }
                self.mark_ui_dirty();
            }
            NetEvent::PeerDisconnected { peer_id } => {
                if let RoomState::Active(room) = &mut self.room {
                    room.remove_peer(&peer_id);
                }
                self.feeds.remove(&peer_id);
                if let Some(mixer) = &self.mixer {
                    mixer.remove_peer(&peer_id);
                }
                self.release_idle_mixer();
                self.mark_ui_dirty();
                self.redraw_video();
            }
            NetEvent::PeerStreamMeta { peer_id, video_live, audio_live, width, height, fps } => {
                if let RoomState::Active(room) = &mut self.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        peer.width = width;
                        peer.height = height;
                        peer.video_live = video_live;
                        peer.audio_live = audio_live;
                        if let Some(mixer) = &self.mixer {
                            if audio_live {
                                apply_gain(mixer, peer);
                            } else {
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
                        if self.feeds.get(&peer_id).map(|feed| feed.preset) != preset {
                            peer.fps = 0.0;
                            if let Some(preset) = preset {
                                let feed = self.feeds.entry(peer_id).or_insert_with(|| Feed::new(preset));
                                feed.preset = preset;
                                feed.begin_recovery();
                            } else {
                                self.feeds.remove(&peer_id);
                            }
                        }
                    }
                }
                self.release_idle_mixer();
                self.mark_ui_dirty();
                self.redraw_video();
            }
            NetEvent::PeerRtt { peer_id, rtt_ms } => {
                if let RoomState::Active(room) = &mut self.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        peer.rtt_ms = rtt_ms;
                    }
                }
            }
            NetEvent::TacticalPing { from_name, target_peer, nx, ny, .. } => {
                if let Some(desktop) = &self.desktop {
                    let payload = UiPingEvent {
                        peer_id: target_peer.0,
                        nx,
                        ny,
                        author: from_name,
                    };
                    if let Ok(json) = serde_json::to_string(&payload) {
                        desktop.eval_js(&format!(
                            "window.__hgv && window.__hgv.receivePing({json});"
                        ));
                    }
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
            NetEvent::ActiveVideoReceiversChanged(count) => {
                self.receivers = count;
                self.share_changed();
            }
            NetEvent::VideoFrameReceived { peer_id, frame } => {
                if self.minimized || self.peer(&peer_id).is_none_or(|p| p.video_paused_by_me) {
                    return;
                }
                let Some(feed) = self.feeds.get_mut(&peer_id) else {
                    return;
                };
                let Some(renderer) = self.desktop.as_ref().and_then(|d| d.renderer.as_ref()) else {
                    return;
                };
                if let Err(error) = feed.receive(renderer, frame) {
                    feed.recover(error);
                }
            }
            NetEvent::AudioPacketReceived { peer_id, packet } => {
                if self
                    .peer(&peer_id)
                    .is_some_and(|p| p.audio_live && !p.audio_muted_by_me)
                {
                    if self.mixer.is_none() {
                        match SquadAudioMixer::start() {
                            Ok(mixer) => {
                                if let RoomState::Active(room) = &self.room {
                                    for peer in &room.peers {
                                        apply_gain(&mixer, peer);
                                    }
                                }
                                self.mixer = Some(mixer);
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
        if self.live && self.selected.as_ref().is_some_and(|target| !valid_target(target)) {
            self.stop();
            self.selected = None;
            self.last_error = Some("공유하던 창이 닫혔습니다".into());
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
        if self.mixer.as_ref().is_some_and(SquadAudioMixer::failed) && self.last_error.is_none() {
            self.last_error = Some("기본 오디오 출력 장치를 확인하세요".into());
            self.mark_ui_dirty();
        }
    }

    fn has_active_video_work(&self, now: Instant) -> bool {
        if self.minimized {
            return false;
        }
        (self.preview_visible.load(Ordering::Acquire)
            && self.capture.as_ref().is_some_and(|worker| worker.encoding.load(Ordering::Relaxed)))
            || self.feeds.values().any(|feed| {
                feed.last_packet
                    .is_some_and(|t| now.duration_since(t) < VIDEO_ACTIVITY)
            })
    }

    fn poll_video(&mut self, now: Instant) -> bool {
        let RoomState::Active(room) = &mut self.room else {
            return false;
        };
        if self.minimized || self.graphics_retry_at.is_some() {
            return false;
        }
        let mut changed = false;
        for peer in &mut room.peers {
            if peer.video_paused_by_me {
                continue;
            }
            let id = &peer.id;
            let Some(feed) = self.feeds.get_mut(id) else {
                continue;
            };
            let was_ready = feed.frame.is_some();
            if let Err(error) = feed.poll() {
                if renderer::is_device_lost(&error) {
                    self.recover_graphics();
                    return false;
                }
                feed.recover(error);
            }
            self.ui_dirty |= !was_ready && feed.frame.is_some();
            peer.fps = feed.delivered_fps(now);
            changed |= std::mem::take(&mut feed.updated);
            if self.controls.is_empty() && feed.request_due(now)
                && self.tx.try_send(NetCommand::RequestKeyframe { peer_id: id.clone() }).is_ok()
            {
                feed.last_kf_request = Some(now);
            }
        }
        if self.preview_visible.load(Ordering::Acquire) {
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
        let Some(desktop) = &mut self.desktop else { return };
        self.capture = None;
        self.bitrate_mbps = 0.0;
        for feed in self.feeds.values_mut() {
            // Textures created by the removed device cannot be reused on another device.
            feed.reset();
            feed.cpu = false;
            feed.last_kf_request = None;
        }
        // Drop the old DirectComposition target before binding the same HWND again.
        desktop.renderer = None;
        let size = desktop.video_window.inner_size();
        match D3dRenderer::new(desktop.video_hwnd, size.width, size.height) {
            Ok(renderer) => {
                desktop.renderer = Some(renderer);
                self.graphics_retry_at = None;
            }
            Err(error) => {
                tracing::warn!(%error, "graphics device unavailable, retrying");
                self.graphics_retry_at = Some(Instant::now() + Duration::from_secs(1));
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
        let self_tex = if self.preview_visible.load(Ordering::Acquire) {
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
        let mut tiles: Vec<(TileRect, &ID3D11Texture2D)> = Vec::new();
        for dom in &self.tile_rects {
            let rect = TileRect {
                x: dom.x * sx,
                y: dom.y * sy,
                width: dom.width * sx,
                height: dom.height * sy,
            };
            if dom.peer_id == "__self__" {
                if let Some(tex) = self_tex.as_ref() {
                    tiles.push((rect, tex));
                }
            } else if let Some(feed) = self.feeds.get(&PeerId(dom.peer_id.clone())) {
                if let Some(frame) = feed.frame.as_ref() {
                    debug_assert!(feed.awaiting_keyframe
                        || (frame.width, frame.height) == (feed.preset.width(), feed.preset.height()));
                    tiles.push((rect, &frame.texture));
                }
            }
        }
        renderer.render_video_tiles(&tiles, scale)
    }

    fn pump(&mut self, events: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_tick {
            let in_room = matches!(self.room, RoomState::Active(_));
            self.next_tick = now + if in_room { HOTKEY_INTERVAL } else { LOBBY_INTERVAL };
            if in_room && f9_pressed(key_state(VK_F9.0), &mut self.f9_down) {
                self.set_sharing(!self.live);
            }
            if in_room && f9_pressed(key_state(VK_F10.0), &mut self.f10_down) {
                self.pip_mode = !self.pip_mode;
                if let Some(d) = &mut self.desktop {
                    d.set_pip(self.pip_mode);
                }
                self.mark_ui_dirty();
            }
            if let Some(d) = &self.desktop {
                self.minimize(d.video_window.is_minimized().unwrap_or(false));
            }
            if self.graphics_retry_at.is_some_and(|deadline| now >= deadline) {
                self.recover_graphics();
            }
            self.workers();
            if self.copied_until.is_some_and(|end| now >= end) {
                self.copied_until = None;
                self.copied = false;
                self.mark_ui_dirty();
            }
            if let Some(capture) = &self.capture {
                let elapsed = now.duration_since(self.last_bitrate_at).as_secs_f32();
                if elapsed >= 1.0 {
                    let bytes = capture.take_bytes_sent();
                    self.bitrate_mbps = (bytes as f32 * 8.0) / (elapsed * 1_000_000.0);
                    self.last_bitrate_at = now;
                }
            }
            if self.save_at.is_none() && self.config.save_error().is_none() && self.config != self.saved {
                self.save_at = Some(now + Duration::from_millis(450));
            }
            if self.save_at.is_some_and(|end| now >= end) {
                self.save();
            }
        }

        self.flush_controls();
        let video_changed = self.poll_video(now);
        let in_room = matches!(self.room, RoomState::Active(_));
        self.push_ui_state();
        if self.ui_ready
            && in_room
            && !self.minimized
            && now.duration_since(self.last_telemetry_push) >= TELEMETRY_PUSH
        {
            self.push_telemetry();
            self.last_telemetry_push = now;
        }
        if video_changed {
            self.redraw_video();
        }
        let mut wake = self.next_tick;
        if let Some(d) = &mut self.desktop {
            if !d.shown && now >= d.show_deadline {
                d.reveal();
            }
            if !d.shown {
                wake = wake.min(d.show_deadline);
            }
        }
        if self.has_active_video_work(now) {
            wake = wake.min(now + VIDEO_INTERVAL);
        }
        events.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

fn apply_gain(mixer: &SquadAudioMixer, peer: &RemotePeer) {
    mixer.set_peer_gain(&peer.id, peer.audio_muted_by_me, peer.audio_volume);
}

impl ApplicationHandler<AppWake> for App {
    fn user_event(&mut self, events: &ActiveEventLoop, event: AppWake) {
        match event {
            AppWake::PreviewFrame => {
                self.preview_wake_queued.store(false, Ordering::Release);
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
                d.resize_webview(size.width, size.height);
                d.sync_video_to_ui();
                if let Err(err) = d.resize_video(size, &mut self.config, self.pip_mode) {
                    self.graphics_error(events, err);
                }
            }
            (true, WindowEvent::Moved(_)) if !self.minimized => d.sync_ui_to_video(),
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
                    }
                    d.sync_ui_to_video();
                    if let Err(err) = d.resize_video(size, &mut self.config, self.pip_mode) {
                        self.minimize(false);
                        self.graphics_error(events, err);
                        return;
                    }
                }
                self.minimize(minimized);
            }
            (true, WindowEvent::Focused(true)) if d.shown && !self.minimized => {
                d.ui_window.focus_window();
            }
            (true, WindowEvent::RedrawRequested) if !self.minimized => {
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
        self.save();
        self.capture = None;
        self.audio = None;
        self.mixer = None;
        let _ = self.tx.try_send(NetCommand::LeaveRoom);
    }
}

fn main() -> Result<()> {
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
    fn smart_share_requires_exactly_one_allowlisted_window() {
        let target = |hwnd, exe_name: &str, is_game_priority| CaptureTarget {
            hwnd,
            pid: 1,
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
    fn f9_accepts_short_taps_and_ignores_repeats_until_release() {
        let mut down = true;
        assert!(!f9_pressed(i16::MIN | 1, &mut down));
        assert!(!f9_pressed(0, &mut down));
        assert!(f9_pressed(1, &mut down));
        assert!(f9_pressed(i16::MIN, &mut down));
        assert!(!f9_pressed(i16::MIN | 1, &mut down));
        assert!(!f9_pressed(0, &mut down));
        assert!(f9_pressed(i16::MIN | 1, &mut down));
    }

    #[test]
    fn frame_count_expires_without_changing_the_negotiated_preset() {
        let mut feed = Feed::new(StreamPreset::P1440Fps60);
        let start = Instant::now();
        feed.delivered
            .extend([start, start + Duration::from_millis(500)]);
        assert_eq!(feed.delivered_fps(start + Duration::from_millis(999)), 2.0);
        assert_eq!(feed.delivered_fps(start + Duration::from_secs(1)), 1.0);
        feed.reset();
        assert_eq!(feed.delivered_fps(start + Duration::from_secs(1)), 0.0);
        assert_eq!(feed.preset, StreamPreset::P1440Fps60);
    }

    #[test]
    fn waiting_feed_limits_requests_across_decoder_resets() {
        let mut feed = Feed::new(StreamPreset::P1080Fps60);
        let now = Instant::now();
        assert!(feed.request_due(now));
        feed.last_kf_request = Some(now);
        feed.reset();
        assert!(!feed.request_due(now + Duration::from_millis(749)));
        assert!(feed.request_due(now + Duration::from_millis(750)));
    }

    #[test]
    fn web_ipc_actions_deserialize_cleanly() {
        let cases = [
            (r#"{"type":"ready"}"#, WebAction::Ready),
            (r#"{"type":"dragWindow"}"#, WebAction::DragWindow),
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
            (r#"{"type":"toggleSelfPreview"}"#, WebAction::ToggleSelfPreview),
            (r#"{"type":"togglePip","enabled":true}"#, WebAction::TogglePip { enabled: true }),
            (r#"{"type":"setPipOpacity","opacity":75}"#, WebAction::SetPipOpacity { opacity: 75 }),
            (r#"{"type":"refreshWindows"}"#, WebAction::RefreshWindows),
            (r#"{"type":"cancelPendingShare"}"#, WebAction::CancelPendingShare),
            (r#"{"type":"selectWindow","hwnd":42}"#, WebAction::SelectWindow { hwnd: 42 }),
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
                r#"{"type":"ping","peerId":"p1","nx":0.42,"ny":0.68}"#,
                WebAction::Ping { peer_id: "p1".into(), nx: 0.42, ny: 0.68 },
            ),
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
    fn viewport_uses_physical_pixels_and_tolerates_rounding() {
        let current = (1920, 1080);
        assert!(viewport_matches((0, 0), current));
        assert!(viewport_matches((1916, 1084), current));
        assert!(!viewport_matches((1915, 1080), current));
        assert!(!viewport_matches((1920, 1085), current));
    }

    #[test]
    fn recovery_requests_an_immediate_idr_then_rate_limits_retries() {
        let mut feed = Feed::new(StreamPreset::P720Fps30);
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
        };
        let patch = UiStatePatch {
            self_id: "me".into(),
            is_maximized: true,
            select_source_request: 7,
            mode: "room",
            squad_name: "team".into(),
            nickname: "player".into(),
            error: String::new(),
            live: true,
            preset: StreamPreset::P720Fps30,
            bitrate_mbps: "2.5".into(),
            game_audio: true,
            self_preview: false,
            copied: false,
            focused_peer_id: None,
            pip_mode: false,
            pip_opacity: 95,
            selected_window_id: 42,
            saved_squads: vec![UiSavedSquad {
                id: "s".into(), name: "team".into(), role: "방장",
                members_online: 0, last_used: "now".into(), live: false,
            }],
            windows: vec![UiWindow {
                id: 42, title: "game".into(), exe: "x.exe".into(), game: true,
            }],
            peers: vec![UiPeer {
                telemetry: telemetry(), name: "a".into(), volume: 80,
                muted: false, paused: false, video_live: true,
            }],
        };
        assert_eq!(to_value(patch).unwrap(), json!({
            "selfId":"me", "isMaximized":true, "selectSourceRequest":7, "mode":"room",
            "squadName":"team", "nickname":"player", "error":"", "live":true,
            "preset":"P720Fps30", "bitrateMbps":"2.5", "gameAudio":true,
            "selfPreview":false, "copied":false, "focusedPeerId":null, "pipMode":false,
            "pipOpacity":95, "selectedWindowId":42,
            "savedSquads":[{"id":"s","name":"team","role":"방장","membersOnline":0,
                "lastUsed":"now","live":false}],
            "windows":[{"id":42,"title":"game","exe":"x.exe","game":true}],
            "peers":[{"id":"p1","rtt":28,"fps":30,"res":"720p","ready":true,"name":"a",
                "volume":80,"muted":false,"paused":false,"videoLive":true}]
        }));
        let stats = UiTelemetryPatch { bitrate_mbps: "2.5".into(), peers: vec![telemetry()] };
        assert_eq!(to_value(stats).unwrap(), json!({
            "bitrateMbps":"2.5","peers":[{"id":"p1","rtt":28,"fps":30,"res":"720p","ready":true}]
        }));
        let url = "data:image/png;base64,AA==";
        let thumbs = HashMap::from([(42_isize, url.to_owned())]);
        assert_eq!(to_value(thumbs).unwrap(), json!({"42":url}));
        let ping = UiPingEvent { peer_id: "me".into(), nx: 0.25, ny: 0.5, author: "a".into() };
        assert_eq!(to_value(ping).unwrap(), json!({"peerId":"me","nx":0.25,"ny":0.5,"author":"a"}));
    }
}

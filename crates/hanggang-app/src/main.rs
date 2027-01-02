#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(non_snake_case)] // CI publishes the binary crate as HangGangView.exe.

mod audio_io;
mod config;
mod renderer;
mod video_codec;
mod windows_capture;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use hanggang_core::{
    domain::{ActiveRoom, LayoutMode, PeerId, RemotePeer, RoomState, StreamPreset, TileRect},
    network::{spawn_network, NetCommand, NetEvent},
    protocol::{RoomTicket, VideoFramePacket},
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HWND},
    Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D},
    System::{
        Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
        WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    },
    UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F10, VK_F9},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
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
use video_codec::{DecodedFrame, MediaFoundation, VideoDecoder, VideoEncoder};
use windows_capture::{
    capture_window_thumbnail, enumerate_windows, is_auto_share_game_exe, valid_target,
    CaptureTarget, WgcCapturer,
};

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

fn copy_to_clipboard(text: &str) -> bool {
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let bytes = utf16.len() * std::mem::size_of::<u16>();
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
        if OpenClipboard(HWND::default()).is_err() {
            let _ = GlobalFree(hmem);
            return false;
        }
        let _ = EmptyClipboard();
        let ok = SetClipboardData(13, HANDLE(hmem.0)).is_ok();
        let _ = CloseClipboard();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        ok
    }
}

struct CaptureWorker {
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    encoding: Arc<AtomicBool>,
    bytes_sent: Arc<AtomicU64>,
    preview: Arc<Mutex<Option<ID3D11Texture2D>>>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl CaptureWorker {
    fn start(
        renderer: &D3dRenderer,
        target: CaptureTarget,
        preset: StreamPreset,
        tx: mpsc::Sender<NetCommand>,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let keyframe = Arc::new(AtomicBool::new(true));
        let encoding = Arc::new(AtomicBool::new(false));
        let bytes_sent = Arc::new(AtomicU64::new(0));
        let preview = Arc::new(Mutex::new(None));
        let pump = CapturePump {
            stop: stop.clone(),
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
        let thread = thread::Builder::new().name("wgc-h264".into()).spawn(move || {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
            let result = pump.run();
            unsafe { RoUninitialize() };
            result
        })?;
        Ok(Self {
            stop,
            keyframe,
            encoding,
            bytes_sent,
            preview,
            thread: Some(thread),
        })
    }

    fn finished(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn preview_texture(&self) -> Option<ID3D11Texture2D> {
        self.preview.lock().ok().and_then(|g| g.clone())
    }

    fn take_bytes_sent(&self) -> u64 {
        self.bytes_sent.swap(0, Ordering::Relaxed)
    }

    fn join(&mut self) -> Result<()> {
        if let Some(handle) = self.thread.take() {
            self.stop.store(true, Ordering::Release);
            handle.thread().unpark();
            handle.join().map_err(|_| anyhow::anyhow!("캡처 스레드 오류"))??;
        }
        Ok(())
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        let _ = self.join();
    }
}

struct CapturePump {
    stop: Arc<AtomicBool>,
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
    fn run(&self) -> Result<()> {
        ensure!(valid_target(&self.target), "선택한 창이 닫혔습니다");
        let mut capture = WgcCapturer::new(&self.device, &self.context, self.target.hwnd)?;
        let mut encoder = VideoEncoder::new(&self.device, &self.context, self.preset, false)?;
        let mut cpu = false;
        let interval = Duration::from_secs_f64(1.0 / f64::from(self.preset.fps()));
        let start = Instant::now();
        let mut deadline = start;
        let mut last = None;
        while !self.stop.load(Ordering::Acquire) {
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
                deadline = (deadline + interval).max(now);
                if self.keyframe.swap(false, Ordering::AcqRel) {
                    encoder.request_keyframe();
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
                    if let Some(tex) = encoder.preview_texture() {
                        if let Ok(mut guard) = self.preview.try_lock() {
                            *guard = Some(tex);
                        }
                    }
                    res
                } else {
                    encoder.poll()
                }
            };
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
                Err(error) if !cpu => {
                    tracing::warn!(%error, "retrying with CPU H.264 encoder");
                    cpu = true;
                    encoder = VideoEncoder::new(&self.device, &self.context, self.preset, true)?;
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

struct Feed {
    decoder: Option<VideoDecoder>,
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

    fn reset(&mut self) {
        self.decoder = None;
        self.frame = None;
        self.last_packet = None;
        self.delivered.clear();
        self.updated = false;
    }

    fn request_due(&self, now: Instant) -> bool {
        self.frame.is_none()
            && self
                .last_kf_request
                .is_none_or(|last| now.duration_since(last) >= KEYFRAME_RETRY)
    }

    fn receive(&mut self, renderer: &D3dRenderer, packet: &VideoFramePacket, cpu: bool) -> Result<()> {
        if self.preset.width() != u32::from(packet.width)
            || self.preset.height() != u32::from(packet.height)
        {
            return Ok(());
        }
        self.last_packet = Some(Instant::now());
        let decoder = match self.decoder {
            Some(ref mut decoder) => decoder,
            None if !packet.is_keyframe() => return Ok(()),
            None => self.decoder.insert(VideoDecoder::new(
                renderer.device(),
                renderer.context(),
                self.preset,
                cpu,
            )?),
        };
        if decoder.has_gap(packet) {
            self.reset();
            return Ok(());
        }
        let frame = decoder.decode(packet)?;
        self.accept(frame);
        Ok(())
    }

    fn poll(&mut self) -> Result<()> {
        if let Some(decoder) = &mut self.decoder {
            let frame = decoder.poll()?;
            self.accept(frame);
        }
        Ok(())
    }

    fn recover(&mut self, error: anyhow::Error) {
        tracing::warn!(%error, "recovering remote video with software decoding");
        self.reset();
    }
}

#[derive(Debug, Deserialize)]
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
    SelectWindow { hwnd: isize },
    SetQuality { preset: StreamPreset },
    #[serde(rename_all = "camelCase")]
    ToggleFocus { peer_id: String },
    #[serde(rename_all = "camelCase")]
    Pause { peer_id: String },
    #[serde(rename_all = "camelCase")]
    Mute { peer_id: String },
    #[serde(rename_all = "camelCase")]
    Gain { peer_id: String, gain: f32 },
    #[serde(rename_all = "camelCase")]
    Ping { peer_id: String, nx: f32, ny: f32 },
    TileRects { rects: Vec<DomTileRect> },
    DismissError,
}

#[derive(Clone, Debug, Deserialize)]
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
    thumb: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiPeer {
    id: String,
    name: String,
    rtt: u32,
    fps: u32,
    res: String,
    volume: u32,
    muted: bool,
    paused: bool,
    video_live: bool,
    ready: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UiPingEvent {
    peer_id: String,
    nx: f32,
    ny: f32,
    author: String,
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
        .body(Cow::Borrowed(body))
        .unwrap_or_else(|_| Response::new(Cow::Borrowed(b"")))
}

struct Desktop {
    renderer: D3dRenderer,
    window: Window,
    webview: WebView,
    hwnd: isize,
    normal_bounds: Option<(PhysicalPosition<i32>, PhysicalSize<u32>)>,
}

impl Desktop {
    fn new(events: &ActiveEventLoop, config: &Config, proxy: EventLoopProxy<AppWake>) -> Result<Self> {
        let size = LogicalSize::new(config.window_width.max(660), config.window_height.max(440));
        let attributes = WindowAttributes::default()
            .with_title("HangGangView")
            .with_decorations(false)
            .with_theme(Some(winit::window::Theme::Dark))
            .with_min_inner_size(LogicalSize::new(660, 440))
            .with_inner_size(size);
        let window = events.create_window(attributes)?;
        let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
            bail!("expected a Win32 window")
        };
        let hwnd = handle.hwnd.get();
        let phys = window.inner_size();
        let renderer = D3dRenderer::new(hwnd, phys.width, phys.height)?;

        let webview = WebViewBuilder::new()
            .with_transparent(true)
            .with_bounds(WryRect {
                position: WryPos::new(0, 0).into(),
                size: WrySize::new(phys.width.max(1), phys.height.max(1)).into(),
            })
            .with_custom_protocol("hgv".into(), |_id, req| serve_asset(req.uri().path()))
            .with_ipc_handler(move |req| {
                let _ = proxy.send_event(AppWake::Ipc(req.body().clone()));
            })
            .with_url("hgv://localhost/index.html")
            .build_as_child(&window)?;

        window.request_redraw();
        Ok(Self {
            renderer,
            window,
            webview,
            hwnd,
            normal_bounds: None,
        })
    }

    fn resize_webview(&self, width: u32, height: u32) {
        let _ = self.webview.set_bounds(WryRect {
            position: WryPos::new(0, 0).into(),
            size: WrySize::new(width.max(1), height.max(1)).into(),
        });
    }

    fn eval_js(&self, script: &str) {
        let _ = self.webview.evaluate_script(script);
    }

    fn set_pip(&mut self, enabled: bool) {
        if enabled {
            if self.normal_bounds.is_none() {
                if let Ok(pos) = self.window.outer_position() {
                    self.normal_bounds = Some((pos, self.window.inner_size()));
                }
            }
            self.window.set_maximized(false);
            self.window.set_min_inner_size(Some(LogicalSize::new(320, 180)));
            let _ = self.window.request_inner_size(LogicalSize::new(440, 248));
            self.window.set_window_level(WindowLevel::AlwaysOnTop);
        } else {
            self.window.set_window_level(WindowLevel::Normal);
            self.window.set_min_inner_size(Some(LogicalSize::new(660, 440)));
            if let Some((pos, size)) = self.normal_bounds.take() {
                let _ = self.window.request_inner_size(size);
                self.window.set_outer_position(pos);
            }
        }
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
    Network,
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
    ready_video_peers: HashSet<PeerId>,
    windows: Vec<CaptureTarget>,
    thumbs: HashMap<isize, String>,
    selected: Option<CaptureTarget>,
    tile_rects: Vec<DomTileRect>,
    tx: mpsc::Sender<NetCommand>,
    inbox: NetworkInbox,
    proxy: EventLoopProxy<AppWake>,
    controls: VecDeque<NetCommand>,
    receivers: usize,
    capture: Option<CaptureWorker>,
    audio: Option<GameAudioCapturer>,
    mixer: Option<SquadAudioMixer>,
    feeds: HashMap<PeerId, Feed>,
    sw_decode_peers: HashSet<PeerId>,
    peer_prefs: HashMap<PeerId, PeerPrefs>,
    desktop: Option<Desktop>,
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
        let now = Instant::now();
        Self {
            config: saved.clone(),
            saved,
            save_at: None,
            room: RoomState::Lobby,
            pending_squad_id: None,
            pending_room_secret: None,
            last_error: None,
            live: false,
            audio_failed: false,
            copied: false,
            pip_mode: false,
            ready_video_peers: HashSet::new(),
            windows: Vec::new(),
            thumbs: HashMap::new(),
            selected: None,
            tile_rects: Vec::new(),
            tx,
            inbox,
            proxy,
            controls: VecDeque::new(),
            receivers: 0,
            capture: None,
            audio: None,
            mixer: None,
            feeds: HashMap::new(),
            sw_decode_peers: HashSet::new(),
            peer_prefs: HashMap::new(),
            desktop: None,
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
                desktop.window.request_redraw();
            }
        }
    }

    fn save(&mut self) {
        if self.saved != self.config {
            match self.config.save() {
                Ok(()) => self.saved = self.config.clone(),
                Err(error) => tracing::warn!(%error, "config save failed"),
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

    fn metadata(&mut self) {
        let preset = self.config.preset;
        self.control(NetCommand::UpdateLocalStreamMeta {
            video_live: self.live,
            audio_live: self.audio.is_some(),
            width: preset.width(),
            height: preset.height(),
            fps: preset.fps(),
        });
    }

    fn stop(&mut self) {
        self.live = false;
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
        if !need_capture {
            self.capture = None;
        } else if self.capture.is_none() {
            let renderer = &self.desktop.as_ref().context("window unavailable")?.renderer;
            self.capture = Some(CaptureWorker::start(
                renderer,
                target.clone(),
                self.config.preset,
                self.tx.clone(),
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
        if let Err(err) = self.sync_share() {
            self.stop();
            self.last_error = Some(err.to_string());
        }
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn set_sharing(&mut self, start: bool) {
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
            self.refresh_windows(true);
            self.last_error = Some("공유할 게임 창을 선택하세요".into());
            self.mark_ui_dirty();
        }
    }

    fn select_window(&mut self, hwnd: isize) {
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
        self.last_error = None;
        self.share_changed();
    }

    fn refresh_windows(&mut self, with_thumbs: bool) {
        let Some(d) = &self.desktop else { return };
        self.windows = enumerate_windows(d.hwnd);
        if with_thumbs {
            self.thumbs.clear();
            for w in self.windows.iter().take(8) {
                if let Some(data_url) = capture_window_thumbnail(w.hwnd) {
                    self.thumbs.insert(w.hwnd, data_url);
                }
            }
        }
        self.mark_ui_dirty();
    }

    fn leave(&mut self) {
        self.capture = None;
        self.audio = None;
        self.mixer = None;
        self.reset_peers();
        self.receivers = 0;
        self.controls.clear();
        self.tile_rects.clear();
        self.live = false;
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
        if let Some(d) = &mut self.desktop {
            d.renderer.release_tiles();
        }
        let _ = self.tx.try_send(NetCommand::LeaveRoom);
        (self.tx, self.inbox) = NetworkInbox::spawn(&self.proxy);
        self.room = RoomState::Lobby;
        self.mark_ui_dirty();
        self.redraw_video();
    }

    fn reset_peers(&mut self) {
        self.feeds.clear();
        self.ready_video_peers.clear();
        self.sw_decode_peers.clear();
        self.peer_prefs.clear();
    }

    fn pause_peer_net(&mut self, id: &PeerId, paused: bool) {
        self.control(NetCommand::SetPeerVideoPaused { peer_id: id.clone(), paused });
        self.ready_video_peers.remove(id);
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
        if minimized {
            self.ready_video_peers.clear();
            if let Some(d) = &mut self.desktop {
                d.renderer.release_tiles();
            }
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
        self.mark_ui_dirty();
    }

    fn start_host(&mut self, squad_name: String, squad_id: Option<String>, fixed_secret: Option<[u8; 16]>) {
        let nickname = self.config.nickname.trim().to_owned();
        if nickname.is_empty() {
            self.last_error = Some("닉네임을 입력하세요".into());
            self.mark_ui_dirty();
            return;
        }
        self.config.nickname = nickname.clone();
        let secret_key = self.config.ensure_host_key();
        let room_secret = fixed_secret.unwrap_or_else(|| {
            let mut s = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut s);
            s
        });
        self.pending_squad_id = squad_id.or_else(|| Some(format!("sq-{}", now_unix())));
        self.pending_room_secret = Some(room_secret);
        self.last_error = None;
        self.room = RoomState::Connecting;
        self.control(NetCommand::HostRoom {
            nickname,
            squad_name,
            secret_key: Some(secret_key),
            room_secret: Some(room_secret),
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
            if copy_to_clipboard(&room.ticket) {
                self.copied = true;
                self.copied_until = Some(Instant::now() + duration);
                self.mark_ui_dirty();
            }
        }
    }

    fn enter_room(&mut self, self_id: PeerId, ticket: String, squad_name: String, is_host: bool) {
        self.reset_peers();
        self.f9_down = key_state(VK_F9.0) < 0;
        self.f10_down = key_state(VK_F10.0) < 0;
        self.next_tick = Instant::now() + HOTKEY_INTERVAL;
        let saved_id = self
            .pending_squad_id
            .take()
            .unwrap_or_else(|| format!("sq-{}", now_unix()));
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
            tracing::debug!(raw, "ignored unknown IPC message");
            return;
        };
        match action {
            WebAction::Ready => {
                self.ui_ready = true;
                self.mark_ui_dirty();
            }
            WebAction::DragWindow => {
                if let Some(d) = &self.desktop {
                    let _ = d.window.drag_window();
                }
            }
            WebAction::DragResize { dir } => {
                if let (Some(d), Some(edge)) = (&self.desktop, parse_resize_dir(&dir)) {
                    let _ = d.window.drag_resize_window(edge);
                }
            }
            WebAction::Minimize => {
                if let Some(d) = &self.desktop {
                    d.window.set_minimized(true);
                }
            }
            WebAction::Maximize => {
                if let Some(d) = &self.desktop {
                    d.window.set_maximized(!d.window.is_maximized());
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
                self.pip_mode = enabled;
                if let Some(d) = &mut self.desktop {
                    d.set_pip(enabled);
                }
                self.mark_ui_dirty();
            }
            WebAction::SetPipOpacity { opacity } => {
                self.config.pip_opacity = opacity.clamp(45, 100);
            }
            WebAction::RefreshWindows => self.refresh_windows(true),
            WebAction::SelectWindow { hwnd } => self.select_window(hwnd),
            WebAction::SetQuality { preset } => {
                if preset != self.config.preset {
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
            WebAction::TileRects { rects } => {
                self.tile_rects = rects;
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

    fn push_ui_state(&mut self) {
        if !self.ui_ready {
            return;
        }
        let Some(desktop) = &self.desktop else { return };
        let (mode, squad_name, focused_peer_id, peers) = match &self.room {
            RoomState::Lobby => ("lobby", String::new(), None, Vec::new()),
            RoomState::Connecting => ("connecting", String::new(), None, Vec::new()),
            RoomState::Active(room) => {
                let focused = match &room.layout {
                    LayoutMode::Focused(id) => Some(id.0.clone()),
                    LayoutMode::AutoGrid => None,
                };
                let peers = room
                    .peers
                    .iter()
                    .map(|p| UiPeer {
                        id: p.id.0.clone(),
                        name: p.name.clone(),
                        rtt: p.rtt_ms,
                        fps: p.fps.round() as u32,
                        res: if p.height > 0 { format!("{}p", p.height) } else { String::new() },
                        volume: (p.audio_volume * 100.0).round() as u32,
                        muted: p.audio_muted_by_me,
                        paused: p.video_paused_by_me,
                        video_live: p.video_live,
                        ready: self.ready_video_peers.contains(&p.id),
                    })
                    .collect();
                ("room", room.squad_name.clone(), focused, peers)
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
            .take(12)
            .map(|w| UiWindow {
                id: w.hwnd,
                title: w.title.clone(),
                exe: w.exe_name.clone(),
                game: w.is_game_priority,
                thumb: self.thumbs.get(&w.hwnd).cloned(),
            })
            .collect();
        let bitrate = if self.bitrate_mbps > 0.05 {
            format!("{:.1}", self.bitrate_mbps)
        } else {
            format!("{:.1}", f32::from(self.config.preset.bitrate_kbps() as u16) / 1000.0)
        };
        let patch = UiStatePatch {
            mode,
            squad_name,
            nickname: self.config.nickname.clone(),
            error: self.last_error.clone().unwrap_or_default(),
            live: self.live,
            preset: self.config.preset,
            bitrate_mbps: bitrate,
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
        self.last_telemetry_push = Instant::now();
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
                self.ready_video_peers.remove(&peer_id);
                self.sw_decode_peers.remove(&peer_id);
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
                            self.ready_video_peers.remove(&peer_id);
                            peer.fps = 0.0;
                            if let Some(preset) = preset {
                                self.feeds.insert(peer_id, Feed::new(preset));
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
                let Some(desktop) = &self.desktop else { return };
                let cpu = self.sw_decode_peers.contains(&peer_id);
                if let Err(error) = feed.receive(&desktop.renderer, &frame, cpu) {
                    feed.recover(error);
                    self.sw_decode_peers.insert(peer_id);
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
        if self.capture.as_ref().is_some_and(CaptureWorker::finished) {
            if let Some(mut capture) = self.capture.take() {
                if let Err(err) = capture.join() {
                    self.last_error = Some(err.to_string());
                }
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
        self.capture
            .as_ref()
            .is_some_and(|worker| worker.encoding.load(Ordering::Relaxed))
            || self.feeds.values().any(|feed| {
                feed.last_packet
                    .is_some_and(|t| now.duration_since(t) < VIDEO_ACTIVITY)
            })
    }

    fn poll_video(&mut self, now: Instant) -> bool {
        let RoomState::Active(room) = &mut self.room else {
            return false;
        };
        if self.minimized {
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
            if let Err(error) = feed.poll() {
                feed.recover(error);
                self.sw_decode_peers.insert(id.clone());
            }
            let updated = std::mem::take(&mut feed.updated);
            let lost = feed.frame.is_none() && self.ready_video_peers.remove(id);
            if updated && self.ready_video_peers.insert(id.clone()) {
                self.ui_dirty = true;
            }
            let fps = feed.delivered_fps(now);
            peer.fps = fps;
            if lost {
                self.ui_dirty = true;
            }
            changed |= updated || lost;
            if self.controls.is_empty() && feed.request_due(now) {
                feed.last_kf_request = Some(now);
                let _ = self.tx.try_send(NetCommand::RequestKeyframe { peer_id: id.clone() });
            }
        }
        if self.live && self.config.self_preview && self.capture.is_some() {
            changed = true;
        }
        changed
    }

    fn draw_video(&mut self) -> Result<()> {
        let Some(desktop) = &mut self.desktop else {
            return Ok(());
        };
        let scale = desktop.window.scale_factor() as f32;
        let self_tex = if self.live && self.config.self_preview {
            self.capture.as_ref().and_then(CaptureWorker::preview_texture)
        } else {
            None
        };
        let mut tiles: Vec<(TileRect, &ID3D11Texture2D)> = Vec::new();
        for dom in &self.tile_rects {
            let rect = TileRect {
                x: dom.x,
                y: dom.y,
                width: dom.width,
                height: dom.height,
            };
            if dom.peer_id == "__self__" {
                if let Some(tex) = self_tex.as_ref() {
                    tiles.push((rect, tex));
                }
            } else if let Some(feed) = self.feeds.get(&PeerId(dom.peer_id.clone())) {
                if let Some(frame) = feed.frame.as_ref() {
                    debug_assert_eq!(
                        (frame.width, frame.height),
                        (feed.preset.width(), feed.preset.height())
                    );
                    tiles.push((rect, &frame.texture));
                }
            }
        }
        desktop.renderer.render_video_tiles(&tiles, scale)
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
                self.minimize(d.window.is_minimized().unwrap_or(false));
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
            if self.config != self.saved && self.save_at.is_none() {
                self.save_at = Some(now + Duration::from_millis(450));
            }
            if self.save_at.is_some_and(|end| now >= end) {
                self.save();
            }
        }

        self.flush_controls();
        let video_changed = self.poll_video(now);
        let in_room = matches!(self.room, RoomState::Active(_));
        if self.ui_dirty
            || (in_room
                && !self.minimized
                && now.duration_since(self.last_telemetry_push) >= TELEMETRY_PUSH)
        {
            self.push_ui_state();
        }
        if video_changed {
            self.redraw_video();
        }
        let mut wake = self.next_tick;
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
            AppWake::Network => {
                self.inbox.wake_queued.store(false, Ordering::Release);
                for _ in 0..self.inbox.rx.len() {
                    let Ok(ev) = self.inbox.rx.try_recv() else {
                        break;
                    };
                    self.network(ev);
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
        if id != d.window.id() {
            return;
        }
        match event {
            WindowEvent::CloseRequested => events.exit(),
            WindowEvent::Resized(size) => {
                let minimized = d.window.is_minimized().unwrap_or(false)
                    || size.width == 0
                    || size.height == 0;
                if !minimized {
                    if let Err(err) = d.renderer.resize(size.width, size.height) {
                        self.fail(events, err);
                        return;
                    }
                    d.resize_webview(size.width, size.height);
                    if !d.window.is_maximized() && !self.pip_mode {
                        let logical = size.to_logical::<u32>(d.window.scale_factor());
                        self.config.window_width = logical.width;
                        self.config.window_height = logical.height;
                    }
                    d.window.request_redraw();
                }
                self.minimize(minimized);
            }
            WindowEvent::RedrawRequested if !self.minimized => {
                if let Err(err) = self.draw_video() {
                    self.fail(events, err);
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
    tracing_subscriber::fmt().with_target(false).init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let result = run();
    unsafe { CoUninitialize() };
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
        let ping: WebAction =
            serde_json::from_str(r#"{"type":"ping","peerId":"p1","nx":0.42,"ny":0.68}"#).unwrap();
        assert!(matches!(ping, WebAction::Ping { peer_id, .. } if peer_id == "p1"));
        let quality: WebAction =
            serde_json::from_str(r#"{"type":"setQuality","preset":"P1440Fps60"}"#).unwrap();
        assert!(matches!(quality, WebAction::SetQuality { preset: StreamPreset::P1440Fps60 }));
        let rects: WebAction = serde_json::from_str(
            r#"{"type":"tileRects","rects":[{"peerId":"p1","x":10.0,"y":50.0,"width":640.0,"height":360.0}]}"#,
        )
        .unwrap();
        assert!(matches!(rects, WebAction::TileRects { rects } if rects.len() == 1));
    }
}

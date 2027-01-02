#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(non_snake_case)] // CI publishes the binary crate as HangGangView.exe.

mod audio_io;
mod config;
mod renderer;
mod ui;
mod video_codec;
mod windows_capture;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use egui::ViewportId;
use hanggang_core::{
    domain::{ActiveRoom, LayoutMode, PeerId, RemotePeer, RoomState, StreamPreset},
    network::{spawn_network, NetCommand, NetEvent},
    protocol::VideoFramePacket,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::sync::mpsc;
use windows::Win32::{
    System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
    Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext},
    System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F9},
};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{ResizeDirection, Window, WindowAttributes, WindowId},
};

use audio_io::{GameAudioCapturer, SquadAudioMixer};
use config::Config;
use renderer::D3dRenderer;
use ui::{DockMode, UiAction, View};
use video_codec::{DecodedFrame, MediaFoundation, VideoDecoder, VideoEncoder};
use windows_capture::{enumerate_windows, is_auto_share_game_exe, valid_target, CaptureTarget, WgcCapturer};

const KEYFRAME_RETRY: Duration = Duration::from_millis(750);
const HOTKEY_INTERVAL: Duration = Duration::from_millis(25);
const LOBBY_INTERVAL: Duration = Duration::from_millis(250);
const VIDEO_INTERVAL: Duration = Duration::from_millis(5);
const VIDEO_ACTIVITY: Duration = Duration::from_millis(250);

struct CaptureWorker {
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    encoding: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl CaptureWorker {
    fn start(renderer: &D3dRenderer, target: CaptureTarget, preset: StreamPreset,
             tx: mpsc::Sender<NetCommand>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let keyframe = Arc::new(AtomicBool::new(true));
        let encoding = Arc::new(AtomicBool::new(false));
        let pump = CapturePump {
            stop: stop.clone(), keyframe: keyframe.clone(), encoding: encoding.clone(),
            target, preset, tx,
            device: renderer.device().clone(), context: renderer.context().clone(),
        };
        let thread = thread::Builder::new().name("wgc-h264".into()).spawn(move || {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
            let result = pump.run();
            unsafe { RoUninitialize() };
            result
        })?;
        Ok(Self { stop, keyframe, encoding, thread: Some(thread) })
    }

    fn finished(&self) -> bool {
        self.thread.as_ref().is_some_and(JoinHandle::is_finished)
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
        let interval = Duration::from_secs_f64(1. / f64::from(self.preset.fps()));
        let start = Instant::now();
        let mut deadline = start;
        let mut last = None;
        while !self.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            let result = if now < deadline {
                // A completed async access unit can go onto the wire well
                // before the next capture tick, especially at 30 fps.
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
                // A capture session can stay open on a static window indefinitely.
                let input = last.as_ref().filter(|_| fresh || encoder.needs_keyframe());
                self.encoding.store(input.is_some() || encoder.output_pending(), Ordering::Relaxed);
                if let Some(frame) = input {
                    let stamp = start.elapsed().as_micros() as u64;
                    encoder.encode(&frame.texture, frame.width, frame.height, stamp)
                } else {
                    encoder.poll()
                }
            };
            match result {
                Ok(Some(packet)) => {
                    if self.tx.try_send(NetCommand::SendVideoFrame(packet)).is_err() {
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
            decoder: None, frame: None, preset, last_kf_request: None, last_packet: None,
            delivered: VecDeque::new(), updated: false,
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
        while self.delivered.front().is_some_and(|&t| now.duration_since(t) >= Duration::from_secs(1)) {
            self.delivered.pop_front();
        }
        self.delivered.len() as f32
    }

    fn reset(&mut self) {
        // Preserve the retry deadline even when consecutive IDRs fail.
        self.decoder = None;
        self.frame = None;
        self.last_packet = None;
        self.delivered.clear();
        self.updated = false;
    }

    fn request_due(&self, now: Instant) -> bool {
        self.frame.is_none()
            && self.last_kf_request.is_none_or(|last| now.duration_since(last) >= KEYFRAME_RETRY)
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
                renderer.device(), renderer.context(), self.preset, cpu,
            )?),
        };
        if decoder.has_gap(packet) {
            // Packet loss requires a fresh IDR, but says nothing about GPU health.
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

fn load_fonts() -> Vec<(&'static str, Vec<u8>)> {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let font_dir = PathBuf::from(windir).join("Fonts");
    let mut fonts = vec![
        (
            "Pretendard-Regular",
            include_bytes!("../assets/fonts/Pretendard-Regular.ttf").to_vec(),
        ),
        (
            "Pretendard-Medium",
            include_bytes!("../assets/fonts/Pretendard-Medium.ttf").to_vec(),
        ),
        (
            "Pretendard-SemiBold",
            include_bytes!("../assets/fonts/Pretendard-SemiBold.ttf").to_vec(),
        ),
    ];
    for (name, file) in [("Segoe UI", "segoeui.ttf"), ("Consolas", "consola.ttf")] {
        if let Ok(data) = fs::read(font_dir.join(file)) {
            fonts.push((name, data));
        }
    }
    fonts
}

struct Desktop {
    renderer: D3dRenderer,
    input: egui_winit::State,
    window: Window,
    hwnd: isize,
    last_cursor: Option<(f64, f64)>,
    repaint: Option<Instant>,
}

impl Desktop {
    fn new(events: &ActiveEventLoop, config: &Config) -> Result<Self> {
        let size = LogicalSize::new(config.window_width.max(660), config.window_height);
        let attributes = WindowAttributes::default()
            .with_title("HangGangView").with_decorations(false)
            .with_theme(Some(winit::window::Theme::Dark))
            .with_min_inner_size(LogicalSize::new(660, 440)).with_inner_size(size);
        let window = events.create_window(attributes)?;
        let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
            bail!("expected a Win32 window")
        };
        let hwnd = handle.hwnd.get();
        let size = window.inner_size();
        let renderer = D3dRenderer::new(hwnd, size.width, size.height)?;
        let ctx = egui::Context::default();
        ui::apply_theme(&ctx, load_fonts());
        let input = egui_winit::State::new(
            ctx, ViewportId::ROOT, &window, Some(window.scale_factor() as f32),
            Some(winit::window::Theme::Dark), Some(8192),
        );
        window.request_redraw();
        Ok(Self { renderer, input, window, hwnd, last_cursor: None, repaint: None })
    }

    fn draw(&mut self, view: &mut View, feeds: &HashMap<PeerId, Feed>) -> Result<Vec<UiAction>> {
        let raw = self.input.take_egui_input(&self.window);
        let ctx = self.input.egui_ctx().clone();
        let mut output = ui::UiOutput::default();
        let frame = ctx.run(raw, |ctx| {
            output = ui::show(ctx, view);
            if let Some(edge) = self.resize_edge(view.dock_mode) {
                use ResizeDirection::*;
                ctx.set_cursor_icon(match edge {
                    North => egui::CursorIcon::ResizeNorth,
                    NorthEast => egui::CursorIcon::ResizeNorthEast,
                    East => egui::CursorIcon::ResizeEast,
                    SouthEast => egui::CursorIcon::ResizeSouthEast,
                    South => egui::CursorIcon::ResizeSouth,
                    SouthWest => egui::CursorIcon::ResizeSouthWest,
                    West => egui::CursorIcon::ResizeWest,
                    NorthWest => egui::CursorIcon::ResizeNorthWest,
                });
            }
        });
        self.input.handle_platform_output(&self.window, frame.platform_output);
        self.repaint = frame.viewport_output.get(&ViewportId::ROOT)
            .and_then(|v| Instant::now().checked_add(v.repaint_delay));
        let meshes = ctx.tessellate(frame.shapes, frame.pixels_per_point);
        let tiles: Vec<_> = output.video_tiles.iter().filter_map(|tile| {
            let feed = feeds.get(&tile.peer_id)?;
            let image = feed.frame.as_ref()?;
            debug_assert_eq!((image.width, image.height), (feed.preset.width(), feed.preset.height()));
            Some((tile.rect, &image.texture))
        }).collect();
        self.renderer.draw_video_tiles(&tiles, frame.pixels_per_point)?;
        self.window.pre_present_notify();
        self.renderer.render_egui(&meshes, frame.textures_delta, frame.pixels_per_point)?;
        Ok(output.actions)
    }

    fn resize_edge(&self, mode: DockMode) -> Option<ResizeDirection> {
        use ResizeDirection::*;
        let (x, y) = self.last_cursor?;
        if mode.is_popup() || self.window.is_maximized() {
            return None;
        }
        let size = self.window.inner_size();
        let (width, height) = (f64::from(size.width), f64::from(size.height));
        if !(0.0..width).contains(&x) || !(0.0..height).contains(&y) {
            return None;
        }
        let margin = f64::from(ui::RESIZE_MARGIN) * self.window.scale_factor();
        let left = x < margin;
        let right = x >= width - margin;
        let top = y < margin;
        let bottom = y >= height - margin;
        match (left, right, top, bottom) {
            (true, _, true, _) => Some(NorthWest),
            (true, _, _, true) => Some(SouthWest),
            (_, true, true, _) => Some(NorthEast),
            (_, true, _, true) => Some(SouthEast),
            (true, _, _, _) => Some(West),
            (_, true, _, _) => Some(East),
            (_, _, true, _) => Some(North),
            (_, _, _, true) => Some(South),
            _ => None,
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

struct AppWake;

struct NetworkInbox {
    rx: mpsc::Receiver<NetEvent>,
    wake_queued: Arc<AtomicBool>,
}

impl NetworkInbox {
    fn spawn(proxy: &EventLoopProxy<AppWake>) -> (mpsc::Sender<NetCommand>, Self) {
        let (commands, mut events) = spawn_network();
        let (tx, rx) = mpsc::channel(64);
        let inbox = Self { rx, wake_queued: Arc::new(AtomicBool::new(false)) };
        let wake_queued = inbox.wake_queued.clone();
        let proxy = proxy.clone();
        tokio::spawn(async move {
            loop {
                // Dropping the inbox must cancel even a silent, in-flight join.
                let event = tokio::select! {
                    _ = tx.closed() => break,
                    event = events.recv() => event,
                };
                let Some(event) = event else { break };
                if tx.send(event).await.is_err() {
                    break;
                }
                if !wake_queued.swap(true, Ordering::AcqRel) && proxy.send_event(AppWake).is_err() {
                    break;
                }
            }
        });
        (commands, inbox)
    }
}

fn f9_state() -> i16 {
    unsafe { GetAsyncKeyState(i32::from(VK_F9.0)) }
}

fn f9_pressed(state: i16, hotkey_down: &mut bool) -> bool {
    let pressed = !*hotkey_down && (state < 0 || (state & 1) != 0);
    *hotkey_down = state < 0;
    pressed
}

struct App {
    view: View,
    saved: Config,
    save_at: Option<Instant>,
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
    minimized: bool,
    hotkey_down: bool,
    next_tick: Instant,
    copied_until: Option<Instant>,
    fatal: Option<anyhow::Error>,
}

impl App {
    fn new(proxy: EventLoopProxy<AppWake>) -> Self {
        let (tx, inbox) = NetworkInbox::spawn(&proxy);
        let saved = Config::load();
        Self {
            view: View { config: saved.clone(), ..Default::default() },
            saved, save_at: None, tx, inbox, proxy, controls: VecDeque::new(), receivers: 0,
            capture: None, audio: None, mixer: None, feeds: HashMap::new(),
            sw_decode_peers: HashSet::new(), peer_prefs: HashMap::new(), desktop: None,
            minimized: false, hotkey_down: false, next_tick: Instant::now(), copied_until: None, fatal: None,
        }
    }

    fn redraw(&self) {
        if let Some(desktop) = &self.desktop {
            if !self.minimized {
                desktop.window.request_redraw();
            }
        }
    }

    fn save(&mut self) {
        if self.saved != self.view.config {
            match self.view.config.save() {
                Ok(()) => self.saved = self.view.config.clone(),
                Err(error) => tracing::warn!(%error, "config save failed"),
            }
        }
        self.save_at = None;
    }

    fn fail(&mut self, events: &ActiveEventLoop, error: anyhow::Error) {
        self.fatal = Some(error);
        events.exit();
    }

    // Keep reliable controls in order without blocking winit behind media.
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
                    self.view.last_error = Some("네트워크 연결이 종료되었습니다".into());
                    break;
                }
            }
        }
    }

    fn metadata(&mut self) {
        let preset = self.view.config.preset;
        self.control(NetCommand::UpdateLocalStreamMeta {
            video_live: self.view.live,
            audio_live: self.audio.is_some(),
            width: preset.width(), height: preset.height(), fps: preset.fps(),
        });
    }

    fn stop(&mut self) {
        self.view.live = false;
        self.view.audio_failed = false;
        self.capture = None;
        self.audio = None;
        self.metadata();
    }

    fn sync_share(&mut self) -> Result<()> {
        if !self.view.live {
            return Ok(());
        }
        let target = self.view.selected.as_ref().context("공유할 창을 선택하세요")?;
        ensure!(valid_target(target), "선택한 창이 닫혔습니다");
        if self.receivers == 0 {
            self.capture = None;
        } else if self.capture.is_none() {
            let renderer = &self.desktop.as_ref().context("window unavailable")?.renderer;
            self.capture = Some(CaptureWorker::start(
                renderer, target.clone(), self.view.config.preset, self.tx.clone(),
            )?);
        }
        // Video pause does not mute a peer listening while minimized.
        let listeners = matches!(&self.view.room, RoomState::Active(room) if !room.peers.is_empty());
        if !self.view.config.share_game_audio || self.view.audio_failed || !listeners {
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
            self.view.last_error = Some(err.to_string());
        }
        self.redraw();
    }

    fn toggle_share(&mut self) {
        self.set_sharing(!self.view.live);
    }

    fn set_sharing(&mut self, start: bool) {
        if self.view.live == start || !matches!(self.view.room, RoomState::Active(_)) {
            return;
        }
        self.view.last_error = None;
        if self.view.dock_mode.is_popup() {
            self.view.dock_mode = DockMode::Share;
        }
        if !start {
            self.stop();
            self.redraw();
            return;
        }
        if !self.view.selected.as_ref().is_some_and(valid_target) {
            self.refresh();
            self.view.selected = auto_share_target(&self.view.windows);
        }
        if self.view.selected.is_some() {
            self.view.live = true;
            self.share_changed();
        } else {
            self.view.dock_mode = DockMode::Source { start_after_select: true };
            self.redraw();
        }
    }

    fn select_source(&mut self, index: usize) {
        let Some(target) = self.view.windows.get(index).filter(|t| valid_target(t)) else {
            // Keep the running capture and the pending start intent intact.
            self.refresh();
            self.view.last_error = Some("선택한 창이 닫혔습니다".into());
            return;
        };
        self.capture = None;
        self.audio = None;
        self.view.audio_failed = false;
        self.view.selected = Some(target.clone());
        self.view.live = self.view.dock_mode.share_after_select(self.view.live);
        self.view.dock_mode = DockMode::Share;
        self.view.last_error = None;
        self.share_changed();
    }

    fn refresh(&mut self) {
        if let Some(d) = &self.desktop {
            self.view.windows = enumerate_windows(d.hwnd);
        }
    }

    fn leave(&mut self) {
        self.capture = None;
        self.audio = None;
        self.mixer = None;
        self.reset_peers();
        self.receivers = 0;
        self.controls.clear();
        if let Some(d) = &mut self.desktop {
            d.renderer.release_tiles();
        }
        let _ = self.tx.try_send(NetCommand::LeaveRoom);
        // Dropping the old event receiver also cancels an in-flight join.
        (self.tx, self.inbox) = NetworkInbox::spawn(&self.proxy);
        self.view = View {
            config: self.view.config.clone(), maximized: self.view.maximized, ..Default::default()
        };
        self.copied_until = None;
    }

    fn reset_peers(&mut self) {
        self.feeds.clear();
        self.view.ready_video_peers.clear();
        self.sw_decode_peers.clear();
        self.peer_prefs.clear();
    }

    fn pause(&mut self, id: &PeerId, paused: bool) {
        self.control(NetCommand::SetPeerVideoPaused { peer_id: id.clone(), paused });
        self.view.ready_video_peers.remove(id);
        // Retain only the negotiated preset. Measured FPS cannot recreate it.
        if let Some(feed) = self.feeds.get_mut(id) {
            feed.reset();
            feed.last_kf_request = None;
        }
        if let RoomState::Active(room) = &mut self.view.room {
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
            self.view.ready_video_peers.clear();
            if let Some(d) = &mut self.desktop {
                d.renderer.release_tiles();
            }
        }
        if let RoomState::Active(room) = &self.view.room {
            let peers: Vec<_> = room.peers.iter().filter(|p| !p.video_paused_by_me)
                .map(|p| p.id.clone()).collect();
            for id in peers {
                self.pause(&id, minimized);
            }
        }
        self.redraw();
    }

    fn gain(&mut self, id: &PeerId, volume: Option<f32>) {
        if let RoomState::Active(room) = &mut self.view.room {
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
    }

    fn action(&mut self, events: &ActiveEventLoop, action: UiAction) {
        let Some(d) = &mut self.desktop else { return };
        match action {
            UiAction::DragWindow => { let _ = d.window.drag_window(); }
            UiAction::ToggleMaximize => {
                d.window.set_maximized(!d.window.is_maximized());
                self.view.maximized = d.window.is_maximized();
            }
            UiAction::Close => events.exit(),
            UiAction::Minimize => d.window.set_minimized(true),
            UiAction::DismissError => {
                self.view.last_error = None;
                if self.mixer.as_ref().is_some_and(SquadAudioMixer::failed) {
                    self.mixer = None;
                }
            }
            UiAction::Host | UiAction::Join => {
                let nickname = self.view.config.nickname.trim().to_owned();
                if nickname.is_empty() {
                    self.view.last_error = Some("닉네임을 입력하세요".into());
                } else {
                    self.view.config.nickname.clone_from(&nickname);
                    let command = if matches!(action, UiAction::Host) {
                        NetCommand::HostRoom { nickname }
                    } else {
                        NetCommand::JoinRoom { nickname, ticket: self.view.ticket.trim().to_owned() }
                    };
                    self.view.last_error = None;
                    self.view.room = RoomState::Connecting;
                    self.control(command);
                }
            }
            UiAction::Leave => self.leave(),
            UiAction::Copy => self.copy_invite(Duration::from_secs(2)),
            UiAction::StartShare => self.set_sharing(true),
            UiAction::StopShare => self.set_sharing(false),
            UiAction::ToggleAudio => {
                self.view.config.share_game_audio = self.view.audio_failed || !self.view.config.share_game_audio;
                self.view.audio_failed = false;
                self.view.last_error = None;
                self.share_changed();
            }
            UiAction::SetDock(mode) => {
                self.view.dock_mode = mode;
                if matches!(mode, DockMode::Source { .. }) {
                    self.refresh();
                }
            }
            UiAction::Refresh => self.refresh(),
            UiAction::Select(index) => self.select_source(index),
            UiAction::Quality(preset) => {
                self.view.dock_mode = DockMode::Share;
                if preset != self.view.config.preset {
                    self.view.config.preset = preset;
                    self.capture = None;
                    self.share_changed();
                }
            }
            UiAction::ToggleFocus(id) => {
                if let RoomState::Active(room) = &mut self.view.room {
                    room.toggle_focus(id);
                }
            }
            UiAction::Pause(id) => {
                if let RoomState::Active(room) = &mut self.view.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == id) {
                        let paused = !peer.video_paused_by_me;
                        peer.video_paused_by_me = paused;
                        self.peer_prefs.insert(id.clone(), PeerPrefs::from(&*peer));
                        if matches!(&room.layout, LayoutMode::Focused(current) if current == &id) {
                            room.layout = LayoutMode::AutoGrid;
                        }
                        self.pause(&id, paused || self.minimized);
                    }
                }
            }
            UiAction::Mute(id) => self.gain(&id, None),
            UiAction::Gain(id, volume) => self.gain(&id, Some(volume)),
        }
        self.redraw();
    }

    fn copy_invite(&mut self, duration: Duration) {
        if let (Some(d), RoomState::Active(room)) = (&mut self.desktop, &self.view.room) {
            d.input.set_clipboard_text(room.ticket.clone());
            self.view.copied = true;
            self.copied_until = Some(Instant::now() + duration);
        }
    }

    fn enter_room(&mut self, self_id: PeerId, ticket: String, is_host: bool) {
        self.reset_peers();
        // Consume the lobby latch and require release if F9 is already held.
        self.hotkey_down = f9_state() < 0;
        self.next_tick = Instant::now() + HOTKEY_INTERVAL;
        self.view.ticket.clear();
        self.view.room = RoomState::Active(ActiveRoom {
            is_host, ticket, self_id, self_name: self.view.config.nickname.clone(),
            peers: Vec::new(), layout: LayoutMode::AutoGrid,
        });
        if is_host {
            self.copy_invite(Duration::from_secs(3));
        }
        self.refresh();
        if self.view.selected.is_none() {
            self.view.selected = auto_share_target(&self.view.windows);
        }
        self.metadata();
    }

    fn peer(&self, id: &PeerId) -> Option<&RemotePeer> {
        let RoomState::Active(room) = &self.view.room else { return None };
        room.peers.iter().find(|peer| &peer.id == id)
    }

    fn network(&mut self, event: NetEvent) {
        match event {
            NetEvent::RoomHosted { self_id, ticket } => self.enter_room(self_id, ticket, true),
            NetEvent::RoomJoined { self_id, ticket } => self.enter_room(self_id, ticket, false),
            NetEvent::RoomError(error) => {
                let retry_join = self.view.lobby_join_mode && matches!(self.view.room, RoomState::Connecting);
                let ticket = std::mem::take(&mut self.view.ticket);
                self.leave();
                if retry_join {
                    self.view.lobby_join_mode = true;
                    self.view.ticket = ticket;
                }
                self.view.last_error = Some(error);
            }
            NetEvent::PeerConnected { peer_id, name } => {
                if let RoomState::Active(room) = &mut self.view.room {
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
                            self.pause(&peer_id, true);
                        }
                    }
                }
            }
            NetEvent::PeerDisconnected { peer_id } => {
                if let RoomState::Active(room) = &mut self.view.room {
                    room.remove_peer(&peer_id);
                }
                self.feeds.remove(&peer_id);
                self.view.ready_video_peers.remove(&peer_id);
                self.sw_decode_peers.remove(&peer_id);
                if let Some(mixer) = &self.mixer {
                    mixer.remove_peer(&peer_id);
                }
                self.release_idle_mixer();
            }
            NetEvent::PeerStreamMeta { peer_id, video_live, audio_live, width, height, fps } => {
                if let RoomState::Active(room) = &mut self.view.room {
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
                        if !video_live && matches!(&room.layout, LayoutMode::Focused(id) if id == &peer_id) {
                            room.layout = LayoutMode::AutoGrid;
                        }
                        let preset = StreamPreset::ALL.into_iter().find(|p| {
                            video_live && p.width() == width && p.height() == height && p.fps() == fps
                        });
                        if self.feeds.get(&peer_id).map(|feed| feed.preset) != preset {
                            self.view.ready_video_peers.remove(&peer_id);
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
            }
            NetEvent::PeerRtt { peer_id, rtt_ms } => {
                if let RoomState::Active(room) = &mut self.view.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        if peer.rtt_ms == rtt_ms {
                            return;
                        }
                        peer.rtt_ms = rtt_ms;
                    }
                    if matches!(&room.layout, LayoutMode::Focused(id) if id != &peer_id) {
                        return;
                    }
                }
            }
            NetEvent::KeyframeRequested => {
                if let Some(capture) = &self.capture {
                    capture.keyframe.store(true, Ordering::Release);
                }
                return;
            }
            NetEvent::ActiveVideoReceiversChanged(count) => {
                self.receivers = count;
                self.share_changed();
            }
            NetEvent::VideoFrameReceived { peer_id, frame } => {
                if self.minimized || self.peer(&peer_id).is_none_or(|p| p.video_paused_by_me) {
                    return;
                }
                let Some(feed) = self.feeds.get_mut(&peer_id) else { return };
                let Some(desktop) = &self.desktop else { return };
                let cpu = self.sw_decode_peers.contains(&peer_id);
                if let Err(error) = feed.receive(&desktop.renderer, &frame, cpu) {
                    feed.recover(error);
                    self.sw_decode_peers.insert(peer_id);
                }
                // Coalesce immediate and asynchronous decoder output in poll_video.
                return;
            }
            NetEvent::AudioPacketReceived { peer_id, packet } => {
                if self.peer(&peer_id).is_some_and(|p| p.audio_live && !p.audio_muted_by_me) {
                    if self.mixer.is_none() {
                        match SquadAudioMixer::start() {
                            Ok(mixer) => {
                                if let RoomState::Active(room) = &self.view.room {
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
                return;
            }
        }
        self.redraw();
    }

    fn release_idle_mixer(&mut self) {
        if let RoomState::Active(room) = &self.view.room {
            if !room.peers.iter().any(|p| p.audio_live) {
                self.mixer = None;
            }
        }
    }

    fn workers(&mut self) {
        if self.view.live && self.view.selected.as_ref().is_some_and(|target| !valid_target(target)) {
            self.stop();
            self.view.selected = None;
            self.view.last_error = Some("공유하던 창이 닫혔습니다".into());
            self.redraw();
        }
        if self.capture.as_ref().is_some_and(CaptureWorker::finished) {
            if let Some(mut capture) = self.capture.take() {
                if let Err(err) = capture.join() {
                    self.view.last_error = Some(err.to_string());
                }
            }
            self.stop();
            self.redraw();
        }
        if self.audio.as_ref().is_some_and(GameAudioCapturer::failed) {
            self.audio = None;
            self.view.audio_failed = true;
            self.view.last_error = Some("게임음 캡처를 시작할 수 없습니다".into());
            self.metadata();
            self.redraw();
        }
        if self.mixer.as_ref().is_some_and(SquadAudioMixer::failed) && self.view.last_error.is_none() {
            self.view.last_error = Some("기본 오디오 출력 장치를 확인하세요".into());
            self.redraw();
        }
    }

    fn has_active_video_work(&self, now: Instant) -> bool {
        if self.minimized {
            return false;
        }
        self.capture.as_ref().is_some_and(|worker| worker.encoding.load(Ordering::Relaxed))
            || self.feeds.values().any(|feed| {
                feed.last_packet.is_some_and(|t| now.duration_since(t) < VIDEO_ACTIVITY)
            })
    }

    fn poll_video(&mut self, now: Instant) -> bool {
        let RoomState::Active(room) = &mut self.view.room else { return false };
        if self.minimized {
            return false;
        }
        let mut changed = false;
        for peer in &mut room.peers {
            if peer.video_paused_by_me {
                continue;
            }
            let id = &peer.id;
            let Some(feed) = self.feeds.get_mut(id) else { continue };
            if let Err(error) = feed.poll() {
                feed.recover(error);
                self.sw_decode_peers.insert(id.clone());
            }
            let updated = std::mem::take(&mut feed.updated);
            let ready = &mut self.view.ready_video_peers;
            let lost = feed.frame.is_none() && ready.remove(id);
            if updated && !ready.contains(id) {
                ready.insert(id.clone());
            }
            let fps = feed.delivered_fps(now);
            let stalled = peer.fps > 0.0 && fps == 0.0;
            peer.fps = fps;
            if !matches!(&room.layout, LayoutMode::Focused(focused) if focused != id) {
                changed |= updated || lost || stalled;
            }
            // Also retry static streams. Never overtake a pending resume.
            if self.controls.is_empty() && feed.request_due(now) {
                feed.last_kf_request = Some(now);
                let _ = self.tx.try_send(NetCommand::RequestKeyframe { peer_id: id.clone() });
            }
        }
        changed
    }

    fn pump(&mut self, events: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_tick {
            let in_room = matches!(self.view.room, RoomState::Active(_));
            self.next_tick = now + if in_room { HOTKEY_INTERVAL } else { LOBBY_INTERVAL };
            if in_room && f9_pressed(f9_state(), &mut self.hotkey_down) {
                self.toggle_share();
            }
            if let Some(d) = &self.desktop {
                self.minimize(d.window.is_minimized().unwrap_or(false));
            }
            self.workers();
            if self.copied_until.is_some_and(|end| now >= end) {
                self.copied_until = None;
                self.view.copied = false;
                self.redraw();
            }
            if self.view.config != self.saved && self.save_at.is_none() {
                self.save_at = Some(now + Duration::from_millis(450));
            }
            if self.save_at.is_some_and(|end| now >= end) {
                self.save();
            }
        }

        self.flush_controls();
        let mut changed = self.poll_video(now);
        let mut wake = self.next_tick;
        if self.has_active_video_work(now) {
            wake = wake.min(now + VIDEO_INTERVAL);
        }
        if !self.minimized {
            if let Some(repaint) = self.desktop.as_ref().and_then(|d| d.repaint) {
                if repaint <= now {
                    changed = true;
                } else {
                    wake = wake.min(repaint);
                }
            }
        }
        if changed {
            self.redraw();
        }
        events.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

fn apply_gain(mixer: &SquadAudioMixer, peer: &RemotePeer) {
    mixer.set_peer_gain(&peer.id, peer.audio_muted_by_me, peer.audio_volume);
}

impl ApplicationHandler<AppWake> for App {
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: AppWake) {
        // Re-arm before taking the batch. New arrivals get their own wake so a
        // continuous stream cannot keep us here and starve input or rendering.
        self.inbox.wake_queued.store(false, Ordering::Release);
        for _ in 0..self.inbox.rx.len() {
            let Ok(event) = self.inbox.rx.try_recv() else { break };
            self.network(event);
        }
    }

    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.desktop.is_none() {
            match Desktop::new(events, &self.view.config) {
                Ok(d) => {
                    self.view.maximized = d.window.is_maximized();
                    self.desktop = Some(d);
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
        if let WindowEvent::MouseInput {
            state: ElementState::Pressed, button: MouseButton::Left, ..
        } = &event {
            if let Some(edge) = d.resize_edge(self.view.dock_mode) {
                let _ = d.window.drag_resize_window(edge);
                return;
            }
        }
        let response = d.input.on_window_event(&d.window, &event);
        // egui-winit also marks RedrawRequested as repaint. Reposting that
        // event would run Present continuously in an idle lobby.
        if response.repaint && !self.minimized && !matches!(event, WindowEvent::RedrawRequested) {
            d.window.request_redraw();
        }
        match event {
            WindowEvent::CloseRequested => events.exit(),
            WindowEvent::CursorMoved { position, .. } => {
                d.last_cursor = Some((position.x, position.y));
            }
            WindowEvent::CursorLeft { .. } | WindowEvent::Focused(false) => d.last_cursor = None,
            WindowEvent::ScaleFactorChanged { .. } => {
                self.view.maximized = d.window.is_maximized();
                d.window.request_redraw();
            }
            WindowEvent::Resized(size) => {
                self.view.maximized = d.window.is_maximized();
                let minimized = d.window.is_minimized().unwrap_or(false)
                    || size.width == 0 || size.height == 0;
                if !minimized {
                    if let Err(err) = d.renderer.resize(size.width, size.height) {
                        self.fail(events, err);
                        return;
                    }
                    if !self.view.maximized {
                        let logical = size.to_logical::<u32>(d.window.scale_factor());
                        self.view.config.window_width = logical.width;
                        self.view.config.window_height = logical.height;
                    }
                    d.window.request_redraw();
                }
                self.minimize(minimized);
            }
            WindowEvent::RedrawRequested if !self.minimized => {
                match d.draw(&mut self.view, &self.feeds) {
                    Ok(actions) => {
                        for action in actions {
                            self.action(events, action);
                        }
                    }
                    Err(err) => self.fail(events, err),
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
        .worker_threads(2).enable_all().build()?;
    let _guard = runtime.enter();
    // Win32 drag/drop uses OLE on the window thread. Keep its STA alive
    // through decoder destruction and MFShutdown.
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
mod snapshots {
    use super::*;
    use crate::renderer::OffscreenRenderer;
    use egui::{pos2, vec2, Event, Pos2, RawInput, Rect};
    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    // Cargo starts binary unit tests in the package directory, but the
    // artifact uploader reads from the workspace target directory.
    fn snapshot_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/snapshots")
    }

    fn snapshot_context() -> Result<egui::Context> {
        let fonts = load_fonts();
        for (name, bytes) in &fonts {
            println!("Loaded {name} ({} bytes)", bytes.len());
        }
        for required in ["Pretendard-Regular", "Pretendard-Medium", "Pretendard-SemiBold", "Consolas"] {
            ensure!(fonts.iter().any(|(name, data)| *name == required && !data.is_empty()),
                    "Missing font {required}");
        }
        let ctx = egui::Context::default();
        ui::apply_theme(&ctx, fonts);
        Ok(ctx)
    }

    fn capture(ctx: &egui::Context, renderer: &mut OffscreenRenderer, view: &mut View,
               pointer_pos: Option<Pos2>, tiles: &[(PeerId, ID3D11Texture2D)], path: &str) -> Result<()> {
        let (width, height) = renderer.dimensions();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(width as f32, height as f32));
        let mut rgba = Vec::new();
        // Settle layout, font atlas, and short UI transitions before capturing.
        // Explicitly clear the previous capture's pointer, including after the HUD.
        let base_time = ctx.input(|i| i.time);
        for (offset, pointer) in [(0.016, None), (0.032, pointer_pos), (0.60, pointer_pos)] {
            let input = RawInput {
                screen_rect: Some(screen),
                time: Some(base_time + offset),
                events: vec![pointer.map_or(Event::PointerGone, Event::PointerMoved)],
                ..Default::default()
            };
            let mut out = ui::UiOutput::default();
            let frame = ctx.run(input, |ctx| out = ui::show(ctx, view));
            let meshes = ctx.tessellate(frame.shapes, frame.pixels_per_point);
            ensure!(out.video_tiles.len() == view.ready_video_peers.len(), "unexpected tile count in {path}");
            let mut video = Vec::with_capacity(out.video_tiles.len());
            for tile in out.video_tiles {
                let (_, texture) = tiles.iter().find(|(id, _)| *id == tile.peer_id)
                    .context("missing snapshot texture")?;
                video.push((tile.rect, texture));
            }
            rgba = renderer.render_rgba(&video, &meshes, frame.textures_delta, frame.pixels_per_point)?;
        }
        let file = fs::File::create(snapshot_dir().join(path))?;
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgba)?;
        writer.finish()?;
        println!("Wrote {path} ({width}x{height})");
        Ok(())
    }

    fn lobby() -> View {
        View {
            config: Config { nickname: "병인".into(), ..Default::default() },
            ..Default::default()
        }
    }

    fn room(live: bool, dock_mode: DockMode) -> View {
        let window = |pid: u32, title: &str, exe: &str| CaptureTarget {
            hwnd: pid as isize, pid, title: title.into(), exe_name: exe.into(),
            is_game_priority: pid == 1,
        };
        let windows = vec![
            window(1, "EscapeFromTarkov", "EscapeFromTarkov.exe"),
            window(2, "Discord", "Discord.exe"),
            window(3, "Tarkov Map", "msedge.exe"),
        ];
        let mut view = View {
            live, dock_mode, copied: !live, selected: windows.first().cloned(), windows,
            ..lobby()
        };
        let mut peers = Vec::new();
        for (name, rtt, gain) in [("민수", 11, 0.8), ("지훈", 15, 1.0), ("현우", 22, 0.45)] {
            if !live && peers.len() == 2 {
                break;
            }
            let mut peer = RemotePeer::new(PeerId(name.into()), name.into());
            peer.rtt_ms = rtt;
            peer.direct_p2p = true;
            if live {
                peer.video_live = true;
                peer.audio_live = true;
                peer.width = view.config.preset.width();
                peer.height = view.config.preset.height();
                peer.fps = view.config.preset.fps() as f32;
                peer.set_audio_volume(gain);
                peer.video_paused_by_me = dock_mode == DockMode::Mixer && peers.len() == 2;
                if !peer.video_paused_by_me {
                    view.ready_video_peers.insert(peer.id.clone());
                }
            }
            peers.push(peer);
        }
        view.room = RoomState::Active(ActiveRoom {
            is_host: true, ticket: "HGV1-snapshot".into(), self_id: PeerId("host".into()),
            self_name: view.config.nickname.clone(), peers, layout: LayoutMode::AutoGrid,
        });
        view
    }

    fn demo_tiles(renderer: &OffscreenRenderer, view: &View) -> Result<Vec<(PeerId, ID3D11Texture2D)>> {
        let RoomState::Active(room) = &view.room else { bail!("expected a live room") };
        room.peers.iter().enumerate().map(|(i, peer)| {
            let texture = renderer.make_demo_nv12(peer.width, peer.height, i as u8)?;
            Ok((peer.id.clone(), texture))
        }).collect()
    }

    #[test]
    #[ignore = "manual Windows D3D11 WARP snapshots"]
    fn render_ui_snapshots() -> Result<()> {
        fs::create_dir_all(snapshot_dir())?;
        let ctx = snapshot_context()?;
        let mut renderer = OffscreenRenderer::new(1180, 720)?;
        let mut view = lobby();
        capture(&ctx, &mut renderer, &mut view, None, &[], "01-lobby-host.png")?;
        view.lobby_join_mode = true;
        view.ticket = "HGV1-K8RW-7M4P-D6JQ".into();
        capture(&ctx, &mut renderer, &mut view, None, &[], "02-lobby-join.png")?;

        let mut empty = room(false, DockMode::Share);
        capture(&ctx, &mut renderer, &mut empty, None, &[], "03-empty-room.png")?;
        let mut live = room(true, DockMode::Share);
        let tiles = demo_tiles(&renderer, &live)?;
        capture(&ctx, &mut renderer, &mut live, Some(pos2(300., 200.)), &tiles, "04-live-3peers.png")?;
        let mut picker = room(true, DockMode::Source { start_after_select: false });
        capture(&ctx, &mut renderer, &mut picker, None, &tiles, "05-source-picker.png")?;
        let mut mixer = room(true, DockMode::Mixer);
        capture(&ctx, &mut renderer, &mut mixer, None, &tiles, "06-mixer-dock.png")?;

        // Both the atlas and NV12 resources belong to the original device.
        let compact_ctx = snapshot_context()?;
        let mut compact = OffscreenRenderer::new(660, 440)?;
        let compact_tiles = demo_tiles(&compact, &live)?;
        capture(&compact_ctx, &mut compact, &mut live, None, &compact_tiles, "07-compact-660x440.png")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_share_requires_exactly_one_allowlisted_window() {
        let target = |hwnd, exe_name: &str, is_game_priority| CaptureTarget {
            hwnd, pid: 1, title: String::new(), exe_name: exe_name.into(), is_game_priority,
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
        let mut down = true; // Held on entry.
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
        let mut feed = Feed::new(StreamPreset::P720Fps60);
        let start = Instant::now();
        feed.delivered.extend([start, start + Duration::from_millis(500)]);
        assert_eq!(feed.delivered_fps(start + Duration::from_millis(999)), 2.0);
        assert_eq!(feed.delivered_fps(start + Duration::from_secs(1)), 1.0);
        feed.reset();
        assert_eq!(feed.delivered_fps(start + Duration::from_secs(1)), 0.0);
        assert_eq!(feed.preset, StreamPreset::P720Fps60);
    }

    #[test]
    fn waiting_feed_limits_requests_across_decoder_resets() {
        let mut feed = Feed::new(StreamPreset::P720Fps30);
        let now = Instant::now();
        assert!(feed.request_due(now));
        feed.last_kf_request = Some(now);
        feed.reset();
        assert!(!feed.request_due(now + Duration::from_millis(749)));
        assert!(feed.request_due(now + Duration::from_millis(750)));
    }
}

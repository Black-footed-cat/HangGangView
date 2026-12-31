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
    dpi::{LogicalSize, PhysicalPosition},
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    window::{CursorIcon, ResizeDirection, Window, WindowAttributes, WindowId},
};

use audio_io::{GameAudioCapturer, SquadAudioMixer};
use config::Config;
use renderer::D3dRenderer;
use ui::{UiAction, View};
use video_codec::{DecodedFrame, MediaFoundation, VideoDecoder, VideoEncoder};
use windows_capture::{enumerate_windows, valid_target, CaptureTarget, WgcCapturer};

const KEYFRAME_RETRY: Duration = Duration::from_millis(750);
const HOTKEY_INTERVAL: Duration = Duration::from_millis(40);

struct CaptureWorker {
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl CaptureWorker {
    fn start(renderer: &D3dRenderer, target: CaptureTarget, preset: StreamPreset,
             tx: mpsc::Sender<NetCommand>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let keyframe = Arc::new(AtomicBool::new(true));
        let pump = CapturePump {
            stop: stop.clone(), keyframe: keyframe.clone(), target, preset, tx,
            device: renderer.device().clone(), context: renderer.context().clone(),
        };
        let thread = thread::Builder::new().name("wgc-h264".into()).spawn(move || {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
            let result = pump.run();
            unsafe { RoUninitialize() };
            result
        })?;
        Ok(Self { stop, keyframe, thread: Some(thread) })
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
                match &last {
                    Some(frame) if fresh || encoder.needs_keyframe() => {
                        let stamp = start.elapsed().as_micros() as u64;
                        encoder.encode(&frame.texture, frame.width, frame.height, stamp)
                    }
                    _ => encoder.poll(),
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
}

impl Feed {
    fn accept(&mut self, frame: Option<DecodedFrame>) -> bool {
        if let Some(decoded) = frame {
            self.frame = Some(decoded);
            true
        } else {
            false
        }
    }

    fn reset(&mut self) {
        // Preserve the retry deadline even when consecutive IDRs fail.
        self.decoder = None;
        self.frame = None;
    }

    fn request_due(&self, now: Instant) -> bool {
        self.frame.is_none()
            && self.last_kf_request.is_none_or(|last| now.duration_since(last) >= KEYFRAME_RETRY)
    }

    fn receive(&mut self, renderer: &D3dRenderer, packet: &VideoFramePacket, cpu: bool) -> Result<bool> {
        if self.preset.width() != u32::from(packet.width)
            || self.preset.height() != u32::from(packet.height)
        {
            return Ok(false);
        }
        let decoder = match self.decoder {
            Some(ref mut decoder) => decoder,
            None if !packet.is_keyframe() => return Ok(false),
            None => self.decoder.insert(VideoDecoder::new(
                renderer.device(), renderer.context(), self.preset, cpu,
            )?),
        };
        if decoder.has_gap(packet) {
            // Packet loss requires a fresh IDR, but says nothing about GPU health.
            self.reset();
            return Ok(true);
        }
        let frame = decoder.decode(packet)?;
        Ok(self.accept(frame))
    }

    fn poll(&mut self) -> Result<bool> {
        let Some(decoder) = &mut self.decoder else { return Ok(false) };
        let frame = decoder.poll()?;
        Ok(self.accept(frame))
    }
}

struct Desktop {
    renderer: D3dRenderer,
    input: egui_winit::State,
    window: Window,
    hwnd: isize,
    edge: Option<ResizeDirection>,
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
        let fonts = [
            ("Segoe UI", r"C:\Windows\Fonts\segoeui.ttf"),
            ("Malgun Gothic Bold", r"C:\Windows\Fonts\malgunbd.ttf"),
            ("Malgun Gothic", r"C:\Windows\Fonts\malgun.ttf"),
        ].into_iter().filter_map(|(name, path)| fs::read(path).ok().map(|data| (name, data))).collect();
        ui::apply_theme(&ctx, fonts);
        let input = egui_winit::State::new(
            ctx, ViewportId::ROOT, &window, Some(window.scale_factor() as f32),
            Some(winit::window::Theme::Dark), Some(8192),
        );
        window.request_redraw();
        Ok(Self { renderer, input, window, hwnd, edge: None, repaint: None })
    }

    fn draw(&mut self, view: &mut View, feeds: &HashMap<PeerId, Feed>) -> Result<Vec<UiAction>> {
        let raw = self.input.take_egui_input(&self.window);
        let ctx = self.input.egui_ctx().clone();
        let mut output = ui::UiOutput::default();
        let frame = ctx.run(raw, |ctx| output = ui::show(ctx, view));
        self.input.handle_platform_output(&self.window, frame.platform_output);
        if let Some(edge) = self.edge {
            self.window.set_cursor(CursorIcon::from(edge));
        }
        self.repaint = frame.viewport_output.get(&ViewportId::ROOT)
            .and_then(|v| Instant::now().checked_add(v.repaint_delay));
        let meshes = ctx.tessellate(frame.shapes, frame.pixels_per_point);
        let tiles: Vec<_> = output.video_tiles.iter().filter_map(|tile| {
            let feed = feeds.get(&tile.peer_id)?;
            let image = feed.frame.as_ref()?;
            debug_assert_eq!((image.width, image.height), (feed.preset.width(), feed.preset.height()));
            Some((tile.rect, &image.texture))
        }).collect();
        self.renderer.draw_video_tiles(&tiles)?;
        self.window.pre_present_notify();
        self.renderer.render_egui(&meshes, frame.textures_delta, frame.pixels_per_point)?;
        Ok(output.actions)
    }

    fn resize_edge(&self, position: PhysicalPosition<f64>) -> Option<ResizeDirection> {
        use ResizeDirection::*;
        if self.window.is_maximized() {
            return None;
        }
        let size = self.window.inner_size();
        let left = position.x <= 6.;
        let right = position.x >= f64::from(size.width) - 6.;
        let top = position.y <= 6.;
        let bottom = position.y >= f64::from(size.height) - 6.;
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

struct App {
    view: View,
    saved: Config,
    save_at: Option<Instant>,
    tx: mpsc::Sender<NetCommand>,
    rx: mpsc::Receiver<NetEvent>,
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
    f9: bool,
    next_hotkey: Instant,
    copied_until: Option<Instant>,
    fatal: Option<anyhow::Error>,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = spawn_network();
        let saved = Config::load();
        Self {
            view: View { config: saved.clone(), ..Default::default() },
            saved, save_at: None, tx, rx, controls: VecDeque::new(), receivers: 0,
            capture: None, audio: None, mixer: None, feeds: HashMap::new(),
            sw_decode_peers: HashSet::new(), peer_prefs: HashMap::new(), desktop: None,
            minimized: false, f9: false, next_hotkey: Instant::now(), copied_until: None, fatal: None,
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
        if !matches!(self.view.room, RoomState::Active(_)) {
            return;
        }
        self.view.last_error = None;
        if self.view.live {
            self.stop();
        } else if self.view.selected.as_ref().is_some_and(valid_target) {
            self.view.live = true;
            self.view.picker = false;
            self.share_changed();
        } else {
            self.view.selected = None;
            self.refresh();
            self.view.picker = true;
        }
        self.redraw();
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
        (self.tx, self.rx) = spawn_network();
        self.view = View { config: self.view.config.clone(), ..Default::default() };
        self.copied_until = None;
    }

    fn reset_peers(&mut self) {
        self.feeds.clear();
        self.sw_decode_peers.clear();
        self.peer_prefs.clear();
    }

    fn reset_feed(&mut self, id: &PeerId) {
        self.feeds.remove(id);
        let Some(peer) = self.peer(id) else { return };
        if self.minimized || peer.video_paused_by_me || !peer.video_live {
            return;
        }
        if let Some(preset) = StreamPreset::ALL.into_iter().find(|p| {
            p.width() == peer.width && p.height() == peer.height && p.fps() as f32 == peer.fps
        }) {
            self.feeds.insert(id.clone(), Feed {
                decoder: None, frame: None, preset, last_kf_request: None,
            });
        }
    }

    fn pause(&mut self, id: &PeerId, paused: bool) {
        self.control(NetCommand::SetPeerVideoPaused { peer_id: id.clone(), paused });
        self.reset_feed(id);
    }

    fn minimize(&mut self, minimized: bool) {
        if self.minimized == minimized {
            return;
        }
        self.minimized = minimized;
        if minimized {
            self.feeds.clear();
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
            UiAction::ToggleMaximize => d.window.set_maximized(!d.window.is_maximized()),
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
            UiAction::Copy => {
                if let RoomState::Active(room) = &self.view.room {
                    d.input.set_clipboard_text(room.ticket.clone());
                    self.view.copied = true;
                    self.copied_until = Some(Instant::now() + Duration::from_secs(2));
                }
            }
            UiAction::ToggleShare => self.toggle_share(),
            UiAction::ToggleAudio => {
                self.view.config.share_game_audio = self.view.audio_failed || !self.view.config.share_game_audio;
                self.view.audio_failed = false;
                self.view.last_error = None;
                self.share_changed();
            }
            UiAction::Picker(open) => {
                self.view.picker = open;
                if open {
                    self.refresh();
                }
            }
            UiAction::Refresh => self.refresh(),
            UiAction::Select(index) => {
                if let Some(target) = self.view.windows.get(index) {
                    self.capture = None;
                    self.audio = None;
                    self.view.audio_failed = false;
                    self.view.selected = Some(target.clone());
                    self.view.picker = false;
                    self.view.last_error = None;
                    self.share_changed();
                }
            }
            UiAction::Quality(preset) => {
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

    fn enter_room(&mut self, self_id: PeerId, ticket: String, is_host: bool) {
        self.reset_peers();
        self.view.ticket.clear();
        self.view.room = RoomState::Active(ActiveRoom {
            is_host, ticket, self_id, self_name: self.view.config.nickname.clone(),
            peers: Vec::new(), layout: LayoutMode::AutoGrid,
        });
        self.metadata();
    }

    fn peer(&self, id: &PeerId) -> Option<&RemotePeer> {
        let RoomState::Active(room) = &self.view.room else { return None };
        room.peers.iter().find(|peer| &peer.id == id)
    }

    fn video(&mut self, id: &PeerId, packet: &VideoFramePacket) -> Result<bool> {
        let Some(feed) = self.feeds.get_mut(id) else { return Ok(false) };
        let Some(desktop) = &self.desktop else { return Ok(false) };
        feed.receive(&desktop.renderer, packet, self.sw_decode_peers.contains(id))
    }

    fn recover(&mut self, peer_id: PeerId, error: anyhow::Error) {
        tracing::warn!(%error, "recovering remote video with software decoding");
        if let Some(feed) = self.feeds.get_mut(&peer_id) {
            feed.reset();
            self.sw_decode_peers.insert(peer_id);
        }
    }

    fn network(&mut self, event: NetEvent) {
        match event {
            NetEvent::RoomHosted { self_id, ticket } => self.enter_room(self_id, ticket, true),
            NetEvent::RoomJoined { self_id, ticket } => self.enter_room(self_id, ticket, false),
            NetEvent::RoomError(error) => {
                self.leave();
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
                if let Some(mixer) = &self.mixer {
                    mixer.remove_peer(&peer_id);
                }
                self.release_idle_mixer();
            }
            NetEvent::PeerStreamMeta { peer_id, video_live, audio_live, width, height, fps } => {
                if let RoomState::Active(room) = &mut self.view.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        let changed = !peer.video_live || peer.width != width || peer.height != height
                            || peer.fps != fps as f32;
                        peer.width = width;
                        peer.height = height;
                        peer.fps = fps as f32;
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
                        if !video_live || changed {
                            self.reset_feed(&peer_id);
                        }
                    }
                }
                self.release_idle_mixer();
            }
            NetEvent::PeerRtt { peer_id, rtt_ms } => {
                if let RoomState::Active(room) = &mut self.view.room {
                    if let Some(peer) = room.peers.iter_mut().find(|p| p.id == peer_id) {
                        peer.rtt_ms = rtt_ms;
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
                match self.video(&peer_id, &frame) {
                    Ok(false) => return,
                    Ok(true) => {}
                    Err(err) => self.recover(peer_id, err),
                }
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

    fn pump(&mut self, events: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_hotkey {
            self.next_hotkey = now + HOTKEY_INTERVAL;
            let pressed = unsafe { GetAsyncKeyState(i32::from(VK_F9.0)) < 0 };
            if pressed && !self.f9 {
                self.toggle_share();
            }
            self.f9 = pressed;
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
        for _ in 0..64 {
            let Ok(event) = self.rx.try_recv() else { break };
            self.network(event);
        }
        let mut changed = false;
        let mut failures = Vec::new();
        for (id, feed) in &mut self.feeds {
            match feed.poll() {
                Ok(updated) => changed |= updated,
                Err(error) => failures.push((id.clone(), error)),
            }
        }
        for (id, error) in failures {
            self.recover(id, error);
            changed = true;
        }
        // Retry even on a static stream with no packets. Never queue retries
        // behind a full channel or overtake a pending resume command.
        if self.controls.is_empty() {
            for (id, feed) in &mut self.feeds {
                if feed.request_due(now) {
                    feed.last_kf_request = Some(now);
                    let _ = self.tx.try_send(NetCommand::RequestKeyframe { peer_id: id.clone() });
                }
            }
        }
        let mut wake = self.next_hotkey;
        if matches!(&self.view.room, RoomState::Active(room) if !room.peers.is_empty()) {
            wake = wake.min(now + Duration::from_millis(5));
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

impl ApplicationHandler for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.desktop.is_none() {
            match Desktop::new(events, &self.view.config) {
                Ok(d) => self.desktop = Some(d),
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
            if let Some(edge) = d.edge {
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
                d.edge = d.resize_edge(position);
                if let Some(edge) = d.edge {
                    d.window.set_cursor(CursorIcon::from(edge));
                }
            }
            WindowEvent::CursorLeft { .. } => d.edge = None,
            WindowEvent::Resized(size) => {
                let minimized = d.window.is_minimized().unwrap_or(false)
                    || size.width == 0 || size.height == 0;
                if !minimized {
                    if let Err(err) = d.renderer.resize(size.width, size.height) {
                        self.fail(events, err);
                        return;
                    }
                    if !d.window.is_maximized() {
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
    let events = EventLoop::new()?;
    let _media = MediaFoundation::start()?;
    let mut app = App::new();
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
    fn waiting_feed_limits_requests_across_decoder_resets() {
        let mut feed = Feed {
            decoder: None, frame: None, preset: StreamPreset::P720Fps30, last_kf_request: None,
        };
        let now = Instant::now();
        assert!(feed.request_due(now));
        feed.last_kf_request = Some(now);
        feed.reset();
        assert!(!feed.request_due(now + Duration::from_millis(749)));
        assert!(feed.request_due(now + Duration::from_millis(750)));
    }
}

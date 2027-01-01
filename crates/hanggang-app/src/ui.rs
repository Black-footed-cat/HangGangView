//! Widgets use logical points. Only the video pass receives physical pixels.
use std::{
    collections::HashSet,
    hash::Hash,
    sync::{Arc, LazyLock},
};

use egui::{
    pos2, vec2, Align2, Color32 as Color, Context, CursorIcon, FontData, FontDefinitions,
    FontFamily, FontId, Galley, Id, Key, Painter, PointerButton, Pos2, Rect, Response,
    Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder,
};
use hanggang_core::domain::{
    compute_tile_layout, ActiveRoom, LayoutMode, PeerId, PlacedTile, RemotePeer, RoomState,
    StreamPreset, TileRect, MAX_ROOM_PEERS,
};

use crate::{config::Config, windows_capture::CaptureTarget};

const VOID: Color = Color::BLACK;
const PANEL: Color = Color::from_gray(0x12);
const ELEV: Color = Color::from_gray(0x1a);
const HOVER: Color = Color::from_gray(0x24);
const ACTIVE: Color = Color::from_gray(0x2e);
const INK: Color = Color::from_gray(0xf2);
const SECONDARY: Color = Color::from_gray(0xa3);
const MUTED: Color = Color::from_gray(0x99);
const DARK: Color = Color::from_gray(0x0a);
const GREEN: Color = Color::from_rgb(34, 197, 94);
const RED: Color = Color::from_rgb(239, 68, 68);
const STOP: Color = Color::from_rgb(40, 21, 23);
const STOP_INK: Color = Color::from_rgb(254, 202, 202);

// egui 0.31 converts unmultiplied sRGBA to premultiplied colors at runtime.
static HAIRLINE: LazyLock<Color> = LazyLock::new(|| Color::from_rgba_unmultiplied(255, 255, 255, 20));
static HUD: LazyLock<Color> = LazyLock::new(|| Color::from_rgba_unmultiplied(10, 10, 10, 219));
static AUDIO_ON_BG: LazyLock<Color> = LazyLock::new(|| Color::from_rgba_unmultiplied(34, 197, 94, 24));
static AUDIO_ON_BORDER: LazyLock<Color> = LazyLock::new(|| Color::from_rgba_unmultiplied(34, 197, 94, 72));

pub const RESIZE_MARGIN: f32 = 6.0;
const TITLE: f32 = 36.0;
const DOCK: f32 = 52.0;
const GAP: f32 = 8.0;
const CONTROL_GAP: f32 = 6.0;
const MAX_GAIN: f32 = 1.5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DockMode {
    #[default]
    Share,
    Mixer,
    Quality,
    Source { start_after_select: bool },
}

impl DockMode {
    pub fn is_popup(self) -> bool {
        matches!(self, Self::Source { .. } | Self::Quality)
    }

    pub fn share_after_select(self, already_live: bool) -> bool {
        already_live || matches!(self, Self::Source { start_after_select: true })
    }

    fn escape(self, layout: &LayoutMode) -> Option<UiAction> {
        match (self, layout) {
            (Self::Share, LayoutMode::Focused(id)) => Some(UiAction::ToggleFocus(id.clone())),
            (Self::Share, LayoutMode::AutoGrid) => None,
            _ => Some(UiAction::SetDock(Self::Share)),
        }
    }
}

pub enum UiAction {
    DragWindow, ToggleMaximize, Minimize, Close,
    Host, Join, Leave, Copy, StartShare, StopShare, ToggleAudio,
    SetDock(DockMode), Refresh, Select(usize), Quality(StreamPreset),
    ToggleFocus(PeerId), Pause(PeerId), Mute(PeerId), Gain(PeerId, f32),
    DismissError,
}

#[derive(Default)]
pub struct UiOutput {
    pub video_tiles: Vec<PlacedTile>,
    pub actions: Vec<UiAction>,
}

#[derive(Default)]
pub struct View {
    pub config: Config,
    pub ticket: String,
    pub room: RoomState,
    pub last_error: Option<String>,
    pub live: bool,
    pub audio_failed: bool,
    pub copied: bool,
    pub dock_mode: DockMode,
    pub maximized: bool,
    pub ready_video_peers: HashSet<PeerId>,
    pub windows: Vec<CaptureTarget>,
    pub selected: Option<CaptureTarget>,
}

pub fn apply_theme(ctx: &Context, fonts: Vec<(&str, Vec<u8>)>) {
    let mut defs = FontDefinitions::default();
    for (name, data) in fonts {
        defs.font_data.insert(name.into(), FontData::from_owned(data).into());
        let family = match name {
            "Malgun Gothic Bold" => continue,
            "Consolas" => FontFamily::Monospace,
            _ => FontFamily::Proportional,
        };
        defs.families.entry(family).or_default().insert(0, name.into());
    }
    let mut bold = defs.families[&FontFamily::Proportional].clone();
    if defs.font_data.contains_key("Malgun Gothic Bold") {
        bold.insert(0, "Malgun Gothic Bold".into());
    }
    defs.families.insert(FontFamily::Name("primary".into()), bold);
    ctx.set_fonts(defs);
    // The native minimum window size and resize handles use Windows logical points.
    ctx.options_mut(|options| options.zoom_with_keyboard = false);
    ctx.set_visuals(egui::Visuals::dark());
    let mut style = (*ctx.style()).clone();
    style.animation_time = 0.;
    style.spacing.item_spacing = vec2(8., 6.);
    let v = &mut style.visuals;
    v.panel_fill = VOID;
    v.window_fill = PANEL;
    v.extreme_bg_color = ELEV;
    v.window_stroke = Stroke::NONE;
    v.window_corner_radius = 8.into();
    v.window_shadow = Default::default();
    v.popup_shadow = Default::default();
    v.override_text_color = Some(INK);
    v.selection.bg_fill = Color::from_gray(70);
    v.selection.stroke = Stroke::new(1.0_f32, INK);
    for (widget, fill) in [
        (&mut v.widgets.noninteractive, PANEL), (&mut v.widgets.inactive, ELEV),
        (&mut v.widgets.hovered, HOVER), (&mut v.widgets.active, ACTIVE),
        (&mut v.widgets.open, ACTIVE),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::NONE;
        widget.fg_stroke = Stroke::new(1.0_f32, INK);
        widget.corner_radius = 8.into();
        widget.expansion = 0.;
    }
    ctx.set_style(style);
}

fn rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(width, height))
}

fn primary(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("primary".into()))
}

fn label(p: &Painter, at: Pos2, align: Align2, text: &str, size: f32, color: Color) {
    p.text(at, align, text, FontId::proportional(size), color);
}

fn fit_text(p: &Painter, text: &str, font: FontId, color: Color, max_width: f32) -> Arc<Galley> {
    let layout = |s| p.layout_no_wrap(s, font.clone(), color);
    let full = layout(text.trim().chars().filter(|c| !c.is_control()).collect());
    if full.size().x <= max_width {
        return full;
    }
    let mut best = layout("…".into());
    if best.size().x > max_width {
        return layout(String::new());
    }
    // Search character boundaries, measuring the suffix along with the prefix.
    let clean = full.text();
    let mut low = 0;
    let mut high = clean.chars().count();
    while low + 1 < high {
        let mid = usize::midpoint(low, high);
        let end = clean.char_indices().nth(mid).map_or(clean.len(), |(i, _)| i);
        let line = layout(format!("{}…", clean[..end].trim_end()));
        if line.size().x <= max_width {
            low = mid;
            best = line;
        } else {
            high = mid;
        }
    }
    best
}

fn fitted(p: &Painter, area: Rect, align: Align2, text: &str, font: FontId, color: Color) {
    let line = fit_text(p, text, font, color, area.width());
    let at = align.align_size_within_rect(line.size(), area).min;
    p.galley(at, line, color);
}

fn outline(p: &Painter, area: Rect, radius: u8, color: Color) {
    p.rect_stroke(area, radius, Stroke::new(1.0_f32, color), StrokeKind::Inside);
}

fn panel(p: &Painter, area: Rect, radius: u8) {
    p.rect_filled(area, radius, PANEL);
    outline(p, area, radius, *HAIRLINE);
}

fn hit(ui: &Ui, area: Rect, id: impl Hash) -> Response {
    ui.interact(area, ui.make_persistent_id(id), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
}

fn surface(ui: &Ui, area: Rect, id: impl Hash, fill: Color) -> Response {
    let response = hit(ui, area, id);
    let color = match (response.is_pointer_button_down_on(), response.hovered()) {
        (true, _) if fill == INK => SECONDARY,
        (_, true) if fill == INK => Color::WHITE,
        (true, _) => ACTIVE,
        (_, true) if fill == STOP => Color::from_rgb(64, 30, 30),
        (_, true) => HOVER,
        _ => fill,
    };
    ui.painter().rect_filled(area, 8, color);
    response
}

fn button(ui: &Ui, area: Rect, id: impl Hash, title: &str, fill: Color) -> bool {
    let response = surface(ui, area, id, fill);
    let (font, tone) = if fill == INK {
        (primary(14.), DARK)
    } else {
        (FontId::proportional(13.), INK)
    };
    ui.painter().text(area.center(), Align2::CENTER_CENTER, title, font, tone);
    response.clicked()
}

fn error(ui: &Ui, area: Rect, text: &str, actions: &mut Vec<UiAction>) {
    if surface(ui, area, "error", STOP).clicked() {
        actions.push(UiAction::DismissError);
    }
    let body = rect(area.left() + 10., area.top(), area.width() - 38., area.height());
    fitted(ui.painter(), body, Align2::LEFT_CENTER, text, FontId::proportional(12.), STOP_INK);
    label(ui.painter(), area.right_center() - vec2(15., 0.), Align2::CENTER_CENTER, "×", 15., STOP_INK);
}

fn status_pill(p: &Painter, area: Rect, text: &str, dot: Color) {
    panel(p, area, 11);
    p.circle_filled(area.left_center() + vec2(11., 0.), 2.5, dot);
    let body = rect(area.left() + 20., area.top(), area.width() - 26., area.height());
    fitted(p, body, Align2::LEFT_CENTER, text, FontId::proportional(12.), SECONDARY);
}

fn window_buttons(ui: &Ui, left: f32, maximized: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let buttons = [UiAction::Minimize, UiAction::ToggleMaximize, UiAction::Close];
    for (i, action) in buttons.into_iter().enumerate() {
        let area = rect(left + i as f32 * 44., 0., 44., TITLE);
        let response = hit(ui, area, ("window", i));
        if response.clicked() {
            actions.push(action);
        }
        if response.hovered() {
            p.rect_filled(area, 0, if i == 2 { Color::from_rgb(116, 38, 41) } else { HOVER });
        }
        let c = area.center();
        let ink = if response.hovered() { INK } else { SECONDARY };
        let stroke = Stroke::new(1.0_f32, ink);
        match i {
            0 => {
                p.line_segment([c - vec2(5., 0.), c + vec2(5., 0.)], stroke);
            }
            1 if maximized => {
                p.add(egui::Shape::line(vec![
                    c + vec2(-2., -4.), c + vec2(-2., -5.),
                    c + vec2(5., -5.), c + vec2(5., 2.), c + vec2(4., 2.),
                ], stroke));
                outline(p, rect(c.x - 5., c.y - 3., 8., 8.), 0, ink);
            }
            1 => outline(p, Rect::from_center_size(c, vec2(10., 10.)), 0, ink),
            _ => {
                for dy in [-4.5, 4.5] {
                    let diagonal = vec2(4.5, dy);
                    p.line_segment([c - diagonal, c + diagonal], stroke);
                }
            }
        }
    }
}

fn titlebar(ui: &Ui, width: f32, view: &View, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let mark = rect(12., 9., 18., 18.);
    p.rect_filled(mark, 4, INK);
    p.text(mark.center(), Align2::CENTER_CENTER, "H", primary(13.), DARK);
    fitted(p, rect(38., 0., 102., TITLE), Align2::LEFT_CENTER, "HangGangView", primary(12.5), INK);

    let controls_left = width - 3. * 44.;
    let mut drag_end = controls_left;
    if let RoomState::Active(room) = &view.room {
        let compact = width < 880.;
        let count = format!("스쿼드 {}/4", room.peers.len() + 1);
        status_pill(p, rect(146., 7., 90., 22.), &count, GREEN);
        if view.live {
            let live = format!("공유 중 · {}", view.config.preset.label());
            status_pill(p, rect(242., 7., 128., 22.), &live, RED);
        }
        let leave = rect(controls_left - 62., 5., 56., 26.);
        let copy_width = if compact { 80. } else { 110. };
        let copy = rect(leave.left() - 4. - copy_width, 5., copy_width, 26.);
        drag_end = copy.left() - 4.;
        let text = match (view.copied, compact) {
            (true, _) => "복사됨 ✓",
            (_, true) => "코드 복사",
            _ => "초대 코드 복사",
        };
        if button(ui, copy, "copy_invite", text, ELEV) {
            actions.push(UiAction::Copy);
        }
        let exit = hit(ui, leave, "leave");
        if exit.hovered() {
            p.rect_filled(leave, 7, STOP);
        }
        label(p, leave.center(), Align2::CENTER_CENTER, "나가기", 12.5,
              if exit.hovered() { STOP_INK } else { SECONDARY });
        if exit.clicked() {
            actions.push(UiAction::Leave);
        }
    }
    let drag_rect = rect(RESIZE_MARGIN, RESIZE_MARGIN, drag_end - RESIZE_MARGIN,
                         TITLE - RESIZE_MARGIN);
    let drag = ui.interact(drag_rect, ui.id().with("drag"), Sense::click_and_drag());
    if drag.double_clicked() {
        actions.push(UiAction::ToggleMaximize);
    } else if drag.drag_started_by(PointerButton::Primary) {
        actions.push(UiAction::DragWindow);
    }
    window_buttons(ui, controls_left, view.maximized, actions);
    p.line_segment([pos2(0., TITLE - 0.5), pos2(width, TITLE - 0.5)],
                   Stroke::new(1.0_f32, *HAIRLINE));
}

fn input(ui: &mut Ui, area: Rect, value: &mut String, hint: &str, limit: usize) -> Response {
    ui.painter().rect_filled(area, 8, ELEV);
    let field = TextEdit::singleline(value)
        .frame(false)
        .margin(egui::Margin::symmetric(12, 0))
        .min_size(area.size())
        .vertical_align(egui::Align::Center)
        .font(FontId::proportional(13.0))
        .desired_width(area.width() - 24.0)
        .char_limit(limit)
        .text_color(INK)
        .hint_text(egui::RichText::new(hint).color(MUTED).size(13.0_f32));
    let response = ui.put(area, field);
    let ring = if response.has_focus() {
        Color::from_rgba_unmultiplied(255, 255, 255, 68)
    } else {
        *HAIRLINE
    };
    outline(ui.painter(), area, 8, ring);
    response
}

fn lobby(ui: &mut Ui, screen: Rect, view: &mut View, actions: &mut Vec<UiAction>) {
    let card = Rect::from_center_size(screen.center(), vec2(380., 340.));
    panel(ui.painter(), card, 12);
    let x = card.left() + 28.;
    let y = card.top();
    ui.painter().text(pos2(x, y + 38.), Align2::LEFT_CENTER, "HangGangView", primary(24.), INK);
    label(ui.painter(), pos2(x, y + 66.), Align2::LEFT_CENTER,
          "1–4인 초경량 P2P 화면 공유", 13., SECONDARY);
    if matches!(view.room, RoomState::Connecting) {
        label(ui.painter(), card.center(), Align2::CENTER_CENTER, "방에 연결 중…", 14., SECONDARY);
        if button(ui, rect(x, y + 236., 324., 40.), "cancel", "취소", ELEV) {
            actions.push(UiAction::Leave);
        }
        return;
    }
    label(ui.painter(), pos2(x, y + 102.), Align2::LEFT_CENTER, "닉네임", 12., SECONDARY);
    input(ui, rect(x, y + 117., 324., 38.), &mut view.config.nickname, "닉네임", 24);
    if button(ui, rect(x, y + 167., 324., 42.), "host", "방 만들기", INK) {
        actions.push(UiAction::Host);
    }
    ui.painter().line_segment([pos2(x, y + 223.), pos2(x + 324., y + 223.)],
                              Stroke::new(1.0_f32, *HAIRLINE));
    let invite = input(ui, rect(x, y + 237., 248., 40.), &mut view.ticket,
                       "초대 코드 붙여넣기 (HGV1-...)", 90_000);
    if button(ui, rect(x + 256., y + 237., 68., 40.), "join", "입장", ELEV)
        || invite.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
    {
        actions.push(UiAction::Join);
    }
    if let Some(message) = &view.last_error {
        error(ui, rect(x, y + 288., 324., 32.), message, actions);
    }
}

fn vacant_outline(p: &Painter, card: Rect) {
    let r = card.shrink(0.5);
    // Approximate each 10 pt corner with three chords, then close the path.
    let (a, b, c, d) = (r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom());
    let path = [
        a + vec2(10., 0.), b + vec2(-10., 0.), b + vec2(-5., 1.34), b + vec2(-1.34, 5.),
        b + vec2(0., 10.), c + vec2(0., -10.), c + vec2(-1.34, -5.), c + vec2(-5., -1.34),
        c + vec2(-10., 0.), d + vec2(10., 0.), d + vec2(5., -1.34), d + vec2(1.34, -5.),
        d + vec2(0., -10.), a + vec2(0., 10.), a + vec2(1.34, 5.), a + vec2(5., 1.34),
        a + vec2(10., 0.),
    ];
    p.extend(egui::Shape::dashed_line(&path, Stroke::new(1.0_f32, *HAIRLINE), 5., 4.));
}

fn presence(ui: &Ui, area: Rect, room: &ActiveRoom, live: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let center = area.center();
    let width = area.width().min(560.);
    let slot_w = (width - 30.) / MAX_ROOM_PEERS as f32;
    let left = center.x - width * 0.5;
    let top = center.y - 96.;
    let mut peers = room.peers.iter().filter(|p| p.connected);
    for slot in 0..MAX_ROOM_PEERS {
        let card = rect(left + slot as f32 * (slot_w + 10.), top, slot_w, 112.);
        let x = card.center().x;
        let (name, status) = if slot == 0 {
            (room.self_name.as_str(), if live { "공유 중" } else { "대기 중" }.to_owned())
        } else if let Some(peer) = peers.next() {
            let status = if peer.video_paused_by_me {
                "일시정지됨".into()
            } else {
                format!("연결됨 · {}ms", peer.rtt_ms)
            };
            (peer.name.as_str(), status)
        } else {
            vacant_outline(p, card);
            label(p, pos2(x, top + 36.), Align2::CENTER_CENTER, "빈 슬롯", 13., MUTED);
            let copy = rect(x - 40., top + 55., 80., 30.);
            if button(ui, copy, ("invite", slot), "초대 복사", ELEV) {
                actions.push(UiAction::Copy);
            }
            continue;
        };
        panel(p, card, 10);
        let avatar = pos2(x, top + 31.);
        p.circle_filled(avatar, 17., ACTIVE);
        let initial = name.trim().chars().next().unwrap_or('?');
        p.text(avatar, Align2::CENTER_CENTER, initial, primary(15.), INK);
        let line = rect(card.left() + GAP, top + 54., slot_w - 2. * GAP, 20.);
        if slot == 0 {
            let suffix = p.layout_no_wrap(" (나)".into(), primary(13.), INK);
            let nick = fit_text(p, name, primary(13.), INK, line.width() - suffix.size().x);
            let start = line.center() - (nick.size() + vec2(suffix.size().x, 0.)) * 0.5;
            p.galley(start + vec2(nick.size().x, 0.), suffix, INK);
            p.galley(start, nick, INK);
        } else {
            fitted(p, line, Align2::CENTER_CENTER, name, primary(13.), INK);
        }
        fitted(p, line.translate(vec2(0., 23.)), Align2::CENTER_CENTER,
               &status, FontId::proportional(12.), SECONDARY);
    }
    p.text(center + vec2(0., 51.), Align2::CENTER_CENTER,
           "공유 중인 팀원 화면이 없습니다", primary(15.), INK);
    label(p, center + vec2(0., 78.), Align2::CENTER_CENTER,
          "F9 또는 아래 버튼으로 내 화면을 공유하세요", 12.5, MUTED);
}

// Keep the 16pt glyph grid centered on a device pixel at fractional DPI.
fn icon_center(p: &Painter, c: Pos2) -> Pos2 {
    let scale = p.ctx().pixels_per_point();
    pos2((c.x * scale).round() / scale, (c.y * scale).round() / scale)
}

fn speaker(p: &Painter, center: Pos2, muted: bool) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.3_f32, if muted { SECONDARY } else { INK });
    p.add(egui::Shape::closed_line(vec![
        c + vec2(-7., -2.), c + vec2(-4., -2.), c + vec2(0., -5.),
        c + vec2(0., 5.), c + vec2(-4., 2.), c + vec2(-7., 2.),
    ], stroke));
    if muted {
        for sign in [-1., 1.] {
            p.line_segment([c + vec2(3., sign * 2.), c + vec2(7., -sign * 2.)], stroke);
        }
    } else {
        for (x, y) in [(2., 2.), (5., 4.)] {
            p.add(egui::Shape::line(vec![
                c + vec2(x, -y), c + vec2(x + 1., 0.), c + vec2(x, y),
            ], stroke));
        }
    }
}

#[derive(Clone, Copy, Hash)]
enum Location {
    Badge,
    Hud,
    Mixer,
}

fn mute_button(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, actions: &mut Vec<UiAction>) {
    if surface(ui, area, ("mute", location, &peer.id), Color::TRANSPARENT).clicked() {
        actions.push(UiAction::Mute(peer.id.clone()));
    }
    speaker(ui.painter(), area.center(), peer.audio_muted_by_me);
}

fn pause_button(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, actions: &mut Vec<UiAction>) {
    if surface(ui, area, ("pause", location, &peer.id), Color::TRANSPARENT).clicked() {
        actions.push(UiAction::Pause(peer.id.clone()));
    }
    let p = ui.painter();
    let c = icon_center(p, area.center());
    if peer.video_paused_by_me {
        p.add(egui::Shape::convex_polygon(vec![
            c + vec2(-4., -6.), c + vec2(6., 0.), c + vec2(-4., 6.),
        ], INK, Stroke::NONE));
    } else {
        for dx in [-3., 3.] {
            p.rect_filled(Rect::from_center_size(c + vec2(dx, 0.), vec2(2., 10.)), 1, INK);
        }
    }
}

fn focus_icon(p: &Painter, center: Pos2, focused: bool) {
    let c = icon_center(p, center);
    for dx in [-1., 1.] {
        for dy in [-1., 1.] {
            if focused {
                p.rect_filled(Rect::from_center_size(c + vec2(dx * 3., dy * 3.), vec2(4., 4.)), 1, INK);
            } else {
                let corner = c + vec2(dx * 6., dy * 6.);
                p.add(egui::Shape::line(vec![
                    corner - vec2(dx * 4., 0.), corner, corner - vec2(0., dy * 4.),
                ], Stroke::new(1.4_f32, INK)));
            }
        }
    }
}

fn gain_change(raw: f32, current: f32) -> Option<f32> {
    let q = (raw.clamp(0., MAX_GAIN) * 100.).round() / 100.;
    ((q - current).abs() >= 0.005).then_some(q)
}

fn slider_id(ui: &Ui, location: Location, id: &PeerId) -> Id {
    ui.id().with(("volume", location, id))
}

fn volume_slider(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, actions: &mut Vec<UiAction>) {
    let slider = ui.interact(area, slider_id(ui, location, &peer.id), Sense::click_and_drag())
        .on_hover_cursor(CursorIcon::PointingHand);
    let track = area.shrink2(vec2(5., 0.));
    // Keep pointer mapping stable through reflow, including the release sample.
    let geometry = (track.left(), track.width());
    let lock = slider.id.with("drag_track");
    let (left, width) = if slider.drag_stopped() {
        ui.ctx().data_mut(|d| d.remove_temp::<(f32, f32)>(lock)).unwrap_or(geometry)
    } else if slider.drag_started() {
        ui.ctx().data_mut(|d| d.insert_temp(lock, geometry));
        geometry
    } else if slider.dragged() {
        ui.ctx().data(|d| d.get_temp(lock)).unwrap_or(geometry)
    } else {
        geometry
    };
    if let Some(cursor) = slider.interact_pointer_pos() {
        let raw = (cursor.x - left) / width * MAX_GAIN;
        if let Some(q) = gain_change(raw, peer.audio_volume) {
            actions.push(UiAction::Gain(peer.id.clone(), q));
        }
    }
    let p = ui.painter();
    let knob = track.left_center() + vec2(track.width() * peer.audio_volume / MAX_GAIN, 0.);
    let tone = if peer.audio_muted_by_me { SECONDARY } else { INK };
    p.line_segment([track.left_center(), track.right_center()], Stroke::new(2.0_f32, MUTED));
    p.line_segment([track.left_center(), knob], Stroke::new(2.0_f32, tone));
    p.circle_filled(knob, if slider.hovered() || slider.dragged() { 4.5 } else { 3.5 }, tone);
}

fn controls(ui: &Ui, tile: Rect, peer: &RemotePeer, focused: bool, actions: &mut Vec<UiAction>) -> Rect {
    let p = ui.painter();
    let stats = tile.width() >= 290.;
    let width = if stats { 272. } else { 170. };
    let bar = rect(tile.right() - width - GAP, tile.top() + GAP, width, 34.);
    p.rect_filled(bar, 6, *HUD);
    if stats {
        let text = if peer.fps > 0. {
            format!("{:.0}fps · {}ms", peer.fps, peer.rtt_ms)
        } else {
            format!("{}ms", peer.rtt_ms)
        };
        let area = rect(bar.left() + GAP, bar.top(), 94., bar.height());
        fitted(p, area, Align2::CENTER_CENTER, &text, FontId::monospace(11.), SECONDARY);
    }
    let x = bar.right() - 167.;
    let y = bar.top() + 2.;
    mute_button(ui, rect(x, y, 30., 30.), peer, Location::Hud, actions);
    volume_slider(ui, rect(x + 31., y, 70., 30.), peer, Location::Hud, actions);
    pause_button(ui, rect(x + 102., y, 30., 30.), peer, Location::Hud, actions);
    let focus = rect(x + 134., y, 30., 30.);
    if surface(ui, focus, ("focus", &peer.id), Color::TRANSPARENT).clicked() {
        actions.push(UiAction::ToggleFocus(peer.id.clone()));
    }
    focus_icon(p, focus.center(), focused);
    bar
}

fn tile_hud(ui: &Ui, area: Rect, peer: &RemotePeer, view: &View, focused: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let ready = view.ready_video_peers.contains(&peer.id);
    if !ready {
        p.rect_filled(area, 8, Color::from_rgb(11, 11, 13));
        label(p, area.center(), Align2::CENTER_CENTER, "연결 중…", 12.5, MUTED);
    }
    // Register the tile first so its child controls have hit-test priority.
    let tile = hit(ui, area, ("tile", &peer.id));
    let padding = if peer.audio_live { 54. } else { 29. };
    let name = fit_text(p, &peer.name, primary(13.), INK, area.width() - 2. * GAP - padding);
    let badge = rect(area.left() + GAP, area.bottom() - 40., name.size().x + padding, 32.);
    p.rect_filled(badge, 6, *HUD);
    p.circle_filled(badge.left_center() + vec2(11., 0.), 2., if ready { GREEN } else { MUTED });
    p.galley(badge.left_center() + vec2(19., -name.size().y * 0.5), name, INK);
    if peer.audio_live {
        let mute = rect(badge.right() - 32., badge.top(), 32., 32.);
        mute_button(ui, mute, peer, Location::Badge, actions);
    }

    let hover = ui.rect_contains_pointer(area) && !view.dock_mode.is_popup();
    let slider_id = slider_id(ui, Location::Hud, &peer.id);
    // egui clears dragged_id on the release pass. Sample that final position too.
    let dragging_this_slider = ui.ctx().dragged_id() == Some(slider_id)
        || ui.ctx().drag_stopped_id() == Some(slider_id);
    let hud = (hover || dragging_this_slider).then(|| controls(ui, area, peer, focused, actions));
    if tile.clicked() && !dragging_this_slider && tile.interact_pointer_pos().is_some_and(|pos| {
        !badge.contains(pos) && hud.is_none_or(|bar| !bar.contains(pos))
    }) {
        actions.push(UiAction::ToggleFocus(peer.id.clone()));
    }
}

fn stage(ui: &Ui, area: Rect, room: &ActiveRoom, view: &View, out: &mut UiOutput) {
    let bounds = TileRect { x: area.left(), y: area.top(), width: area.width(), height: area.height() };
    let peers = room.visible_video_peers();
    out.video_tiles = compute_tile_layout(bounds, &peers, &room.layout, GAP);
    if out.video_tiles.is_empty() {
        presence(ui, area, room, view.live, &mut out.actions);
        return;
    }
    let focused = matches!(room.layout, LayoutMode::Focused(_));
    let scale = ui.ctx().pixels_per_point();
    for tile in &mut out.video_tiles {
        let r = &mut tile.rect;
        if let Some(peer) = room.peers.iter().find(|p| p.id == tile.peer_id) {
            tile_hud(ui, rect(r.x, r.y, r.width, r.height), peer, view, focused, &mut out.actions);
        }
        r.x *= scale;
        r.y *= scale;
        r.width *= scale;
        r.height *= scale;
    }
}

fn dock_rect(screen: Rect) -> Rect {
    let width = (screen.width() - 2. * GAP).min(864.);
    rect(screen.center().x - width * 0.5, screen.bottom() - GAP - DOCK, width, DOCK)
}

struct ShareLayout {
    share: Rect,
    source: Rect,
    quality: Rect,
    audio: Rect,
    mixer: Rect,
}

impl ShareLayout {
    fn new(area: Rect, compact: bool) -> Self {
        let [share_w, quality_w, audio_w, mixer_w] = if compact {
            [96., 104., 84., 58.]
        } else {
            [138., 120., 102., 78.]
        };
        let inner = area.shrink(GAP);
        let control = |left, width| rect(left, inner.top(), width, inner.height());
        let share = control(inner.left(), share_w);
        let mixer = control(inner.right() - mixer_w, mixer_w);
        let audio = control(mixer.left() - CONTROL_GAP - audio_w, audio_w);
        let quality = control(audio.left() - CONTROL_GAP - quality_w, quality_w);
        let x = share.right() + CONTROL_GAP;
        let source = control(x, (quality.left() - CONTROL_GAP - x).max(110.));
        Self { share, source, quality, audio, mixer }
    }
}

fn share_button(ui: &Ui, area: Rect, live: bool, actions: &mut Vec<UiAction>) {
    let (id, title, fill, tone, action) = if live {
        ("share_stop", "공유 중지 · F9", STOP, STOP_INK, UiAction::StopShare)
    } else {
        ("share_start", "공유 시작 · F9", INK, DARK, UiAction::StartShare)
    };
    if surface(ui, area, id, fill).clicked() {
        actions.push(action);
    }
    let p = ui.painter();
    let mut line = p.layout_no_wrap(title.into(), primary(14.), tone);
    let minimum_padding = if live { 24. } else { 12. };
    if area.width() <= 92. || line.size().x + minimum_padding > area.width() {
        let short = if live { "중지 F9" } else { "공유 F9" };
        line = p.layout_no_wrap(short.into(), primary(14.), tone);
    }
    let at = area.center() - line.size() * 0.5 + vec2(if live { 6. } else { 0. }, 0.);
    if live {
        p.circle_filled(pos2(at.x - 9., area.center().y), 3., RED);
    }
    p.galley(at, line, tone);
}

fn chevron(p: &Painter, center: Pos2) {
    let c = icon_center(p, center);
    p.add(egui::Shape::line(vec![
        c + vec2(-4., -2.), c + vec2(0., 2.), c + vec2(4., -2.),
    ], Stroke::new(1.4_f32, SECONDARY)));
}

fn monitor_icon(p: &Painter, center: Pos2) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.2_f32, SECONDARY);
    p.rect_stroke(rect(c.x - 7., c.y - 6., 14., 10.), 2, stroke, StrokeKind::Inside);
    p.line_segment([c + vec2(0., 4.), c + vec2(0., 6.)], stroke);
    p.line_segment([c + vec2(-3., 6.), c + vec2(3., 6.)], stroke);
}

fn mixer_icon(p: &Painter, center: Pos2) {
    let c = icon_center(p, center);
    for dy in [-4., 0., 4.] {
        let row = c + vec2(0., dy);
        p.line_segment([row - vec2(6., 0.), row + vec2(6., 0.)], Stroke::new(1.0_f32, SECONDARY));
        p.circle_filled(row + vec2(if dy == 0. { 3. } else { -2. }, 0.), 1.6, INK);
    }
}

fn share_dock(ui: &Ui, layout: &ShareLayout, room: &ActiveRoom, view: &View, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    share_button(ui, layout.share, view.live, actions);
    let source = layout.source;
    let open = matches!(view.dock_mode, DockMode::Source { .. });
    if surface(ui, source, "source", if open { ACTIVE } else { ELEV }).clicked() {
        actions.push(UiAction::SetDock(DockMode::Source { start_after_select: false }));
    }
    monitor_icon(p, source.left_center() + vec2(18., 0.));
    chevron(p, source.right_center() - vec2(17., 0.));
    let title = view.selected.as_ref().map_or("창 선택", |t| t.title.as_str());
    let text = rect(source.left() + 34., source.top(), source.width() - 64., source.height());
    fitted(p, text, Align2::LEFT_CENTER, title, FontId::proportional(13.), INK);

    let quality = layout.quality;
    let fill = if view.dock_mode == DockMode::Quality { ACTIVE } else { ELEV };
    if surface(ui, quality, "quality", fill).clicked() {
        actions.push(UiAction::SetDock(DockMode::Quality));
    }
    label(p, quality.center() - vec2(9., 0.), Align2::CENTER_CENTER,
          view.config.preset.label(), 13., INK);
    chevron(p, quality.right_center() - vec2(16., 0.));

    let audio = layout.audio;
    let on = view.config.share_game_audio && !view.audio_failed;
    if surface(ui, audio, "audio", if on { *AUDIO_ON_BG } else { ELEV }).clicked() {
        actions.push(UiAction::ToggleAudio);
    }
    let c = audio.center();
    speaker(p, c - vec2(24., 0.), !on);
    label(p, c + vec2(6., 0.), Align2::CENTER_CENTER, "게임음", 13., if on { INK } else { SECONDARY });
    if on {
        outline(p, audio, 8, *AUDIO_ON_BORDER);
        p.circle_filled(c + vec2(33., 0.), 2., GREEN);
    } else if view.audio_failed {
        p.circle_filled(c + vec2(33., 0.), 2., RED);
    }

    let mixer = layout.mixer;
    if surface(ui, mixer, "mixer", ELEV).clicked() {
        actions.push(UiAction::SetDock(DockMode::Mixer));
    }
    mixer_icon(p, mixer.center() - vec2(16., 0.));
    label(p, mixer.center() + vec2(9., 0.), Align2::CENTER_CENTER, "믹서", 13., INK);
    if room.peers.iter().any(|peer| peer.video_paused_by_me || peer.audio_muted_by_me) {
        p.circle_filled(mixer.right_top() + vec2(-6., 6.), 2., STOP_INK);
    }
}

fn mixer_slot(ui: &Ui, slot: Rect, peer: &RemotePeer, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let name = rect(slot.left() + 6., slot.top(), slot.width() - 54., 18.);
    fitted(p, name, Align2::LEFT_CENTER, &peer.name, primary(13.), INK);
    p.text(pos2(slot.right() - 6., name.center().y), Align2::RIGHT_CENTER,
           format!("{:.0}%", peer.audio_volume * 100.), FontId::monospace(11.), SECONDARY);
    let y = slot.bottom() - 30.;
    let mute = rect(slot.left(), y, 30., 30.);
    let pause = rect(slot.right() - 30., y, 30., 30.);
    let slider = rect(mute.right(), y, slot.width() - 60., 30.);
    mute_button(ui, mute, peer, Location::Mixer, actions);
    volume_slider(ui, slider, peer, Location::Mixer, actions);
    pause_button(ui, pause, peer, Location::Mixer, actions);
}

fn mixer_dock(ui: &Ui, area: Rect, room: &ActiveRoom, view: &View, actions: &mut Vec<UiAction>) {
    let inner = area.shrink(GAP);
    let share = rect(inner.left(), inner.top(), 92., inner.height());
    let close = rect(inner.right() - 58., inner.top(), 58., inner.height());
    share_button(ui, share, view.live, actions);
    if button(ui, close, "close_mixer", "닫기", ELEV) {
        actions.push(UiAction::SetDock(DockMode::Share));
    }
    let peers = room.peers.iter().filter(|p| p.connected);
    let count = peers.clone().count();
    if count == 0 {
        label(ui.painter(), pos2((share.right() + close.left()) * 0.5, area.center().y),
              Align2::CENTER_CENTER, "접속 중인 팀원이 없습니다", 13., MUTED);
        return;
    }
    let stride = (close.left() - share.right() - CONTROL_GAP) / count as f32;
    for (index, peer) in peers.enumerate() {
        let left = share.right() + CONTROL_GAP + stride * index as f32;
        let slot = rect(left, area.top() + 2., stride - CONTROL_GAP, 48.);
        if index > 0 {
            let x = left - CONTROL_GAP * 0.5;
            ui.painter().line_segment([pos2(x, inner.top()), pos2(x, inner.bottom())],
                                      Stroke::new(1.0_f32, *HAIRLINE));
        }
        mixer_slot(ui, slot, peer, actions);
    }
}

fn popup_rect(screen: Rect, anchor: Rect, width: f32, height: f32) -> Rect {
    let bounds = screen.shrink(GAP);
    let w = width.min(bounds.width());
    let h = height.min(bounds.height());
    let x = anchor.left().clamp(bounds.left(), bounds.right() - w);
    let y = (anchor.top() - 2. * GAP - h).clamp(bounds.top(), bounds.bottom() - h);
    rect(x, y, w, h)
}

fn source_popup_height(windows: usize, has_error: bool) -> f32 {
    let (max_rows, extra) = if has_error { (6, 30. + GAP) } else { (7, 0.) };
    54. + extra + windows.clamp(1, max_rows) as f32 * 36.
}

fn source_popup(ui: &mut Ui, area: Rect, view: &View, actions: &mut Vec<UiAction>) {
    let title = if view.live {
        "공유할 창 변경"
    } else if view.dock_mode.share_after_select(view.live) {
        "창을 선택하면 바로 공유를 시작합니다"
    } else {
        "공유할 창"
    };
    let header = rect(area.left() + 16., area.top() + 8., area.width() - 112., 30.);
    fitted(ui.painter(), header, Align2::LEFT_CENTER, title, primary(13.), INK);
    if button(ui, rect(area.right() - 86., header.top(), 78., 30.), "refresh", "새로고침", ELEV) {
        actions.push(UiAction::Refresh);
    }
    let mut list = area.shrink(GAP);
    list.min.y = header.bottom() + GAP;
    if let Some(message) = &view.last_error {
        let row = rect(list.left(), list.top(), list.width(), 30.);
        error(ui, row, message, actions);
        list.min.y = row.bottom() + GAP;
    }
    if view.windows.is_empty() {
        label(ui.painter(), list.center(), Align2::CENTER_CENTER, "선택할 창이 없습니다", 13., SECONDARY);
        return;
    }
    let mut child = ui.new_child(UiBuilder::new().max_rect(list));
    child.set_clip_rect(list);
    child.spacing_mut().item_spacing.y = 0.;
    egui::ScrollArea::vertical().max_height(list.height())
        .show_rows(&mut child, 36., view.windows.len(), |ui, range| {
            for index in range {
                let window = &view.windows[index];
                let (_, row) = ui.allocate_space(vec2(ui.available_width(), 36.));
                let selected = view.selected.as_ref().is_some_and(|w| {
                    w.hwnd == window.hwnd && w.pid == window.pid
                });
                let bg = if selected { ACTIVE } else { Color::TRANSPARENT };
                if surface(ui, row, ("target", window.hwnd, window.pid), bg).clicked() {
                    actions.push(UiAction::Select(index));
                }
                let p = ui.painter();
                if window.is_game_priority {
                    p.circle_filled(row.left_center() + vec2(10., 0.), 2., GREEN);
                }
                let name = rect(row.left() + 20., row.top(), row.width() - 146., 36.);
                let exe = rect(row.right() - 118., row.top(), 106., 36.);
                fitted(p, name, Align2::LEFT_CENTER, &window.title, FontId::proportional(13.), INK);
                fitted(p, exe, Align2::RIGHT_CENTER, &window.exe_name, FontId::proportional(11.), MUTED);
            }
        });
}

fn quality_popup(ui: &Ui, area: Rect, current: StreamPreset, actions: &mut Vec<UiAction>) {
    for (i, preset) in StreamPreset::ALL.into_iter().enumerate() {
        let row = rect(area.left() + GAP, area.top() + GAP + i as f32 * 36., area.width() - 2. * GAP, 36.);
        let fill = if preset == current { ACTIVE } else { Color::TRANSPARENT };
        if surface(ui, row, ("preset", i), fill).clicked() {
            actions.push(UiAction::Quality(preset));
        }
        label(ui.painter(), row.left_center() + vec2(12., 0.), Align2::LEFT_CENTER,
              preset.label(), 13., INK);
        if preset == current {
            ui.painter().circle_filled(row.right_center() - vec2(14., 0.), 2.5, GREEN);
        }
    }
}

fn popup(ui: &mut Ui, screen: Rect, layout: &ShareLayout, view: &View, actions: &mut Vec<UiAction>) {
    let area = match view.dock_mode {
        DockMode::Source { .. } => {
            let height = source_popup_height(view.windows.len(), view.last_error.is_some());
            popup_rect(screen, layout.source, 392., height)
        }
        DockMode::Quality => popup_rect(screen, layout.quality, 144., 16. + 36. * StreamPreset::ALL.len() as f32),
        _ => return,
    };
    // Paint last. The backdrop owns outside clicks, including clicks on the
    // originating button. Discard background responses from the opening frame
    // too, since egui hit-tests the previous frame's widget rectangles.
    actions.clear();
    ui.interact(screen, ui.id().with("backdrop"), Sense::click_and_drag());
    if ui.input(|i| i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !area.contains(p))) {
        actions.push(UiAction::SetDock(DockMode::Share));
        return;
    }
    panel(ui.painter(), area, 10);
    if view.dock_mode == DockMode::Quality {
        quality_popup(ui, area, view.config.preset, actions);
    } else {
        source_popup(ui, area, view, actions);
    }
}

pub fn show(ctx: &Context, view: &mut View) -> UiOutput {
    let mut out = UiOutput::default();
    // Keep the central frame transparent so the D3D11 video pass stays visible.
    egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
        let screen = ui.max_rect();
        titlebar(ui, screen.width(), view, &mut out.actions);
        let RoomState::Active(room) = &view.room else {
            lobby(ui, screen, view, &mut out.actions);
            return;
        };
        let dock = dock_rect(screen);
        let stage_rect = rect(GAP, TITLE + GAP, screen.width() - 2. * GAP, dock.top() - TITLE - 2. * GAP);
        stage(ui, stage_rect, room, view, &mut out);
        if let Some(message) = view.last_error.as_deref().filter(|_| !view.dock_mode.is_popup()) {
            let pill = rect(screen.center().x - 210., TITLE + GAP + 4.0, 420., 32.);
            error(ui, pill, message, &mut out.actions);
        }
        panel(ui.painter(), dock, 10);
        if view.dock_mode == DockMode::Mixer {
            mixer_dock(ui, dock, room, view, &mut out.actions);
        } else {
            let layout = ShareLayout::new(dock, screen.width() < 880.);
            share_dock(ui, &layout, room, view, &mut out.actions);
            popup(ui, screen, &layout, view, &mut out.actions);
        }
        if ui.input(|i| i.key_pressed(Key::Escape)) {
            out.actions.clear();
            out.actions.extend(view.dock_mode.escape(&room.layout));
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selecting_a_source_only_starts_on_request_or_during_a_broadcast() {
        let select = DockMode::Source { start_after_select: false };
        let share = DockMode::Source { start_after_select: true };
        assert!(!select.share_after_select(false));
        assert!(select.share_after_select(true));
        assert!(share.share_after_select(false));
        assert!(share.share_after_select(true));
    }

    #[test]
    fn escape_dismisses_the_current_dock_before_leaving_focus() {
        let id = PeerId("friend".into());
        let layout = LayoutMode::Focused(id.clone());
        assert_eq!(DockMode::default(), DockMode::Share);
        for mode in [
            DockMode::Source { start_after_select: true },
            DockMode::Source { start_after_select: false },
            DockMode::Quality,
            DockMode::Mixer,
        ] {
            assert!(matches!(mode.escape(&layout), Some(UiAction::SetDock(DockMode::Share))));
        }
        assert!(matches!(DockMode::Share.escape(&layout), Some(UiAction::ToggleFocus(peer)) if peer == id));
        assert!(DockMode::Share.escape(&LayoutMode::AutoGrid).is_none());
    }

    #[test]
    fn gain_is_bounded_and_only_changes_at_percent_steps() {
        assert_eq!(gain_change(0.804, 0.8), None);
        assert_eq!(gain_change(0.806, 0.8), Some(0.81));
        assert_eq!(gain_change(0.806, 0.81), None);
        assert_eq!(gain_change(-0.5, 0.8), Some(0.0));
        assert_eq!(gain_change(1.6, 0.8), Some(1.5));
    }

    #[test]
    fn dock_controls_and_popups_fit_at_both_sides_of_the_breakpoint() {
        for (width, height) in [
            (660., 440.), (800., 520.), (879., 440.), (880., 440.),
            (1180., 720.), (1920., 1080.), (2560., 1440.),
        ] {
            let screen = rect(0., 0., width, height);
            let dock = dock_rect(screen);
            let layout = ShareLayout::new(dock, width < 880.);
            let controls = [layout.share, layout.source, layout.quality, layout.audio, layout.mixer];
            assert!(layout.source.width() >= 110.);
            assert!(controls.iter().all(|r| dock.shrink(GAP).contains_rect(*r)));
            assert!(controls.windows(2).all(|pair| pair[0].right() + CONTROL_GAP <= pair[1].left()));
            for popup in [
                popup_rect(screen, layout.source, 392., source_popup_height(10, false)),
                popup_rect(screen, layout.source, 392., source_popup_height(10, true)),
                popup_rect(screen, layout.quality, 144., 124.),
            ] {
                assert!(screen.shrink(GAP).contains_rect(popup));
                assert!(popup.bottom() <= dock.top() - GAP);
            }
        }
    }
}

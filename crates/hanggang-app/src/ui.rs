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

// The D3D11 GUI pass blends premultiplied bytes into a UNORM backbuffer.
// Match CSS sRGB compositing here. Linear premultiplication would turn a
// white 6% hairline into a much brighter edge on this surface.
const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    const fn channel(c: u8, a: u8) -> u8 {
        ((c as u16 * a as u16 + 127) / 255) as u8
    }
    Color::from_rgba_premultiplied(channel(r, a), channel(g, a), channel(b, a), a)
}

const fn white(alpha: u8) -> Color {
    Color::from_rgba_premultiplied(alpha, alpha, alpha, alpha)
}

const VOID: Color = Color::from_rgb(8, 8, 10);
const PANEL: Color = Color::from_rgb(17, 17, 21);
static DOCK_BG: LazyLock<Color> = LazyLock::new(|| Color::from_rgba_unmultiplied(18, 18, 22, 242));
const POPOVER_BG: Color = Color::from_rgb(22, 22, 27);
const SLOT_BG: Color = Color::from_rgb(18, 18, 22);
const PILL: Color = Color::from_rgb(20, 20, 24);
const INPUT_BG: Color = Color::from_rgb(25, 25, 31);
const TAB_TRACK: Color = Color::from_rgb(24, 24, 30);
const TAB_ACTIVE: Color = Color::from_rgb(38, 38, 47);
const DOCK_BTN: Color = Color::from_rgb(27, 27, 33);
const HOVER: Color = Color::from_rgb(36, 36, 44);
const ACTIVE: Color = Color::from_rgb(46, 46, 56);
const HAIRLINE: Color = white(21);
const BTN_BORDER: Color = white(16);
const POP_BORDER: Color = white(28);
const INK: Color = Color::from_rgb(244, 244, 246);
const SECONDARY: Color = Color::from_rgb(166, 166, 178);
const MUTED: Color = Color::from_rgb(142, 142, 155);
const DARK: Color = Color::from_rgb(11, 11, 13);
const BRAND_INK: Color = Color::from_rgb(9, 9, 11);
const GREEN: Color = Color::from_rgb(34, 197, 94);
const RED: Color = Color::from_rgb(239, 68, 68);
const STOP: Color = Color::from_rgb(40, 21, 23);
const STOP_HOVER: Color = Color::from_rgb(56, 27, 30);
const STOP_BORDER: Color = rgba(239, 68, 68, 82);
const STOP_INK: Color = Color::from_rgb(254, 202, 202);
const HUD_BG: Color = rgba(10, 10, 14, 218);
const HUD_BORDER: Color = white(22);
const AUDIO_ON_BG: Color = rgba(34, 197, 94, 24);
const AUDIO_ON_BORDER: Color = rgba(34, 197, 94, 72);

pub const RESIZE_MARGIN: f32 = 6.0;
const TITLE: f32 = 40.0;
const DOCK: f32 = 48.0;
const COMPACT_BELOW: f32 = 820.;
const MIXER_HEIGHT: f32 = 58.0;
const DOCK_BOTTOM: f32 = 14.0;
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
    pub lobby_join_mode: bool,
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
    v.extreme_bg_color = INPUT_BG;
    v.window_stroke = Stroke::NONE;
    v.window_corner_radius = 8.into();
    v.window_shadow = Default::default();
    v.popup_shadow = Default::default();
    v.override_text_color = Some(INK);
    v.selection.bg_fill = Color::from_gray(70);
    v.selection.stroke = Stroke::new(1.0_f32, INK);
    for (widget, fill) in [
        (&mut v.widgets.noninteractive, PANEL), (&mut v.widgets.inactive, DOCK_BTN),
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

fn framed(p: &Painter, area: Rect, radius: u8, fill: Color, border: Color) {
    p.rect_filled(area, radius, fill);
    outline(p, area, radius, border);
}

fn shadow(p: &Painter, area: Rect, radius: u8, y: i8, blur: u8, alpha: u8) {
    let shadow = egui::epaint::Shadow {
        offset: [0, y], blur, spread: 0, color: Color::from_black_alpha(alpha),
    };
    p.add(shadow.as_shape(area, radius));
}

fn hit(ui: &Ui, area: Rect, id: impl Hash) -> Response {
    ui.interact(area, ui.make_persistent_id(id), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
}

fn light_fill(response: &Response) -> Color {
    if response.is_pointer_button_down_on() {
        SECONDARY
    } else if response.hovered() {
        Color::WHITE
    } else {
        INK
    }
}

fn secondary_button(ui: &Ui, area: Rect, id: impl Hash, title: &str) -> bool {
    let (response, color) = dock_button(ui, area, id, DOCK_BTN);
    label(ui.painter(), area.center(), Align2::CENTER_CENTER, title, 12.5, color);
    response.clicked()
}

fn icon_button(ui: &Ui, area: Rect, id: impl Hash) -> bool {
    let response = hit(ui, area, id);
    if response.hovered() {
        ui.painter().rect_filled(area, 6, white(28));
    }
    response.clicked()
}

fn error(ui: &Ui, area: Rect, text: &str, actions: &mut Vec<UiAction>) {
    let response = hit(ui, area, "error");
    if response.clicked() {
        actions.push(UiAction::DismissError);
    }
    framed(ui.painter(), area, 8, if response.hovered() { STOP_HOVER } else { STOP }, STOP_BORDER);
    let body = rect(area.left() + 10., area.top(), area.width() - 38., area.height());
    fitted(ui.painter(), body, Align2::LEFT_CENTER, text, FontId::proportional(12.), STOP_INK);
    label(ui.painter(), area.right_center() - vec2(15., 0.), Align2::CENTER_CENTER, "×", 15., STOP_INK);
}

fn status_pill(p: &Painter, x: f32, end: f32, pad: f32, text: &str, live: bool) -> f32 {
    let (dot, border, color) = if live {
        (RED, white(28), Color::from_rgb(243, 243, 246))
    } else {
        (GREEN, BTN_BORDER, Color::from_rgb(180, 180, 192))
    };
    let extra = pad * 2. + 12.;
    let line = fit_text(p, text, FontId::proportional(11.5), color, end - x - extra);
    let pill = rect(x, 8., line.size().x + extra, 24.);
    framed(p, pill, 12, PILL, border);
    p.circle_filled(pill.left_center() + vec2(pad + 3., 0.), 3., dot);
    p.galley(pill.left_center() + vec2(pad + 12., -line.size().y * 0.5), line, color);
    pill.right()
}

fn copy_icon(p: &Painter, c: Pos2, color: Color) {
    let stroke = Stroke::new(1.3_f32, color);
    p.rect_stroke(rect(c.x - 2., c.y - 2., 7., 7.), 2, stroke, StrokeKind::Inside);
    p.add(egui::Shape::line(vec![
        c + vec2(2., -3.), c + vec2(2., -4.), c + vec2(1., -5.),
        c + vec2(-4., -5.), c + vec2(-5., -4.), c + vec2(-5., 1.),
        c + vec2(-4., 2.), c + vec2(-3., 2.),
    ], stroke));
}

fn logout_icon(p: &Painter, c: Pos2, color: Color) {
    let stroke = Stroke::new(1.3_f32, color);
    p.add(egui::Shape::line(vec![
        c + vec2(-2., -5.), c + vec2(-4., -5.), c + vec2(-5., -4.),
        c + vec2(-5., 4.), c + vec2(-4., 5.), c + vec2(-2., 5.),
    ], stroke));
    p.add(egui::Shape::line(vec![
        c + vec2(2., -3.), c + vec2(5., 0.), c + vec2(2., 3.),
    ], stroke));
    p.line_segment([c - vec2(2., 0.), c + vec2(5., 0.)], stroke);
}

fn ghost_button(ui: &Ui, area: Rect, text: &str, leave: bool, copied: bool) -> bool {
    let p = ui.painter();
    let response = hit(ui, area, if leave { "leave" } else { "copy_invite" });
    let (fill, border, color) = match (response.hovered(), leave) {
        (true, true) => (rgba(239, 68, 68, 36), rgba(239, 68, 68, 72), Color::from_rgb(252, 165, 165)),
        (true, false) => (Color::from_rgb(30, 30, 36), white(36), Color::WHITE),
        _ => (PILL, white(18), Color::from_rgb(200, 200, 210)),
    };
    framed(p, area, 6, fill, border);
    let line = fit_text(p, text, FontId::proportional(11.5), color, area.width() - 25.);
    let start = area.center() - vec2((line.size().x + 19.) * 0.5, 0.);
    let icon = icon_center(p, start + vec2(6.5, 0.));
    if leave {
        logout_icon(p, icon, color);
    } else if copied {
        p.add(egui::Shape::line(vec![
            icon + vec2(-5., 0.), icon + vec2(-1.5, 3.5), icon + vec2(5., -3.),
        ], Stroke::new(1.8_f32, GREEN)));
    } else {
        copy_icon(p, icon, color);
    }
    p.galley(start + vec2(19., -line.size().y * 0.5), line, color);
    response.clicked()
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
            p.rect_filled(area, 0, if i == 2 { Color::from_rgb(180, 35, 42) } else { white(18) });
        }
        let c = area.center();
        let ink = if response.hovered() { Color::WHITE } else { Color::from_rgb(138, 138, 150) };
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
    p.rect_filled(rect(0., 0., width, TITLE), 0, VOID);
    let mark = rect(14., 11., 18., 18.);
    p.rect_filled(mark, 5, Color::from_rgb(242, 242, 245));
    p.text(mark.center(), Align2::CENTER_CENTER, "H", primary(10.), BRAND_INK);
    let wordmark = p.text(mark.right_center() + vec2(10., 0.), Align2::LEFT_CENTER,
                          "HangGangView", primary(12.5), Color::from_rgb(212, 212, 220));

    let controls_left = width - 3. * 44.;
    let mut drag_end = controls_left;
    if let RoomState::Active(room) = &view.room {
        let compact = width < 920.;
        let tight = width < 720.;
        let leave_w = if tight { 64. } else { 76. };
        let copy_w = if tight { 80. } else if compact { 90. } else { 118. };
        let leave = rect(controls_left - 10. - leave_w, 7., leave_w, 26.);
        let copy = rect(leave.left() - 6. - copy_w, 7., copy_w, 26.);
        drag_end = copy.left() - 4.;

        let gap = if tight { 6. } else { 10. };
        let pad = if tight { 5. } else { 9. };
        let sep = rect(wordmark.right() + gap, 13.5, 1., 13.);
        p.rect_filled(sep, 0, white(26));
        let members = 1 + room.peers.iter().filter(|peer| peer.connected).count();
        let count = format!("스쿼드 {members}/{MAX_ROOM_PEERS}");
        let right = status_pill(p, sep.right() + gap, drag_end, pad, &count, false);
        if view.live {
            let state = if compact { "공유 중" } else { "내 화면 공유 중" };
            let live = format!("{state} · {}", view.config.preset.label());
            status_pill(p, right + 6., drag_end, pad, &live, true);
        }
        let text = match (view.copied, compact) {
            (true, _) => "복사됨",
            (_, true) => "코드 복사",
            _ => "초대 코드 복사",
        };
        if ghost_button(ui, copy, text, false, view.copied) {
            actions.push(UiAction::Copy);
        }
        if ghost_button(ui, leave, "나가기", true, false) {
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
    p.line_segment([pos2(0., TITLE - 0.5), pos2(width, TITLE - 0.5)], Stroke::new(1.0_f32, white(14)));
}

fn input(ui: &mut Ui, area: Rect, value: &mut String, hint: &str, limit: usize) -> Response {
    ui.painter().rect_filled(area, 9, INPUT_BG);
    let field = TextEdit::singleline(value)
        .id(ui.make_persistent_id(hint))
        .frame(false)
        .margin(egui::Margin::symmetric(13, 0))
        .min_size(area.size())
        .vertical_align(egui::Align::Center)
        .font(FontId::proportional(13.5))
        .desired_width(area.width() - 26.)
        .char_limit(limit)
        .text_color(INK)
        .hint_text(egui::RichText::new(hint).color(MUTED).size(13.5_f32));
    let response = ui.put(area, field);
    outline(ui.painter(), area, 9, if response.has_focus() { white(71) } else { HAIRLINE });
    response
}

struct LobbyLayout {
    card: Rect,
    nickname: Rect,
    track: Rect,
    invite: Option<Rect>,
    submit: Rect,
    error: Option<Rect>,
}

impl LobbyLayout {
    fn new(screen: Rect, join: bool, has_error: bool) -> Self {
        let body = rect(0., TITLE, screen.width(), screen.height() - TITLE);
        let base = if join { 366.0_f32 } else { 316.0_f32 };
        let ideal = base + if has_error { 44. } else { 0. };
        // Compress only the three section gaps, keeping the footer spacing fixed.
        let height = ideal.min(body.height() - 2. * RESIZE_MARGIN);
        let gap = 20. - (ideal - height) / 3.;
        let card = Rect::from_center_size(body.center(), vec2(420., height));
        let row = |y, h| rect(card.left() + 28., y, card.width() - 56., h);
        let nickname = row(card.top() + 106. + gap, 40.);
        let track = row(nickname.bottom() + gap, 40.);
        let bottom = card.bottom() - 28.;
        let error = has_error.then(|| row(bottom - 32., 32.));
        let submit = row(error.map_or(bottom, |pill| pill.top() - 12.) - 42., 42.);
        let invite = join.then(|| row(submit.top() - 50., 40.));
        Self { card, nickname, track, invite, submit, error }
    }

    fn tabs(&self) -> [Rect; 2] {
        let inner = self.track.shrink(4.);
        let width = (inner.width() - 4.) * 0.5;
        [rect(inner.left(), inner.top(), width, 32.), rect(inner.right() - width, inner.top(), width, 32.)]
    }
}

fn lobby_background(p: &Painter, screen: Rect, card: Rect) {
    let body = rect(0., TITLE, screen.width(), screen.height() - TITLE);
    let p = p.with_clip_rect(body);
    // One triangle fan for the proposal's faint 3% elliptical highlight.
    let center = pos2(body.center().x, body.top() + body.height() * 0.3);
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, white(8));
    for i in 0..32 {
        let (sin, cos) = (std::f32::consts::TAU * i as f32 / 32.).sin_cos();
        let offset = vec2(body.width() * 0.42 * cos, body.height() * 0.315 * sin);
        mesh.colored_vertex(center + offset, Color::TRANSPARENT);
        mesh.add_triangle(0, i + 1, (i + 1) % 32 + 1);
    }
    p.add(mesh);
    shadow(&p, card, 14, 24, 64, 153);
    framed(&p, card, 14, PANEL, HAIRLINE);
}

fn lobby(ui: &mut Ui, screen: Rect, view: &mut View, actions: &mut Vec<UiAction>) {
    let connecting = matches!(view.room, RoomState::Connecting);
    let mut layout = LobbyLayout::new(screen, view.lobby_join_mode, !connecting && view.last_error.is_some());
    let mut focus_invite = false;
    if !connecting {
        let [host, join] = layout.tabs();
        let host_clicked = hit(ui, host, "host_tab").clicked();
        focus_invite = hit(ui, join, "join_tab").clicked();
        if host_clicked || focus_invite {
            if view.lobby_join_mode != focus_invite {
                view.last_error = None;
            }
            view.lobby_join_mode = focus_invite;
            layout = LobbyLayout::new(screen, view.lobby_join_mode, view.last_error.is_some());
            ui.ctx().request_repaint();
        }
    }
    let card = layout.card;
    let x = layout.nickname.left();
    let p = ui.painter();
    lobby_background(p, screen, card);
    p.text(pos2(x, card.top() + 41.), Align2::LEFT_CENTER,
           "HangGangView", primary(20.), Color::from_rgb(246, 246, 249));
    label(p, pos2(x, card.top() + 68.), Align2::LEFT_CENTER,
          "1–4인 스쿼드 초경량 P2P 화면 공유 · 서버 0원", 13., Color::from_rgb(150, 150, 164));
    if connecting {
        label(p, card.center(), Align2::CENTER_CENTER, "방에 연결 중…", 14., SECONDARY);
        if secondary_button(ui, layout.submit, "cancel", "취소") {
            actions.push(UiAction::Leave);
        }
        return;
    }
    label(p, pos2(x, layout.nickname.top() - 15.), Align2::LEFT_CENTER, "닉네임", 12., SECONDARY);
    input(ui, layout.nickname, &mut view.config.nickname, "닉네임", 24);

    let p = ui.painter();
    p.rect_filled(layout.track, 9, TAB_TRACK);
    let [host, join] = layout.tabs();
    for (tab, text, active) in [(host, "방 만들기", !view.lobby_join_mode),
                                (join, "초대 코드로 입장", view.lobby_join_mode)] {
        if active {
            p.rect_filled(tab, 6, TAB_ACTIVE);
        }
        let color = if active { INK } else { MUTED };
        p.text(tab.center(), Align2::CENTER_CENTER, text, primary(12.5), color);
    }
    let (id, title, action, enter) = if let Some(area) = layout.invite {
        let invite = input(ui, area, &mut view.ticket, "HGV1- 초대 코드 붙여넣기", 90_000);
        if focus_invite {
            invite.request_focus();
        }
        let enter = invite.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ("join", "방 입장", UiAction::Join, enter)
    } else {
        ("host", "스쿼드 방 열기", UiAction::Host, false)
    };
    let submit = hit(ui, layout.submit, id);
    ui.painter().rect_filled(layout.submit, 9, light_fill(&submit));
    ui.painter().text(layout.submit.center(), Align2::CENTER_CENTER, title, primary(13.5), BRAND_INK);
    if submit.clicked() || enter {
        actions.push(action);
    }
    if let (Some(area), Some(message)) = (layout.error, &view.last_error) {
        error(ui, area, message, actions);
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
    p.extend(egui::Shape::dashed_line(&path, Stroke::new(1.0_f32, white(26)), 5., 4.));
}

fn presence(ui: &Ui, area: Rect, room: &ActiveRoom, live: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let center = area.center();
    let width = area.width().min(560.);
    let slot_w = (width - 30.) / MAX_ROOM_PEERS as f32;
    let left = center.x - width * 0.5;
    let top = center.y - 81.;
    let mut peers = room.peers.iter().filter(|p| p.connected);
    for slot in 0..MAX_ROOM_PEERS {
        let card = rect(left + slot as f32 * (slot_w + 10.), top, slot_w, 96.);
        let x = card.center().x;
        let (name, status) = if slot == 0 {
            (room.self_name.as_str(), if live { "공유 중" } else { "대기 중" }.to_owned())
        } else if let Some(peer) = peers.next() {
            let status = if peer.video_paused_by_me {
                "일시정지됨".into()
            } else {
                format!("접속됨 · {}ms", peer.rtt_ms)
            };
            (peer.name.as_str(), status)
        } else {
            vacant_outline(p, card);
            label(p, pos2(x, top + 36.), Align2::CENTER_CENTER, "빈 슬롯", 11.5, MUTED);
            let copy = rect(x - 46., top + 47., 92., 26.);
            let response = hit(ui, copy, ("invite", slot));
            label(p, copy.center(), Align2::CENTER_CENTER, "초대 코드 복사", 11.5,
                  if response.hovered() { INK } else { SECONDARY });
            if response.clicked() {
                actions.push(UiAction::Copy);
            }
            continue;
        };
        framed(p, card, 10, SLOT_BG, BTN_BORDER);
        let avatar = pos2(x, top + 26.);
        p.circle_filled(avatar, 15., Color::from_rgb(35, 35, 43));
        let initial = name.trim().chars().next().unwrap_or('?');
        p.text(avatar, Align2::CENTER_CENTER, initial, primary(12.), INK);

        let color = Color::from_rgb(214, 214, 223);
        let suffix = (slot == 0).then(|| p.layout_no_wrap(" (나)".into(), primary(12.), color));
        let suffix_w = suffix.as_ref().map_or(0., |s| s.size().x);
        let nick = fit_text(p, name, primary(12.), color, slot_w - 2. * GAP - 11. - suffix_w);
        let start = pos2(x - (nick.size().x + suffix_w + 11.) * 0.5, top + 56.);
        let dot = if slot == 0 && live { RED } else { GREEN };
        p.circle_filled(start + vec2(3., 0.), 3., dot);
        let at = start + vec2(11., -nick.size().y * 0.5);
        if let Some(suffix) = suffix {
            p.galley(at + vec2(nick.size().x, 0.), suffix, color);
        }
        p.galley(at, nick, color);
        label(p, pos2(x, top + 78.), Align2::CENTER_CENTER, &status, 11., Color::from_rgb(146, 146, 159));
    }
    p.text(pos2(center.x, top + 128.), Align2::CENTER_CENTER,
           "공유 중인 팀원 화면이 없습니다", primary(15.5), Color::from_rgb(216, 216, 224));
    label(p, pos2(center.x, top + 153.), Align2::CENTER_CENTER,
          "아래에서 게임 창을 고르거나 F9 키로 바로 공유를 시작하세요", 12.5, Color::from_rgb(150, 150, 163));
}

// Keep the 16pt glyph grid centered on a device pixel at fractional DPI.
fn icon_center(p: &Painter, c: Pos2) -> Pos2 {
    let scale = p.ctx().pixels_per_point();
    pos2((c.x * scale).round() / scale, (c.y * scale).round() / scale)
}

fn speaker(p: &Painter, center: Pos2, muted: bool, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.3_f32, color);
    p.add(egui::Shape::closed_line(vec![
        c + vec2(-6., -2.), c + vec2(-3., -2.), c + vec2(0., -5.),
        c + vec2(0., 5.), c + vec2(-3., 2.), c + vec2(-6., 2.),
    ], stroke));
    if muted {
        for sign in [-1., 1.] {
            p.line_segment([c + vec2(2., sign * 2.), c + vec2(6., -sign * 2.)], stroke);
        }
    } else {
        p.add(egui::Shape::line(vec![
            c + vec2(3., -2.5), c + vec2(4., -1.), c + vec2(4., 1.), c + vec2(3., 2.5),
        ], stroke));
    }
}

#[derive(Clone, Copy, Hash)]
enum Location {
    Badge,
    Hud,
    Mixer,
}

fn mute_button(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, actions: &mut Vec<UiAction>) {
    if icon_button(ui, area, ("mute", location, &peer.id)) {
        actions.push(UiAction::Mute(peer.id.clone()));
    }
    let color = if peer.audio_muted_by_me { SECONDARY } else { Color::from_rgb(212, 212, 220) };
    speaker(ui.painter(), area.center(), peer.audio_muted_by_me, color);
}

fn pause_button(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, actions: &mut Vec<UiAction>) {
    if icon_button(ui, area, ("pause", location, &peer.id)) {
        actions.push(UiAction::Pause(peer.id.clone()));
    }
    let p = ui.painter();
    let c = icon_center(p, area.center());
    if peer.video_paused_by_me {
        p.add(egui::Shape::convex_polygon(vec![
            c + vec2(-4., -6.), c + vec2(6., 0.), c + vec2(-4., 6.),
        ], INK, Stroke::NONE));
    } else {
        for dx in [-2., 2.] {
            p.rect_filled(Rect::from_center_size(c + vec2(dx, 0.), vec2(2., 9.)), 1, INK);
        }
    }
}

fn focus_icon(p: &Painter, center: Pos2, focused: bool) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.4_f32, INK);
    for sign in [-1., 1.] {
        if focused {
            for dy in [-3., 3.] {
                p.rect_filled(Rect::from_center_size(c + vec2(sign * 3., dy), vec2(4., 4.)), 1, INK);
            }
        } else {
            let corner = c + vec2(sign * 5., -sign * 5.);
            p.add(egui::Shape::line(vec![
                corner - vec2(sign * 4., 0.), corner, corner + vec2(0., sign * 4.),
            ], stroke));
            p.line_segment([corner, c + vec2(sign, -sign)], stroke);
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
    let tone = if peer.audio_muted_by_me { SECONDARY } else { Color::from_rgb(212, 212, 220) };
    let rail = Rect::from_center_size(track.center(), vec2(track.width(), 4.));
    p.rect_filled(rail, 2, Color::from_rgb(51, 51, 61));
    p.rect_filled(rect(rail.left(), rail.top(), knob.x - rail.left(), 4.), 2, tone);
    p.circle_filled(knob, if slider.hovered() || slider.dragged() { 5. } else { 4.5 }, Color::WHITE);
}

fn controls(ui: &Ui, tile: Rect, peer: &RemotePeer, focused: bool, actions: &mut Vec<UiAction>) -> Rect {
    let p = ui.painter();
    let stats = tile.width() >= 255.;
    let width = if stats { (tile.width() - 20.).min(256.) } else { 160. };
    let bar = rect(tile.right() - width - 10., tile.top() + 10., width, 34.);
    framed(p, bar, 8, HUD_BG, HUD_BORDER);
    if stats {
        let text = if peer.fps > 0. {
            format!("{:.0}fps · {}ms", peer.fps, peer.rtt_ms)
        } else {
            format!("{}ms", peer.rtt_ms)
        };
        let area = rect(bar.left() + 6., bar.top(), width - 160., bar.height());
        fitted(p, area, Align2::CENTER_CENTER, &text, FontId::monospace(11.), SECONDARY);
    }
    let x = bar.right() - 154.;
    let y = bar.top() + 4.;
    mute_button(ui, rect(x, y, 26., 26.), peer, Location::Hud, actions);
    volume_slider(ui, rect(x + 30., y, 58., 26.), peer, Location::Hud, actions);
    pause_button(ui, rect(x + 92., y, 26., 26.), peer, Location::Hud, actions);
    let focus = rect(x + 122., y, 26., 26.);
    if icon_button(ui, focus, ("focus", &peer.id)) {
        actions.push(UiAction::ToggleFocus(peer.id.clone()));
    }
    focus_icon(p, focus.center(), focused);
    bar
}

fn tile_hud(ui: &Ui, area: Rect, peer: &RemotePeer, view: &View, focused: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let ready = view.ready_video_peers.contains(&peer.id);
    let hover = ui.rect_contains_pointer(area) && !view.dock_mode.is_popup();
    if !ready {
        framed(p, area, 8, Color::from_rgb(14, 14, 17), white(15));
        label(p, area.center(), Align2::CENTER_CENTER, "연결 중…", 12.5, MUTED);
    } else {
        outline(p, area, 8, white(if hover { 41 } else { 15 }));
    }
    // Register the tile first so its child controls have hit-test priority.
    let tile = hit(ui, area, ("tile", &peer.id));
    let padding = if peer.audio_live { 54. } else { 33. };
    let name = fit_text(p, &peer.name, primary(12.), INK, area.width() - 20. - padding);
    let badge = rect(area.left() + 10., area.bottom() - 38., name.size().x + padding, 28.);
    framed(p, badge, 7, HUD_BG, HUD_BORDER);
    p.circle_filled(badge.left_center() + vec2(13., 0.), 3., if ready { GREEN } else { MUTED });
    p.galley(badge.left_center() + vec2(23., -name.size().y * 0.5), name, INK);
    if peer.audio_live {
        let mute = rect(badge.right() - 28., badge.top() + 1., 26., 26.);
        mute_button(ui, mute, peer, Location::Badge, actions);
    }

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

fn dock_rect(screen: Rect, mode: DockMode) -> Rect {
    let width = screen.width() - 2. * GAP;
    let (w, h) = if mode == DockMode::Mixer {
        (width.min(760.), MIXER_HEIGHT)
    } else if screen.width() < COMPACT_BELOW {
        // The compact source gets the remaining space up to 154 pt.
        (width.min(537.), DOCK)
    } else {
        (631., DOCK)
    };
    rect(screen.center().x - w * 0.5, screen.bottom() - DOCK_BOTTOM - h, w, h)
}

fn stage_rect(screen: Rect, dock: Rect) -> Rect {
    rect(10., TITLE + 10., screen.width() - 20., dock.top() - TITLE - 20.)
}

struct ShareLayout {
    share: Rect,
    divider: Rect,
    source: Rect,
    quality: Rect,
    audio: Rect,
    mixer: Rect,
}

impl ShareLayout {
    fn new(dock: Rect, compact: bool) -> Self {
        // At 631 pt the five controls, 13 pt divider and insets leave 12 pt
        // for the three gaps between the secondary buttons.
        let [share_w, divider_w, quality_w, audio_w, mixer_w, gap] = if compact {
            [108., 9., 96., 78., 62., CONTROL_GAP]
        } else {
            [136., 13., 118., 88., 74., 4.]
        };
        let inner = dock.shrink(CONTROL_GAP);
        let control = |left, width| rect(left, inner.top(), width, inner.height());
        let share = control(inner.left(), share_w);
        let divider = rect(share.right() + (divider_w - 1.) * 0.5, inner.center().y - 10., 1., 20.);
        let mixer = control(inner.right() - mixer_w, mixer_w);
        let audio = control(mixer.left() - gap - audio_w, audio_w);
        let quality = control(audio.left() - gap - quality_w, quality_w);
        let x = share.right() + divider_w;
        let source = control(x, quality.left() - gap - x);
        Self { share, divider, source, quality, audio, mixer }
    }
}

fn share_button(ui: &Ui, area: Rect, live: bool, actions: &mut Vec<UiAction>) {
    let compact = area.width() < 100.;
    let (id, title, tone, action) = if live {
        ("share_stop", if compact { "중지" } else { "공유 중지" }, STOP_INK, UiAction::StopShare)
    } else {
        ("share_start", if compact { "공유" } else { "공유 시작" }, DARK, UiAction::StartShare)
    };
    let response = hit(ui, area, id);
    if response.clicked() {
        actions.push(action);
    }
    let p = ui.painter();
    if live {
        framed(p, area, 8, if response.hovered() { STOP_HOVER } else { STOP }, STOP_BORDER);
    } else {
        p.rect_filled(area, 8, light_fill(&response));
    }

    let gap = if area.width() < 120. { 6. } else { 8. };
    let dot = if live { 6. + gap } else { 0. };
    let fixed = dot + gap + 24.;
    let line = fit_text(p, title, primary(12.5), tone, area.width() - fixed - 6.);
    let start = area.center() - vec2((line.size().x + fixed) * 0.5, 0.);
    if live {
        p.circle_filled(start + vec2(3., 0.), 3., RED);
    }
    let key = rect(start.x + dot + line.size().x + gap, start.y - 9.5, 24., 19.);
    p.galley(start + vec2(dot, -line.size().y * 0.5), line, tone);
    p.rect_filled(key, 4, if live { white(26) } else { Color::from_black_alpha(30) });
    p.text(key.center(), Align2::CENTER_CENTER, "F9", FontId::monospace(10.5), tone);
}

fn chevron(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    p.add(egui::Shape::line(vec![
        c + vec2(-3., -1.5), c + vec2(0., 1.5), c + vec2(3., -1.5),
    ], Stroke::new(1.4_f32, color)));
}

fn monitor_icon(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.4_f32, color);
    p.rect_stroke(rect(c.x - 6.5, c.y - 6., 13., 10.), 2, stroke, StrokeKind::Inside);
    p.line_segment([c + vec2(0., 4.), c + vec2(0., 6.)], stroke);
    p.line_segment([c + vec2(-3., 6.), c + vec2(3., 6.)], stroke);
}

fn mixer_icon(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    for dy in [-4., 0., 4.] {
        let row = c + vec2(0., dy);
        p.line_segment([row - vec2(6., 0.), row + vec2(6., 0.)], Stroke::new(1.0_f32, color));
        p.circle_filled(row + vec2(if dy == 0. { 3. } else { -2. }, 0.), 1.6, color);
    }
}

fn dock_button(ui: &Ui, area: Rect, id: impl Hash, fill: Color) -> (Response, Color) {
    let response = hit(ui, area, id);
    let (bg, border, ink) = if fill == AUDIO_ON_BG {
        (fill, AUDIO_ON_BORDER, if response.hovered() { Color::WHITE } else { INK })
    } else if response.is_pointer_button_down_on() {
        (ACTIVE, white(30), INK)
    } else if response.hovered() {
        (HOVER, white(30), Color::WHITE)
    } else {
        (fill, BTN_BORDER, Color::from_rgb(208, 208, 218))
    };
    framed(ui.painter(), area, 8, bg, border);
    (response, ink)
}

fn quality_label(preset: StreamPreset) -> &'static str {
    match preset {
        StreamPreset::P720Fps30 => "720p · 30",
        StreamPreset::P720Fps60 => "720p · 60",
        StreamPreset::P1080Fps30 => "1080p · 30",
    }
}

fn share_dock(ui: &Ui, layout: &ShareLayout, room: &ActiveRoom, view: &View, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    share_button(ui, layout.share, view.live, actions);
    p.rect_filled(layout.divider, 0, white(20));

    let source = layout.source;
    let open = matches!(view.dock_mode, DockMode::Source { .. });
    let (response, color) = dock_button(ui, source, "source", if open { ACTIVE } else { DOCK_BTN });
    if response.clicked() {
        actions.push(UiAction::SetDock(DockMode::Source { start_after_select: false }));
    }
    let inset = if source.width() < 160. { 12. } else { 18. };
    monitor_icon(p, source.left_center() + vec2(inset, 0.), color);
    chevron(p, source.right_center() - vec2(inset - 2., 0.), color);
    let title = view.selected.as_ref().map_or("창 선택", |t| t.title.as_str());
    let text = rect(source.left() + inset + 14., source.top(),
                    (source.width() - 2. * inset - 30.).max(16.), source.height());
    fitted(p, text, Align2::LEFT_CENTER, title, FontId::proportional(12.5), color);

    let quality = layout.quality;
    let fill = if view.dock_mode == DockMode::Quality { ACTIVE } else { DOCK_BTN };
    let (response, color) = dock_button(ui, quality, "quality", fill);
    if response.clicked() {
        actions.push(UiAction::SetDock(DockMode::Quality));
    }
    label(p, quality.center() - vec2(9., 0.), Align2::CENTER_CENTER,
          quality_label(view.config.preset), 12.5, color);
    chevron(p, quality.right_center() - vec2(14., 0.), color);

    let audio = layout.audio;
    let on = view.config.share_game_audio && !view.audio_failed;
    let (response, color) = dock_button(ui, audio, "audio", if on { AUDIO_ON_BG } else { DOCK_BTN });
    if response.clicked() {
        actions.push(UiAction::ToggleAudio);
    }
    speaker(p, audio.center() - vec2(23., 0.), !on, color);
    label(p, audio.center() + vec2(10., 0.), Align2::CENTER_CENTER, "게임음", 12.5, color);
    if view.audio_failed {
        p.circle_filled(audio.right_top() + vec2(-6., 6.), 2., RED);
    }

    let mixer = layout.mixer;
    let (response, color) = dock_button(ui, mixer, "mixer", DOCK_BTN);
    if response.clicked() {
        actions.push(UiAction::SetDock(DockMode::Mixer));
    }
    mixer_icon(p, mixer.center() - vec2(16., 0.), color);
    label(p, mixer.center() + vec2(10., 0.), Align2::CENTER_CENTER, "믹서", 12.5, color);
    if room.peers.iter().any(|peer| peer.video_paused_by_me || peer.audio_muted_by_me) {
        p.circle_filled(mixer.right_top() + vec2(-6., 6.), 2., STOP_INK);
    }
}

struct MixerLayout {
    share: Rect,
    close: Rect,
}

impl MixerLayout {
    fn new(dock: Rect) -> Self {
        let inner = dock.shrink(CONTROL_GAP);
        let share = rect(inner.left(), inner.top(), 96., inner.height());
        let close = rect(inner.right() - 60., inner.top(), 60., inner.height());
        Self { share, close }
    }

    fn slot(&self, index: usize, count: usize) -> Rect {
        let stride = (self.close.left() - self.share.right() - CONTROL_GAP) / count as f32;
        let left = self.share.right() + CONTROL_GAP + stride * index as f32;
        rect(left, self.share.top(), stride - CONTROL_GAP, self.share.height())
    }
}

fn mixer_controls(slot: Rect) -> [Rect; 3] {
    let y = slot.bottom() - 30.;
    let mute = rect(slot.left(), y, 30., 30.);
    let pause = rect(slot.right() - 30., y, 30., 30.);
    let slider = rect(mute.right(), y, slot.width() - 60., 30.);
    [mute, slider, pause]
}

fn mixer_slot(ui: &Ui, slot: Rect, peer: &RemotePeer, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let [mute, slider, pause] = mixer_controls(slot);
    let name = rect(slot.left() + 6., slot.top(), slot.width() - 54., mute.top() - slot.top());
    fitted(p, name, Align2::LEFT_CENTER, &peer.name, primary(12.), INK);
    p.text(pos2(slot.right() - 6., name.center().y), Align2::RIGHT_CENTER,
           format!("{:.0}%", peer.audio_volume * 100.), FontId::monospace(11.), SECONDARY);
    mute_button(ui, mute, peer, Location::Mixer, actions);
    volume_slider(ui, slider, peer, Location::Mixer, actions);
    pause_button(ui, pause, peer, Location::Mixer, actions);
}

fn mixer_dock(ui: &Ui, area: Rect, room: &ActiveRoom, view: &View, actions: &mut Vec<UiAction>) {
    let layout = MixerLayout::new(area);
    share_button(ui, layout.share, view.live, actions);
    if secondary_button(ui, layout.close, "close_mixer", "닫기") {
        actions.push(UiAction::SetDock(DockMode::Share));
    }
    let peers = room.peers.iter().filter(|p| p.connected);
    let count = peers.clone().count();
    if count == 0 {
        let center = pos2((layout.share.right() + layout.close.left()) * 0.5, area.center().y);
        label(ui.painter(), center, Align2::CENTER_CENTER, "접속 중인 팀원이 없습니다", 13., MUTED);
        return;
    }
    for (index, peer) in peers.enumerate() {
        let slot = layout.slot(index, count);
        if index > 0 {
            let x = slot.left() - CONTROL_GAP * 0.5;
            ui.painter().line_segment([pos2(x, layout.share.top()), pos2(x, layout.share.bottom())],
                                      Stroke::new(1.0_f32, HAIRLINE));
        }
        mixer_slot(ui, slot, peer, actions);
    }
}

const PICKER_ROW: f32 = 34.;
const PICKER_STRIDE: f32 = PICKER_ROW + CONTROL_GAP;

fn popup_rect(screen: Rect, layout: &ShareLayout, mode: DockMode, windows: usize, has_error: bool) -> Option<Rect> {
    let (anchor, width, height) = match mode {
        DockMode::Source { .. } => {
            let center = pos2(screen.center().x, layout.source.top());
            (center, 360.0_f32, source_popup_height(windows, has_error))
        }
        DockMode::Quality => {
            let height = 20. + PICKER_STRIDE * StreamPreset::ALL.len() as f32 - CONTROL_GAP;
            (layout.quality.center_top(), 144.0_f32, height)
        }
        _ => return None,
    };
    let bounds = screen.shrink(GAP);
    let w = width.min(bounds.width());
    let bottom = anchor.y - 2. * CONTROL_GAP;
    let h = height.min(bottom - TITLE - GAP);
    let x = (anchor.x - w * 0.5).clamp(bounds.left(), bounds.right() - w);
    Some(rect(x, bottom - h, w, h))
}

fn source_popup_height(windows: usize, has_error: bool) -> f32 {
    let error_rows = usize::from(has_error);
    let rows = windows.clamp(1, 7 - error_rows) + error_rows;
    // 10 pt insets, a 24 pt header and one 6 pt gap per row.
    44. + rows as f32 * PICKER_STRIDE
}

fn picker_row(ui: &Ui, row: Rect, id: impl Hash, selected: bool) -> bool {
    let response = hit(ui, row, id);
    if selected {
        ui.painter().rect_filled(row, 8, Color::from_rgb(36, 36, 45));
    } else if response.hovered() {
        ui.painter().rect_filled(row, 8, white(15));
    }
    response.clicked()
}

fn source_popup(ui: &mut Ui, area: Rect, view: &View, actions: &mut Vec<UiAction>) {
    let title = if view.live {
        "공유할 창 변경"
    } else if view.dock_mode.share_after_select(view.live) {
        "창을 선택하면 바로 공유를 시작합니다"
    } else {
        "공유할 창 선택"
    };
    let refresh = rect(area.right() - 78. - 10., area.top() + 10., 76., 24.);
    let header = Rect::from_min_max(
        pos2(area.left() + 16., refresh.top()),
        pos2(refresh.left() - CONTROL_GAP, refresh.bottom()),
    );
    fitted(ui.painter(), header, Align2::LEFT_CENTER, title, primary(12.), SECONDARY);
    let response = hit(ui, refresh, "refresh");
    if response.hovered() {
        framed(ui.painter(), refresh, 12, DOCK_BTN, BTN_BORDER);
    }
    label(ui.painter(), refresh.center(), Align2::CENTER_CENTER, "새로고침",
          11., if response.hovered() { INK } else { SECONDARY });
    if response.clicked() {
        actions.push(UiAction::Refresh);
    }
    let mut list = area.shrink(10.);
    list.min.y = header.bottom() + CONTROL_GAP;
    if let Some(message) = &view.last_error {
        let row = rect(list.left(), list.top(), list.width(), PICKER_ROW);
        error(ui, row, message, actions);
        list.min.y += PICKER_STRIDE;
    }
    if view.windows.is_empty() {
        label(ui.painter(), list.center(), Align2::CENTER_CENTER, "선택할 창이 없습니다", 12.5, SECONDARY);
        return;
    }
    let mut child = ui.new_child(UiBuilder::new().max_rect(list));
    child.set_clip_rect(list);
    child.spacing_mut().item_spacing.y = CONTROL_GAP;
    egui::ScrollArea::vertical().max_height(list.height())
        .show_rows(&mut child, PICKER_ROW, view.windows.len(), |ui, range| {
            for index in range {
                let window = &view.windows[index];
                let (_, row) = ui.allocate_space(vec2(ui.available_width(), PICKER_ROW));
                let selected = view.selected.as_ref().is_some_and(|w| {
                    w.hwnd == window.hwnd && w.pid == window.pid
                });
                if picker_row(ui, row, ("target", window.hwnd, window.pid), selected) {
                    actions.push(UiAction::Select(index));
                }
                let p = ui.painter();
                let dot = if window.is_game_priority { GREEN } else { Color::from_rgb(85, 86, 96) };
                p.circle_filled(row.left_center() + vec2(13., 0.), 3., dot);
                let exe = fit_text(p, &window.exe_name, FontId::monospace(10.5), MUTED, row.width() * 0.43);
                let at = row.right_center() - vec2(10. + exe.size().x, exe.size().y * 0.5);
                let name = rect(row.left() + 25., row.top(), at.x - row.left() - 35., PICKER_ROW);
                fitted(p, name, Align2::LEFT_CENTER, &window.title, FontId::proportional(12.5), INK);
                p.galley(at, exe, MUTED);
            }
        });
}

fn quality_popup(ui: &Ui, area: Rect, current: StreamPreset, actions: &mut Vec<UiAction>) {
    for (i, preset) in StreamPreset::ALL.into_iter().enumerate() {
        let y = area.top() + 10. + i as f32 * PICKER_STRIDE;
        let row = rect(area.left() + 10., y, area.width() - 20., PICKER_ROW);
        if picker_row(ui, row, ("preset", i), preset == current) {
            actions.push(UiAction::Quality(preset));
        }
        label(ui.painter(), row.left_center() + vec2(10., 0.), Align2::LEFT_CENTER,
              quality_label(preset), 12.5, INK);
        if preset == current {
            ui.painter().circle_filled(row.right_center() - vec2(14., 0.), 3., GREEN);
        }
    }
}

fn popup(ui: &mut Ui, screen: Rect, layout: &ShareLayout, view: &View, actions: &mut Vec<UiAction>) {
    let Some(area) = popup_rect(screen, layout, view.dock_mode, view.windows.len(), view.last_error.is_some())
    else { return };
    // Paint last. The backdrop owns outside clicks, including clicks on the
    // originating button. Discard background responses from the opening frame
    // too, since egui hit-tests the previous frame's widget rectangles.
    actions.clear();
    ui.interact(screen, ui.id().with("backdrop"), Sense::click_and_drag());
    if ui.input(|i| i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !area.contains(p))) {
        actions.push(UiAction::SetDock(DockMode::Share));
        return;
    }
    shadow(ui.painter(), area, 12, 20, 54, 191);
    framed(ui.painter(), area, 12, POPOVER_BG, POP_BORDER);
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
        let dock = dock_rect(screen, view.dock_mode);
        stage(ui, stage_rect(screen, dock), room, view, &mut out);
        if let Some(message) = view.last_error.as_deref().filter(|_| !view.dock_mode.is_popup()) {
            let pill = rect(screen.center().x - 210., TITLE + GAP + 4.0, 420., 32.);
            error(ui, pill, message, &mut out.actions);
        }
        let border = if view.dock_mode == DockMode::Mixer { HAIRLINE } else { white(23) };
        shadow(ui.painter(), dock, 12, 12, 36, 166);
        framed(ui.painter(), dock, 12, *DOCK_BG, border);
        if view.dock_mode == DockMode::Mixer {
            mixer_dock(ui, dock, room, view, &mut out.actions);
        } else {
            let layout = ShareLayout::new(dock, screen.width() < COMPACT_BELOW);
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

    fn screens() -> impl Iterator<Item = Rect> {
        [
            (660., 440.), (720., 450.), (775., 465.), (776., 466.),
            (800., 520.), (819., 440.), (820., 520.),
            (919., 440.), (920., 440.), (1180., 720.), (1920., 1080.), (2560., 1440.),
        ].into_iter().map(|(width, height)| rect(0., 0., width, height))
    }

    fn check_stage(screen: Rect, dock: Rect) {
        assert!(screen.shrink(GAP).contains_rect(dock));
        assert_eq!(dock.center().x, screen.center().x);
        assert_eq!(screen.bottom() - dock.bottom(), 14.);
        let stage = stage_rect(screen, dock);
        assert_eq!(stage.min, pos2(10., 50.));
        assert_eq!(stage.max, pos2(screen.right() - 10., dock.top() - 10.));
    }

    #[test]
    fn share_controls_fit_the_capsule_at_all_breakpoints() {
        for screen in screens() {
            let compact = screen.width() < 820.;
            let dock = dock_rect(screen, DockMode::Share);
            check_stage(screen, dock);
            assert_eq!(dock.size(), vec2(if compact { 537. } else { 631. }, 48.));
            let layout = ShareLayout::new(dock, compact);
            let controls = [layout.share, layout.source, layout.quality, layout.audio, layout.mixer];
            let widths = if compact { [108., 154., 96., 78., 62.] } else { [136., 178., 118., 88., 74.] };
            for (control, width) in controls.into_iter().zip(widths) {
                assert_eq!(control.size(), vec2(width, 36.));
                assert!(dock.shrink(6.).contains_rect(control));
            }
            assert_eq!(layout.divider.size(), vec2(1., 20.));
            let pad = if compact { 4. } else { 6. };
            assert_eq!(layout.divider.left() - layout.share.right(), pad);
            assert_eq!(layout.source.left() - layout.divider.right(), pad);
            let gap = if compact { 6. } else { 4. };
            assert!(controls[1..].windows(2).all(|pair| pair[0].right() + gap == pair[1].left()));
        }
    }

    #[test]
    fn mixer_tracks_fit_one_to_three_connected_peers() {
        for screen in screens() {
            let dock = dock_rect(screen, DockMode::Mixer);
            check_stage(screen, dock);
            assert_eq!(dock.size(), vec2((screen.width() - 16.).min(760.), 58.));
            let layout = MixerLayout::new(dock);
            assert_eq!(layout.share.width(), 96.);
            assert_eq!(layout.close.width(), 60.);
            for count in 1..MAX_ROOM_PEERS {
                let mut previous = layout.share;
                for index in 0..count {
                    let slot = layout.slot(index, count);
                    assert!(dock.shrink(6.).contains_rect(slot));
                    assert_eq!(slot.height(), 46.);
                    assert_eq!(slot.center().y, dock.center().y);
                    assert!(previous.right() + 5.99 <= slot.left());
                    let [mute, slider, pause] = mixer_controls(slot);
                    assert!(slider.width() - 10. >= 72.);
                    assert_eq!(mute.right(), slider.left());
                    assert!((slider.right() - pause.left()).abs() < 0.001);
                    previous = slot;
                }
                assert!(previous.right() + 5.99 <= layout.close.left());
            }
        }
    }

    #[test]
    fn popovers_clear_the_title_and_dock_even_with_a_full_list_and_error() {
        for screen in screens() {
            let dock = dock_rect(screen, DockMode::Share);
            let layout = ShareLayout::new(dock, screen.width() < COMPACT_BELOW);
            for mode in [
                DockMode::Source { start_after_select: false },
                DockMode::Source { start_after_select: true },
                DockMode::Quality,
            ] {
                assert_eq!(dock_rect(screen, mode), dock);
                for (windows, error) in [(0, false), (1, true), (7, false), (100, true)] {
                    let area = popup_rect(screen, &layout, mode, windows, error).unwrap();
                    assert!(screen.shrink(GAP).contains_rect(area));
                    assert!(area.top() >= TITLE + GAP);
                    assert_eq!(area.bottom(), dock.top() - 6.);
                    if mode == DockMode::Quality {
                        assert_eq!(area.size(), vec2(144., 134.));
                        assert_eq!(area.center().x, layout.quality.center().x);
                    } else {
                        assert_eq!(area.size(), vec2(360., source_popup_height(windows, error)));
                        assert_eq!(area.center().x, screen.center().x);
                    }
                }
            }
        }
    }

    #[test]
    fn lobby_tabs_expand_only_for_visible_errors() {
        assert!(!View::default().lobby_join_mode);
        for screen in screens() {
            for (join, has_error, ideal) in [
                (false, false, 316.), (false, true, 360.),
                (true, false, 366.), (true, true, 410.),
            ] {
                let layout = LobbyLayout::new(screen, join, has_error);
                let card = layout.card;
                let height = (screen.height() - 52.).min(ideal);
                assert_eq!(card.size(), vec2(420., height));
                assert!(card.top() >= TITLE + RESIZE_MARGIN);
                assert!(card.bottom() <= screen.bottom() - RESIZE_MARGIN);
                assert_eq!(layout.nickname.size(), vec2(364., 40.));
                assert!(layout.nickname.bottom() < layout.track.top());
                assert_eq!(layout.track.size(), vec2(364., 40.));
                let [left, right] = layout.tabs();
                assert_eq!(left.size(), vec2(176., 32.));
                assert_eq!(right.left() - left.right(), 4.);
                assert_eq!(layout.invite.is_some(), join);
                if let Some(invite) = layout.invite {
                    assert_eq!(invite.size(), layout.nickname.size());
                    assert!(layout.track.bottom() < invite.top());
                    assert_eq!(layout.submit.top() - invite.bottom(), 10.);
                }
                assert!(layout.track.bottom() < layout.submit.top());
                assert_eq!(layout.submit.size(), vec2(364., 42.));
                assert_eq!(layout.error.is_some(), has_error);
                if let Some(error) = layout.error {
                    assert_eq!(error.top() - layout.submit.bottom(), 12.);
                    assert_eq!(error.size(), vec2(364., 32.));
                    assert_eq!(error.bottom(), card.bottom() - 28.);
                } else {
                    assert_eq!(layout.submit.bottom(), card.bottom() - 28.);
                }
            }
        }
    }

    #[test]
    fn join_tab_accepts_paste_and_enter_without_a_second_click() {
        use egui::{Event, Modifiers, RawInput};

        let screen = rect(0., 0., 660., 440.);
        let ctx = Context::default();
        apply_theme(&ctx, Vec::new());
        let mut view = View::default();
        let mut frame = |events| {
            let input = RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let mut output = UiOutput::default();
            let _ = ctx.run(input, |ctx| output = show(ctx, &mut view));
            output.actions
        };
        let pos = LobbyLayout::new(screen, false, false).tabs()[1].center();
        let click = |pressed| Event::PointerButton {
            pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
        };
        // egui hit-tests the previous frame's widgets.
        assert!(frame(vec![Event::PointerMoved(pos)]).is_empty());
        assert!(frame(vec![click(true)]).is_empty());
        assert!(frame(vec![click(false)]).is_empty());
        assert!(frame(vec![Event::Paste("HGV1-test".into())]).is_empty());
        let actions = frame(vec![Event::Key {
            key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE,
        }]);
        assert!(view.lobby_join_mode);
        assert_eq!(view.ticket, "HGV1-test");
        assert!(matches!(actions.as_slice(), [UiAction::Join]));
    }
}

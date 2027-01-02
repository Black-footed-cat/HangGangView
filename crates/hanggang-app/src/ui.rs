//! Widgets use logical points. Only the video pass receives physical pixels.
use std::{
    collections::HashSet,
    hash::Hash,
    sync::Arc,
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
// faint hairline into a much brighter edge on this surface.
const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    const fn channel(c: u8, a: u8) -> u8 {
        ((c as u16 * a as u16 + 127) / 255) as u8
    }
    Color::from_rgba_premultiplied(channel(r, a), channel(g, a), channel(b, a), a)
}

const fn white(alpha: u8) -> Color {
    rgba(245, 247, 250, alpha)
}

fn mul_alpha(c: Color, factor: f32) -> Color {
    let f = factor.clamp(0.0, 1.0);
    let scale = |v: u8| (f32::from(v) * f).round().clamp(0.0, 255.0) as u8;
    Color::from_rgba_premultiplied(scale(c.r()), scale(c.g()), scale(c.b()), scale(c.a()))
}

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| {
        (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round().clamp(0.0, 255.0) as u8
    };
    Color::from_rgba_premultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

// Obsidian Hardware palette (unified with Companion + POS)
const VOID: Color = Color::from_rgb(7, 8, 10);
const SURFACE: Color = Color::from_rgb(16, 18, 23);
const SURFACE_DEEP: Color = Color::from_rgb(11, 13, 18);
const DOCK_BG: Color = rgba(17, 20, 27, 242);
const POPOVER_BG: Color = rgba(18, 21, 29, 248);
const SLOT_BG: Color = Color::from_rgb(15, 17, 23);
const SLOT_EMPTY: Color = rgba(245, 247, 250, 7);
const SLOT_EMPTY_HOVER: Color = rgba(245, 247, 250, 14);
const INPUT_BG: Color = Color::from_rgb(11, 13, 18);
const TAB_TRACK: Color = Color::from_rgb(11, 13, 18);
const TAB_ACTIVE: Color = Color::from_rgb(28, 32, 42);
const RAISED: Color = Color::from_rgb(24, 28, 37);
const HOVER: Color = Color::from_rgb(31, 36, 48);
const ACTIVE: Color = Color::from_rgb(40, 46, 61);
const HAIRLINE: Color = white(17);
const HAIRLINE_SOFT: Color = white(11);
const HAIRLINE_FOCUS: Color = white(76);
const SPECULAR_TOP: Color = white(30);
const POP_BORDER: Color = white(24);
const INK: Color = Color::from_rgb(245, 247, 250);
const INK_PRESSED: Color = Color::from_rgb(218, 223, 232);
const SECONDARY: Color = Color::from_rgb(156, 163, 178);
const MUTED: Color = Color::from_rgb(110, 117, 133);
const DARK_INK: Color = Color::from_rgb(7, 8, 10);
const MINT: Color = Color::from_rgb(63, 207, 142);
const MINT_SOFT: Color = rgba(63, 207, 142, 26);
const MINT_BORDER: Color = rgba(63, 207, 142, 68);
const MINT_HALO: Color = rgba(63, 207, 142, 46);
const CORAL: Color = Color::from_rgb(255, 69, 58);
const CORAL_HALO: Color = rgba(255, 69, 58, 52);
const STOP_BG: Color = rgba(255, 69, 58, 30);
const STOP_HOVER: Color = rgba(255, 69, 58, 48);
const STOP_BORDER: Color = rgba(255, 69, 58, 82);
const STOP_INK: Color = Color::from_rgb(255, 210, 206);
const HUD_BG: Color = rgba(11, 13, 18, 224);
const HUD_BORDER: Color = white(20);
const CLOSE_HOVER: Color = rgba(220, 48, 54, 210);

pub const RESIZE_MARGIN: f32 = 6.0;
const TITLE: f32 = 42.0;
const DOCK: f32 = 52.0;
const COMPACT_BELOW: f32 = 820.0;
const MIXER_HEIGHT: f32 = 64.0;
const DOCK_BOTTOM: f32 = 16.0;
const DOCK_INSET: f32 = 7.0;
const GAP: f32 = 8.0;
const CONTROL_GAP: f32 = 6.0;
const TILE_RADIUS: u8 = 12;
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
        match name {
            "Pretendard-Regular" => {
                defs.families.entry(FontFamily::Proportional).or_default().insert(0, name.into());
            }
            "Pretendard-Medium" | "Pretendard-SemiBold" => {}
            "Consolas" => {
                defs.families.entry(FontFamily::Monospace).or_default().insert(0, name.into());
            }
            _ => {
                defs.families.entry(FontFamily::Proportional).or_default().push(name.into());
            }
        }
    }
    let fallback = defs.families[&FontFamily::Proportional].clone();
    let mut medium = fallback.clone();
    if defs.font_data.contains_key("Pretendard-Medium") {
        medium.insert(0, "Pretendard-Medium".into());
    }
    let mut semibold = medium.clone();
    if defs.font_data.contains_key("Pretendard-SemiBold") {
        semibold.insert(0, "Pretendard-SemiBold".into());
    }
    defs.families.insert(FontFamily::Name("medium".into()), medium);
    defs.families.insert(FontFamily::Name("semibold".into()), semibold);
    ctx.set_fonts(defs);

    // Keep native minimum window sizing and resize edges in Windows logical points.
    ctx.options_mut(|options| options.zoom_with_keyboard = false);
    ctx.set_visuals(egui::Visuals::dark());
    let mut style = (*ctx.style()).clone();
    style.animation_time = 0.16;
    style.spacing.item_spacing = vec2(8.0, 6.0);
    let v = &mut style.visuals;
    v.panel_fill = VOID;
    v.window_fill = SURFACE;
    v.extreme_bg_color = INPUT_BG;
    v.window_stroke = Stroke::NONE;
    v.window_corner_radius = 12.into();
    v.window_shadow = Default::default();
    v.popup_shadow = Default::default();
    v.override_text_color = Some(INK);
    v.selection.bg_fill = rgba(63, 207, 142, 64);
    v.selection.stroke = Stroke::new(1.0_f32, INK);
    for (widget, fill) in [
        (&mut v.widgets.noninteractive, SURFACE),
        (&mut v.widgets.inactive, RAISED),
        (&mut v.widgets.hovered, HOVER),
        (&mut v.widgets.active, ACTIVE),
        (&mut v.widgets.open, ACTIVE),
    ] {
        widget.bg_fill = fill;
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::NONE;
        widget.fg_stroke = Stroke::new(1.0_f32, INK);
        widget.corner_radius = 10.into();
        widget.expansion = 0.0;
    }
    ctx.set_style(style);
}

fn rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(width, height))
}

fn regular(size: f32) -> FontId {
    FontId::proportional(size)
}

fn medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("medium".into()))
}

fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

fn label(p: &Painter, at: Pos2, align: Align2, text: &str, size: f32, color: Color) {
    p.text(at, align, text, regular(size), color);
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
    let line = fit_text(p, text, font, color, area.width().max(0.0));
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
    let s = egui::epaint::Shadow {
        offset: [0, y],
        blur,
        spread: 0,
        color: Color::from_black_alpha(alpha),
    };
    p.add(s.as_shape(area, radius));
}

/// Top-lit Obsidian glass surface: soft drop shadow, deep fill, subtle top sheen,
/// perimeter hairline, and a crisp top-edge specular highlight.
fn glass_panel(
    p: &Painter,
    area: Rect,
    radius: u8,
    fill: Color,
    border: Color,
    drop: Option<(i8, u8, u8)>,
) {
    if let Some((y, blur, alpha)) = drop {
        shadow(p, area, radius, y, blur, alpha);
    }
    p.rect_filled(area, radius, fill);

    let inset = 1.0_f32;
    let inner = area.shrink(inset);
    let ir = (f32::from(radius) - inset).clamp(0.0, inner.width().min(inner.height()) * 0.5);
    let sheen_h = (inner.height() * 0.42).min(84.0);
    if inner.width() > 2.0 * ir && sheen_h > 4.0 {
        let arc_h = ir.min(sheen_h);
        let mut ys = [0.0, 0.08, 0.22, 0.45, 0.72, 1.0]
            .into_iter()
            .map(|f| arc_h * f)
            .collect::<Vec<_>>();
        if sheen_h > arc_h + 0.5 {
            ys.push(sheen_h);
        }
        let mut mesh = egui::Mesh::default();
        for &dy in &ys {
            let dx = if dy >= ir || ir <= 0.0 {
                0.0
            } else {
                let d = ir - dy;
                (ir - (ir * ir - d * d).max(0.0).sqrt()).max(0.0)
            };
            let a = (9.0 * (1.0 - dy / sheen_h).clamp(0.0, 1.0)).round() as u8;
            let color = white(a);
            mesh.colored_vertex(pos2(inner.left() + dx, inner.top() + dy), color);
            mesh.colored_vertex(pos2(inner.right() - dx, inner.top() + dy), color);
        }
        for row in 0..(ys.len() as u32).saturating_sub(1) {
            let i = row * 2;
            mesh.add_triangle(i, i + 1, i + 3);
            mesh.add_triangle(i, i + 3, i + 2);
        }
        p.with_clip_rect(inner).add(mesh);
    }

    outline(p, area, radius, border);

    let r = f32::from(radius).min(area.width() * 0.45);
    let spec_y = area.top() + 0.75;
    if area.right() - r > area.left() + r {
        p.line_segment(
            [pos2(area.left() + r, spec_y), pos2(area.right() - r, spec_y)],
            Stroke::new(1.0_f32, SPECULAR_TOP),
        );
    }
}

/// Subtle 5pt status dot with optional soft ambient halo for live states.
fn status_dot(p: &Painter, center: Pos2, color: Color, halo: Option<Color>) {
    if let Some(glow) = halo {
        p.circle_filled(center, 5.2, glow);
    }
    p.circle_filled(center, 2.6, color);
}

fn hit(ui: &Ui, area: Rect, id: impl Hash) -> Response {
    ui.interact(area, ui.make_persistent_id(id), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
}

fn hover_t(ui: &Ui, id: Id, hovered: bool) -> f32 {
    ui.ctx().animate_bool_with_time(id.with("hov"), hovered, 0.14)
}

fn light_fill(response: &Response) -> Color {
    if response.is_pointer_button_down_on() {
        INK_PRESSED
    } else if response.hovered() {
        Color::WHITE
    } else {
        INK
    }
}

fn icon_button(ui: &Ui, area: Rect, id: impl Hash, alpha: f32) -> bool {
    let response = hit(ui, area, id);
    let t = hover_t(ui, response.id, response.hovered());
    if t > 0.01 {
        ui.painter().rect_filled(area, 7, mul_alpha(white(22), t * alpha));
    }
    response.clicked()
}

fn error_pill(ui: &Ui, area: Rect, text: &str, actions: &mut Vec<UiAction>) {
    let response = hit(ui, area, "error");
    if response.clicked() {
        actions.push(UiAction::DismissError);
    }
    let t = hover_t(ui, response.id, response.hovered());
    framed(
        ui.painter(),
        area,
        10,
        lerp_color(STOP_BG, STOP_HOVER, t),
        STOP_BORDER,
    );
    let body = rect(area.left() + 12.0, area.top(), area.width() - 40.0, area.height());
    fitted(ui.painter(), body, Align2::LEFT_CENTER, text, medium(12.0), STOP_INK);
    let close_c = icon_center(ui.painter(), area.right_center() - vec2(16.0, 0.0));
    let stroke = Stroke::new(1.3_f32, STOP_INK);
    for dy in [-3.5_f32, 3.5] {
        ui.painter().line_segment([close_c - vec2(3.5, dy), close_c + vec2(3.5, dy)], stroke);
    }
}

// Keep crisp 1pt/1.4pt vector glyphs locked to physical device pixels.
fn icon_center(p: &Painter, c: Pos2) -> Pos2 {
    let scale = p.ctx().pixels_per_point();
    pos2((c.x * scale).round() / scale, (c.y * scale).round() / scale)
}

/// Minimal dual-pane overlapping frame mark (communicates squad screen sharing).
fn brand_mark(p: &Painter, center: Pos2, size: f32) {
    let c = icon_center(p, center);
    let s = size / 18.0;
    let back = rect(c.x - 7.0 * s, c.y - 5.5 * s, 9.5 * s, 7.5 * s);
    let front = rect(c.x - 2.5 * s, c.y - 2.0 * s, 9.5 * s, 7.5 * s);
    p.rect_stroke(back, (2.5 * s).round() as u8, Stroke::new(1.3 * s, white(110)), StrokeKind::Inside);
    p.rect_filled(front, (2.5 * s).round() as u8, INK);
}

fn copy_icon(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.3_f32, color);
    p.rect_stroke(rect(c.x - 2.0, c.y - 2.0, 7.0, 7.0), 2, stroke, StrokeKind::Inside);
    p.add(egui::Shape::line(
        vec![
            c + vec2(2.0, -3.0), c + vec2(2.0, -4.0), c + vec2(1.0, -5.0),
            c + vec2(-4.0, -5.0), c + vec2(-5.0, -4.0), c + vec2(-5.0, 1.0),
            c + vec2(-4.0, 2.0), c + vec2(-3.0, 2.0),
        ],
        stroke,
    ));
}

fn check_icon(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    p.add(egui::Shape::line(
        vec![c + vec2(-4.5, 0.2), c + vec2(-1.2, 3.5), c + vec2(4.8, -3.2)],
        Stroke::new(1.7_f32, color),
    ));
}

fn logout_icon(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.3_f32, color);
    p.add(egui::Shape::line(
        vec![
            c + vec2(-1.5, -5.0), c + vec2(-4.0, -5.0), c + vec2(-5.0, -4.0),
            c + vec2(-5.0, 4.0), c + vec2(-4.0, 5.0), c + vec2(-1.5, 5.0),
        ],
        stroke,
    ));
    p.add(egui::Shape::line(
        vec![c + vec2(2.0, -2.8), c + vec2(5.0, 0.0), c + vec2(2.0, 2.8)],
        stroke,
    ));
    p.line_segment([c + vec2(-1.5, 0.0), c + vec2(5.0, 0.0)], stroke);
}

fn plus_icon(p: &Painter, center: Pos2, half: f32, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.5_f32, color);
    p.line_segment([c - vec2(half, 0.0), c + vec2(half, 0.0)], stroke);
    p.line_segment([c - vec2(0.0, half), c + vec2(0.0, half)], stroke);
}

fn chevron(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    p.add(egui::Shape::line(
        vec![c + vec2(-3.2, -1.5), c + vec2(0.0, 1.8), c + vec2(3.2, -1.5)],
        Stroke::new(1.35_f32, color),
    ));
}

fn monitor_icon(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.35_f32, color);
    p.rect_stroke(rect(c.x - 6.5, c.y - 5.5, 13.0, 9.5), 2, stroke, StrokeKind::Inside);
    p.line_segment([c + vec2(0.0, 4.0), c + vec2(0.0, 6.0)], stroke);
    p.line_segment([c + vec2(-3.2, 6.0), c + vec2(3.2, 6.0)], stroke);
}

fn mixer_icon(p: &Painter, center: Pos2, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.2_f32, color);
    for (dy, knob_x) in [(-4.0_f32, -2.0_f32), (0.0, 2.5), (4.0, -1.0)] {
        let row = c + vec2(0.0, dy);
        p.line_segment([row - vec2(6.0, 0.0), row + vec2(6.0, 0.0)], stroke);
        p.circle_filled(row + vec2(knob_x, 0.0), 1.8, color);
    }
}

fn speaker(p: &Painter, center: Pos2, muted: bool, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.35_f32, color);
    p.add(egui::Shape::closed_line(
        vec![
            c + vec2(-6.0, -2.2), c + vec2(-3.0, -2.2), c + vec2(0.2, -5.0),
            c + vec2(0.2, 5.0), c + vec2(-3.0, 2.2), c + vec2(-6.0, 2.2),
        ],
        stroke,
    ));
    if muted {
        for sign in [-1.0_f32, 1.0] {
            p.line_segment([c + vec2(2.4, sign * 2.2), c + vec2(6.4, -sign * 2.2)], stroke);
        }
    } else {
        p.add(egui::Shape::line(
            vec![
                c + vec2(2.6, -2.2), c + vec2(3.6, -0.9), c + vec2(3.6, 0.9), c + vec2(2.6, 2.2),
            ],
            stroke,
        ));
        p.add(egui::Shape::line(
            vec![
                c + vec2(4.6, -3.8), c + vec2(6.0, -1.6), c + vec2(6.0, 1.6), c + vec2(4.6, 3.8),
            ],
            Stroke::new(1.2_f32, mul_alpha(color, 0.72)),
        ));
    }
}

fn pause_icon(p: &Painter, center: Pos2, paused: bool, color: Color) {
    let c = icon_center(p, center);
    if paused {
        p.add(egui::Shape::convex_polygon(
            vec![c + vec2(-3.5, -5.5), c + vec2(5.5, 0.0), c + vec2(-3.5, 5.5)],
            color,
            Stroke::NONE,
        ));
    } else {
        for dx in [-2.2_f32, 2.2] {
            p.rect_filled(Rect::from_center_size(c + vec2(dx, 0.0), vec2(2.2, 9.5)), 1, color);
        }
    }
}

fn focus_icon(p: &Painter, center: Pos2, focused: bool, color: Color) {
    let c = icon_center(p, center);
    let stroke = Stroke::new(1.35_f32, color);
    for sign in [-1.0_f32, 1.0] {
        if focused {
            for dy in [-2.8_f32, 2.8] {
                p.rect_filled(Rect::from_center_size(c + vec2(sign * 2.8, dy), vec2(3.6, 3.6)), 1, color);
            }
        } else {
            let corner = c + vec2(sign * 4.8, -sign * 4.8);
            p.add(egui::Shape::line(
                vec![corner - vec2(sign * 3.8, 0.0), corner, corner + vec2(0.0, sign * 3.8)],
                stroke,
            ));
            p.line_segment([corner, c + vec2(sign * 1.1, -sign * 1.1)], stroke);
        }
    }
}

/// Borderless titlebar status readout (unified subtle dot + low-saturation text).
fn title_status(p: &Painter, x: f32, end: f32, text: &str, dot: Color, halo: Option<Color>, ink: Color) -> f32 {
    let max_w = (end - x - 14.0).max(0.0);
    if max_w < 20.0 {
        return x;
    }
    let line = fit_text(p, text, medium(12.0), ink, max_w);
    let cy = TITLE * 0.5;
    let line_w = line.size().x;
    let line_h = line.size().y;
    status_dot(p, pos2(x + 3.0, cy), dot, halo);
    p.galley(pos2(x + 12.0, cy - line_h * 0.5), line, ink);
    x + 12.0 + line_w
}

/// Borderless titlebar action that reveals a soft obsidian pill only on hover.
fn title_action(ui: &Ui, area: Rect, text: &str, leave: bool, copied: bool) -> bool {
    let p = ui.painter();
    let response = hit(ui, area, if leave { "leave" } else { "copy_invite" });
    let t = hover_t(ui, response.id, response.hovered());
    if t > 0.01 {
        let fill = if leave { mul_alpha(STOP_BG, t) } else { mul_alpha(white(18), t) };
        p.rect_filled(area, 8, fill);
    }
    let color = if leave {
        lerp_color(SECONDARY, STOP_INK, t)
    } else if copied {
        lerp_color(MINT, INK, t * 0.3)
    } else {
        lerp_color(SECONDARY, INK, t)
    };
    let line = fit_text(p, text, medium(11.5), color, area.width() - 24.0);
    let total_w = line.size().x + 18.0;
    let start = area.center() - vec2(total_w * 0.5, 0.0);
    let icon_pos = start + vec2(6.0, 0.0);
    if leave {
        logout_icon(p, icon_pos, color);
    } else if copied {
        check_icon(p, icon_pos, MINT);
    } else {
        copy_icon(p, icon_pos, color);
    }
    p.galley(start + vec2(18.0, -line.size().y * 0.5), line, color);
    response.clicked()
}

fn window_buttons(ui: &Ui, left: f32, maximized: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let buttons = [UiAction::Minimize, UiAction::ToggleMaximize, UiAction::Close];
    for (i, action) in buttons.into_iter().enumerate() {
        let area = rect(left + i as f32 * 44.0, 0.0, 44.0, TITLE);
        let response = hit(ui, area, ("window", i));
        if response.clicked() {
            actions.push(action);
        }
        let t = hover_t(ui, response.id, response.hovered());
        if t > 0.01 {
            let fill = if i == 2 { mul_alpha(CLOSE_HOVER, t) } else { mul_alpha(white(16), t) };
            p.rect_filled(area, 0, fill);
        }
        let c = icon_center(p, area.center());
        let ink = lerp_color(MUTED, Color::WHITE, t);
        let stroke = Stroke::new(1.1_f32, ink);
        match i {
            0 => {
                p.line_segment([c - vec2(5.0, 0.0), c + vec2(5.0, 0.0)], stroke);
            }
            1 if maximized => {
                p.add(egui::Shape::line(
                    vec![
                        c + vec2(-2.0, -4.0), c + vec2(-2.0, -5.0),
                        c + vec2(5.0, -5.0), c + vec2(5.0, 2.0), c + vec2(4.0, 2.0),
                    ],
                    stroke,
                ));
                outline(p, rect(c.x - 5.0, c.y - 3.0, 8.0, 8.0), 1, ink);
            }
            1 => outline(p, Rect::from_center_size(c, vec2(9.5, 9.5)), 1, ink),
            _ => {
                for dy in [-4.2_f32, 4.2] {
                    let d = vec2(4.2, dy);
                    p.line_segment([c - d, c + d], stroke);
                }
            }
        }
    }
}

fn titlebar(ui: &Ui, width: f32, view: &View, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    p.rect_filled(rect(0.0, 0.0, width, TITLE), 0, VOID);
    brand_mark(p, pos2(22.0, TITLE * 0.5), 16.0);
    let wordmark = p.text(
        pos2(38.0, TITLE * 0.5),
        Align2::LEFT_CENTER,
        "HangGangView",
        semibold(13.0),
        mul_alpha(INK, 0.92),
    );

    let controls_left = width - 3.0 * 44.0;
    let mut drag_end = controls_left;
    if let RoomState::Active(room) = &view.room {
        let compact = width < 900.0;
        let tight = width < 720.0;
        let leave_w = if tight { 66.0 } else { 76.0 };
        let copy_w = if tight { 78.0 } else if compact { 88.0 } else { 104.0 };
        let leave = rect(controls_left - 8.0 - leave_w, 7.0, leave_w, 28.0);
        let copy = rect(leave.left() - 4.0 - copy_w, 7.0, copy_w, 28.0);
        drag_end = copy.left() - 6.0;

        let gap = if tight { 10.0 } else { 14.0 };
        let sep_x = wordmark.right() + gap;
        p.rect_filled(rect(sep_x, 14.5, 1.0, 13.0), 0, white(20));

        let members = 1 + room.peers.iter().filter(|peer| peer.connected).count();
        let count = format!("스쿼드 {members} / {MAX_ROOM_PEERS}");
        let mut x = title_status(p, sep_x + gap, drag_end, &count, MINT, None, SECONDARY);
        if view.live && x + 36.0 < drag_end {
            x += gap;
            p.rect_filled(rect(x, 15.0, 1.0, 12.0), 0, white(18));
            let live_label = if compact {
                format!("공유 · {}", view.config.preset.label())
            } else {
                format!("공유 중 · {}", view.config.preset.label())
            };
            title_status(p, x + gap, drag_end, &live_label, CORAL, Some(CORAL_HALO), INK);
        }

        let copy_label = match (view.copied, tight) {
            (true, _) => "복사됨",
            (_, true) => "복사",
            _ => "초대 복사",
        };
        if title_action(ui, copy, copy_label, false, view.copied) {
            actions.push(UiAction::Copy);
        }
        if title_action(ui, leave, "나가기", true, false) {
            actions.push(UiAction::Leave);
        }
    }

    let drag_rect = rect(RESIZE_MARGIN, RESIZE_MARGIN, (drag_end - RESIZE_MARGIN).max(0.0), TITLE - RESIZE_MARGIN);
    let drag = ui.interact(drag_rect, ui.id().with("drag"), Sense::click_and_drag());
    if drag.double_clicked() {
        actions.push(UiAction::ToggleMaximize);
    } else if drag.drag_started_by(PointerButton::Primary) {
        actions.push(UiAction::DragWindow);
    }
    window_buttons(ui, controls_left, view.maximized, actions);
    p.line_segment([pos2(0.0, TITLE - 0.5), pos2(width, TITLE - 0.5)], Stroke::new(1.0_f32, HAIRLINE_SOFT));
}

fn input_field(ui: &mut Ui, area: Rect, value: &mut String, hint: &str, limit: usize) -> Response {
    ui.painter().rect_filled(area, 12, INPUT_BG);
    let field = TextEdit::singleline(value)
        .id(ui.make_persistent_id(hint))
        .frame(false)
        .margin(egui::Margin::symmetric(14, 0))
        .min_size(area.size())
        .vertical_align(egui::Align::Center)
        .font(regular(13.5))
        .desired_width(area.width() - 28.0)
        .char_limit(limit)
        .text_color(INK)
        .hint_text(egui::RichText::new(hint).color(MUTED).size(13.5_f32));
    let response = ui.put(area, field);
    let border = if response.has_focus() {
        HAIRLINE_FOCUS
    } else if response.hovered() {
        white(30)
    } else {
        HAIRLINE
    };
    outline(ui.painter(), area, 12, border);
    response
}

struct LobbyLayout {
    card: Rect,
    header_y: f32,
    track: Rect,
    nickname: Rect,
    invite: Option<Rect>,
    submit: Rect,
    error: Option<Rect>,
}

impl LobbyLayout {
    fn new(screen: Rect, join: bool, has_error: bool) -> Self {
        let body = rect(0.0, TITLE, screen.width(), screen.height() - TITLE);
        let base = if join { 338.0_f32 } else { 282.0_f32 };
        let ideal = base + if has_error { 46.0 } else { 0.0 };
        let height = ideal.min(body.height() - 2.0 * RESIZE_MARGIN);
        let compress = (ideal - height) / 3.0;
        let card = Rect::from_center_size(body.center(), vec2(404.0, height));
        let row = |y, h| rect(card.left() + 30.0, y, card.width() - 60.0, h);
        let header_y = card.top() + 43.0;
        let track = row(card.top() + 80.0 - compress, 40.0);
        let nickname = row(track.bottom() + (24.0 - compress), 44.0);
        let invite = join.then(|| row(nickname.bottom() + 12.0, 44.0));
        let bottom = card.bottom() - 28.0;
        let error = has_error.then(|| row(bottom - 34.0, 34.0));
        let submit = row(error.map_or(bottom, |pill| pill.top() - 12.0) - 46.0, 46.0);
        Self { card, header_y, track, nickname, invite, submit, error }
    }

    fn tabs(&self) -> [Rect; 2] {
        let inner = self.track.shrink(4.0);
        let width = (inner.width() - 4.0) * 0.5;
        [rect(inner.left(), inner.top(), width, 32.0), rect(inner.right() - width, inner.top(), width, 32.0)]
    }
}

fn lobby_atmosphere(p: &Painter, screen: Rect, card: Rect) {
    let body = rect(0.0, TITLE, screen.width(), screen.height() - TITLE);
    let p = p.with_clip_rect(body);
    // Restrained obsidian radial glow above the centered hardware card.
    let center = pos2(body.center().x, body.top() + body.height() * 0.28);
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, rgba(210, 224, 240, 10));
    for i in 0..32_u32 {
        let (sin, cos) = (std::f32::consts::TAU * i as f32 / 32.0).sin_cos();
        let offset = vec2(body.width() * 0.44 * cos, body.height() * 0.38 * sin);
        mesh.colored_vertex(center + offset, Color::TRANSPARENT);
        mesh.add_triangle(0, i + 1, (i + 1) % 32 + 1);
    }
    p.add(mesh);
    glass_panel(&p, card, 22, SURFACE, HAIRLINE, Some((24, 64, 165)));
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
    let x = layout.track.left();
    lobby_atmosphere(ui.painter(), screen, card);

    // Clean hardware header — zero marketing copy slop.
    let emblem = rect(x, layout.header_y - 14.0, 28.0, 28.0);
    framed(ui.painter(), emblem, 8, RAISED, HAIRLINE);
    brand_mark(ui.painter(), emblem.center(), 15.0);
    ui.painter().text(
        pos2(emblem.right() + 11.0, layout.header_y),
        Align2::LEFT_CENTER,
        "HangGangView",
        semibold(20.0),
        INK,
    );

    if connecting {
        let center = pos2(card.center().x, card.center().y - 10.0);
        status_dot(ui.painter(), center - vec2(32.0, 0.0), MINT, Some(MINT_HALO));
        ui.painter().text(center - vec2(20.0, 0.0), Align2::LEFT_CENTER, "연결 중", medium(14.0), INK);
        let cancel = hit(ui, layout.submit, "cancel");
        let t = hover_t(ui, cancel.id, cancel.hovered());
        framed(ui.painter(), layout.submit, 13, lerp_color(RAISED, HOVER, t), HAIRLINE);
        ui.painter().text(layout.submit.center(), Align2::CENTER_CENTER, "취소", medium(13.5), INK);
        if cancel.clicked() {
            actions.push(UiAction::Leave);
        }
        return;
    }

    // Smooth sliding segmented control
    let slide = ui.ctx().animate_value_with_time(
        ui.id().with("lobby_tab_slide"),
        if view.lobby_join_mode { 1.0 } else { 0.0 },
        0.16,
    );
    let [host_tab, join_tab] = layout.tabs();
    framed(ui.painter(), layout.track, 11, TAB_TRACK, HAIRLINE_SOFT);
    let thumb_x = host_tab.left() + (join_tab.left() - host_tab.left()) * slide;
    let thumb = rect(thumb_x, host_tab.top(), host_tab.width(), host_tab.height());
    glass_panel(ui.painter(), thumb, 8, TAB_ACTIVE, white(22), None);
    for (tab, text, active_weight) in [
        (host_tab, "방 만들기", 1.0 - slide),
        (join_tab, "초대 코드 입장", slide),
    ] {
        let ink = lerp_color(MUTED, INK, active_weight);
        ui.painter().text(tab.center(), Align2::CENTER_CENTER, text, medium(12.5), ink);
    }

    label(ui.painter(), pos2(x + 2.0, layout.nickname.top() - 12.0), Align2::LEFT_CENTER, "닉네임", 11.5, MUTED);
    input_field(ui, layout.nickname, &mut view.config.nickname, "닉네임", 24);

    let (id, title, action, enter) = if let Some(area) = layout.invite {
        let invite = input_field(ui, area, &mut view.ticket, "초대 코드 붙여넣기", 90_000);
        if focus_invite {
            invite.request_focus();
        }
        let enter = invite.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ("join", "입장하기", UiAction::Join, enter)
    } else {
        ("host", "방 열기", UiAction::Host, false)
    };

    let submit = hit(ui, layout.submit, id);
    ui.painter().rect_filled(layout.submit, 13, light_fill(&submit));
    ui.painter().text(layout.submit.center(), Align2::CENTER_CENTER, title, semibold(14.0), DARK_INK);
    if submit.clicked() || enter {
        actions.push(action);
    }
    if let (Some(area), Some(message)) = (layout.error, &view.last_error) {
        error_pill(ui, area, message, actions);
    }
}

fn presence(ui: &Ui, area: Rect, room: &ActiveRoom, live: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let center = area.center();
    let width = (area.width() - 24.0).min(480.0);
    let card_gap = 12.0_f32;
    let slot_w = (width - card_gap * (MAX_ROOM_PEERS - 1) as f32) / MAX_ROOM_PEERS as f32;
    let left = center.x - width * 0.5;
    let top = center.y - 84.0;
    let mut peers = room.peers.iter().filter(|peer| peer.connected);

    for slot in 0..MAX_ROOM_PEERS {
        let card = rect(left + slot as f32 * (slot_w + card_gap), top, slot_w, 108.0);
        let cx = card.center().x;
        let (name, status, dot, halo) = if slot == 0 {
            let (st, d, h) = if live {
                ("공유 중", CORAL, Some(CORAL_HALO))
            } else {
                ("대기 중", MINT, None)
            };
            (room.self_name.as_str(), st.to_owned(), d, h)
        } else if let Some(peer) = peers.next() {
            let (st, d) = if peer.video_paused_by_me {
                ("일시정지".into(), MUTED)
            } else {
                (format!("{}ms", peer.rtt_ms), MINT)
            };
            (peer.name.as_str(), st, d, None)
        } else {
            let response = hit(ui, card, ("invite", slot));
            let t = hover_t(ui, response.id, response.hovered());
            framed(
                p,
                card,
                16,
                lerp_color(SLOT_EMPTY, SLOT_EMPTY_HOVER, t),
                lerp_color(HAIRLINE_SOFT, white(28), t),
            );
            plus_icon(p, pos2(cx, card.center().y - 6.0), 6.5, lerp_color(MUTED, INK, t));
            label(
                p,
                pos2(cx, card.center().y + 18.0),
                Align2::CENTER_CENTER,
                "초대",
                11.5,
                lerp_color(MUTED, SECONDARY, t),
            );
            if response.clicked() {
                actions.push(UiAction::Copy);
            }
            continue;
        };

        glass_panel(p, card, 16, SLOT_BG, HAIRLINE, None);
        let avatar = pos2(cx, top + 34.0);
        p.circle_filled(avatar, 18.0, RAISED);
        p.circle_stroke(avatar, 18.0, Stroke::new(1.0_f32, white(22)));
        let initial = name.trim().chars().next().unwrap_or('?');
        p.text(avatar, Align2::CENTER_CENTER, initial, semibold(13.5), INK);

        let name_label = if slot == 0 { format!("{name} · 나") } else { name.to_owned() };
        let name_rect = rect(card.left() + 8.0, top + 60.0, slot_w - 16.0, 18.0);
        fitted(p, name_rect, Align2::CENTER_CENTER, &name_label, medium(12.5), INK);

        let status_line = fit_text(p, &status, regular(11.0), SECONDARY, slot_w - 28.0);
        let row_w = status_line.size().x + 11.0;
        let row_x = cx - row_w * 0.5;
        let row_y = top + 88.0;
        status_dot(p, pos2(row_x + 2.5, row_y), dot, halo);
        p.galley(pos2(row_x + 11.0, row_y - status_line.size().y * 0.5), status_line, SECONDARY);
    }

    p.text(
        pos2(center.x, top + 140.0),
        Align2::CENTER_CENTER,
        "공유 중인 화면이 없습니다",
        medium(14.5),
        mul_alpha(INK, 0.88),
    );

    // Compact single hint line with F9 keycap
    let prefix = p.layout_no_wrap("창을 선택하거나 ".into(), regular(12.0), MUTED);
    let suffix = p.layout_no_wrap(" 키로 공유를 시작하세요".into(), regular(12.0), MUTED);
    let cap_w = 24.0_f32;
    let total = prefix.size().x + cap_w + suffix.size().x;
    let y = top + 166.0;
    let mut x = center.x - total * 0.5;
    let prefix_w = prefix.size().x;
    let prefix_h = prefix.size().y;
    p.galley(pos2(x, y - prefix_h * 0.5), prefix, MUTED);
    x += prefix_w;
    let cap = rect(x, y - 9.5, cap_w, 19.0);
    framed(p, cap, 5, RAISED, white(20));
    p.text(cap.center(), Align2::CENTER_CENTER, "F9", FontId::monospace(10.0), SECONDARY);
    x += cap_w;
    p.galley(pos2(x, y - suffix.size().y * 0.5), suffix, MUTED);
}

#[derive(Clone, Copy, Hash)]
enum Location {
    Badge,
    Hud,
    Mixer,
}

fn mute_button(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, alpha: f32, actions: &mut Vec<UiAction>) {
    if icon_button(ui, area, ("mute", location, &peer.id), alpha) {
        actions.push(UiAction::Mute(peer.id.clone()));
    }
    let color = if peer.audio_muted_by_me { MUTED } else { INK };
    speaker(ui.painter(), area.center(), peer.audio_muted_by_me, mul_alpha(color, alpha));
}

fn pause_button(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, alpha: f32, actions: &mut Vec<UiAction>) {
    if icon_button(ui, area, ("pause", location, &peer.id), alpha) {
        actions.push(UiAction::Pause(peer.id.clone()));
    }
    pause_icon(ui.painter(), area.center(), peer.video_paused_by_me, mul_alpha(INK, alpha));
}

fn gain_change(raw: f32, current: f32) -> Option<f32> {
    let q = (raw.clamp(0.0, MAX_GAIN) * 100.0).round() / 100.0;
    ((q - current).abs() >= 0.005).then_some(q)
}

fn slider_id(ui: &Ui, location: Location, id: &PeerId) -> Id {
    ui.id().with(("volume", location, id))
}

fn volume_slider(ui: &Ui, area: Rect, peer: &RemotePeer, location: Location, alpha: f32, actions: &mut Vec<UiAction>) {
    let slider = ui.interact(area, slider_id(ui, location, &peer.id), Sense::click_and_drag())
        .on_hover_cursor(CursorIcon::PointingHand);
    let track = area.shrink2(vec2(5.0, 0.0));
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
    let ratio = (peer.audio_volume / MAX_GAIN).clamp(0.0, 1.0);
    let knob = track.left_center() + vec2(track.width() * ratio, 0.0);
    let fill_color = if peer.audio_muted_by_me { MUTED } else { MINT };
    let rail = Rect::from_center_size(track.center(), vec2(track.width(), 3.5));
    p.rect_filled(rail, 2, mul_alpha(white(26), alpha));
    let fill_w = (knob.x - rail.left()).max(0.0);
    if fill_w > 0.5 {
        p.rect_filled(rect(rail.left(), rail.top(), fill_w, 3.5), 2, mul_alpha(fill_color, alpha));
    }
    let active = slider.hovered() || slider.dragged();
    let r = if active { 5.2 } else { 4.2 };
    if active && !peer.audio_muted_by_me {
        p.circle_filled(knob, 8.0, mul_alpha(MINT_HALO, alpha));
    }
    p.circle_filled(knob, r, mul_alpha(Color::WHITE, alpha));
}

fn controls(ui: &Ui, tile: Rect, peer: &RemotePeer, focused: bool, alpha: f32, actions: &mut Vec<UiAction>) -> Rect {
    let p = ui.painter();
    let stats = tile.width() >= 260.0;
    let width = if stats { (tile.width() - 20.0).min(264.0) } else { 164.0 };
    let lift = (1.0 - alpha) * 3.0;
    let bar = rect(tile.right() - width - 10.0, tile.top() + 10.0 - lift, width, 34.0);
    framed(p, bar, 11, mul_alpha(HUD_BG, alpha), mul_alpha(HUD_BORDER, alpha));
    if stats {
        let text = if peer.fps > 0.0 {
            format!("{:.0}fps · {}ms", peer.fps, peer.rtt_ms)
        } else {
            format!("{}ms", peer.rtt_ms)
        };
        let stat_area = rect(bar.left() + 8.0, bar.top(), width - 168.0, bar.height());
        fitted(p, stat_area, Align2::CENTER_CENTER, &text, FontId::monospace(10.5), mul_alpha(SECONDARY, alpha));
        let div_x = bar.right() - 160.0;
        p.rect_filled(rect(div_x, bar.top() + 9.0, 1.0, 16.0), 0, mul_alpha(white(22), alpha));
    }
    let x = bar.right() - 154.0;
    let y = bar.top() + 4.0;
    mute_button(ui, rect(x, y, 26.0, 26.0), peer, Location::Hud, alpha, actions);
    volume_slider(ui, rect(x + 30.0, y, 58.0, 26.0), peer, Location::Hud, alpha, actions);
    pause_button(ui, rect(x + 92.0, y, 26.0, 26.0), peer, Location::Hud, alpha, actions);
    let focus = rect(x + 122.0, y, 26.0, 26.0);
    if icon_button(ui, focus, ("focus", &peer.id), alpha) {
        actions.push(UiAction::ToggleFocus(peer.id.clone()));
    }
    focus_icon(p, focus.center(), focused, mul_alpha(INK, alpha));
    bar
}

fn tile_hud(ui: &Ui, area: Rect, peer: &RemotePeer, view: &View, focused: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let ready = view.ready_video_peers.contains(&peer.id);
    let hover = ui.rect_contains_pointer(area) && !view.dock_mode.is_popup();
    let hover_amt = hover_t(ui, ui.id().with(("tile_rim", &peer.id)), hover);

    if !ready {
        framed(p, area, TILE_RADIUS, SURFACE_DEEP, HAIRLINE_SOFT);
        let c = area.center();
        status_dot(p, c - vec2(28.0, 0.0), MUTED, None);
        label(p, c - vec2(17.0, 0.0), Align2::LEFT_CENTER, "연결 중", 12.5, SECONDARY);
    } else {
        outline(p, area, TILE_RADIUS, lerp_color(HAIRLINE_SOFT, white(44), hover_amt));
    }

    // Register the tile first so its child controls have hit-test priority.
    let tile = hit(ui, area, ("tile", &peer.id));

    // Bottom-left frosted obsidian name pill
    let padding = if peer.audio_live { 54.0 } else { 32.0 };
    let name = fit_text(p, &peer.name, medium(12.0), INK, area.width() - 20.0 - padding);
    let badge = rect(area.left() + 10.0, area.bottom() - 38.0, name.size().x + padding, 28.0);
    framed(p, badge, 14, HUD_BG, HUD_BORDER);
    status_dot(
        p,
        badge.left_center() + vec2(13.0, 0.0),
        if ready { MINT } else { MUTED },
        None,
    );
    p.galley(badge.left_center() + vec2(23.0, -name.size().y * 0.5), name, INK);
    if peer.audio_live {
        let mute = rect(badge.right() - 28.0, badge.top() + 1.0, 26.0, 26.0);
        mute_button(ui, mute, peer, Location::Badge, 1.0, actions);
    }

    let slider_id = slider_id(ui, Location::Hud, &peer.id);
    // egui clears dragged_id on the release pass. Sample that final position too.
    let dragging_this_slider = ui.ctx().dragged_id() == Some(slider_id)
        || ui.ctx().drag_stopped_id() == Some(slider_id);
    let hud_alpha = ui.ctx().animate_bool_with_time(
        ui.id().with(("tile_hud_vis", &peer.id)),
        hover || dragging_this_slider,
        0.14,
    );
    let hud = (hud_alpha > 0.02).then(|| controls(ui, area, peer, focused, hud_alpha, actions));
    if tile.clicked()
        && !dragging_this_slider
        && tile.interact_pointer_pos().is_some_and(|pos| {
            !badge.contains(pos) && hud.is_none_or(|bar| !bar.contains(pos))
        })
    {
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
    let width = screen.width() - 2.0 * GAP;
    let (w, h) = if mode == DockMode::Mixer {
        (width.min(760.0), MIXER_HEIGHT)
    } else if screen.width() < COMPACT_BELOW {
        (width.min(548.0), DOCK)
    } else {
        (640.0, DOCK)
    };
    rect(screen.center().x - w * 0.5, screen.bottom() - DOCK_BOTTOM - h, w, h)
}

fn stage_rect(screen: Rect, dock: Rect) -> Rect {
    rect(10.0, TITLE + 10.0, screen.width() - 20.0, dock.top() - TITLE - 20.0)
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
        let [share_w, divider_w, quality_w, audio_w, mixer_w, gap] = if compact {
            [112.0, 11.0, 96.0, 78.0, 66.0, 4.0]
        } else {
            [138.0, 15.0, 114.0, 88.0, 76.0, 4.0]
        };
        let inner = dock.shrink(DOCK_INSET);
        let control = |left, width| rect(left, inner.top(), width, inner.height());
        let share = control(inner.left(), share_w);
        let divider = rect(share.right() + (divider_w - 1.0) * 0.5, inner.center().y - 10.0, 1.0, 20.0);
        let mixer = control(inner.right() - mixer_w, mixer_w);
        let audio = control(mixer.left() - gap - audio_w, audio_w);
        let quality = control(audio.left() - gap - quality_w, quality_w);
        let x = share.right() + divider_w;
        let source = control(x, quality.left() - gap - x);
        Self { share, divider, source, quality, audio, mixer }
    }
}

fn share_button(ui: &Ui, area: Rect, live: bool, actions: &mut Vec<UiAction>) {
    let compact = area.width() < 106.0;
    let (id, title, tone, action) = if live {
        ("share_stop", if compact { "중지" } else { "공유 중지" }, STOP_INK, UiAction::StopShare)
    } else {
        ("share_start", if compact { "공유" } else { "공유 시작" }, DARK_INK, UiAction::StartShare)
    };
    let response = hit(ui, area, id);
    if response.clicked() {
        actions.push(action);
    }
    let p = ui.painter();
    let t = hover_t(ui, response.id, response.hovered());
    if live {
        framed(p, area, 11, lerp_color(STOP_BG, STOP_HOVER, t), STOP_BORDER);
    } else {
        p.rect_filled(area, 11, light_fill(&response));
    }

    let gap = if area.width() < 120.0 { 6.0 } else { 8.0 };
    let dot = if live { 6.0 + gap } else { 0.0 };
    let fixed = dot + gap + 24.0;
    let line = fit_text(p, title, semibold(12.5), tone, area.width() - fixed - 6.0);
    let start = area.center() - vec2((line.size().x + fixed) * 0.5, 0.0);
    if live {
        status_dot(p, start + vec2(3.0, 0.0), CORAL, Some(CORAL_HALO));
    }
    let key = rect(start.x + dot + line.size().x + gap, start.y - 9.5, 24.0, 19.0);
    p.galley(start + vec2(dot, -line.size().y * 0.5), line, tone);
    p.rect_filled(key, 5, if live { white(24) } else { Color::from_black_alpha(26) });
    p.text(key.center(), Align2::CENTER_CENTER, "F9", FontId::monospace(10.0), tone);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DockTone {
    Ghost,
    Active,
    Mint,
}

/// Borderless capsule dock control — zero box-in-box borders when idle.
fn dock_control(ui: &Ui, area: Rect, id: impl Hash, tone: DockTone) -> (Response, Color) {
    let response = hit(ui, area, id);
    let t = hover_t(ui, response.id, response.hovered());
    let p = ui.painter();
    match tone {
        DockTone::Mint => {
            let fill = lerp_color(MINT_SOFT, rgba(63, 207, 142, 38), t);
            framed(p, area, 11, fill, MINT_BORDER);
            (response, lerp_color(INK, Color::WHITE, t))
        }
        DockTone::Active => {
            framed(p, area, 11, lerp_color(RAISED, HOVER, t), white(24));
            (response, INK)
        }
        DockTone::Ghost => {
            if response.is_pointer_button_down_on() {
                p.rect_filled(area, 11, ACTIVE);
            } else if t > 0.01 {
                p.rect_filled(area, 11, mul_alpha(HOVER, t));
            }
            (response, lerp_color(SECONDARY, INK, t))
        }
    }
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
    p.rect_filled(layout.divider, 0, white(16));

    let source = layout.source;
    let source_open = matches!(view.dock_mode, DockMode::Source { .. });
    let (response, color) = dock_control(
        ui,
        source,
        "source",
        if source_open { DockTone::Active } else { DockTone::Ghost },
    );
    if response.clicked() {
        actions.push(UiAction::SetDock(DockMode::Source { start_after_select: false }));
    }
    let inset = if source.width() < 164.0 { 12.0 } else { 15.0 };
    let selected_game = view.selected.as_ref().is_some_and(|w| w.is_game_priority);
    monitor_icon(p, source.left_center() + vec2(inset, 0.0), if selected_game { INK } else { color });
    chevron(p, source.right_center() - vec2(inset - 2.0, 0.0), mul_alpha(color, 0.8));
    let title = view.selected.as_ref().map_or("창 선택", |t| t.title.as_str());
    let text = rect(
        source.left() + inset + 14.0,
        source.top(),
        (source.width() - 2.0 * inset - 28.0).max(16.0),
        source.height(),
    );
    fitted(p, text, Align2::LEFT_CENTER, title, medium(12.5), if view.selected.is_some() { INK } else { color });

    let quality = layout.quality;
    let (response, color) = dock_control(
        ui,
        quality,
        "quality",
        if view.dock_mode == DockMode::Quality { DockTone::Active } else { DockTone::Ghost },
    );
    if response.clicked() {
        actions.push(UiAction::SetDock(DockMode::Quality));
    }
    p.text(quality.center() - vec2(8.0, 0.0), Align2::CENTER_CENTER, quality_label(view.config.preset), medium(12.5), color);
    chevron(p, quality.right_center() - vec2(13.0, 0.0), mul_alpha(color, 0.8));

    let audio = layout.audio;
    let audio_on = view.config.share_game_audio && !view.audio_failed;
    let (response, color) = dock_control(
        ui,
        audio,
        "audio",
        if audio_on { DockTone::Mint } else { DockTone::Ghost },
    );
    if response.clicked() {
        actions.push(UiAction::ToggleAudio);
    }
    speaker(p, audio.center() - vec2(22.0, 0.0), !audio_on, if audio_on { MINT } else { color });
    p.text(audio.center() + vec2(10.0, 0.0), Align2::CENTER_CENTER, "게임음", medium(12.5), color);
    if view.audio_failed {
        p.circle_filled(audio.right_top() + vec2(-6.0, 6.0), 2.5, CORAL);
    }

    let mixer = layout.mixer;
    let (response, color) = dock_control(ui, mixer, "mixer", DockTone::Ghost);
    if response.clicked() {
        actions.push(UiAction::SetDock(DockMode::Mixer));
    }
    mixer_icon(p, mixer.center() - vec2(16.0, 0.0), color);
    p.text(mixer.center() + vec2(10.0, 0.0), Align2::CENTER_CENTER, "믹서", medium(12.5), color);
    if room.peers.iter().any(|peer| peer.video_paused_by_me || peer.audio_muted_by_me) {
        p.circle_filled(mixer.right_top() + vec2(-7.0, 7.0), 2.5, CORAL);
    }
}

struct MixerLayout {
    share: Rect,
    close: Rect,
}

impl MixerLayout {
    fn new(dock: Rect) -> Self {
        let inner = dock.shrink(DOCK_INSET);
        let share = rect(inner.left(), inner.top(), 98.0, inner.height());
        let close = rect(inner.right() - 62.0, inner.top(), 62.0, inner.height());
        Self { share, close }
    }

    fn slot(&self, index: usize, count: usize) -> Rect {
        let stride = (self.close.left() - self.share.right() - CONTROL_GAP) / count as f32;
        let left = self.share.right() + CONTROL_GAP + stride * index as f32;
        rect(left, self.share.top(), stride - CONTROL_GAP, self.share.height())
    }
}

fn mixer_controls(slot: Rect) -> [Rect; 3] {
    let y = slot.bottom() - 30.0;
    let mute = rect(slot.left(), y, 30.0, 30.0);
    let pause = rect(slot.right() - 30.0, y, 30.0, 30.0);
    let slider = rect(mute.right(), y, slot.width() - 60.0, 30.0);
    [mute, slider, pause]
}

fn mixer_slot(ui: &Ui, slot: Rect, peer: &RemotePeer, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let [mute, slider, pause] = mixer_controls(slot);
    let name = rect(slot.left() + 6.0, slot.top() + 1.0, slot.width() - 54.0, mute.top() - slot.top());
    fitted(p, name, Align2::LEFT_CENTER, &peer.name, medium(12.0), INK);
    p.text(
        pos2(slot.right() - 6.0, name.center().y),
        Align2::RIGHT_CENTER,
        format!("{:.0}%", peer.audio_volume * 100.0),
        FontId::monospace(10.5),
        if peer.audio_muted_by_me { MUTED } else { SECONDARY },
    );
    mute_button(ui, mute, peer, Location::Mixer, 1.0, actions);
    volume_slider(ui, slider, peer, Location::Mixer, 1.0, actions);
    pause_button(ui, pause, peer, Location::Mixer, 1.0, actions);
}

fn mixer_dock(ui: &Ui, area: Rect, room: &ActiveRoom, view: &View, actions: &mut Vec<UiAction>) {
    let layout = MixerLayout::new(area);
    share_button(ui, layout.share, view.live, actions);
    let (close_resp, close_ink) = dock_control(ui, layout.close, "close_mixer", DockTone::Ghost);
    ui.painter().text(layout.close.center(), Align2::CENTER_CENTER, "닫기", medium(12.5), close_ink);
    if close_resp.clicked() {
        actions.push(UiAction::SetDock(DockMode::Share));
    }
    let peers = room.peers.iter().filter(|p| p.connected);
    let count = peers.clone().count();
    if count == 0 {
        let center = pos2((layout.share.right() + layout.close.left()) * 0.5, area.center().y);
        label(ui.painter(), center, Align2::CENTER_CENTER, "접속 중인 팀원이 없습니다", 12.5, MUTED);
        return;
    }
    for (index, peer) in peers.enumerate() {
        let slot = layout.slot(index, count);
        if index > 0 {
            let x = slot.left() - CONTROL_GAP * 0.5;
            ui.painter().line_segment(
                [pos2(x, layout.share.top() + 4.0), pos2(x, layout.share.bottom() - 4.0)],
                Stroke::new(1.0_f32, HAIRLINE_SOFT),
            );
        }
        mixer_slot(ui, slot, peer, actions);
    }
}

const PICKER_ROW: f32 = 34.0;
const PICKER_GAP: f32 = 4.0;
const PICKER_STRIDE: f32 = PICKER_ROW + PICKER_GAP;

fn popup_rect(screen: Rect, layout: &ShareLayout, mode: DockMode, windows: usize, has_error: bool) -> Option<Rect> {
    let (anchor, width, height) = match mode {
        DockMode::Source { .. } => {
            let center = pos2(screen.center().x, layout.source.top() - DOCK_INSET);
            (center, 376.0_f32, source_popup_height(windows, has_error))
        }
        DockMode::Quality => {
            let height = 20.0 + PICKER_STRIDE * StreamPreset::ALL.len() as f32 - PICKER_GAP;
            (pos2(layout.quality.center().x, layout.quality.top() - DOCK_INSET), 156.0_f32, height)
        }
        _ => return None,
    };
    let bounds = screen.shrink(GAP);
    let w = width.min(bounds.width());
    let bottom = anchor.y - 8.0;
    let h = height.min(bottom - TITLE - GAP);
    let x = (anchor.x - w * 0.5).clamp(bounds.left(), bounds.right() - w);
    Some(rect(x, bottom - h, w, h))
}

fn source_popup_height(windows: usize, has_error: bool) -> f32 {
    let error_rows = usize::from(has_error);
    let rows = windows.clamp(1, 7 - error_rows) + error_rows;
    48.0 + rows as f32 * PICKER_STRIDE - PICKER_GAP
}

fn picker_row(ui: &Ui, row: Rect, id: impl Hash, selected: bool) -> bool {
    let response = hit(ui, row, id);
    let t = hover_t(ui, response.id, response.hovered());
    if selected {
        framed(ui.painter(), row, 10, RAISED, white(18));
    } else if t > 0.01 {
        ui.painter().rect_filled(row, 10, mul_alpha(white(14), t));
    }
    response.clicked()
}

fn source_popup(ui: &mut Ui, area: Rect, view: &View, actions: &mut Vec<UiAction>) {
    let title = if view.live {
        "공유할 창 변경"
    } else if view.dock_mode.share_after_select(view.live) {
        "창을 선택하면 바로 공유합니다"
    } else {
        "공유할 창"
    };
    let refresh = rect(area.right() - 72.0 - 10.0, area.top() + 10.0, 72.0, 26.0);
    let header = Rect::from_min_max(
        pos2(area.left() + 16.0, refresh.top()),
        pos2(refresh.left() - CONTROL_GAP, refresh.bottom()),
    );
    fitted(ui.painter(), header, Align2::LEFT_CENTER, title, semibold(12.5), SECONDARY);
    let response = hit(ui, refresh, "refresh");
    let t = hover_t(ui, response.id, response.hovered());
    if t > 0.01 {
        ui.painter().rect_filled(refresh, 8, mul_alpha(white(16), t));
    }
    ui.painter().text(
        refresh.center(),
        Align2::CENTER_CENTER,
        "새로고침",
        medium(11.5),
        lerp_color(MUTED, INK, t),
    );
    if response.clicked() {
        actions.push(UiAction::Refresh);
    }

    let mut list = area.shrink(10.0);
    list.min.y = header.bottom() + 8.0;
    if let Some(message) = &view.last_error {
        let row = rect(list.left(), list.top(), list.width(), PICKER_ROW);
        error_pill(ui, row, message, actions);
        list.min.y += PICKER_STRIDE;
    }
    if view.windows.is_empty() {
        label(ui.painter(), list.center(), Align2::CENTER_CENTER, "선택할 창이 없습니다", 12.5, MUTED);
        return;
    }
    let mut child = ui.new_child(UiBuilder::new().max_rect(list));
    child.set_clip_rect(list);
    child.spacing_mut().item_spacing.y = PICKER_GAP;
    egui::ScrollArea::vertical().max_height(list.height()).show_rows(
        &mut child,
        PICKER_ROW,
        view.windows.len(),
        |ui, range| {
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
                let dot_color = if window.is_game_priority { MINT } else { white(46) };
                status_dot(p, row.left_center() + vec2(14.0, 0.0), dot_color, None);
                let right_pad = if selected { 28.0 } else { 10.0 };
                let exe = fit_text(p, &window.exe_name, FontId::monospace(10.5), MUTED, row.width() * 0.38);
                let exe_at = row.right_center() - vec2(right_pad + exe.size().x, exe.size().y * 0.5);
                let name = rect(row.left() + 26.0, row.top(), (exe_at.x - row.left() - 36.0).max(16.0), PICKER_ROW);
                fitted(p, name, Align2::LEFT_CENTER, &window.title, medium(12.5), INK);
                p.galley(exe_at, exe, MUTED);
                if selected {
                    check_icon(p, row.right_center() - vec2(14.0, 0.0), MINT);
                }
            }
        },
    );
}

fn quality_popup(ui: &Ui, area: Rect, current: StreamPreset, actions: &mut Vec<UiAction>) {
    for (i, preset) in StreamPreset::ALL.into_iter().enumerate() {
        let y = area.top() + 10.0 + i as f32 * PICKER_STRIDE;
        let row = rect(area.left() + 10.0, y, area.width() - 20.0, PICKER_ROW);
        let active = preset == current;
        if picker_row(ui, row, ("preset", i), active) {
            actions.push(UiAction::Quality(preset));
        }
        ui.painter().text(
            row.left_center() + vec2(12.0, 0.0),
            Align2::LEFT_CENTER,
            quality_label(preset),
            medium(12.5),
            if active { INK } else { SECONDARY },
        );
        if active {
            status_dot(ui.painter(), row.right_center() - vec2(14.0, 0.0), MINT, None);
        }
    }
}

fn popup(ui: &mut Ui, screen: Rect, layout: &ShareLayout, view: &View, actions: &mut Vec<UiAction>) {
    let Some(area) = popup_rect(screen, layout, view.dock_mode, view.windows.len(), view.last_error.is_some())
    else {
        return;
    };
    // Paint last so outside clicks close the popover cleanly.
    actions.clear();
    ui.interact(screen, ui.id().with("backdrop"), Sense::click_and_drag());
    if ui.input(|i| i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|p| !area.contains(p))) {
        actions.push(UiAction::SetDock(DockMode::Share));
        return;
    }
    glass_panel(ui.painter(), area, 14, POPOVER_BG, POP_BORDER, Some((18, 48, 190)));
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
            let pill = rect(screen.center().x - 210.0, TITLE + GAP + 4.0, 420.0, 34.0);
            error_pill(ui, pill, message, &mut out.actions);
        }
        glass_panel(ui.painter(), dock, 16, DOCK_BG, POP_BORDER, Some((14, 40, 170)));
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
            (660.0, 440.0), (720.0, 450.0), (775.0, 465.0), (776.0, 466.0),
            (800.0, 520.0), (819.0, 440.0), (820.0, 520.0),
            (919.0, 440.0), (920.0, 440.0), (1180.0, 720.0), (1920.0, 1080.0), (2560.0, 1440.0),
        ].into_iter().map(|(width, height)| rect(0.0, 0.0, width, height))
    }

    fn check_stage(screen: Rect, dock: Rect) {
        assert!(screen.shrink(GAP).contains_rect(dock));
        assert_eq!(dock.center().x, screen.center().x);
        assert_eq!(screen.bottom() - dock.bottom(), DOCK_BOTTOM);
        let stage = stage_rect(screen, dock);
        assert_eq!(stage.min, pos2(10.0, TITLE + 10.0));
        assert_eq!(stage.max, pos2(screen.right() - 10.0, dock.top() - 10.0));
    }

    #[test]
    fn share_controls_fit_the_capsule_at_all_breakpoints() {
        for screen in screens() {
            let compact = screen.width() < COMPACT_BELOW;
            let dock = dock_rect(screen, DockMode::Share);
            check_stage(screen, dock);
            assert_eq!(dock.size(), vec2(if compact { 548.0 } else { 640.0 }, DOCK));
            let layout = ShareLayout::new(dock, compact);
            let controls = [layout.share, layout.source, layout.quality, layout.audio, layout.mixer];
            let widths = if compact { [112.0, 159.0, 96.0, 78.0, 66.0] } else { [138.0, 183.0, 114.0, 88.0, 76.0] };
            for (control, width) in controls.into_iter().zip(widths) {
                assert_eq!(control.size(), vec2(width, DOCK - 2.0 * DOCK_INSET));
                assert!(dock.shrink(DOCK_INSET).contains_rect(control));
            }
            assert_eq!(layout.divider.size(), vec2(1.0, 20.0));
            let pad = if compact { 5.0 } else { 7.0 };
            assert_eq!(layout.divider.left() - layout.share.right(), pad);
            assert_eq!(layout.source.left() - layout.divider.right(), pad);
            assert!(controls[1..].windows(2).all(|pair| pair[0].right() + 4.0 == pair[1].left()));
        }
    }

    #[test]
    fn mixer_tracks_fit_one_to_three_connected_peers() {
        for screen in screens() {
            let dock = dock_rect(screen, DockMode::Mixer);
            check_stage(screen, dock);
            assert_eq!(dock.size(), vec2((screen.width() - 16.0).min(760.0), MIXER_HEIGHT));
            let layout = MixerLayout::new(dock);
            assert_eq!(layout.share.width(), 98.0);
            assert_eq!(layout.close.width(), 62.0);
            for count in 1..MAX_ROOM_PEERS {
                let mut previous = layout.share;
                for index in 0..count {
                    let slot = layout.slot(index, count);
                    assert!(dock.shrink(DOCK_INSET).contains_rect(slot));
                    assert_eq!(slot.height(), MIXER_HEIGHT - 2.0 * DOCK_INSET);
                    assert_eq!(slot.center().y, dock.center().y);
                    assert!(previous.right() + 5.99 <= slot.left());
                    let [mute, slider, pause] = mixer_controls(slot);
                    assert!(slider.width() - 10.0 >= 72.0);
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
                    assert_eq!(area.bottom(), dock.top() - 8.0);
                    if mode == DockMode::Quality {
                        assert_eq!(area.size(), vec2(156.0, 130.0));
                        assert_eq!(area.center().x, layout.quality.center().x);
                    } else {
                        assert_eq!(area.size(), vec2(376.0, source_popup_height(windows, error)));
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
                (false, false, 282.0), (false, true, 328.0),
                (true, false, 338.0), (true, true, 384.0),
            ] {
                let layout = LobbyLayout::new(screen, join, has_error);
                let card = layout.card;
                let height = (screen.height() - TITLE - 2.0 * RESIZE_MARGIN).min(ideal);
                assert_eq!(card.size(), vec2(404.0, height));
                assert!(card.top() >= TITLE + RESIZE_MARGIN);
                assert!(card.bottom() <= screen.bottom() - RESIZE_MARGIN);
                assert_eq!(layout.track.size(), vec2(344.0, 40.0));
                assert_eq!(layout.nickname.size(), vec2(344.0, 44.0));
                assert!(layout.track.bottom() < layout.nickname.top());
                let [left, right] = layout.tabs();
                assert_eq!(left.size(), vec2(166.0, 32.0));
                assert_eq!(right.left() - left.right(), 4.0);
                assert_eq!(layout.invite.is_some(), join);
                if let Some(invite) = layout.invite {
                    assert_eq!(invite.size(), layout.nickname.size());
                    assert_eq!(invite.top() - layout.nickname.bottom(), 12.0);
                    assert!(invite.bottom() < layout.submit.top());
                } else {
                    assert!(layout.nickname.bottom() < layout.submit.top());
                }
                assert_eq!(layout.submit.size(), vec2(344.0, 46.0));
                assert_eq!(layout.error.is_some(), has_error);
                if let Some(error) = layout.error {
                    assert_eq!(error.top() - layout.submit.bottom(), 12.0);
                    assert_eq!(error.size(), vec2(344.0, 34.0));
                    assert_eq!(error.bottom(), card.bottom() - 28.0);
                } else {
                    assert_eq!(layout.submit.bottom(), card.bottom() - 28.0);
                }
            }
        }
    }

    #[test]
    fn join_tab_accepts_paste_and_enter_without_a_second_click() {
        use egui::{Event, Modifiers, RawInput};

        let screen = rect(0.0, 0.0, 660.0, 440.0);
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

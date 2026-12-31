//! UI coordinates are logical points. Only the returned video rectangles are
//! converted to physical pixels. OS, network and media work lives in main.
use egui::{
    pos2, vec2, Align2, Color32 as Color, Context, CursorIcon, FontData, FontDefinitions,
    FontFamily, FontId, Key, Painter, PointerButton, Pos2, Rect, Response, Sense, Stroke,
    TextEdit, Ui, UiBuilder,
};
use hanggang_core::domain::{
    compute_tile_layout, ActiveRoom, LayoutMode, PeerId, PlacedTile, RemotePeer, RoomState,
    StreamPreset, TileRect,
};

use crate::{config::Config, windows_capture::CaptureTarget};

const PANEL: Color = Color::from_gray(0x12);
const ELEV: Color = Color::from_gray(0x1a);
const HOVER: Color = Color::from_gray(0x24);
const ACTIVE: Color = Color::from_gray(0x2e);
const INK: Color = Color::from_gray(0xf2);
const SECONDARY: Color = Color::from_gray(0xa3);
const MUTED: Color = Color::from_gray(0x66);
const DARK: Color = Color::from_gray(10);
const GREEN: Color = Color::from_rgb(34, 197, 94);
const RED: Color = Color::from_rgb(239, 68, 68);
const STOP: Color = Color::from_rgb(31, 21, 21);
const TITLE: f32 = 36.;
const DOCK: f32 = 52.;
const GAP: f32 = 8.;

pub enum UiAction {
    DragWindow, ToggleMaximize, Minimize, Close,
    Host, Join, Leave, Copy, ToggleShare, ToggleAudio,
    Picker(bool), Refresh, Select(usize), Quality(StreamPreset),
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
    pub picker: bool,
    pub windows: Vec<CaptureTarget>,
    pub selected: Option<CaptureTarget>,
}

pub fn apply_theme(ctx: &Context, fonts: Vec<(&str, Vec<u8>)>) {
    let mut defs = FontDefinitions::default();
    for (name, data) in fonts {
        defs.font_data.insert(name.into(), FontData::from_owned(data).into());
        if name == "Malgun Gothic Bold" {
            continue;
        }
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            defs.families.entry(family).or_default().insert(0, name.into());
        }
    }
    let mut bold = defs.families[&FontFamily::Proportional].clone();
    if defs.font_data.contains_key("Malgun Gothic Bold") {
        bold.insert(0, "Malgun Gothic Bold".into());
    }
    defs.families.insert(FontFamily::Name("primary".into()), bold);
    ctx.set_fonts(defs);
    ctx.set_visuals(egui::Visuals::dark());
    let mut style = (*ctx.style()).clone();
    style.animation_time = 0.;
    style.spacing.item_spacing = vec2(8., 6.);
    let v = &mut style.visuals;
    v.panel_fill = Color::BLACK;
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

fn label(p: &Painter, at: Pos2, align: Align2, text: &str, size: f32, color: Color) {
    p.text(at, align, text, FontId::proportional(size), color);
}

fn short(text: &str, limit: usize) -> String {
    let mut chars = text.chars().filter(|c| !c.is_control());
    let mut out: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn hit(ui: &Ui, area: Rect, id: impl std::hash::Hash) -> Response {
    ui.interact(area, ui.make_persistent_id(id), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
}

fn surface(ui: &Ui, area: Rect, id: impl std::hash::Hash, fill: Color) -> Response {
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

fn button(ui: &Ui, area: Rect, title: &str, fill: Color) -> bool {
    let response = surface(ui, area, title, fill);
    let tone = if fill == INK { DARK } else { SECONDARY };
    let painter = ui.painter_at(area);
    let pos = area.center();
    let size = if area.height() >= 40. { 15. } else { 13. };
    let font = if fill == INK && area.height() >= 34. {
        FontId::new(size, FontFamily::Name("primary".into()))
    } else {
        FontId::proportional(size)
    };
    painter.text(pos, Align2::CENTER_CENTER, title, font, tone);
    response.clicked()
}

fn error(ui: &Ui, area: Rect, text: &str, actions: &mut Vec<UiAction>) {
    if surface(ui, area, "error", STOP).clicked() {
        actions.push(UiAction::DismissError);
    }
    label(&ui.painter_at(area.shrink(5.)), area.left_center() + vec2(10., 0.),
          Align2::LEFT_CENTER, &short(text, 68), 12., Color::from_rgb(238, 177, 177));
}

fn titlebar(ui: &Ui, width: f32, view: &View, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    label(p, pos2(16., 18.), Align2::LEFT_CENTER, "H A N G G A N G", 11., SECONDARY);
    if let RoomState::Active(room) = &view.room {
        p.circle_filled(pos2(132., 18.), 2., GREEN);
        label(p, pos2(141., 18.), Align2::LEFT_CENTER, &format!("{}/4", room.peers.len() + 1), 12., SECONDARY);
        if view.live {
            label(p, pos2(182., 18.), Align2::LEFT_CENTER,
                  &format!("LIVE  ·  {}", view.config.preset.label()), 11., SECONDARY);
        }
    }
    let drag = ui.interact(rect(0., 0., width - 132., TITLE), ui.id().with("drag"), Sense::click_and_drag());
    if drag.double_clicked() {
        actions.push(UiAction::ToggleMaximize);
    } else if drag.drag_started_by(PointerButton::Primary) {
        actions.push(UiAction::DragWindow);
    }
    for (i, action) in [UiAction::Minimize, UiAction::ToggleMaximize, UiAction::Close].into_iter().enumerate() {
        let area = rect(width - 132. + i as f32 * 44., 0., 44., TITLE);
        let r = hit(ui, area, ("window", i));
        if r.clicked() {
            actions.push(action);
        }
        if r.hovered() {
            p.rect_filled(area, 0, if i == 2 { Color::from_rgb(116, 38, 41) } else { HOVER });
        }
        let c = area.center();
        let stroke = Stroke::new(1.0_f32, if r.hovered() { INK } else { SECONDARY });
        let a = vec2(4.5, 4.5);
        let b = vec2(4.5, -4.5);
        match i {
            0 => { p.line_segment([c - vec2(5., 0.), c + vec2(5., 0.)], stroke); }
            1 => { p.add(egui::Shape::closed_line(vec![c - a, c + b, c + a, c - b], stroke)); }
            _ => {
                p.line_segment([c - a, c + a], stroke);
                p.line_segment([c - b, c + b], stroke);
            }
        }
    }
}

fn input(ui: &mut Ui, area: Rect, value: &mut String, hint: &str, limit: usize) -> Response {
    ui.painter().rect_filled(area, 8, ELEV);
    let field = TextEdit::singleline(value).frame(false).margin(0)
        .font(FontId::proportional(13.)).char_limit(limit)
        .desired_width(area.width() - 24.).text_color(INK)
        .hint_text(egui::RichText::new(hint).color(MUTED).size(12.));
    ui.put(area.shrink2(vec2(12., 0.)), field)
}

fn lobby(ui: &mut Ui, screen: Rect, view: &mut View, actions: &mut Vec<UiAction>) {
    let height = if view.last_error.is_some() { 340. } else { 300. };
    let card = Rect::from_center_size(screen.center(), vec2(380., height));
    ui.painter().rect_filled(card, 8, PANEL);
    let x = card.left() + 28.;
    let y = card.top();
    label(ui.painter(), pos2(x, y + 38.), Align2::LEFT_CENTER, "HangGangView", 24., INK);
    label(ui.painter(), pos2(x, y + 66.), Align2::LEFT_CENTER,
          "1–4인 초경량 P2P 화면 공유", 13., SECONDARY);
    if matches!(view.room, RoomState::Connecting) {
        label(ui.painter(), card.center(), Align2::CENTER_CENTER, "방에 연결 중…", 14., SECONDARY);
        if button(ui, rect(x, y + 230., 324., 40.), "취소", ELEV) {
            actions.push(UiAction::Leave);
        }
        return;
    }
    label(ui.painter(), pos2(x, y + 102.), Align2::LEFT_CENTER, "닉네임", 12., SECONDARY);
    input(ui, rect(x, y + 117., 324., 38.), &mut view.config.nickname, "닉네임", 24);
    if button(ui, rect(x, y + 167., 324., 42.), "방 만들기", INK) {
        actions.push(UiAction::Host);
    }
    let invite = input(ui, rect(x, y + 231., 248., 40.), &mut view.ticket,
                       "초대 코드 붙여넣기 (HGV1-...)", 90_000);
    if button(ui, rect(x + 256., y + 231., 68., 40.), "입장", ELEV)
        || invite.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
    {
        actions.push(UiAction::Join);
    }
    if let Some(message) = &view.last_error {
        error(ui, rect(x, y + 282., 324., 32.), message, actions);
    }
}

fn speaker(p: &Painter, c: Pos2, muted: bool) {
    let stroke = Stroke::new(1.2_f32, if muted { SECONDARY } else { INK });
    p.add(egui::Shape::closed_line(vec![
        c + vec2(-6., -2.), c + vec2(-3., -2.), c + vec2(0., -5.),
        c + vec2(0., 5.), c + vec2(-3., 2.), c + vec2(-6., 2.),
    ], stroke));
    if muted {
        for sign in [-1., 1.] {
            p.line_segment([c + vec2(3., sign * 2.), c + vec2(7., -sign * 2.)], stroke);
        }
    } else {
        p.add(egui::Shape::line(vec![c + vec2(3., -4.), c + vec2(5., 0.), c + vec2(3., 4.)], stroke));
    }
}

fn mute_button(ui: &Ui, area: Rect, peer: &RemotePeer, actions: &mut Vec<UiAction>) {
    if surface(ui, area, ("mute", &peer.id), Color::TRANSPARENT).clicked() {
        actions.push(UiAction::Mute(peer.id.clone()));
    }
    speaker(ui.painter(), area.center(), peer.audio_muted_by_me);
}

fn controls(ui: &Ui, tile: Rect, peer: &RemotePeer, focused: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let id = &peer.id;
    let stats = tile.width() > 278.;
    let width = if stats { 262. } else { 160. };
    let bar = rect(tile.right() - width - 8., tile.top() + 8., width, 32.);
    p.rect_filled(bar, 6, Color::from_rgba_unmultiplied(10, 10, 10, 217));
    if stats {
        let text = format!("{:.0}fps · {}ms", peer.fps, peer.rtt_ms);
        p.text(bar.left_center() + vec2(10., 0.), Align2::LEFT_CENTER,
               text, FontId::monospace(11.), SECONDARY);
    }
    let x = bar.right() - 157.;
    let y = bar.top() + 2.;
    mute_button(ui, rect(x, y, 28., 28.), peer, actions);
    let track = rect(x + 32., y + 4., 54., 20.);
    let slider = ui.interact(track, ui.id().with(("volume", id)), Sense::click_and_drag())
        .on_hover_cursor(CursorIcon::PointingHand);
    if let Some(cursor) = slider.interact_pointer_pos() {
        let volume = ((cursor.x - track.left()) / track.width()).clamp(0., 1.) * 1.5;
        actions.push(UiAction::Gain(id.clone(), volume));
    }
    let knob = track.left_center() + vec2(track.width() * peer.audio_volume / 1.5, 0.);
    p.line_segment([track.left_center(), track.right_center()], Stroke::new(2.0_f32, MUTED));
    p.line_segment([track.left_center(), knob], Stroke::new(2.0_f32, SECONDARY));
    p.circle_filled(knob, 3., INK);

    let pause = rect(x + 94., y, 28., 28.);
    if surface(ui, pause, ("pause", id), Color::TRANSPARENT).clicked() {
        actions.push(UiAction::Pause(id.clone()));
    }
    for dx in [-2.5, 2.5] {
        let c = pause.center() + vec2(dx, 0.);
        p.line_segment([c - vec2(0., 5.), c + vec2(0., 5.)], Stroke::new(1.8_f32, INK));
    }
    let focus = rect(x + 125., y, 28., 28.);
    if surface(ui, focus, ("focus", id), Color::TRANSPARENT).clicked() {
        actions.push(UiAction::ToggleFocus(id.clone()));
    }
    for dx in [-1., 1.] {
        for dy in [-1., 1.] {
            let c = focus.center();
            if focused {
                p.rect_filled(Rect::from_center_size(c + vec2(dx * 3., dy * 3.), vec2(4., 4.)), 1, INK);
            } else {
                let corner = c + vec2(dx * 5., dy * 5.);
                p.add(egui::Shape::line(vec![
                    corner - vec2(dx * 4., 0.), corner, corner - vec2(0., dy * 4.),
                ], Stroke::new(1.3_f32, INK)));
            }
        }
    }
}

fn tile_hud(ui: &Ui, area: Rect, peer: &RemotePeer, focused: bool, actions: &mut Vec<UiAction>) {
    let p = ui.painter();
    let hover = ui.rect_contains_pointer(area);
    let hud_width = if area.width() > 278. { 278. } else { 176. };
    let hud = rect(area.right() - hud_width, area.top(), hud_width, 48.);
    if hit(ui, area, ("tile", &peer.id)).clicked() && !(hover && ui.rect_contains_pointer(hud)) {
        actions.push(UiAction::ToggleFocus(peer.id.clone()));
    }
    let name = short(&peer.name, 16);
    let galley = p.layout_no_wrap(name, FontId::proportional(13.), INK);
    let padding = if peer.audio_live { 51. } else { 29. };
    let w = (galley.size().x + padding).min(area.width() - 16.);
    let badge = rect(area.left() + GAP, area.bottom() - 36., w, 28.);
    p.rect_filled(badge, 6, Color::from_rgba_unmultiplied(10, 10, 10, 204));
    p.circle_filled(badge.left_center() + vec2(11., 0.), 2., GREEN);
    let name_area = rect(badge.left() + 19., badge.top(), w - padding, badge.height());
    let top_left = name_area.left_center() - vec2(0., galley.size().y / 2.);
    ui.painter_at(name_area).galley(top_left, galley, INK);
    if peer.audio_live {
        speaker(p, badge.right_center() - vec2(15., 0.), peer.audio_muted_by_me);
    }
    if hover {
        controls(ui, area, peer, focused, actions);
    }
}

fn stage(ui: &Ui, area: Rect, room: &ActiveRoom, picker: bool, out: &mut UiOutput) {
    let bounds = TileRect { x: area.left(), y: area.top(), width: area.width(), height: area.height() };
    let peers = room.visible_video_peers();
    out.video_tiles = compute_tile_layout(bounds, &peers, &room.layout, GAP);
    let actions = &mut out.actions;
    let focused = matches!(room.layout, LayoutMode::Focused(_));
    if ui.input(|i| i.key_pressed(Key::Escape)) {
        if picker {
            actions.push(UiAction::Picker(false));
        } else if let LayoutMode::Focused(id) = &room.layout {
            actions.push(UiAction::ToggleFocus(id.clone()));
        }
    }
    if out.video_tiles.is_empty() {
        let c = area.center();
        let p = ui.painter();
        if !room.peers.is_empty() {
            let names: Vec<_> = room.peers.iter().map(|peer| short(&peer.name, 10)).collect();
            let text = format!("접속 중: {}", names.join(", "));
            let line = p.layout_no_wrap(text, FontId::proportional(12.), SECONDARY);
            let pill = Rect::from_center_size(c - vec2(0., 50.), line.size() + vec2(24., 12.));
            p.rect_filled(pill, 8, PANEL);
            p.galley(pill.min + vec2(12., 6.), line, SECONDARY);
        }
        label(p, c, Align2::CENTER_CENTER, "공유 중인 팀원이 없습니다", 17., SECONDARY);
        label(p, c + vec2(0., 29.), Align2::CENTER_CENTER,
              "F9 또는 아래 버튼으로 내 화면을 공유하세요", 13., MUTED);
    }
    let scale = ui.ctx().pixels_per_point();
    for tile in &mut out.video_tiles {
        let r = &mut tile.rect;
        if let Some(peer) = room.peers.iter().find(|p| p.id == tile.peer_id) {
            if !picker {
                tile_hud(ui, rect(r.x, r.y, r.width, r.height), peer, focused, actions);
            }
        }
        r.x *= scale;
        r.y *= scale;
        r.width *= scale;
        r.height *= scale;
    }
    for (i, peer) in room.peers.iter().filter(|p| p.video_paused_by_me).enumerate() {
        let chip = rect(area.center().x - 145., area.top() + 6. + 34. * i as f32, 290., 28.);
        ui.painter().rect_filled(chip, 8, PANEL);
        let resume = rect(chip.left(), chip.top(), chip.width() - 32., chip.height());
        if surface(ui, resume, ("resume", &peer.id), Color::TRANSPARENT).clicked() {
            actions.push(UiAction::Pause(peer.id.clone()));
        }
        label(&ui.painter_at(resume), resume.center(), Align2::CENTER_CENTER,
              &format!("{} · 일시정지됨 · 클릭하여 재개", short(&peer.name, 8)), 12., SECONDARY);
        mute_button(ui, rect(chip.right() - 28., chip.top(), 28., 28.), peer, actions);
    }
}

fn picker(ui: &mut Ui, anchor: Rect, view: &View, actions: &mut Vec<UiAction>) {
    let rows = view.windows.len().clamp(1, 7) as f32;
    let height = 54. + rows * 36.;
    let panel = rect(anchor.left(), anchor.top() - height - 16., 354., height);
    ui.painter().rect_filled(panel, 8, Color::from_gray(24));
    label(ui.painter(), panel.min + vec2(16., 23.), Align2::LEFT_CENTER, "공유할 창", 13., INK);
    if button(ui, rect(panel.right() - 86., panel.top() + 8., 78., 28.), "새로고침", ELEV) {
        actions.push(UiAction::Refresh);
    }
    if ui.input(|i| i.pointer.primary_clicked() && i.pointer.interact_pos()
        .is_some_and(|p| !panel.contains(p) && !anchor.contains(p))) {
        actions.push(UiAction::Picker(false));
    }
    let list = rect(panel.left() + 8., panel.top() + 46., 338., height - 54.);
    let mut child = ui.new_child(UiBuilder::new().max_rect(list));
    child.set_clip_rect(list);
    if view.windows.is_empty() {
        label(child.painter(), list.center(), Align2::CENTER_CENTER, "선택할 창이 없습니다", 13., SECONDARY);
    }
    child.spacing_mut().item_spacing.y = 0.;
    egui::ScrollArea::vertical().show(&mut child, |ui| {
        for (index, window) in view.windows.iter().enumerate() {
            let (_, row) = ui.allocate_space(vec2(ui.available_width(), 36.));
            let selected = view.selected.as_ref().is_some_and(|w| w.hwnd == window.hwnd);
            let bg = if selected { ACTIVE } else { Color::TRANSPARENT };
            if surface(ui, row, ("target", window.hwnd), bg).clicked() {
                actions.push(UiAction::Select(index));
            }
            if window.is_game_priority {
                ui.painter().circle_filled(row.left_center() + vec2(10., 0.), 2., GREEN);
            }
            let title = rect(row.left() + 20., row.top(), row.width() - 134., 36.);
            label(&ui.painter_at(title), title.left_center(), Align2::LEFT_CENTER,
                  &short(&window.title, 32), 13., INK);
            label(&ui.painter_at(row), row.right_center() - vec2(9., 0.), Align2::RIGHT_CENTER,
                  &short(&window.exe_name, 11), 10., MUTED);
        }
    });
}

fn dock(ui: &mut Ui, area: Rect, view: &View, actions: &mut Vec<UiAction>) {
    ui.painter().rect_filled(area, 8, PANEL);
    let y = area.top() + 9.;
    let compact = area.width() < 850.;
    let share_w = if compact { 80. } else { 143. };
    let left = area.left() + 9.;
    let share = rect(left, y, share_w, 34.);
    let title = match (view.live, compact) {
        (true, true) => "중지 · F9",
        (false, true) => "공유 · F9",
        (true, false) => "공유 중지 · F9",
        (false, false) => "공유 시작 · F9",
    };
    let clicked = if view.live {
        let response = surface(ui, share, "stop", STOP);
        let dot = share.left_center() + vec2(if compact { 10. } else { 20. }, 0.);
        ui.painter().circle_filled(dot, 3., RED);
        label(ui.painter(), share.center() + vec2(6., 0.), Align2::CENTER_CENTER, title, 13., INK);
        response.clicked()
    } else {
        button(ui, share, title, INK)
    };
    if clicked {
        actions.push(UiAction::ToggleShare);
    }
    let segment = if compact { 59. } else { 73. };
    let audio_w = if compact { 70. } else { 100. };
    let center_w = segment * 3. + 14. + audio_w;
    let center_x = area.center().x - center_w / 2.;
    let target_x = share.right() + GAP;
    let anchor = rect(target_x, y, (center_x - target_x - GAP).min(185.), 34.);
    if surface(ui, anchor, "picker", ELEV).clicked() {
        actions.push(UiAction::Picker(!view.picker));
    }
    let target = view.selected.as_ref().map_or("창 선택", |t| &t.title);
    let text_area = anchor.shrink2(vec2(9., 0.));
    let limit = ((anchor.width() - 22.) / 12.).max(3.) as usize;
    label(&ui.painter_at(text_area), text_area.left_center(), Align2::LEFT_CENTER,
          &short(target, limit), 12., SECONDARY);
    let track = rect(center_x, y, 3. * segment + 6., 34.);
    ui.painter().rect_filled(track, 8, ELEV);
    for (i, preset) in StreamPreset::ALL.into_iter().enumerate() {
        let pill = rect(track.left() + 3. + segment * i as f32, y + 3., segment, 28.);
        let bg = if view.config.preset == preset { INK } else { Color::TRANSPARENT };
        if button(ui, pill, preset.label(), bg) {
            actions.push(UiAction::Quality(preset));
        }
    }
    let audio = rect(track.right() + GAP, y, audio_w, 34.);
    if surface(ui, audio, "audio", ELEV).clicked() {
        actions.push(UiAction::ToggleAudio);
    }
    let on = view.config.share_game_audio && !view.audio_failed;
    if on {
        ui.painter().circle_filled(audio.left_center() + vec2(if compact { 8. } else { 14. }, 0.), 2., GREEN);
    }
    label(ui.painter(), audio.center() + vec2(3., 0.), Align2::CENTER_CENTER,
          if on { "게임음 ON" } else { "게임음 OFF" }, if compact { 11. } else { 13. }, SECONDARY);

    let leave_w = if compact { 52. } else { 68. };
    let leave = rect(area.right() - leave_w - GAP, y, leave_w, 34.);
    let copy_w = if compact { 84. } else { 122. };
    let copy = rect(leave.left() - GAP - copy_w, y, copy_w, 34.);
    let text = match (view.copied, compact) {
        (true, _) => "복사됨 ✓",
        (_, true) => "코드 복사",
        _ => "초대 코드 복사",
    };
    if button(ui, copy, text, ELEV) {
        actions.push(UiAction::Copy);
    }
    if button(ui, leave, "나가기", PANEL) {
        actions.push(UiAction::Leave);
    }
    if view.picker {
        picker(ui, anchor, view, actions);
    }
}

pub fn show(ctx: &Context, view: &mut View) -> UiOutput {
    let mut out = UiOutput::default();
    // A transparent frame is essential: an opaque black central panel would
    // cover the video pass even though the void around the tiles looks right.
    egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
        let screen = ui.max_rect();
        titlebar(ui, screen.width(), view, &mut out.actions);
        if let RoomState::Active(room) = &view.room {
            let dock_rect = rect(GAP, screen.height() - GAP - DOCK, screen.width() - GAP * 2., DOCK);
            let stage_rect = rect(GAP, TITLE + GAP, dock_rect.width(), dock_rect.top() - TITLE - 2. * GAP);
            stage(ui, stage_rect, room, view.picker, &mut out);
            if let Some(message) = &view.last_error {
                let pill = rect(screen.center().x - 210., dock_rect.top() - 46., 420., 32.);
                error(ui, pill, message, &mut out.actions);
            }
            dock(ui, dock_rect, view, &mut out.actions);
        } else {
            lobby(ui, screen, view, &mut out.actions);
        }
    });
    out
}

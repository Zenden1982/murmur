//! Интерфейс указки и управления: слой поверх трансляции у зрителя, запрос и плашка у стримера.

use eframe::egui::{self, Align2, Color32, CornerRadius, Frame, Id, Margin, Pos2, Rect, RichText, Sense, Shape, Stroke, Ui, pos2, vec2};
use egui_phosphor::regular as ph;

use crate::kit::{self, ButtonKind};
use crate::remote::draw::{LIFE, Stroke as Line};
use crate::remote::draw_overlay::{line_width, outline_width};
use crate::remote::engine::DrawAct;
use crate::remote::geom::to_norm;
use crate::remote::guest::GuestPhase;
use crate::remote::proto::{Btn, InputEv, Level, unquant};
use crate::theme as t;
use crate::voice::{Cmd, VoiceHandle, VoiceState};

use crate::app::ON_VIDEO;

/// Цвет указки участника — яркий и одинаковый в любой теме (у стримера, у зрителей).
pub fn pointer_color(name: &str) -> Color32 {
    const P: [Color32; 6] = [
        Color32::from_rgb(0xF5, 0x9E, 0x0B),
        Color32::from_rgb(0xEC, 0x48, 0x99),
        Color32::from_rgb(0x14, 0xB8, 0xA6),
        Color32::from_rgb(0x63, 0x66, 0xF1),
        Color32::from_rgb(0x22, 0xC5, 0x5E),
        Color32::from_rgb(0xF4, 0x3F, 0x5E),
    ];
    let mut h: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    P[(h % P.len() as u32) as usize]
}

/// Подписи кнопок зрителя по состоянию доступа.
pub fn guest_buttons(phase: &GuestPhase, upgrade_pending: bool, draw_ok: bool, drawing: bool) -> Vec<&'static str> {
    let granted = matches!(phase, GuestPhase::Granted { .. });
    if granted && drawing {
        return vec!["Закончить", "Не исчезать", "Стереть"];
    }
    let mut v = match phase {
        GuestPhase::Idle => vec!["Попросить управление"],
        GuestPhase::Requested { .. } => Vec::new(),
        GuestPhase::Granted { controlling: true, .. } => vec!["Вернуть указку"],
        GuestPhase::Granted { .. } if upgrade_pending => Vec::new(),
        GuestPhase::Granted { .. } => vec!["Взять управление"],
    };
    if granted && draw_ok {
        v.push("Рисовать");
    }
    v
}

/// Плитка маленькая: подписи короче, в рисовании имя и «В эфире» скрыты.
pub const SMALL_TILE: f32 = 200.0;
/// Сколько места справа внизу занимают кнопки самой плитки (видны при наведении).
const TILE_BUTTONS: f32 = 190.0;

/// Первая подпись, которая помещается в `max`; если ни одна — последняя (самая короткая).
fn caption_choice(widths: &[f32], max: f32) -> usize {
    widths.iter().position(|w| *w <= max).unwrap_or(widths.len().saturating_sub(1))
}

/// Поднять ряд кнопок, чтобы кнопки плитки не легли поверх. В рисовании их нет; одна кнопка — на прежнем месте.
fn row_lift(row: f32, tile: f32, count: usize, drawing: bool) -> bool {
    !drawing && count > 1 && row / 2.0 + TILE_BUTTONS > tile / 2.0
}

const PILL_GAP: f32 = 8.0;

/// Ряд кнопок по центру: смещения их середин от середины ряда. None — не помещаются в `max`.
fn pill_row(widths: &[f32], max: f32) -> Option<Vec<f32>> {
    let total = widths.iter().sum::<f32>() + PILL_GAP * widths.len().saturating_sub(1) as f32;
    if total > max {
        return None;
    }
    let mut x = -total / 2.0;
    Some(
        widths
            .iter()
            .map(|w| {
                let c = x + w / 2.0;
                x += w + PILL_GAP;
                c
            })
            .collect(),
    )
}

fn name_of(vs: &VoiceState, id: &str) -> String {
    vs.peers.iter().find(|p| p.identity == id).map(|p| p.name.clone()).unwrap_or_else(|| id.to_string())
}

fn my_identity(vs: &VoiceState) -> Option<&str> {
    vs.peers.iter().find(|p| p.is_local).map(|p| p.identity.as_str())
}

fn chip(painter: &egui::Painter, pos: Pos2, anchor: Align2, text: &str, color: Color32) -> Rect {
    let galley = painter.layout_no_wrap(text.to_string(), t::semibold(13.0), color);
    let size = galley.size() + vec2(18.0, 10.0);
    let r = anchor.anchor_size(pos, size);
    painter.rect_filled(r, CornerRadius::same(255), t::overlay_dark(200));
    painter.galley(r.min + vec2(9.0, 5.0), galley, color);
    r
}

const PILL_PAD: egui::Vec2 = vec2(26.0, 14.0);

/// Кнопка-пилюля поверх видео.
fn pill(ui: &Ui, center: Pos2, text: &str, id: Id, accent: bool) -> (egui::Response, Rect) {
    let galley = ui.painter().layout_no_wrap(text.to_string(), t::semibold(13.5), ON_VIDEO);
    let rect = Rect::from_center_size(center, galley.size() + PILL_PAD);
    let resp = ui.interact(rect, id, Sense::click());
    let hot = resp.hovered();
    let fill = match (accent, hot) {
        (true, false) => t::p().accent_strong,
        (true, true) => t::p().accent_strong_hover,
        (false, false) => t::overlay_dark(210),
        (false, true) => t::p().accent,
    };
    ui.painter().rect_filled(rect, CornerRadius::same(255), fill);
    ui.painter().galley(rect.min + vec2(13.0, 7.0), galley, ON_VIDEO);
    (resp.on_hover_cursor(egui::CursorIcon::PointingHand), rect)
}

/// Стрелка указки (острие в `tip`) и ник.
fn arrow(painter: &egui::Painter, tip: Pos2, color: Color32, name: &str) {
    let pts = [(0.0, 0.0), (0.0, 19.0), (5.0, 14.0), (9.0, 22.0), (12.0, 21.0), (8.0, 13.0), (14.0, 13.0)];
    let poly: Vec<Pos2> = pts.iter().map(|(x, y)| tip + vec2(*x, *y)).collect();
    painter.add(Shape::convex_polygon(poly[..3].iter().copied().chain([poly[6], poly[5]]).collect(), color, Stroke::new(1.0, Color32::from_gray(25))));
    painter.add(Shape::convex_polygon(vec![poly[2], poly[3], poly[4], poly[5]], color, Stroke::new(1.0, Color32::from_gray(25))));
    let galley = painter.layout_no_wrap(name.to_string(), t::semibold(12.0), Color32::WHITE);
    let r = Rect::from_min_size(tip + vec2(14.0, 20.0), galley.size() + vec2(12.0, 6.0));
    painter.rect_filled(r, CornerRadius::same(6), color);
    painter.galley(r.min + vec2(6.0, 3.0), galley, Color32::WHITE);
}

/// Указки других зрителей поверх трансляции `streamer` (свою не рисуем — видна своя мышь).
pub fn draw_pointers(painter: &egui::Painter, vr: Rect, streamer: &str, vs: &VoiceState) {
    let Some(list) = vs.rc_pointers.get(streamer) else { return };
    let me = my_identity(vs);
    for p in list {
        if Some(p.who.as_str()) == me {
            continue;
        }
        let name = name_of(vs, &p.who);
        let tip = vr.min + vec2(p.x * vr.width(), p.y * vr.height());
        arrow(painter, tip, pointer_color(&name), &name);
    }
}

/// Не больше скруглённых поворотов в одной линии.
const MAX_ROUND: usize = 200;

/// Одна линия: тёмная обводка, поверх — цвет рисующего; концы и резкие повороты скруглены.
fn draw_line(painter: &egui::Painter, vr: Rect, line: &Line, color: Color32, alpha: f32) {
    let pts: Vec<Pos2> = line
        .pts
        .iter()
        .map(|p| {
            let (x, y) = unquant(*p);
            vr.min + vec2(x * vr.width(), y * vr.height())
        })
        .collect();
    let (Some(first), Some(last)) = (pts.first(), pts.last()) else { return };
    let mut round = vec![*first, *last];
    // у обычных линий резких поворотов немного; сплошной зигзаг рисуем без скруглений, чтобы не тормозить
    let sharp = pts.windows(3).filter(|w| (w[1] - w[0]).normalized().dot((w[2] - w[1]).normalized()) < 0.85).map(|w| w[1]);
    round.extend(sharp.take(MAX_ROUND));
    let width = line_width(vr.height());
    let dark = Color32::from_black_alpha(150);
    for (w, c) in [(outline_width(width), dark), (width, color)] {
        let c = c.gamma_multiply(alpha);
        painter.add(Shape::line(pts.clone(), Stroke::new(w, c)));
        for p in &round {
            painter.circle_filled(*p, w / 2.0, c);
        }
    }
}

/// Рисунки (и свои) поверх трансляции `streamer`.
fn draw_lines(painter: &egui::Painter, vr: Rect, streamer: &str, vs: &VoiceState) {
    let Some(view) = vs.rc_draw.get(streamer) else { return };
    let painter = painter.with_clip_rect(vr.intersect(painter.clip_rect()));
    let now = std::time::Instant::now();
    for (who, line) in &view.strokes {
        let alpha = line.alpha(now);
        if alpha > 0.0 {
            draw_line(&painter, vr, line, pointer_color(&name_of(vs, who)), alpha);
        }
        // до начала исчезания кадры не нужны, потом — 30 в секунду
        if let Some(end) = line.ended.filter(|_| !line.keep && alpha > 0.0) {
            let wait = LIFE.saturating_sub(now.saturating_duration_since(end));
            painter.ctx().request_repaint_after(wait.max(std::time::Duration::from_millis(33)));
        }
    }
}

/// Мышь в режиме рисования → действия, строго в порядке событий (быстрый штрих умещается в один кадр).
/// `held` — линия начата; `free` — в этой точке можно начать линию или закончить режим (не кнопка, не другое окно).
fn draw_acts(events: &[egui::Event], held: &mut bool, vr: Rect, free: &dyn Fn(Pos2) -> bool) -> Vec<DrawAct> {
    use egui::PointerButton::{Primary, Secondary};
    let mut out = Vec::new();
    for e in events {
        match *e {
            egui::Event::PointerButton { pos, button: Primary, pressed: true, .. } if free(pos) => {
                if let Some((x, y)) = to_norm(vr, pos) {
                    *held = true;
                    out.push(DrawAct::Down { x, y });
                }
            }
            egui::Event::PointerButton { pos, button: Primary, pressed: false, .. } if *held => {
                if let Some((x, y)) = to_norm(vr, pos) {
                    out.push(DrawAct::Move { x, y });
                }
                *held = false;
                out.push(DrawAct::Up);
            }
            egui::Event::PointerButton { pos, button: Secondary, pressed: true, .. } if free(pos) => out.push(DrawAct::Mode(false)),
            egui::Event::PointerMoved(pos) if *held => match to_norm(vr, pos) {
                Some((x, y)) => out.push(DrawAct::Move { x, y }),
                None => {
                    // ушли за край картинки
                    *held = false;
                    out.push(DrawAct::Up);
                }
            },
            egui::Event::PointerGone if *held => {
                *held = false;
                out.push(DrawAct::Up);
            }
            _ => {}
        }
    }
    out
}

/// Рисование закончили нажатием правой кнопки (`started` — в этом кадре): до её отпускания включительно
/// плитка не должна принять её за свой правый щелчок (окошко громкости). true — клики плитки не обрабатывать.
fn swallow_right(ctx: &egui::Context, streamer: &str, started: bool) -> bool {
    let id = Id::new(("rc-right-exit", streamer));
    let eating = started || ctx.data(|d| d.get_temp::<bool>(id).unwrap_or(false));
    let down = ctx.input(|i| i.pointer.secondary_down());
    ctx.data_mut(|d| d.insert_temp(id, eating && down));
    eating
}

fn btn_of(b: egui::PointerButton) -> Btn {
    match b {
        egui::PointerButton::Primary => Btn::L,
        egui::PointerButton::Secondary => Btn::R,
        egui::PointerButton::Middle => Btn::M,
        egui::PointerButton::Extra1 => Btn::X1,
        egui::PointerButton::Extra2 => Btn::X2,
    }
}

/// Колесо egui → единицы WHEEL_DELTA (120 на щелчок).
fn wheel_units(unit: egui::MouseWheelUnit, d: f32) -> i16 {
    let lines = match unit {
        egui::MouseWheelUnit::Line => d,
        egui::MouseWheelUnit::Point => d / 40.0,
        egui::MouseWheelUnit::Page => d * 3.0,
    };
    (lines * 120.0).round().clamp(-30000.0, 30000.0) as i16
}

/// Слой поверх просматриваемой трансляции: указки, кнопки доступа, указка/управление.
/// Возвращает `true`, если мышь над видео сейчас управляет ПК друга (плитке нельзя реагировать на клики).
pub fn guest_layer(ui: &mut Ui, rect: Rect, vr: Rect, streamer: &str, vs: &VoiceState, voice: &VoiceHandle, hovered: bool) -> bool {
    let mut right_exit = false;
    let captured = guest_layer_inner(ui, rect, vr, streamer, vs, voice, hovered, &mut right_exit);
    swallow_right(ui.ctx(), streamer, right_exit) || captured
}

#[allow(clippy::too_many_arguments)]
fn guest_layer_inner(
    ui: &mut Ui,
    rect: Rect,
    vr: Rect,
    streamer: &str,
    vs: &VoiceState,
    voice: &VoiceHandle,
    hovered: bool,
    right_exit: &mut bool,
) -> bool {
    let painter = ui.painter().clone();
    draw_lines(&painter, vr, streamer, vs);
    draw_pointers(&painter, vr, streamer, vs);
    let view = vs.rc_guest.get(streamer);
    let draw_ok = view.is_some_and(|v| v.draw_ok);
    let drawing = view.is_some_and(|v| v.drawing);
    let keep = view.is_some_and(|v| v.keep);
    let phase = view.map(|v| v.phase.clone()).unwrap_or(GuestPhase::Idle);
    let upgrade = view.is_some_and(|v| v.upgrade_pending);
    let controlling = matches!(phase, GuestPhase::Granted { controlling: true, .. });
    let granted = matches!(phase, GuestPhase::Granted { .. });
    let sid = streamer.to_string();
    let send = |c: Cmd| voice.send(c);

    // состояние — подписью сверху
    let top = pos2(vr.center().x, vr.top() + 14.0);
    let small = rect.height() < SMALL_TILE;
    // место — без значка «В эфире» справа вверху (на маленькой плитке в рисовании его нет)
    let caption_room = rect.width() - if small && drawing { 16.0 } else { 200.0 };
    let caption = |icon: &str, full: &str, short: &str| {
        let texts = [format!("{icon}  {full}"), format!("{icon}  {short}"), icon.to_string()];
        let width = |s: &String| painter.layout_no_wrap(s.clone(), t::semibold(13.0), ON_VIDEO).size().x + 18.0;
        let i = caption_choice(&texts.each_ref().map(width), caption_room);
        chip(&painter, top, Align2::CENTER_TOP, &texts[i], ON_VIDEO);
    };
    match &phase {
        GuestPhase::Granted { .. } if drawing => {
            caption(ph::PENCIL_SIMPLE, "Рисуешь · правая кнопка мыши — закончить", "Рисуешь");
        }
        GuestPhase::Requested { .. } => {
            chip(&painter, top, Align2::CENTER_TOP, &format!("{}  Ждём ответа друга…", ph::HOURGLASS), ON_VIDEO);
        }
        GuestPhase::Granted { controlling: true, .. } => {
            let v = view.expect("granted");
            if v.paused {
                caption(ph::PAUSE, "Друг двигает мышь — управление на паузе", "Пауза");
            } else {
                let lay = if v.layout.is_empty() { String::new() } else { format!(" · раскладка {}", v.layout) };
                caption(ph::CURSOR_CLICK, &format!("Ты управляешь{lay} · правый Ctrl — вернуть указку"), "Ты управляешь");
            }
        }
        GuestPhase::Granted { .. } if upgrade => {
            chip(&painter, top, Align2::CENTER_TOP, &format!("{}  Ждём разрешения на управление…", ph::HOURGLASS), ON_VIDEO);
        }
        GuestPhase::Granted { .. } if hovered => {
            chip(&painter, top, Align2::CENTER_TOP, &format!("{}  Указка: друг видит твою мышь", ph::HAND_POINTING), ON_VIDEO);
        }
        _ => {}
    }

    // кнопки — снизу по центру (при наведении или пока управляем)
    let mut blocked: Vec<Rect> = Vec::new();
    let menu_id = Id::new(("rc-menu", streamer));
    let mut menu_open = ui.ctx().data(|d| d.get_temp::<bool>(menu_id).unwrap_or(false));
    if hovered || controlling || drawing || menu_open {
        let c = pos2(rect.center().x, rect.bottom() - 30.0);
        let items: Vec<(&str, &str, bool)> = guest_buttons(&phase, upgrade, draw_ok, drawing)
            .into_iter()
            .map(|label| match label {
                "Попросить управление" => (label, ph::HAND_POINTING, false),
                "Взять управление" => (label, ph::CURSOR_CLICK, true),
                "Рисовать" => (label, ph::PENCIL_SIMPLE, false),
                "Закончить" => (label, ph::CHECK, true),
                "Не исчезать" => (label, ph::PUSH_PIN, keep),
                "Стереть" => (label, ph::ERASER, false),
                _ => (label, ph::ARROW_U_UP_LEFT, false),
            })
            .collect();
        let width = |text: String| painter.layout_no_wrap(text, t::semibold(13.5), ON_VIDEO).size().x + PILL_PAD.x;
        let full: Vec<f32> = items.iter().map(|(l, i, _)| width(format!("{i}  {l}"))).collect();
        // на маленькой плитке — только значки с подсказками (одна кнопка — всегда с подписью, как раньше)
        let room = if items.len() > 1 { rect.width() - 24.0 } else { f32::INFINITY };
        let row = pill_row(&full, room);
        let compact = row.is_none();
        let widths = if compact { items.iter().map(|(_, i, _)| width(i.to_string())).collect() } else { full };
        let offsets = row.or_else(|| pill_row(&widths, f32::INFINITY)).unwrap_or_default();
        let total = widths.iter().sum::<f32>() + PILL_GAP * widths.len().saturating_sub(1) as f32;
        let c = if row_lift(total, rect.width(), items.len(), drawing) { c - vec2(0.0, 44.0) } else { c };
        for ((label, icon, accent), dx) in items.into_iter().zip(offsets) {
            let text = if compact { icon.to_string() } else { format!("{icon}  {label}") };
            let (mut resp, r) = pill(ui, c + vec2(dx, 0.0), &text, Id::new(("rc-btn", streamer, label)), accent);
            if compact {
                resp = resp.on_hover_text(label);
            }
            blocked.push(r);
            if resp.clicked() {
                let draw = |act| send(Cmd::RcDraw { identity: sid.clone(), act });
                match label {
                    "Попросить управление" => menu_open = !menu_open,
                    "Взять управление" => send(Cmd::RcTake { identity: sid.clone(), on: true }),
                    "Рисовать" => draw(DrawAct::Mode(true)),
                    "Закончить" => draw(DrawAct::Mode(false)),
                    "Не исчезать" => draw(DrawAct::Keep(!keep)),
                    "Стереть" => draw(DrawAct::Clear),
                    _ => send(Cmd::RcTake { identity: sid.clone(), on: false }),
                }
            }
        }
        if menu_open && matches!(phase, GuestPhase::Idle) {
            let opts = [("Указка и управление", Level::Control, 92.0), ("Только указка", Level::Pointer, 50.0)];
            for (label, level, dy) in opts {
                let (resp, r) = pill(ui, c - vec2(0.0, dy), label, Id::new(("rc-opt", streamer, label)), level == Level::Control);
                blocked.push(r);
                if resp.clicked() {
                    send(Cmd::RcRequest { identity: sid.clone(), level });
                    menu_open = false;
                }
            }
        } else {
            menu_open = false;
        }
    } else {
        menu_open = false;
    }
    ui.ctx().data_mut(|d| d.insert_temp(menu_id, menu_open));

    let held_id = Id::new(("rc-draw-held", streamer));
    if !drawing {
        ui.ctx().data_mut(|d| d.remove::<bool>(held_id));
    }
    if !granted {
        return false;
    }
    // указка (и курсор, если управляем)
    let hover = ui.ctx().pointer_hover_pos().filter(|p| !blocked.iter().any(|r| r.contains(*p)));
    if let Some((x, y)) = hover.and_then(|p| to_norm(vr, p)) {
        send(Cmd::RcPointer { identity: sid.clone(), x, y });
    }
    if drawing {
        let over_tile = ui.rect_contains_pointer(rect);
        let free = |pos: Pos2| over_tile && rect.contains(pos) && !blocked.iter().any(|r| r.contains(pos));
        let mut held = ui.ctx().data(|d| d.get_temp::<bool>(held_id).unwrap_or(false));
        let events = ui.input(|i| i.events.clone());
        for act in draw_acts(&events, &mut held, vr, &free) {
            *right_exit |= act == DrawAct::Mode(false);
            send(Cmd::RcDraw { identity: sid.clone(), act });
        }
        ui.ctx().data_mut(|d| d.insert_temp(held_id, held));
        let over = hover.is_some_and(|p| vr.contains(p));
        if over {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        return over;
    }
    if !controlling {
        return false;
    }
    let events = ui.input(|i| i.events.clone());
    for e in events {
        match e {
            egui::Event::PointerButton { pos, button, pressed, .. } => {
                if blocked.iter().any(|r| r.contains(pos)) {
                    continue;
                }
                let b = btn_of(button);
                if pressed {
                    if let Some((x, y)) = to_norm(vr, pos) {
                        send(Cmd::RcInput { identity: sid.clone(), ev: InputEv::Button { b, down: true, x, y } });
                    }
                } else {
                    // отпускание — всегда, даже за краем видео (иначе кнопка «залипнет» у друга)
                    let x = ((pos.x - vr.min.x) / vr.width().max(1.0)).clamp(0.0, 1.0);
                    let y = ((pos.y - vr.min.y) / vr.height().max(1.0)).clamp(0.0, 1.0);
                    send(Cmd::RcInput { identity: sid.clone(), ev: InputEv::Button { b, down: false, x, y } });
                }
            }
            egui::Event::MouseWheel { unit, delta, .. } => {
                if let Some((x, y)) = hover.and_then(|p| to_norm(vr, p)) {
                    let (dx, dy) = (wheel_units(unit, delta.x), wheel_units(unit, delta.y));
                    if dx != 0 || dy != 0 {
                        send(Cmd::RcInput { identity: sid.clone(), ev: InputEv::Wheel { dx, dy, x, y } });
                    }
                }
            }
            _ => {}
        }
    }
    hover.is_some_and(|p| vr.contains(p))
}

/// Стример: запрос доступа (поверх всего окна Murmur).
pub fn host_dialog(ctx: &egui::Context, vs: &VoiceState, voice: &VoiceHandle) {
    let Some((who, level)) = vs.rc_host.pending.first().cloned() else { return };
    let name = name_of(vs, &who);
    // кнопки оживают через 0,5 с после смены запроса — чтобы клик, начатый для другого запроса, не ответил этому
    let seen_id = Id::new("rc-ask-seen");
    let now = ctx.input(|i| i.time);
    let shown_at = match ctx.data(|d| d.get_temp::<(String, f64)>(seen_id)) {
        Some((w, at)) if w == who => at,
        _ => {
            ctx.data_mut(|d| d.insert_temp(seen_id, (who.clone(), now)));
            now
        }
    };
    let armed = now - shown_at >= 0.5;
    if !armed {
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
    egui::Area::new(Id::new("rc-ask"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_TOP, vec2(0.0, 84.0))
        .show(ctx, |ui| {
            Frame::new()
                .fill(t::p().surface)
                .stroke(Stroke::new(1.0, t::p().accent))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::same(18))
                .shadow(egui::epaint::Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(90) })
                .show(ui, |ui| {
                    ui.set_max_width(460.0);
                    let what = if level == Level::Control { "указку и управление" } else { "указку" };
                    ui.label(RichText::new(format!("{}  {name} просит {what}", ph::HAND_POINTING)).font(t::bold(16.0)).color(t::p().text));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Указка — второй курсор на твоём экране: ничего не нажимает, но ей можно рисовать поверх экрана. Управление — мышь и клавиатура. Забрать в любой момент: Ctrl+Alt+Пробел.")
                            .size(13.0)
                            .color(t::p().text_muted),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        let mut answer = None;
                        if kit::button(ui, ButtonKind::Secondary, "Только указка", Some(ph::HAND_POINTING)).clicked() {
                            answer = Some(Some(Level::Pointer));
                        }
                        if kit::button(ui, ButtonKind::Primary, "Указка и управление", Some(ph::CURSOR_CLICK)).clicked() {
                            answer = Some(Some(Level::Control));
                        }
                        if kit::button(ui, ButtonKind::Ghost, "Отказать", None).clicked() {
                            answer = Some(None);
                        }
                        if let Some(grant) = answer.filter(|_| armed) {
                            voice.send(Cmd::RcRespond { identity: who.clone(), grant });
                        }
                    });
                });
        });
}

/// Стример: кто сейчас с указкой/управлением и кнопка «Забрать».
pub fn host_bar(ctx: &egui::Context, vs: &VoiceState, voice: &VoiceHandle) {
    let h = &vs.rc_host;
    if h.pointers.is_empty() {
        return;
    }
    let text = match &h.controller {
        Some(c) => format!("{}  Тобой управляет {}", ph::CURSOR_CLICK, name_of(vs, c)),
        None => format!("{}  Указка: {}", ph::HAND_POINTING, h.pointers.iter().map(|p| name_of(vs, p)).collect::<Vec<_>>().join(", ")),
    };
    egui::Area::new(Id::new("rc-bar"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_TOP, vec2(130.0, 76.0))
        .show(ctx, |ui| {
            Frame::new()
                .fill(t::p().warn_bg)
                .stroke(Stroke::new(1.0, t::p().warn_border))
                .corner_radius(CornerRadius::same(255))
                .inner_margin(Margin::symmetric(14, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(text).color(t::p().text).size(13.5).strong());
                        if h.paused && h.controller.is_some() {
                            ui.label(RichText::new("· пауза").color(t::p().text_muted).size(13.0));
                        }
                        if let Some(b) = &h.blocked {
                            ui.label(RichText::new(format!("· {b}")).color(t::p().text_muted).size(13.0));
                        }
                        if h.no_overlay {
                            ui.label(RichText::new("· указка на экране недоступна (нужна Windows 10 2004+)").color(t::p().text_muted).size(13.0));
                        }
                        if h.drawings && kit::button(ui, ButtonKind::Secondary, "Стереть рисунки", Some(ph::ERASER)).clicked() {
                            voice.send(Cmd::RcHostClearDrawings);
                        }
                        if kit::button(ui, ButtonKind::Danger, "Забрать", None).on_hover_text("Ctrl+Alt+Пробел — с любого окна").clicked() {
                            voice.send(Cmd::RcRevokeAll);
                        }
                    });
                });
        });
}

/// Уведомление об управлении («Друг отказал», «кликни в окно»).
pub fn notice(ctx: &egui::Context, vs: &VoiceState) {
    let Some(n) = &vs.rc_notice else { return };
    egui::Area::new(Id::new("rc-notice"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_BOTTOM, vec2(130.0, -140.0))
        .interactable(false)
        .show(ctx, |ui| {
            Frame::new()
                .fill(t::overlay_dark(220))
                .corner_radius(CornerRadius::same(255))
                .inner_margin(Margin::symmetric(16, 8))
                .show(ui, |ui| {
                    ui.label(RichText::new(format!("{}  {n}", ph::INFO)).color(ON_VIDEO).size(13.5));
                });
        });
}

/// Отладка вёрстки (MURMUR_DEMO=1 + MURMUR_DEMO_WATCH=1): MURMUR_DEMO_DRAW=ready — кнопки при управлении, draw — режим
/// рисования с линиями, host — плашка стримера с рисунками, ask — запрос доступа. С приставкой big- (big-ready, big-draw) трансляция крупно.
#[cfg(debug_assertions)]
pub fn demo_draw(vs: &mut VoiceState) {
    use crate::remote::draw::Board;
    use crate::remote::engine::{RcGuestView, RcHostView};
    use crate::remote::proto::{DrawOp, Session, quant};
    let Ok(what) = std::env::var("MURMUR_DEMO_DRAW") else { return };
    let what = what.trim_start_matches("big-").to_string();
    match what.as_str() {
        "ask" => vs.rc_host.pending = vec![("mayuri".into(), Level::Control)],
        "host" => {
            vs.rc_host = RcHostView {
                controller: Some("mayuri".into()),
                pointers: vec!["mayuri".into()],
                drawings: true,
                ..Default::default()
            };
        }
        _ => {
            let drawing = what == "draw";
            for id in vs.watching.clone() {
                let phase = GuestPhase::Granted { level: Level::Control, session: Session(String::new()), controlling: true };
                let view = RcGuestView {
                    phase,
                    layout: "RU".into(),
                    paused: false,
                    upgrade_pending: false,
                    draw_ok: true,
                    drawing,
                    keep: drawing,
                };
                vs.rc_guest.insert(id.clone(), view);
                if !drawing {
                    continue;
                }
                let now = std::time::Instant::now();
                let mut b = Board::default();
                let mut line = |who: &str, id: u32, pts: Vec<(f32, f32)>| {
                    let p: Vec<_> = pts.into_iter().map(|(x, y)| quant(x, y)).collect();
                    b.apply(who, &DrawOp::Start { id, keep: true, p: p[0] }, now);
                    b.apply(who, &DrawOp::Points { id, p }, now);
                };
                let circle = (0..=40).map(|i| i as f32 * std::f32::consts::TAU / 40.0);
                line("tester", 1, circle.map(|a| (0.35 + 0.12 * a.cos(), 0.45 + 0.2 * a.sin())).collect());
                line("tester", 2, vec![(0.2, 0.2)]);
                line("mayuri", 1, vec![(0.85, 0.75), (0.6, 0.5), (0.68, 0.5), (0.6, 0.5), (0.61, 0.62)]);
                vs.rc_draw.insert(id, b.view());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::guest::GuestPhase;
    use crate::remote::proto::{Level, Session};

    fn s() -> Session {
        Session(format!("{:032x}", 1))
    }

    #[test]
    fn guest_buttons_with_drawing() {
        let g = |controlling| GuestPhase::Granted { level: Level::Control, session: s(), controlling };
        assert_eq!(guest_buttons(&g(false), false, true, false), vec!["Взять управление", "Рисовать"]);
        assert_eq!(guest_buttons(&g(true), false, true, false), vec!["Вернуть указку", "Рисовать"]);
        assert_eq!(guest_buttons(&g(false), true, true, false), vec!["Рисовать"], "ждём управления — рисовать можно");
        for c in [false, true] {
            assert_eq!(guest_buttons(&g(c), false, true, true), vec!["Закончить", "Не исчезать", "Стереть"]);
        }
        // доступа нет — рисования нет, что бы ни говорил флаг
        assert_eq!(guest_buttons(&GuestPhase::Idle, false, true, true), vec!["Попросить управление"]);
        assert!(guest_buttons(&GuestPhase::Requested { level: Level::Pointer }, false, true, true).is_empty());
    }

    fn button(pos: Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
        egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() }
    }

    /// Быстрый штрих: нажали, провели и отпустили за один кадр — это линия, а не точка.
    #[test]
    fn quick_flick_is_a_line() {
        use egui::PointerButton::Primary;
        let vr = Rect::from_min_max(pos2(0.0, 0.0), pos2(100.0, 100.0));
        let mut held = false;
        let ev = [
            button(pos2(10.0, 10.0), Primary, true),
            egui::Event::PointerMoved(pos2(50.0, 10.0)),
            button(pos2(90.0, 10.0), Primary, false),
            egui::Event::PointerMoved(pos2(95.0, 10.0)),
        ];
        let acts = draw_acts(&ev, &mut held, vr, &|_| true);
        assert_eq!(
            acts,
            vec![
                DrawAct::Down { x: 0.1, y: 0.1 },
                DrawAct::Move { x: 0.5, y: 0.1 },
                DrawAct::Move { x: 0.9, y: 0.1 },
                DrawAct::Up
            ]
        );
        assert!(!held);
        // нажатие над кнопкой линию не начинает; уход за край заканчивает
        assert!(draw_acts(&ev[..2], &mut held, vr, &|_| false).is_empty());
        let out = [button(pos2(10.0, 10.0), Primary, true), egui::Event::PointerMoved(pos2(150.0, 10.0)), egui::Event::PointerMoved(pos2(50.0, 10.0))];
        assert_eq!(draw_acts(&out, &mut held, vr, &|_| true), vec![DrawAct::Down { x: 0.1, y: 0.1 }, DrawAct::Up]);
        let right = [button(pos2(10.0, 10.0), egui::PointerButton::Secondary, true)];
        assert_eq!(draw_acts(&right, &mut held, vr, &|_| true), vec![DrawAct::Mode(false)]);
    }

    /// Вышли из рисования правой кнопкой: до её отпускания (включительно) плитка не реагирует, потом — как обычно.
    #[test]
    fn right_button_exit_is_swallowed_until_release() {
        let ctx = egui::Context::default();
        let at = pos2(10.0, 10.0);
        let frame = |events: Vec<egui::Event>, started: bool| {
            let mut eaten = false;
            let mut out = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| {
                eaten = swallow_right(ui.ctx(), "st", started);
            });
            out.textures_delta.clear();
            eaten
        };
        let right = egui::PointerButton::Secondary;
        assert!(!frame(vec![egui::Event::PointerMoved(at)], false));
        assert!(frame(vec![button(at, right, true)], true));
        assert!(frame(vec![], false), "кнопка ещё нажата");
        assert!(frame(vec![button(at, right, false)], false), "кадр отпускания");
        assert!(!frame(vec![], false));
        assert!(!frame(vec![button(at, right, true)], false), "обычный правый клик не трогаем");
    }

    #[test]
    fn caption_fits_or_shortens() {
        let w = [200.0, 90.0, 30.0];
        assert_eq!(caption_choice(&w, 250.0), 0);
        assert_eq!(caption_choice(&w, 120.0), 1);
        assert_eq!(caption_choice(&w, 40.0), 2);
        assert_eq!(caption_choice(&w, 5.0), 2, "совсем нет места — хотя бы значок");
    }

    /// Кнопки плитки (справа внизу, до 190 px) не должны ложиться на наши.
    #[test]
    fn row_lifts_above_tile_buttons() {
        assert!(!row_lift(330.0, 730.0, 2, false), "большая плитка — места хватает");
        assert!(row_lift(86.0, 233.0, 2, false));
        assert!(!row_lift(133.0, 233.0, 3, true), "рисуем — кнопок плитки нет");
        assert!(!row_lift(190.0, 233.0, 1, false), "одна кнопка — как раньше");
    }

    #[test]
    fn pill_row_compacts() {
        // 100 + 8 + 60 = 168: центры от середины ряда
        assert_eq!(pill_row(&[100.0, 60.0], 168.0), Some(vec![-34.0, 54.0]));
        assert_eq!(pill_row(&[100.0, 60.0], 167.0), None, "не помещается — только значки");
        assert_eq!(pill_row(&[100.0], 300.0), Some(vec![0.0]));
        assert_eq!(pill_row(&[], 300.0), Some(vec![]));
    }

    #[test]
    fn guest_buttons_by_phase() {
        assert_eq!(guest_buttons(&GuestPhase::Idle, false, false, false), vec!["Попросить управление"]);
        assert!(guest_buttons(&GuestPhase::Requested { level: Level::Pointer }, false, false, false).is_empty());
        let ptr = GuestPhase::Granted { level: Level::Pointer, session: s(), controlling: false };
        assert_eq!(guest_buttons(&ptr, false, false, false), vec!["Взять управление"]);
        assert!(guest_buttons(&ptr, true, false, false).is_empty());
        let ctl = GuestPhase::Granted { level: Level::Control, session: s(), controlling: true };
        assert_eq!(guest_buttons(&ctl, false, false, false), vec!["Вернуть указку"]);
    }

    #[test]
    fn pointer_color_stable_and_bright() {
        let a = pointer_color("Никита");
        assert_eq!(a, pointer_color("Никита"));
        let max = a.r().max(a.g()).max(a.b());
        assert!(max >= 180, "{a:?}");
    }
}

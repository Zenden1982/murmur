//! Карточка профиля — одна для всех мест: всплывающая (список участников, звонок, друзья, ЛС) и предпросмотр в настройках.
//! Сверху баннер 120 px (свой, GIF играет всегда; иначе — волны в цвете аватара), аватар, имя, логин, статус, «О себе».

use eframe::egui::{self, Color32, CornerRadius, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use proto::PublicUser;

use crate::kit;
use crate::people::People;
use crate::theme as t;

pub const CARD_W: f32 = 300.0;
pub const BANNER_H: f32 = 120.0;

/// Что показать в карточке.
pub struct CardData<'a> {
    pub user: &'a PublicUser,
    /// Ключ своего баннера.
    pub banner: Option<&'a str>,
    pub status: Option<&'a str>,
    pub online: bool,
}

/// Баннер и аватар (с точкой «в сети»), под ними — отступ под имя. Ширина — `CARD_W`.
pub fn head(ui: &mut Ui, people: &People, d: &CardData) {
    let p = t::p();
    let (b, _) = ui.allocate_exact_size(vec2(CARD_W, BANNER_H), Sense::hover());
    let round = CornerRadius { nw: kit::R_CARD, ne: kit::R_CARD, sw: 0, se: 0 };
    paint_banner(ui.painter(), b, round, people, d.user, d.banner, true);
    let av = pos2(b.left() + 50.0, b.bottom() + 4.0);
    ui.painter().circle_filled(av, 38.0, p.surface);
    people.paint_playing(ui.painter(), av, 34.0, d.user, 0.0, false);
    crate::friends::status_dot(ui.painter(), av + vec2(25.0, 25.0), d.online, p.surface);
    ui.add_space(40.0);
}

/// Свой баннер (cover), а пока не загружен или его нет — волны в цвете аватара.
/// play — анимировать GIF (миниатюра в настройках — нет).
pub fn paint_banner(painter: &egui::Painter, rect: Rect, round: CornerRadius, people: &People, user: &PublicUser, key: Option<&str>, play: bool) {
    if let Some(tex) = key.and_then(|k| people.banner(k, play, rect.height() * painter.ctx().pixels_per_point())) {
        let img = tex.size_vec2();
        let scale = (rect.width() / img.x).max(rect.height() / img.y);
        let shown = vec2(rect.width() / (img.x * scale), rect.height() / (img.y * scale));
        let uv = Rect::from_center_size(pos2(0.5, 0.5), shown);
        painter.add(egui::epaint::RectShape::filled(rect, round, Color32::WHITE).with_texture(tex.id(), uv));
        return;
    }
    let name = crate::people::avatar_name(user);
    let (bg, line) = t::avatar_colors(name);
    crate::banner::paint_waves(painter, rect, round, bg, line, (user.id % 5) as f32);
}

/// Имя, логин и плашка статуса (внутри полей карточки).
pub fn identity(ui: &mut Ui, d: &CardData) {
    let p = t::p();
    ui.label(RichText::new(d.user.shown_name()).font(t::xbold(18.0)).color(p.text));
    ui.label(RichText::new(&d.user.name).size(13.0).color(p.text_muted));
    if let Some(st) = d.status.filter(|s| !s.trim().is_empty()) {
        ui.add_space(6.0);
        egui::Frame::new().fill(p.surface_3).corner_radius(CornerRadius::same(kit::R_ROW)).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
            ui.set_width(CARD_W - 32.0 - 20.0);
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(8.0, 14.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 3.5, if d.online { p.status_online } else { p.text_muted });
                crate::emoji::paint::label(ui, st, t::font(13.0), p.text, false);
            });
        });
    }
}

/// «О СЕБЕ».
pub fn about(ui: &mut Ui, about: Option<&str>) {
    let p = t::p();
    if let Some(about) = about.filter(|s| !s.trim().is_empty()) {
        ui.add_space(6.0);
        ui.label(RichText::new("О СЕБЕ").font(t::bold(11.5)).color(p.text_muted));
        ui.add(egui::Label::new(RichText::new(about).size(13.0).color(p.text)).wrap());
    }
}

/// Правка ролей в карточке (у кого есть право выдавать их этому человеку).
pub struct RolesEdit<'a> {
    /// Роли, которые я могу выдать и которых у человека ещё нет (по убыванию позиции).
    pub addable: &'a [&'a proto::Role],
    /// Можно ли снять эту роль.
    pub removable: &'a dyn Fn(i64) -> bool,
    /// Открыт список «+».
    pub list_open: bool,
    /// Запрос идёт — кнопки не нажимаются.
    pub busy: bool,
    pub error: Option<&'a str>,
}

/// Что нажали в ролях карточки.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RoleClick {
    Add(i64),
    Remove(i64),
    ToggleList,
}

/// Роли человека на сервере плашками: цветная точка (без цвета — серая) и имя; @everyone не показывается.
/// С правкой: в конце «+» (список ролей, которые можно выдать), на снимаемой плашке под курсором точка → «×».
pub fn roles(ui: &mut Ui, roles: &[&proto::Role], edit: Option<RolesEdit>) -> Option<RoleClick> {
    let can_add = edit.as_ref().is_some_and(|e| !e.addable.is_empty());
    if roles.is_empty() && !can_add {
        return None;
    }
    let p = t::p();
    let busy = edit.as_ref().is_some_and(|e| e.busy);
    let mut click = None;
    ui.add_space(6.0);
    ui.label(RichText::new("РОЛИ").font(t::bold(11.5)).color(p.text_muted));
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
        for r in roles {
            let removable = edit.as_ref().is_some_and(|e| (e.removable)(r.id));
            let mut dot = Rect::NOTHING;
            let fr = egui::Frame::new().fill(p.surface_3).corner_radius(CornerRadius::same(kit::R_PILL)).inner_margin(egui::Margin { left: 8, right: 10, top: 3, bottom: 3 }).show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                dot = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover()).0;
                ui.add(egui::Label::new(RichText::new(&r.name).size(12.5).color(p.text)).selectable(false));
            });
            let color = r.color.map(t::rgb).unwrap_or(p.text_faint);
            if removable {
                let resp = ui.interact(fr.response.rect, ui.id().with(("role-pill", r.id)), if busy { Sense::hover() } else { Sense::click() });
                if resp.hovered() && !busy {
                    ui.painter().circle_filled(dot.center(), 6.0, color);
                    ui.painter().text(dot.center(), egui::Align2::CENTER_CENTER, egui_phosphor::regular::X, egui::FontId::proportional(9.0), contrast_on(color));
                } else {
                    ui.painter().circle_filled(dot.center(), 5.0, color);
                }
                if resp.on_hover_text("Снять роль").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    click = Some(RoleClick::Remove(r.id));
                }
            } else {
                ui.painter().circle_filled(dot.center(), 5.0, color);
            }
        }
        if can_add {
            let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), if busy { Sense::hover() } else { Sense::click() });
            let open = edit.as_ref().is_some_and(|e| e.list_open);
            let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered() || open, kit::HOVER_S);
            ui.painter().circle_filled(rect.center(), 12.0, p.surface_3.lerp_to_gamma(p.row_hover, hover));
            let fg = if busy { p.text_faint } else { p.text_muted.lerp_to_gamma(p.text, hover) };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, egui_phosphor::regular::PLUS, t::font(14.0), fg);
            if resp.on_hover_text("Выдать роль").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                click = Some(RoleClick::ToggleList);
            }
        }
    });
    if let Some(e) = &edit {
        if e.list_open && can_add {
            ui.add_space(4.0);
            egui::Frame::new().fill(p.surface_3).corner_radius(CornerRadius::same(kit::R_ROW)).inner_margin(egui::Margin::same(4)).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                egui::ScrollArea::vertical().max_height(180.0).auto_shrink([false, true]).show(ui, |ui| {
                    for r in e.addable {
                        let w = ui.available_width();
                        let (rect, resp) = ui.allocate_exact_size(vec2(w, 28.0), if e.busy { Sense::hover() } else { Sense::click() });
                        let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), kit::HOVER_S);
                        ui.painter().rect_filled(rect, CornerRadius::same(kit::R_ROW), Color32::TRANSPARENT.lerp_to_gamma(p.row_hover, hover));
                        ui.painter().circle_filled(pos2(rect.left() + 14.0, rect.center().y), 5.0, r.color.map(t::rgb).unwrap_or(p.text_faint));
                        let name = crate::banner::truncate_galley(ui.painter(), &r.name, t::font(13.0), p.text, rect.width() - 34.0);
                        ui.painter().galley(pos2(rect.left() + 26.0, rect.center().y - name.size().y / 2.0), name, p.text);
                        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            click = Some(RoleClick::Add(r.id));
                        }
                    }
                });
            });
        }
        if let Some(err) = e.error {
            ui.add_space(2.0);
            ui.label(RichText::new(err).size(12.5).color(p.danger_text));
        }
    }
    click
}

/// Цвет «×» на цветной точке: тёмный на светлом, светлый на тёмном.
fn contrast_on(c: Color32) -> Color32 {
    let l = 0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32;
    if l > 150.0 { Color32::from_black_alpha(220) } else { Color32::WHITE }
}

/// Рамка карточки (фон, обводка, скругление).
pub fn frame() -> egui::Frame {
    let p = t::p();
    egui::Frame::new().fill(p.surface).stroke(Stroke::new(1.0, p.border)).corner_radius(CornerRadius::same(kit::R_CARD))
}

/// Поля внутри карточки под баннером.
pub fn body_frame() -> egui::Frame {
    egui::Frame::new().inner_margin(egui::Margin { left: 16, right: 16, top: 0, bottom: 14 })
}

/// Предпросмотр в настройках: та же карточка, без кнопок.
pub fn preview(ui: &mut Ui, people: &People, d: &CardData, about_text: Option<&str>) {
    frame().show(ui, |ui| {
        ui.set_width(CARD_W);
        head(ui, people, d);
        body_frame().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            identity(ui, d);
            about(ui, about_text);
        });
    });
}

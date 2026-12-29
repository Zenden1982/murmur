//! Вкладка «Роли» в настройках сервера: слева роли сверху вниз (@everyone внизу), справа — правка выбранной:
//! имя, цвет, «показывать отдельно», галочки прав по группам. Галочки, цвет и «отдельно» уходят на сервер сразу
//! (PATCH), имя — по Enter или потере фокуса. Модель обновят события сервера; до них показываем отправленное.

use std::collections::HashMap;
use std::time::{Duration, Instant};
use std::sync::mpsc as std_mpsc;

use eframe::egui::{self, Align, Align2, Color32, CornerRadius, Layout, RichText, Sense, Stroke, Ui, pos2, vec2};
use egui_phosphor::regular as ph;
use proto::{Role, UpdateRoleRequest, limits, perm};

use crate::api::Api;
use crate::kit::{self, ButtonKind};
use crate::model::Model;
use crate::theme as t;

/// Подсказка у недоступного: роль не ниже моей высшей.
pub const ABOVE: &str = "Выше вашей роли";
/// Подсказка у недоступного: этого права нет у меня самого.
pub const NO_PERM: &str = "У вас нет этого права";
/// Имя новой роли.
const NEW_ROLE: &str = "новая роль";
/// Сколько после последнего ответа PATCH показывать отправленное, если событие так и не пришло.
const SHADOW_TTL: Duration = Duration::from_secs(2);

pub struct PermInfo {
    pub bit: u32,
    pub name: &'static str,
    pub desc: &'static str,
}

const fn pi(bit: u32, name: &'static str, desc: &'static str) -> PermInfo {
    PermInfo { bit, name, desc }
}

/// Старые серверы отклоняют незнакомый бит и в ролях, и в правах канала.
pub fn visible_perms(list: &[PermInfo], supports_mentions: bool) -> impl Iterator<Item = &PermInfo> {
    list.iter().filter(move |p| supports_mentions || p.bit != perm::MENTION_EVERYONE)
}

/// Права текстовых каналов (и в окне настроек канала).
pub const TEXT: &[PermInfo] = &[
    pi(perm::READ_HISTORY, "Читать историю", "Видеть сообщения, отправленные раньше. Без этого права видны только новые, пока Murmur открыт."),
    pi(perm::SEND_MESSAGES, "Писать сообщения", "Отправлять сообщения, GIF из поиска и стикеры."),
    pi(perm::MENTION_EVERYONE, "Упоминать @все", "Будить всех упоминанием @все, @everyone и @here. Без права такое упоминание никого не уведомляет."),
    pi(perm::ATTACH_FILES, "Прикреплять файлы", "Свои картинки и файлы. GIF из поиска и стикеры — без этого права."),
    pi(perm::ADD_REACTIONS, "Добавлять реакции", "Ставить новые реакции. Чтобы нажать на уже стоящую, достаточно права „Читать историю“."),
    pi(perm::MANAGE_MESSAGES, "Удалять чужие сообщения", "Удалять сообщения других участников."),
];

/// Права голосовых каналов (и в окне настроек канала).
pub const VOICE: &[PermInfo] = &[
    pi(perm::CONNECT, "Подключаться", "Заходить в голосовые каналы."),
    pi(perm::SPEAK, "Говорить", "Включать микрофон в голосовом канале."),
    pi(perm::CAMERA, "Камера", "Включать камеру."),
    pi(perm::STREAM, "Демонстрация экрана", "Показывать экран или окно, вместе со звуком."),
];

/// Права по группам — порядок и тексты вкладки.
pub const GROUPS: [(&str, &[PermInfo]); 4] = [
    ("Общие", &[
        pi(perm::ADMINISTRATOR, "Администратор", "Все права, кроме удаления сервера и передачи владения. Давайте осторожно."),
        pi(perm::MANAGE_SERVER, "Управлять сервером", "Название, значок, баннер, описание и все приглашения сервера."),
        pi(perm::MANAGE_ROLES, "Управлять ролями", "Создавать и менять роли ниже своей, выдавать их участникам."),
        pi(perm::MANAGE_CHANNELS, "Управлять каналами", "Создавать, переименовывать, двигать и удалять каналы и категории."),
        pi(perm::INVITE, "Приглашать", "Создавать приглашения на сервер."),
        pi(perm::VIEW_CHANNEL, "Видеть каналы", "Видеть каналы и категории. Закрытые каналы это право не открывает."),
    ]),
    ("Участники", &[
        pi(perm::KICK, "Выгонять", "Убирать с сервера участников ниже по роли; вернуться можно по приглашению."),
        pi(perm::BAN, "Банить", "Убирать без права вернуться и снимать баны."),
        pi(perm::DISCONNECT, "Отключать от голоса", "Выкидывать из голосовых каналов участников ниже по роли."),
    ]),
    ("Текст", TEXT),
    ("Голос", VOICE),
];

/// Роли сверху вниз; @everyone — последней.
pub fn sorted_roles(roles: &[Role]) -> Vec<Role> {
    let mut v = roles.to_vec();
    v.sort_by_key(|r| (r.is_everyone, std::cmp::Reverse(r.position), r.id));
    v
}

/// Достигнут лимит ролей сервера (@everyone не считается — как на сервере).
pub fn roles_full(roles: &[Role]) -> bool {
    roles.iter().filter(|r| !r.is_everyone).count() >= limits::ROLES_MAX
}

/// Сколько людей с ролью (у @everyone — все участники).
pub fn members_with(model: &Model, server: i64, role: &Role) -> usize {
    let list = model.members.get(&server).map(Vec::as_slice).unwrap_or(&[]);
    if role.is_everyone {
        return list.len();
    }
    list.iter().filter(|m| m.role_ids.contains(&role.id)).count()
}

/// Порядок ролей сверху вниз (без @everyone) после сдвига роли на одну вверх/вниз; None — двигать некуда.
pub fn moved_order(sorted: &[Role], id: i64, up: bool) -> Option<Vec<i64>> {
    let mut ids: Vec<i64> = sorted.iter().filter(|r| !r.is_everyone).map(|r| r.id).collect();
    let i = ids.iter().position(|x| *x == id)?;
    let j = if up { i.checked_sub(1)? } else { i + 1 };
    if j >= ids.len() {
        return None;
    }
    ids.swap(i, j);
    Some(ids)
}

/// Сдвиг возможен, если и роль, и её сосед — ниже моей высшей (их можно править).
pub fn can_move(model: &Model, server: i64, sorted: &[Role], id: i64, up: bool) -> bool {
    let Some(order) = moved_order(sorted, id, up) else { return false };
    let i = order.iter().position(|x| *x == id).unwrap_or(0);
    let other = if up { order[i + 1] } else { order[i - 1] };
    model.can_edit_role(server, id) && model.can_edit_role(server, other)
}

/// Почему бит в роли не переключить (None — можно).
pub fn bit_block(model: &Model, server: i64, role: &Role, bit: u32) -> Option<&'static str> {
    if !model.can_edit_role(server, role.id) {
        Some(ABOVE)
    } else if !model.can_toggle_bit(server, bit) {
        Some(NO_PERM)
    } else {
        None
    }
}

/// Имя к отправке: без пробелов по краям, 1–ROLE_NAME_MAX символов и не то же самое.
pub fn committed_name(draft: &str, current: &str) -> Option<String> {
    let n = draft.trim();
    let len = n.chars().count();
    (len >= 1 && len <= limits::ROLE_NAME_MAX && n != current).then(|| n.to_string())
}

/// Держать ли «тень» роли после последнего ответа PATCH: пока модель не догнала её и не менялась
/// с первого кадра после ответа (base) — иначе чужая правка, пришедшая раньше нашего ответа, затёрлась бы нашей.
pub fn keep_shadow(shadow: &Role, model: &Role, base: &Role, age: Duration) -> bool {
    shadow != model && base == model && age < SHADOW_TTL
}

enum Ev {
    Created(Result<Role, String>),
    Updated(i64, Result<Role, String>),
    Done(Result<(), String>),
}

pub struct RolesTab {
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    tx: std_mpsc::Sender<Ev>,
    rx: std_mpsc::Receiver<Ev>,
    selected: Option<i64>,
    /// Черновик имени и (роль, имя), с которых он взят.
    name: String,
    name_from: Option<(i64, String)>,
    name_focus: bool,
    /// Отправленное, но ещё не пришедшее событием (роль → как показывать).
    shadow: HashMap<i64, Role>,
    /// Ждём ответов PATCH по роли.
    inflight: HashMap<i64, u32>,
    /// Роль в модели на первом кадре после последнего ответа и когда это было.
    settled: HashMap<i64, (Role, Instant)>,
    /// Ждём создания, удаления или порядка.
    busy: bool,
    error: Option<String>,
    /// Подтверждение удаления: (id, имя, сколько людей).
    confirm: Option<(i64, String, usize)>,
    /// Отладка: прокрутить правку один раз (MURMUR_ROLES_SCROLL).
    debug_scroll: Option<f32>,
}

impl RolesTab {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context) -> Self {
        let (tx, rx) = std_mpsc::channel();
        Self {
            rt,
            ctx,
            tx,
            rx,
            selected: None,
            name: String::new(),
            name_from: None,
            name_focus: false,
            shadow: HashMap::new(),
            inflight: HashMap::new(),
            settled: HashMap::new(),
            busy: false,
            error: None,
            confirm: None,
            debug_scroll: None,
        }
    }

    /// Новое открытие настроек: всё с нуля. Отладка (скриншоты): MURMUR_ROLES_SELECT=<id роли> — выбрать её,
    /// MURMUR_ROLES_SCROLL=<px> — прокрутить правку, MURMUR_ROLES_ERROR=<текст> — показать ошибку.
    pub fn reset(&mut self) {
        let (tx, rx) = std_mpsc::channel();
        (self.tx, self.rx) = (tx, rx);
        self.selected = None;
        self.name_from = None;
        self.name_focus = false;
        self.shadow.clear();
        self.inflight.clear();
        self.settled.clear();
        self.busy = false;
        self.error = None;
        self.confirm = None;
        #[cfg(debug_assertions)]
        {
            self.selected = std::env::var("MURMUR_ROLES_SELECT").ok().and_then(|v| v.parse().ok());
            self.debug_scroll = std::env::var("MURMUR_ROLES_SCROLL").ok().and_then(|v| v.parse().ok());
            self.error = std::env::var("MURMUR_ROLES_ERROR").ok();
        }
    }

    pub fn is_confirming(&self) -> bool {
        self.confirm.is_some()
    }

    fn spawn(&self, fut: impl std::future::Future<Output = Ev> + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let _ = tx.send(fut.await);
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Ev::Created(r) => {
                    self.busy = false;
                    match r {
                        Ok(role) => self.selected = Some(role.id),
                        Err(e) => self.error = Some(e),
                    }
                }
                Ev::Updated(rid, r) => {
                    let left = self.inflight.get(&rid).copied().unwrap_or(1).saturating_sub(1);
                    if left == 0 {
                        self.inflight.remove(&rid);
                    } else {
                        self.inflight.insert(rid, left);
                    }
                    match r {
                        // последний ответ — как есть на сервере; тень уйдёт, когда модель догонит
                        Ok(role) if left == 0 => {
                            self.shadow.insert(rid, role);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            self.shadow.remove(&rid);
                            self.name_from = None;
                            self.error = Some(e);
                        }
                    }
                }
                Ev::Done(r) => {
                    self.busy = false;
                    match r {
                        Ok(()) => self.confirm = None,
                        Err(e) => self.error = Some(e),
                    }
                }
            }
        }
    }

    /// Правка роли: показать сразу, отправить PATCH.
    fn patch(&mut self, api: &Api, server: i64, edited: Role, req: UpdateRoleRequest) {
        let rid = edited.id;
        self.error = None;
        self.shadow.insert(rid, edited);
        *self.inflight.entry(rid).or_default() += 1;
        let api = api.clone();
        self.spawn(async move { Ev::Updated(rid, api.update_role(server, rid, &req).await.map_err(|e| e.message)) });
    }

    pub fn show(&mut self, ui: &mut Ui, model: &Model, api: &Api, server: i64, supports_mentions: bool) {
        let Some(s) = model.server(server) else { return };
        // тень: пока ждём ответов — всегда; после последнего — до первого изменения модели (или SHADOW_TTL)
        let now = Instant::now();
        for id in self.shadow.keys().copied().collect::<Vec<_>>() {
            let Some(m) = s.roles.iter().find(|r| r.id == id) else {
                self.shadow.remove(&id);
                continue;
            };
            if self.inflight.contains_key(&id) {
                self.settled.remove(&id);
                continue;
            }
            let (base, at) = self.settled.entry(id).or_insert_with(|| (m.clone(), now));
            if keep_shadow(&self.shadow[&id], m, base, now - *at) {
                ui.ctx().request_repaint_after(SHADOW_TTL);
            } else {
                self.shadow.remove(&id);
            }
        }
        self.settled.retain(|id, _| self.shadow.contains_key(id));
        let shown: Vec<Role> = s.roles.iter().map(|r| self.shadow.get(&r.id).cloned().unwrap_or_else(|| r.clone())).collect();
        let sorted = sorted_roles(&shown);
        if !self.selected.is_some_and(|id| sorted.iter().any(|r| r.id == id)) {
            self.selected = sorted.first().map(|r| r.id);
        }
        let Some(role) = sorted.iter().find(|r| Some(r.id) == self.selected).cloned() else { return };
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(210.0);
                self.list(ui, model, api, server, &sorted);
            });
            ui.add_space(12.0);
            let (sep, _) = ui.allocate_exact_size(vec2(1.0, 460.0), Sense::hover());
            ui.painter().vline(sep.center().x, sep.y_range(), Stroke::new(1.0, t::p().border));
            ui.add_space(14.0);
            ui.vertical(|ui| {
                let mut area = egui::ScrollArea::vertical().id_salt("roles-edit").max_height(460.0).auto_shrink([false, true]);
                if let Some(px) = self.debug_scroll.take() {
                    area = area.vertical_scroll_offset(px);
                }
                area.show(ui, |ui| {
                    self.editor(ui, model, api, server, &role, supports_mentions);
                });
            });
        });
        // ошибка — под обеими колонками, вне прокрутки (видна при любой прокрутке правки)
        if let Some(e) = &self.error
            && self.confirm.is_none()
        {
            ui.add_space(8.0);
            ui.label(RichText::new(format!("{}  {e}", ph::WARNING_CIRCLE)).size(13.0).color(t::p().danger_text));
        }
        self.ui_confirm(ui.ctx(), api, server);
    }

    /// Левая колонка: роли, ↑↓ у выбранной/наведённой, «Создать роль».
    fn list(&mut self, ui: &mut Ui, model: &Model, api: &Api, server: i64, sorted: &[Role]) {
        let p = t::p();
        let mut move_to: Option<Vec<i64>> = None;
        egui::ScrollArea::vertical().id_salt("roles-list").max_height(404.0).auto_shrink([false, true]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for r in sorted {
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(w, 36.0), Sense::click());
                let active = Some(r.id) == self.selected;
                let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), kit::HOVER_S);
                let bg = if active { p.row_active } else { Color32::TRANSPARENT.lerp_to_gamma(p.row_hover, hover) };
                ui.painter().rect_filled(rect, CornerRadius::same(kit::R_ROW), bg);
                let dot = pos2(rect.left() + 16.0, rect.center().y);
                match r.color {
                    Some(c) => {
                        ui.painter().circle_filled(dot, 5.5, t::rgb(c));
                    }
                    None => {
                        ui.painter().circle_stroke(dot, 4.5, Stroke::new(1.5, p.text_faint));
                    }
                }
                let fg = if active { p.text } else { p.text_muted.lerp_to_gamma(p.text, hover) };
                let font = if active { t::bold(14.5) } else { t::semibold(14.5) };
                let movable = !r.is_everyone && model.can_edit_role(server, r.id);
                // наведение — по прямоугольнику строки: над стрелкой hovered() у строки уже false
                let arrows = movable && (active || ui.rect_contains_pointer(rect));
                let right_w = if arrows { 60.0 } else { 40.0 };
                crate::banner::paint_truncated(ui.painter(), pos2(rect.left() + 30.0, rect.center().y), Align2::LEFT_CENTER, &r.name, font, fg, rect.width() - 30.0 - right_w);
                if arrows {
                    for (i, up) in [(0, false), (1, true)] {
                        let c = pos2(rect.right() - 16.0 - 26.0 * i as f32, rect.center().y);
                        let ok = can_move(model, server, sorted, r.id, up) && !self.busy;
                        let br = egui::Rect::from_center_size(c, vec2(24.0, 24.0));
                        let b = ui.interact(br, resp.id.with(("move", up)), if ok { Sense::click() } else { Sense::hover() });
                        if ok && b.hovered() {
                            ui.painter().rect_filled(br, CornerRadius::same(6), p.border);
                        }
                        let icon = if up { ph::CARET_UP } else { ph::CARET_DOWN };
                        ui.painter().text(c, Align2::CENTER_CENTER, icon, t::font(15.0), if ok { p.text } else { p.text_faint });
                        let tip = if up { "Выше" } else { "Ниже" };
                        if b.on_hover_text(tip).clicked() {
                            move_to = moved_order(sorted, r.id, up);
                        }
                    }
                } else {
                    let n = members_with(model, server, r);
                    ui.painter().text(pos2(rect.right() - 12.0, rect.center().y), Align2::RIGHT_CENTER, format!("{n} {}", ph::USER), t::semibold(12.5), p.text_faint);
                }
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !active {
                    // несохранённое имя прежней роли — отправить до смены выбора
                    if let Some(cur) = sorted.iter().find(|x| Some(x.id) == self.selected) {
                        self.commit_name(model, api, server, cur);
                    }
                    self.selected = Some(r.id);
                    self.error = None;
                }
            }
        });
        if let Some(order) = move_to {
            self.busy = true;
            self.error = None;
            let api = api.clone();
            self.spawn(async move { Ev::Done(api.reorder_roles(server, order).await.map(|_| ()).map_err(|e| e.message)) });
        }
        ui.add_space(8.0);
        let full = roles_full(&sorted);
        let can_create = model.has_perm(server, perm::MANAGE_ROLES) && !full && !self.busy;
        let r = kit::button_ex(ui, ButtonKind::Secondary, "Создать роль", Some(ph::PLUS), can_create);
        if full {
            r.on_disabled_hover_text(format!("Не больше {} ролей", limits::ROLES_MAX));
        } else if r.clicked() {
            self.busy = true;
            self.error = None;
            let api = api.clone();
            self.spawn(async move { Ev::Created(api.create_role(server, NEW_ROLE).await.map_err(|e| e.message)) });
        }
    }

    /// Отправить черновик имени роли, если он её и годится; true — отправлен.
    fn commit_name(&mut self, model: &Model, api: &Api, server: i64, role: &Role) -> bool {
        if role.is_everyone || !model.can_edit_role(server, role.id) || self.name_from.as_ref().map(|(id, _)| *id) != Some(role.id) {
            return false;
        }
        let Some(name) = committed_name(&self.name, &role.name) else { return false };
        let mut e = role.clone();
        e.name = name.clone();
        self.name_from = Some((role.id, name.clone()));
        self.patch(api, server, e, UpdateRoleRequest { name: Some(name), ..Default::default() });
        true
    }

    /// Правая колонка: правка выбранной роли.
    fn editor(&mut self, ui: &mut Ui, model: &Model, api: &Api, server: i64, role: &Role, supports_mentions: bool) {
        let p = t::p();
        let editable = model.can_edit_role(server, role.id);
        let w = ui.available_width();
        if !editable {
            ui.label(RichText::new(format!("{}  {ABOVE} — изменить её нельзя.", ph::LOCK_SIMPLE)).size(13.0).color(p.text_muted));
            ui.add_space(10.0);
        }
        if role.is_everyone {
            ui.label(RichText::new("@everyone").font(t::xbold(18.0)).color(p.text));
            ui.label(RichText::new("Права, которые есть у всех участников сервера. Остальные роли только добавляют к ним.").size(12.5).color(p.text_muted));
        } else {
            // имя: черновик берётся из роли, пока поле не в фокусе
            let from = Some((role.id, role.name.clone()));
            if self.name_from != from && (!self.name_focus || self.name_from.as_ref().is_none_or(|(id, _)| *id != role.id)) {
                self.name = role.name.clone();
                self.name_from = from;
            }
            label(ui, "Название роли");
            let resp = ui.add_enabled(editable, kit::text_field(&mut self.name, w.min(360.0)).char_limit(limits::ROLE_NAME_MAX));
            self.name_focus = resp.has_focus();
            if resp.lost_focus() && !self.commit_name(model, api, server, role) {
                self.name = role.name.clone();
            }
            ui.add_space(14.0);
            label(ui, "Цвет");
            ui.add_enabled_ui(editable, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let mut pick: Option<Option<u32>> = None;
                    for value in std::iter::once(None).chain(t::ROLE_COLORS.iter().copied().map(Some)) {
                        let (rect, resp) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                        let c = rect.center();
                        match value {
                            Some(v) => {
                                ui.painter().circle_filled(c, 12.0, t::rgb(v));
                            }
                            None => {
                                ui.painter().circle_stroke(c, 11.0, Stroke::new(1.5, p.border_strong));
                                ui.painter().text(c, Align2::CENTER_CENTER, ph::PROHIBIT, t::font(15.0), p.text_faint);
                            }
                        }
                        if role.color == value {
                            ui.painter().circle_stroke(c, 14.5, Stroke::new(2.0, p.text));
                        }
                        let tip = match value {
                            Some(v) => format!("#{v:06X}"),
                            None => "Без цвета".into(),
                        };
                        if resp.on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && role.color != value {
                            pick = Some(value);
                        }
                    }
                    if let Some(color) = pick {
                        let mut e = role.clone();
                        e.color = color;
                        self.patch(api, server, e, UpdateRoleRequest { color: Some(color), ..Default::default() });
                    }
                });
            });
            ui.label(RichText::new("Цвет имени в чате и в списке участников — у высшей роли с цветом.").size(12.0).color(p.text_muted));
            ui.add_space(14.0);
            let mut hoist = role.hoist;
            if toggle_row(ui, w, "Показывать отдельно в списке участников", "Участники с этой ролью — своей группой над «В сети».", None, editable, &mut hoist) {
                let mut e = role.clone();
                e.hoist = hoist;
                self.patch(api, server, e, UpdateRoleRequest { hoist: Some(hoist), ..Default::default() });
            }
        }
        for (group, list) in GROUPS.iter() {
            ui.add_space(16.0);
            ui.label(RichText::new(group.to_uppercase()).font(t::bold(12.0)).color(p.text_faint));
            ui.add_space(2.0);
            for info in visible_perms(list, supports_mentions) {
                let block = bit_block(model, server, role, info.bit);
                // у роли, которую не изменить, причина одна — сверху; у строк — только подсказка
                let note = block.filter(|_| editable);
                let mut on = perm::has(role.permissions, info.bit);
                if toggle_row(ui, w, info.name, info.desc, note, block.is_none(), &mut on) {
                    let mut e = role.clone();
                    e.permissions = if on { role.permissions | info.bit } else { role.permissions & !info.bit };
                    let req = UpdateRoleRequest { permissions: Some(e.permissions), ..Default::default() };
                    self.patch(api, server, e, req);
                }
            }
        }
        if !role.is_everyone && editable {
            ui.add_space(20.0);
            if kit::button_ex(ui, ButtonKind::Danger, "Удалить роль", Some(egui_phosphor::fill::TRASH), !self.busy).clicked() {
                self.error = None;
                self.confirm = Some((role.id, role.name.clone(), members_with(model, server, role)));
            }
        }
    }

    fn ui_confirm(&mut self, ctx: &egui::Context, api: &Api, server: i64) {
        let Some((rid, name, count)) = self.confirm.clone() else { return };
        let mut go = false;
        let mut cancel = false;
        let (busy, error) = (self.busy, self.error.clone());
        let res = kit::modal(ctx, "role-delete", "Удалить роль", 400.0, |ui| {
            let who = if count > 0 { format!(" Её снимут с {}.", t::plural(count, "участника", "участников", "участников")) } else { String::new() };
            ui.label(RichText::new(format!("Удалить роль «{name}»?{who}")).size(14.0));
            if let Some(e) = &error {
                ui.add_space(8.0);
                ui.label(RichText::new(e).size(13.0).color(t::p().danger_text));
            }
            ui.add_space(18.0);
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                go = kit::button_ex(ui, ButtonKind::Danger, if busy { "Подождите…" } else { "Удалить" }, None, !busy).clicked();
                cancel = kit::button(ui, ButtonKind::Ghost, "Отмена", None).clicked();
            });
        });
        if go {
            self.busy = true;
            self.error = None;
            let api = api.clone();
            self.spawn(async move { Ev::Done(api.delete_role(server, rid).await.map_err(|e| e.message)) });
        }
        if res == kit::ModalResult::Closed || cancel {
            self.confirm = None;
            self.error = None;
        }
    }
}

fn label(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(t::semibold(13.0)).color(t::p().text_muted));
}

/// Строка «название + описание — переключатель справа»; note — причина недоступности (видна под описанием).
/// Возвращает true, если переключили.
pub fn toggle_row(ui: &mut Ui, w: f32, name: &str, desc: &str, note: Option<&str>, enabled: bool, on: &mut bool) -> bool {
    let p = t::p();
    let mut changed = false;
    let resp = ui
        .add_enabled_ui(enabled, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(w - 64.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(name).font(t::semibold(14.5)).color(p.text));
                    ui.add(egui::Label::new(RichText::new(desc).size(12.5).color(p.text_muted)).wrap());
                    if let Some(n) = note {
                        ui.label(RichText::new(format!("{}  {n}", ph::LOCK_SIMPLE)).size(12.0).color(p.text_faint));
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(4.0);
                    changed = kit::switch(ui, on).changed();
                });
            });
        })
        .response;
    if !enabled {
        resp.on_disabled_hover_text(note.unwrap_or(ABOVE));
    }
    ui.add_space(6.0);
    changed && enabled
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{Member, PublicUser, Server};

    fn roles() -> Vec<Role> {
        vec![
            Role { id: 8, name: "@everyone".into(), position: 0, permissions: perm::EVERYONE_DEFAULT, is_everyone: true, ..Default::default() },
            Role { id: 11, name: "Админ".into(), position: 3, permissions: perm::ALL & !perm::ADMINISTRATOR, ..Default::default() },
            Role { id: 12, name: "Модератор".into(), position: 2, permissions: perm::KICK | perm::MANAGE_ROLES, ..Default::default() },
            Role { id: 13, name: "Гость".into(), position: 1, permissions: 0, ..Default::default() },
            Role { id: 14, name: "Лаборант".into(), position: 4, permissions: 0, color: Some(0x8B5CF6), ..Default::default() },
        ]
    }

    /// Я (5) — с ролями my_roles; владелец — 9.
    fn model(my_roles: &[i64]) -> Model {
        let mut m = Model::with_me(5);
        m.set_servers(vec![Server { id: 1, name: "s".into(), owner_id: 9, roles: roles(), my_role_ids: my_roles.to_vec(), ..Default::default() }]);
        let u = |id: i64| PublicUser { id, name: format!("u{id}"), display_name: None, avatar: None };
        m.set_members(1, vec![
            Member { user: u(5), role_id: 0, role_ids: my_roles.to_vec(), online: false, activity: None },
            Member { user: u(6), role_id: 11, role_ids: vec![11, 13], online: false, activity: None },
            Member { user: u(7), role_id: 13, role_ids: vec![13], online: false, activity: None },
            Member { user: u(9), role_id: 8, role_ids: vec![], online: false, activity: None },
        ]);
        m
    }

    fn ids(v: &[Role]) -> Vec<i64> {
        v.iter().map(|r| r.id).collect()
    }

    #[test]
    fn groups_cover_every_bit_once() {
        let bits: Vec<u32> = GROUPS.iter().flat_map(|(_, g)| g.iter().map(|p| p.bit)).collect();
        assert_eq!(bits.len(), 19);
        assert_eq!(bits.iter().fold(0, |a, b| a | b), perm::ALL);
        assert_eq!(GROUPS.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec!["Общие", "Участники", "Текст", "Голос"]);
    }

    #[test]
    fn old_servers_hide_only_mention_everyone() {
        let mask = |supported| GROUPS.iter().flat_map(|(_, g)| visible_perms(g, supported)).fold(0, |a, p| a | p.bit);
        assert_eq!(mask(true), perm::ALL);
        assert_eq!(mask(false), perm::ALL & !perm::MENTION_EVERYONE);
    }

    #[test]
    fn sorted_top_down_everyone_last() {
        assert_eq!(ids(&sorted_roles(&roles())), vec![14, 11, 12, 13, 8]);
    }

    #[test]
    fn member_counts() {
        let m = model(&[12]);
        let r = roles();
        let count = |id: i64| members_with(&m, 1, r.iter().find(|x| x.id == id).unwrap());
        assert_eq!(count(13), 2);
        assert_eq!(count(12), 1);
        assert_eq!(count(8), 4, "у @everyone — все");
    }

    #[test]
    fn move_swaps_neighbours() {
        let s = sorted_roles(&roles());
        assert_eq!(moved_order(&s, 12, true), Some(vec![14, 12, 11, 13]));
        assert_eq!(moved_order(&s, 12, false), Some(vec![14, 11, 13, 12]));
        assert_eq!(moved_order(&s, 14, true), None, "выше некуда");
        assert_eq!(moved_order(&s, 13, false), None, "ниже @everyone нельзя");
        assert_eq!(moved_order(&s, 8, true), None, "@everyone не двигается");
    }

    #[test]
    fn move_only_below_me() {
        let m = model(&[11]); // админ, позиция 3
        let s = sorted_roles(&m.server(1).unwrap().roles);
        assert!(can_move(&m, 1, &s, 13, true), "гость выше модератора — оба ниже меня");
        assert!(!can_move(&m, 1, &s, 12, true), "над модератором — моя роль");
        assert!(!can_move(&m, 1, &s, 11, false), "свою роль не двигаю");
        assert!(!can_move(&m, 1, &s, 13, false));
        let owner = { let mut o = model(&[]); o.me = Some(9); o };
        assert!(can_move(&owner, 1, &s, 14, false), "владельцу можно всё");
    }

    #[test]
    fn bits_blocked_by_hierarchy_and_own_perms() {
        let m = model(&[12]); // модератор: KICK | MANAGE_ROLES + @everyone
        let r = roles();
        let guest = r.iter().find(|x| x.id == 13).unwrap();
        let admin = r.iter().find(|x| x.id == 11).unwrap();
        assert_eq!(bit_block(&m, 1, guest, perm::KICK), None);
        assert_eq!(bit_block(&m, 1, guest, perm::SEND_MESSAGES), None, "есть через @everyone");
        assert_eq!(bit_block(&m, 1, guest, perm::BAN), Some(NO_PERM));
        assert_eq!(bit_block(&m, 1, admin, perm::KICK), Some(ABOVE));
        let owner = { let mut o = model(&[]); o.me = Some(9); o };
        assert_eq!(bit_block(&owner, 1, admin, perm::ADMINISTRATOR), None);
    }

    #[test]
    fn shadow_lives_until_model_moves() {
        let r = roles();
        let base = r[2].clone();
        let mine = Role { permissions: base.permissions | perm::BAN, ..base.clone() };
        let theirs = Role { permissions: base.permissions | perm::INVITE, ..base.clone() };
        let ms = Duration::from_millis;
        assert!(keep_shadow(&mine, &base, &base, ms(100)), "событие ещё не пришло — держим своё");
        assert!(!keep_shadow(&mine, &mine, &base, ms(100)), "модель догнала");
        assert!(!keep_shadow(&mine, &theirs, &base, ms(100)), "модель сменилась (чужая правка) — не перетираем");
        assert!(!keep_shadow(&mine, &base, &base, SHADOW_TTL), "событие не пришло — не вечно");
    }

    #[test]
    fn name_commit_rules() {
        assert_eq!(committed_name("  Новая  ", "старая"), Some("Новая".into()));
        assert_eq!(committed_name("старая", "старая"), None);
        assert_eq!(committed_name("   ", "старая"), None);
        assert_eq!(committed_name(&"я".repeat(33), "старая"), None);
        assert_eq!(committed_name(&"я".repeat(32), "старая"), Some("я".repeat(32)));
    }

    #[test]
    fn roles_limit_ignores_everyone() {
        let role = |id: i64| Role { id, position: id as i32, ..Default::default() };
        let mut rs: Vec<Role> = (1..limits::ROLES_MAX as i64).map(role).collect();
        rs.push(Role { id: 0, is_everyone: true, ..Default::default() });
        assert!(!roles_full(&rs), "{} своих + @everyone — можно ещё одну", limits::ROLES_MAX - 1);
        rs.push(role(limits::ROLES_MAX as i64));
        assert!(roles_full(&rs));
    }
}

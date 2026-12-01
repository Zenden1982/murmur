//! Список участников сервера справа (232 px) и карточка профиля (поповер ~300 px).
//! Группы: в сети — по hoist-ролям («АДМИН — 1», по высшей такой роли человека), остальные — «В СЕТИ — N»;
//! все не в сети — «НЕ В СЕТИ — N». Ник — цветом высшей роли с цветом.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, CornerRadius, Id, Pos2, RichText, Sense, Stroke, Ui, pos2, vec2};
use egui_phosphor::regular as ph;
use proto::{Channel, Member, UserProfile};

use crate::api::Api;
use crate::kit::{self, ButtonKind};
use crate::model::Model;
use crate::people::People;
use crate::theme as t;

/// Ширина списка участников.
pub const WIDTH: f32 = 232.0;
const CARD_W: f32 = 300.0;

/// Группа списка: заголовок и люди; цвет — у группы роли (цвет роли), иначе нет.
pub struct Group {
    pub title: String,
    pub color: Option<Color32>,
    pub members: Vec<Member>,
    pub dim: bool,
}

/// Кого показывать в списке справа: всех, только видящих открытый канал, или пока никого.
#[derive(Default, Debug)]
pub enum ViewersState {
    /// Без фильтра: нет открытого канала сервера или старый бэкенд.
    #[default]
    All,
    /// Список видящих ещё не пришёл (или канал уже не виден) — никого не показываем.
    Loading,
    Ready(HashSet<i64>),
    Failed(String),
}

impl ViewersState {
    fn shows(&self, user: i64) -> bool {
        match self {
            Self::All => true,
            Self::Ready(set) => set.contains(&user),
            Self::Loading | Self::Failed(_) => false,
        }
    }
}

/// Группы участников сервера: в сети / не в сети (по имени); только те, кого пускает `viewers`.
pub fn groups(model: &Model, people: &People, server: i64, viewers: &ViewersState) -> Vec<Group> {
    group_members(model, server, viewers, |m| people.resolve(m.user.clone()).shown_name().to_lowercase())
}

fn group_members(model: &Model, server: i64, viewers: &ViewersState, name: impl Fn(&Member) -> String) -> Vec<Group> {
    // фильтр до копирования: счётчики и группы ниже считаются уже по отфильтрованным
    let list: Vec<Member> = model.members.get(&server).map(|l| l.iter().filter(|m| viewers.shows(m.user.id)).cloned().collect()).unwrap_or_default();
    let me = model.me;
    let (mut on, mut off): (Vec<Member>, Vec<Member>) = list.into_iter().partition(|m| m.online || Some(m.user.id) == me);
    on.sort_by_key(&name);
    off.sort_by_key(&name);
    let mut out = Vec::new();
    // В сети — сначала по высшей hoist-роли человека (группы по позиции роли), остальные — «В сети».
    let mut hoisted: Vec<&proto::Role> = model.server(server).map(|s| s.roles.iter().filter(|r| r.hoist && !r.is_everyone).collect()).unwrap_or_default();
    hoisted.sort_by_key(|r| std::cmp::Reverse(r.position));
    let top_hoist = |m: &Member| model.member_roles(server, m.user.id).into_iter().find(|r| r.hoist).map(|r| r.id);
    for role in hoisted {
        let (inside, rest): (Vec<Member>, Vec<Member>) = on.into_iter().partition(|m| top_hoist(m) == Some(role.id));
        on = rest;
        if !inside.is_empty() {
            let color = role.color.map(t::rgb);
            out.push(Group { title: format!("{} — {}", role.name.to_uppercase(), inside.len()), color, members: inside, dim: false });
        }
    }
    if !on.is_empty() {
        out.push(Group { title: format!("В СЕТИ — {}", on.len()), color: None, members: on, dim: false });
    }
    if !off.is_empty() {
        out.push(Group { title: format!("НЕ В СЕТИ — {}", off.len()), color: None, members: off, dim: true });
    }
    out
}

/// Обновление списка видящих объединяет частые события: смена одной роли шлёт их пачкой.
const VIEWERS_DEBOUNCE: Duration = Duration::from_millis(250);

/// Срок запроса после события: первый повод ставит срок, следующие его не сдвигают.
fn viewers_deadline(pending: Option<Instant>, now: Instant) -> Instant {
    pending.unwrap_or(now + VIEWERS_DEBOUNCE)
}

/// Канал, по которому фильтруется список: (канал, сервер). Старый бэкенд (нет `my_perms`) — без фильтра.
fn viewers_key(ch: Option<&Channel>, supports_access: bool) -> Option<(i64, i64)> {
    ch.filter(|_| supports_access).map(|c| (c.id, c.server_id))
}

/// Чем кончился запрос видящих.
enum ViewersOutcome {
    Ok(Vec<i64>),
    /// 404: канал уже не виден — раскладка скоро уберёт его, повторять нечего.
    Hidden,
    Failed(String),
}

/// Состояние запросов видящих канал; без egui, чтобы проверять тестами.
#[derive(Default)]
struct Viewers {
    key: Option<(i64, i64)>,
    state: ViewersState,
    /// Номер последнего запроса или смены канала: ответ с другим номером устарел.
    req: u64,
    in_flight: bool,
    /// Срок следующего запроса.
    pending: Option<Instant>,
}

impl Viewers {
    fn set_key(&mut self, key: Option<(i64, i64)>, now: Instant) {
        if key == self.key {
            return;
        }
        self.key = key;
        self.req += 1;
        self.in_flight = false;
        self.state = if key.is_some() { ViewersState::Loading } else { ViewersState::All };
        self.pending = key.map(|_| now); // смена канала — сразу, без задержки
    }

    /// Событие, после которого список мог измениться.
    fn dirty(&mut self, server: i64, now: Instant) {
        if self.key.is_some_and(|(_, s)| s == server) {
            self.pending = Some(viewers_deadline(self.pending, now));
        }
    }

    fn dirty_any(&mut self, now: Instant) {
        if self.key.is_some() {
            self.pending = Some(viewers_deadline(self.pending, now));
        }
    }

    fn retry(&mut self, now: Instant) {
        if self.key.is_some() {
            self.state = ViewersState::Loading;
            self.pending = Some(now);
        }
    }

    /// Пора слать запрос? Один за раз; событие во время запроса — ещё один после ответа.
    fn due(&mut self, now: Instant) -> Option<(u64, i64)> {
        let (channel, _) = self.key?;
        if self.in_flight || self.pending.is_none_or(|t| t > now) {
            return None;
        }
        self.pending = None;
        self.in_flight = true;
        self.req += 1;
        Some((self.req, channel))
    }

    /// Через сколько проснуться, чтобы отправить отложенный запрос.
    fn wait(&self, now: Instant) -> Option<Duration> {
        if self.in_flight {
            return None;
        }
        self.pending.map(|t| t.saturating_duration_since(now))
    }

    fn finish(&mut self, req: u64, out: ViewersOutcome) {
        if req != self.req || self.key.is_none() {
            return;
        }
        self.in_flight = false;
        self.state = match out {
            ViewersOutcome::Ok(ids) => ViewersState::Ready(ids.into_iter().collect()),
            ViewersOutcome::Hidden => ViewersState::Loading,
            ViewersOutcome::Failed(e) => ViewersState::Failed(e),
        };
    }

    /// Смена аккаунта: всё забыть, запоздалые ответы отбросятся по номеру.
    fn reset(&mut self) {
        self.req += 1;
        *self = Self { req: self.req, ..Self::default() };
    }
}

/// Что нажали в карточке профиля.
pub enum Act {
    Join(Channel),
    Message(i64),
    AddFriend(String),
}

enum Ev {
    Profile(i64, Result<UserProfile, String>),
    /// Ответ на выдачу/снятие роли из карточки.
    Roles(i64, Result<Member, String>),
    /// Ответ «кто видит канал»: номер запроса и итог.
    Viewers(u64, ViewersOutcome),
}

/// Открытая карточка: чей профиль, где, с какого сервера открыта (роль и баннер).
struct Card {
    user: i64,
    pos: Pos2,
    server: Option<i64>,
    opened: std::time::Instant,
    /// Открыт список «+» (выдать роль).
    roles_list: bool,
    roles_busy: bool,
    roles_error: Option<String>,
}

pub struct Members {
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    api: Api,
    tx: std_mpsc::Sender<Ev>,
    rx: std_mpsc::Receiver<Ev>,
    profiles: HashMap<i64, Result<UserProfile, String>>,
    card: Option<Card>,
    viewers: Viewers,
}

impl Members {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context, api: Api) -> Self {
        let (tx, rx) = std_mpsc::channel();
        Self { rt, ctx, api, tx, rx, profiles: HashMap::new(), card: None, viewers: Viewers::default() }
    }

    pub fn set_api(&mut self, api: Api) {
        self.api = api;
        let (tx, rx) = std_mpsc::channel();
        self.tx = tx;
        self.rx = rx;
        self.profiles.clear();
        self.card = None;
        self.viewers.reset();
    }

    /// Канал, по которому фильтруется список справа (зовётся каждый кадр, пока панель видна); `None` — все участники.
    /// Заодно отправляет отложенный запрос и просит перерисовку к его сроку.
    pub fn set_channel(&mut self, ch: Option<&Channel>, supports_access: bool) {
        let now = Instant::now();
        self.viewers.set_key(viewers_key(ch, supports_access), now);
        if let Some((req, channel)) = self.viewers.due(now) {
            let (api, tx, ctx) = (self.api.clone(), self.tx.clone(), self.ctx.clone());
            self.rt.spawn(async move {
                let out = match api.viewers(channel).await {
                    Ok(ids) => ViewersOutcome::Ok(ids),
                    Err(e) if e.code == "not_found" => ViewersOutcome::Hidden,
                    Err(e) => ViewersOutcome::Failed(e.message),
                };
                let _ = tx.send(Ev::Viewers(req, out));
                ctx.request_repaint();
            });
        } else if let Some(left) = self.viewers.wait(now) {
            self.ctx.request_repaint_after(left);
        }
    }

    /// Сменилась раскладка, роли или состав сервера: перечитать видящих (события объединяются).
    pub fn viewers_dirty(&mut self, server: i64) {
        self.viewers.dirty(server, Instant::now());
    }

    /// Поток событий (пере)открылся — мог пропасть любой из поводов.
    pub fn viewers_dirty_any(&mut self) {
        self.viewers.dirty_any(Instant::now());
    }

    pub fn poll(&mut self, model: &mut Model) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Ev::Viewers(req, out) => self.viewers.finish(req, out),
                Ev::Profile(id, res) => {
                    self.profiles.insert(id, res);
                }
                Ev::Roles(server, res) => {
                    let card = self.card.as_mut().filter(|c| c.server == Some(server));
                    match res {
                        Ok(member) => {
                            if let Some(c) = card
                                && c.user == member.user.id
                            {
                                c.roles_busy = false;
                                c.roles_error = None;
                            }
                            model.apply(&proto::ServerEvent::MemberUpserted { server_id: server, member });
                        }
                        Err(e) => {
                            if let Some(c) = card {
                                c.roles_busy = false;
                                c.roles_error = Some(e);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Выдать/снять роль из карточки: шлём весь новый список ролей человека.
    fn set_roles(&mut self, server: i64, user: i64, role_ids: Vec<i64>) {
        if let Some(c) = self.card.as_mut() {
            c.roles_busy = true;
            c.roles_error = None;
            c.roles_list = false;
        }
        let (api, tx, ctx) = (self.api.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let res = api.set_member_roles(server, user, role_ids).await.map_err(|e| e.message);
            let _ = tx.send(Ev::Roles(server, res));
            ctx.request_repaint();
        });
    }

    /// Профиль изменился (событие) — при следующем открытии перечитать.
    pub fn forget(&mut self, id: i64) {
        self.profiles.remove(&id);
    }

    pub fn card_open(&self) -> bool {
        self.card.is_some()
    }

    /// Открыть карточку профиля у точки.
    pub fn open_card(&mut self, user: i64, pos: Pos2, server: Option<i64>) {
        // MURMUR_CARD_ROLES_LIST=1 — сразу открыть список «+» (проверка вида)
        let roles_list = cfg!(debug_assertions) && std::env::var("MURMUR_CARD_ROLES_LIST").is_ok();
        self.card = Some(Card { user, pos, server, opened: std::time::Instant::now(), roles_list, roles_busy: false, roles_error: None });
        let (api, tx, ctx) = (self.api.clone(), self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let res = api.user_profile(user).await.map_err(|e| e.message);
            let _ = tx.send(Ev::Profile(user, res));
            ctx.request_repaint();
        });
    }

    /// Список участников справа. Клик по человеку — карточка профиля.
    pub fn panel(&mut self, ui: &mut Ui, model: &Model, people: &People, server: i64, speaking: &[i64]) {
        let p = t::p();
        ui.add_space(12.0);
        // состояние на время рисования забираем, чтобы клик по человеку мог менять `self`
        let state = std::mem::take(&mut self.viewers.state);
        let groups = groups(model, people, server, &state);
        let mut retry = false;
        match &state {
            ViewersState::Loading => {
                ui.add_space(8.0);
                ui.vertical_centered(|ui| kit::spinner(ui, 18.0));
            }
            ViewersState::Failed(e) => {
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        ui.set_max_width(WIDTH - 28.0);
                        ui.label(RichText::new(format!("Не удалось загрузить список: {e}")).size(12.5).color(p.danger_text));
                        ui.add_space(4.0);
                        retry = kit::button(ui, ButtonKind::Secondary, "Повторить", None).clicked();
                    });
                });
            }
            ViewersState::All | ViewersState::Ready(_) => {}
        }
        self.viewers.state = state;
        if retry {
            self.viewers.retry(Instant::now());
            self.ctx.request_repaint();
        }
        for g in groups {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(RichText::new(&g.title).font(t::bold(12.0)).color(p.text_muted));
            });
            ui.add_space(2.0);
            for m in &g.members {
                let u = people.resolve(m.user.clone());
                let w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(w, 46.0), Sense::click());
                let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), kit::HOVER_S);
                ui.painter().rect_filled(rect, CornerRadius::same(kit::R_ROW), Color32::TRANSPARENT.lerp_to_gamma(p.row_hover, hover));
                let online = m.online || Some(m.user.id) == model.me;
                let av = pos2(rect.left() + 24.0, rect.center().y);
                let glow = if speaking.contains(&u.id) { 0.6 } else { 0.0 };
                people.paint(ui.painter(), av, 16.0, &u, glow, g.dim);
                crate::friends::status_dot(ui.painter(), av + vec2(11.5, 11.5), online, p.surface);
                let x = rect.left() + 48.0;
                let max_w = rect.right() - x - 6.0;
                let name_c = match model.name_color(server, u.id).or(g.color) {
                    Some(c) if g.dim => c.gamma_multiply(0.6),
                    Some(c) => c,
                    None if g.dim => p.text_muted,
                    None => p.text,
                };
                let name = crate::banner::truncate_galley(ui.painter(), u.shown_name(), t::semibold(14.0), name_c, max_w);
                let voice = if online { model.voice_of(u.id) } else { None };
                let sub = sub_line(voice.map(|(_, c)| c), m.activity.as_ref(), online);
                let (top, sub_y) = if sub.is_some() { (rect.center().y - 17.0, rect.center().y + 9.0) } else { (rect.center().y - name.size().y / 2.0, 0.0) };
                ui.painter().galley(pos2(x, top), name, name_c);
                if let Some((kind, text)) = sub {
                    let tx = match kind {
                        Sub::Voice => {
                            kit::wave(ui.painter(), pos2(x, sub_y), 16.0, if speaking.contains(&u.id) { 3.0 } else { 1.4 }, ui.input(|i| i.time) as f32 * 14.0, p.speaking, kit::WaveStyle::Solid);
                            x + 20.0
                        }
                        Sub::Game => {
                            ui.painter().text(pos2(x, sub_y), Align2::LEFT_CENTER, ph::GAME_CONTROLLER, t::font(13.0), p.accent_text);
                            x + 17.0
                        }
                        Sub::Text => x,
                    };
                    crate::emoji::paint::line(ui.painter(), pos2(tx, sub_y), &text, t::font(12.0), p.text_muted, rect.right() - tx - 6.0);
                }
                let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    let pos = pos2(rect.left() - CARD_W - 12.0, rect.top());
                    self.open_card(u.id, pos, Some(server));
                }
            }
        }
    }

    /// Карточка профиля (если открыта). Возвращает действие.
    pub fn card_ui(&mut self, ctx: &egui::Context, model: &Model, people: &People, my_voice: Option<i64>, me: i64, is_friend: &dyn Fn(i64) -> bool) -> Option<Act> {
        let card = self.card.as_ref()?;
        let (uid, server, opened) = (card.user, card.server, card.opened);
        let (roles_list, roles_busy, roles_error) = (card.roles_list, card.roles_busy, card.roles_error.clone());
        let mut role_click = None;
        let screen = ctx.content_rect();
        let pos = pos2(card.pos.x.clamp(screen.left() + 8.0, screen.right() - CARD_W - 8.0), card.pos.y.clamp(screen.top() + 8.0, (screen.bottom() - 420.0).max(screen.top() + 8.0)));
        let mut act = None;
        let p = t::p();
        let prof = self.profiles.get(&uid);
        let base = people.user(uid).or_else(|| model.user(uid)).cloned().or_else(|| prof.and_then(|r| r.as_ref().ok()).map(|p| p.user.clone()));
        let Some(u) = base else {
            self.card = None;
            return None;
        };
        let u = people.resolve(u);
        let area = egui::Area::new(Id::new("profile-card")).order(egui::Order::Foreground).fixed_pos(pos).show(ctx, |ui| {
            egui::Frame::new()
                .fill(p.surface)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(kit::R_CARD))
                .shadow(egui::epaint::Shadow { offset: [0, 6], blur: 24, spread: 0, color: Color32::from_black_alpha(60) })
                .show(ui, |ui| {
                    ui.set_width(CARD_W);
                    let online = prof.and_then(|r| r.as_ref().ok()).map(|p| p.online).unwrap_or(false) || uid == me;
                    let pr_ok = prof.and_then(|r| r.as_ref().ok());
                    let d = crate::profile_card::CardData {
                        user: &u,
                        banner: pr_ok.and_then(|p| p.banner.as_deref()),
                        status: pr_ok.and_then(|p| p.activity.as_ref()).and_then(|a| a.status.as_deref()),
                        online,
                    };
                    crate::profile_card::head(ui, people, &d);
                    crate::profile_card::body_frame().show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        crate::profile_card::identity(ui, &d);
                        match prof {
                            None => {
                                ui.add_space(4.0);
                                kit::spinner(ui, 16.0);
                            }
                            Some(Err(e)) => {
                                ui.label(RichText::new(e).size(12.5).color(p.danger_text));
                            }
                            Some(Ok(pr)) => {
                                if let Some(a) = &pr.activity
                                    && let Some(g) = a.game.as_deref()
                                {
                                    let since = a.since.map(|s| format!(" · {}", crate::activity::elapsed_text(s, now()))).unwrap_or_default();
                                    ui.label(RichText::new(format!("{}  играет в {g}{since}", ph::GAME_CONTROLLER)).size(13.0).color(p.accent_text));
                                }
                                crate::profile_card::about(ui, pr.about.as_deref());
                            }
                        }
                        // роли на сервере
                        if let Some(s) = server {
                            let held = model.member_roles(s, uid);
                            // править роли: MANAGE_ROLES и человек ниже меня (себе — тоже можно, как на сервере)
                            let can = model.has_perm(s, proto::perm::MANAGE_ROLES) && (uid == me || model.can_act_on(s, uid));
                            let grantable = if can { model.grantable_roles(s) } else { Vec::new() };
                            let addable: Vec<&proto::Role> = grantable.iter().copied().filter(|r| !held.iter().any(|h| h.id == r.id)).collect();
                            let removable = |rid: i64| can && model.can_assign(s, rid);
                            let edit = can.then(|| crate::profile_card::RolesEdit {
                                addable: &addable,
                                removable: &removable,
                                list_open: roles_list,
                                busy: roles_busy,
                                error: roles_error.as_deref(),
                            });
                            if let Some(c) = crate::profile_card::roles(ui, &held, edit) {
                                role_click = Some((s, c, held.iter().map(|r| r.id).collect::<Vec<i64>>()));
                            }
                        }
                        // в голосе
                        if online && let Some((s, c)) = model.voice_of(uid) {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("{}  в голосе · {} · {}", ph::SPEAKER_HIGH, c.name, s.name)).size(12.5).color(p.text_muted));
                            });
                            if my_voice != Some(c.id) && uid != me && model.can_connect(c) && kit::button_wide(ui, ButtonKind::Primary, "Присоединиться", CARD_W - 32.0, true).clicked() {
                                act = Some(Act::Join(c.clone()));
                            }
                        }
                        if uid != me {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if kit::button(ui, ButtonKind::Secondary, "Написать", Some(egui_phosphor::fill::CHAT_CIRCLE)).clicked() {
                                    act = Some(Act::Message(uid));
                                }
                                if !is_friend(uid) && kit::button(ui, ButtonKind::Ghost, "В друзья", Some(egui_phosphor::fill::USER_PLUS)).clicked() {
                                    act = Some(Act::AddFriend(u.name.clone()));
                                }
                            });
                        }
                    });
                });
        });
        let outside = ctx.input(|i| i.pointer.any_pressed()) && !area.response.contains_pointer() && opened.elapsed().as_millis() > 150;
        if let Some((s, c, ids)) = role_click {
            use crate::profile_card::RoleClick;
            match c {
                RoleClick::ToggleList => {
                    if let Some(card) = self.card.as_mut() {
                        card.roles_list = !card.roles_list;
                    }
                }
                RoleClick::Add(rid) => self.set_roles(s, uid, ids.into_iter().chain([rid]).collect()),
                RoleClick::Remove(rid) => self.set_roles(s, uid, ids.into_iter().filter(|&r| r != rid).collect()),
            }
        }
        if outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) || act.is_some() {
            self.card = None;
        }
        act
    }
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sub {
    Voice,
    Game,
    Text,
}

/// Строка под ником: голос важнее игры, игра — важнее «в сети».
pub fn sub_line(voice: Option<&Channel>, activity: Option<&proto::Activity>, online: bool) -> Option<(Sub, String)> {
    if !online {
        return None;
    }
    if let Some(c) = voice {
        return Some((Sub::Voice, format!("в голосе · {}", c.name)));
    }
    let (game, text) = crate::activity::line(activity?)?;
    Some((if game { Sub::Game } else { Sub::Text }, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(name: &str) -> Channel {
        Channel { id: 1, name: name.into(), kind: proto::ChannelKind::Voice, server_id: 1, category_id: None, position: 0, user_limit: None, my_perms: None, private: false, synced: false }
    }

    fn role(id: i64, name: &str, position: i32, color: Option<u32>, hoist: bool) -> proto::Role {
        proto::Role { id, name: name.into(), position, color, hoist, ..Default::default() }
    }

    fn member(id: i64, name: &str, role_ids: Vec<i64>, online: bool) -> Member {
        let user = proto::PublicUser { id, name: name.into(), display_name: None, avatar: None };
        Member { user, role_id: role_ids.first().copied().unwrap_or(1), role_ids, online, activity: None }
    }

    /// Сервер: две hoist-роли (Основатели выше Модераторов), обычная цветная, @everyone.
    fn model(members: Vec<Member>) -> Model {
        let roles = vec![
            proto::Role { id: 1, name: "@everyone".into(), is_everyone: true, ..Default::default() },
            role(4, "Основатели", 4, Some(0xF59E0B), true),
            role(3, "Модераторы", 3, Some(0x14B8A6), true),
            role(2, "Лаборанты", 2, Some(0x8B5CF6), false),
        ];
        let mut m = Model::with_me(100);
        m.set_servers(vec![proto::Server { id: 1, name: "s".into(), owner_id: 100, roles, ..Default::default() }]);
        m.set_members(1, members);
        m
    }

    fn shape(g: &[Group]) -> Vec<(String, Vec<i64>)> {
        g.iter().map(|g| (g.title.clone(), g.members.iter().map(|m| m.user.id).collect())).collect()
    }

    #[test]
    fn groups_by_hoisted_roles() {
        let m = model(vec![
            member(5, "eve", vec![2], true),         // обычная роль — «в сети»
            member(3, "carl", vec![3], true),        // модератор
            member(2, "bob", vec![3, 4], true),      // обе hoist — по высшей (Основатели)
            member(4, "dan", vec![], true),          // только @everyone
            member(1, "alice", vec![4], true),       // основатель
            member(6, "fred", vec![4], false),       // не в сети — в «не в сети»
        ]);
        let g = group_members(&m, 1, &ViewersState::All, |mb| mb.user.name.clone());
        assert_eq!(shape(&g), vec![
            ("ОСНОВАТЕЛИ — 2".to_string(), vec![1, 2]),
            ("МОДЕРАТОРЫ — 1".to_string(), vec![3]),
            ("В СЕТИ — 2".to_string(), vec![4, 5]),
            ("НЕ В СЕТИ — 1".to_string(), vec![6]),
        ]);
        assert_eq!(g[0].color, Some(Color32::from_rgb(0xF5, 0x9E, 0x0B)), "цвет группы — цвет роли");
        assert_eq!(g[2].color, None);
        assert!(g[3].dim && !g[0].dim);
    }

    #[test]
    fn offline_never_in_role_group() {
        let m = model(vec![member(1, "alice", vec![4], false), member(2, "bob", vec![3], false)]);
        let g = group_members(&m, 1, &ViewersState::All, |mb| mb.user.name.clone());
        assert_eq!(shape(&g), vec![("НЕ В СЕТИ — 2".to_string(), vec![1, 2])]);
    }

    #[test]
    fn voice_beats_game() {
        let a = proto::Activity { game: Some("Dota 2".into()), since: None, status: None };
        assert_eq!(sub_line(Some(&ch("Общий")), Some(&a), true), Some((Sub::Voice, "в голосе · Общий".into())));
        assert_eq!(sub_line(None, Some(&a), true), Some((Sub::Game, "играет в Dota 2".into())));
        assert_eq!(sub_line(None, Some(&a), false), None);
        assert_eq!(sub_line(None, None, true), None);
    }
    fn names(g: &[Group]) -> Vec<(String, Vec<i64>)> {
        shape(g)
    }

    fn viewers_model() -> Model {
        model(vec![
            member(1, "alice", vec![4], true),
            member(2, "bob", vec![4], true),
            member(3, "carl", vec![], true),
            member(4, "dan", vec![], false),
            member(5, "eve", vec![], false),
        ])
    }

    #[test]
    fn groups_only_viewers() {
        let m = viewers_model();
        let v = ViewersState::Ready([2, 3, 5].into_iter().collect());
        let g = group_members(&m, 1, &v, |mb| mb.user.name.clone());
        // счётчики и группы — по отфильтрованным; пустая группа не показывается
        assert_eq!(names(&g), vec![
            ("ОСНОВАТЕЛИ — 1".to_string(), vec![2]),
            ("В СЕТИ — 1".to_string(), vec![3]),
            ("НЕ В СЕТИ — 1".to_string(), vec![5]),
        ]);
    }

    #[test]
    fn groups_all_for_old_backend() {
        let m = viewers_model();
        // у старого бэкенда нет my_perms — список не фильтруется и запрос не нужен
        assert_eq!(viewers_key(Some(&ch("общий")), false), None);
        let mut v = Viewers::default();
        v.set_key(viewers_key(Some(&ch("общий")), false), Instant::now());
        assert!(matches!(v.state, ViewersState::All));
        assert!(v.due(Instant::now() + Duration::from_secs(5)).is_none(), "запроса нет");
        let g = group_members(&m, 1, &v.state, |mb| mb.user.name.clone());
        assert_eq!(g.iter().map(|g| g.members.len()).sum::<usize>(), 5);
    }

    #[test]
    fn loading_shows_nobody() {
        let m = viewers_model();
        for v in [ViewersState::Loading, ViewersState::Failed("x".into())] {
            assert!(group_members(&m, 1, &v, |mb| mb.user.name.clone()).is_empty());
        }
    }

    #[test]
    fn stale_viewers_response_ignored() {
        let t0 = Instant::now();
        let mut v = Viewers::default();
        v.set_key(Some((10, 1)), t0);
        assert!(matches!(v.state, ViewersState::Loading));
        let (old, ch) = v.due(t0).expect("запрос сразу при смене канала");
        assert_eq!(ch, 10);
        v.set_key(Some((11, 1)), t0); // канал сменили, пока ответ в пути
        v.finish(old, ViewersOutcome::Ok(vec![1]));
        assert!(matches!(v.state, ViewersState::Loading), "ответ про старый канал отброшен");
        let (new, ch) = v.due(t0).expect("запрос для нового канала");
        assert_eq!(ch, 11);
        v.finish(new, ViewersOutcome::Ok(vec![2]));
        assert!(matches!(&v.state, ViewersState::Ready(s) if s.contains(&2) && s.len() == 1));
        // после смены аккаунта запоздалый ответ тоже отбрасывается
        let (r, _) = {
            v.dirty(1, t0);
            v.due(t0 + Duration::from_secs(1)).unwrap()
        };
        v.reset();
        v.finish(r, ViewersOutcome::Ok(vec![9]));
        assert!(matches!(v.state, ViewersState::All));
    }

    #[test]
    fn dirty_events_are_coalesced() {
        let t0 = Instant::now();
        // срок ставит первый повод, остальные его не сдвигают
        let d1 = viewers_deadline(None, t0);
        assert_eq!(d1, t0 + VIEWERS_DEBOUNCE);
        assert_eq!(viewers_deadline(Some(d1), t0 + Duration::from_millis(100)), d1);

        let mut v = Viewers::default();
        v.set_key(Some((10, 1)), t0);
        let (r, _) = v.due(t0).unwrap();
        v.finish(r, ViewersOutcome::Ok(vec![1]));
        for ms in [0, 30, 60, 90] {
            v.dirty(1, t0 + Duration::from_millis(ms)); // всплеск событий одной смены роли
        }
        v.dirty(2, t0); // чужой сервер — ничего
        assert!(v.due(t0 + Duration::from_millis(100)).is_none(), "ждём 250 мс");
        let (r2, _) = v.due(t0 + Duration::from_millis(260)).expect("один запрос");
        assert!(v.due(t0 + Duration::from_secs(5)).is_none(), "запрос в пути — второй не шлём");
        // событие, пока запрос в пути → ровно один повторный после ответа
        v.dirty(1, t0 + Duration::from_millis(300));
        v.dirty(1, t0 + Duration::from_millis(310));
        assert!(v.due(t0 + Duration::from_secs(5)).is_none());
        v.finish(r2, ViewersOutcome::Ok(vec![1]));
        assert!(v.due(t0 + Duration::from_secs(5)).is_some());
        assert!(v.due(t0 + Duration::from_secs(9)).is_none());
    }

    #[test]
    fn viewers_failure_and_hidden() {
        let t0 = Instant::now();
        let mut v = Viewers::default();
        v.set_key(Some((10, 1)), t0);
        let (r, _) = v.due(t0).unwrap();
        v.finish(r, ViewersOutcome::Ok(vec![1]));
        // фоновое обновление: до ответа список остаётся
        v.dirty(1, t0);
        let (r, _) = v.due(t0 + Duration::from_secs(1)).unwrap();
        assert!(matches!(v.state, ViewersState::Ready(_)));
        v.finish(r, ViewersOutcome::Failed("сеть".into()));
        assert!(matches!(&v.state, ViewersState::Failed(e) if e == "сеть"));
        // «Повторить»
        v.retry(t0);
        assert!(matches!(v.state, ViewersState::Loading));
        let (r, _) = v.due(t0 + Duration::from_secs(1)).unwrap();
        // 404 — канал не виден: ничего не показываем и не повторяем
        v.finish(r, ViewersOutcome::Hidden);
        assert!(matches!(v.state, ViewersState::Loading));
        assert!(v.due(t0 + Duration::from_secs(30)).is_none());
    }

}

//! Окно настроек канала и категории: «Основное» (название, лимит) и «Доступ» (закрытый канал, кто допущен, точные
//! настройки прав). Правки доступа уходят по одной и видны сразу; при ошибке возвращается прежнее состояние. Что можно
//! менять, решает бэкенд (check_change), здесь те же правила — чтобы заранее сделать недоступное серым.

use std::cmp::Reverse;
use std::sync::mpsc as std_mpsc;

use eframe::egui::{self, Align, Align2, Color32, CornerRadius, Frame, Layout, Margin, Rect, Response, RichText, Sense, Stroke, Ui, pos2, vec2};
use egui_phosphor::regular as ph;
use proto::perm::{self, Overwrite};
use proto::{AccessInfo, AccessOverwrite, AccessPatch, AccessTarget, ChannelKind, PublicUser, Role, UpdateChannelRequest, limits};

use crate::api::{AccessObject, Api, ApiError, ApiResult};
use crate::channels_ui::{limit_of, name_of};
use crate::kit::{self, ButtonKind, Tri};
use crate::model::Model;
use crate::people::People;
use crate::roles_ui::{self, PermInfo};
use crate::theme as t;

// ------------------------------------------------------------ правила

/// Причины недоступного (правила те же, что у check_change на бэкенде).
const NOT_BELOW: &str = "Можно менять права только тех, кто ниже вас";
const NEED_ROLE: &str = "Чтобы менять права @everyone, нужна хотя бы одна роль";
const ADMIN_ONLY: &str = "Меняют только владелец и администраторы";
const OWN_ROW: &str = "В своих правах можно только снимать разрешения";
const DEPARTED: &str = "Человека нет на сервере: разрешить ему ничего нельзя";
const NO_ROLE: &str = "Этой роли больше нет";
const NOT_HERE: &str = "не на сервере";

/// Сколько найденных ролей и людей рисовать в окошке «Добавить».
const FOUND_MAX: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Text,
    Voice,
    Category,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Main,
    Access,
}

/// Положение переключателя права в строке.
pub fn tri_of(row: Overwrite, bit: u32) -> Tri {
    if perm::has(row.deny, bit) {
        Tri::Deny
    } else if perm::has(row.allow, bit) {
        Tri::Allow
    } else {
        Tri::Neutral
    }
}

/// Правка, после которой биты bit окажутся в положении to.
pub fn patch_for(bit: u32, to: Tri) -> AccessPatch {
    match to {
        Tri::Deny => AccessPatch { deny: bit, ..Default::default() },
        Tri::Neutral => AccessPatch { clear: bit, ..Default::default() },
        Tri::Allow => AccessPatch { allow: bit, ..Default::default() },
    }
}

/// Строка после правки (как на бэкенде).
fn patched(row: Overwrite, AccessPatch { allow, deny, clear }: AccessPatch) -> Overwrite {
    Overwrite { allow: row.allow & !(deny | clear) | allow, deny: row.deny & !(allow | clear) | deny }
}

/// Что даёт «Добавить» и сбрасывает «✕» в списке допущенных.
pub fn quick_bits(kind: ObjectKind) -> u32 {
    match kind {
        ObjectKind::Text => perm::VIEW_CHANNEL,
        ObjectKind::Voice | ObjectKind::Category => perm::VIEW_CHANNEL | perm::CONNECT,
    }
}

fn role(model: &Model, server: i64, id: i64) -> Option<&Role> {
    model.server(server)?.roles.iter().find(|r| r.id == id)
}

fn everyone(model: &Model, server: i64) -> Option<AccessTarget> {
    model.server(server)?.roles.iter().find(|r| r.is_everyone).map(|r| AccessTarget::Role(r.id))
}

/// Человек на сервере. Пока участники не загружены, считаем, что да: решит бэкенд.
fn is_member(model: &Model, server: i64, user: i64) -> bool {
    model.members.get(&server).is_none_or(|l| l.iter().any(|m| m.user.id == user))
}

/// Владелец или ADMINISTRATOR: ограничений на правку нет.
fn exempt(model: &Model, server: i64) -> bool {
    model.has_perm(server, perm::ADMINISTRATOR)
}

/// Почему права этой роли или человека мне не поменять (None — можно). У своей строки — причина, почему нельзя добавить.
pub fn target_block(model: &Model, server: i64, target: AccessTarget) -> Option<&'static str> {
    let (position, is_everyone) = match target {
        AccessTarget::Role(id) => match role(model, server, id) {
            Some(r) => (r.position, r.is_everyone),
            None => return Some(NO_ROLE),
        },
        AccessTarget::User(id) => (model.position_of(server, id), false),
    };
    if exempt(model, server) {
        None
    } else if model.me.is_some_and(|me| target == AccessTarget::User(me)) {
        Some(OWN_ROW)
    } else if position >= model.my_position(server) {
        Some(if is_everyone { NEED_ROLE } else { NOT_BELOW })
    } else {
        None
    }
}

/// Почему строку нельзя поменять с old на new (None — можно) — то же, что check_change на бэкенде.
/// object_perms — мои права в канале или категории.
fn change_block(model: &Model, server: i64, object_perms: u32, target: AccessTarget, old: Overwrite, new: Overwrite) -> Option<&'static str> {
    let added = new.allow & !old.allow;
    if let AccessTarget::User(id) = target
        && added != 0
        && !is_member(model, server, id)
    {
        return Some(DEPARTED);
    }
    if exempt(model, server) {
        return None;
    }
    let changed = (old.allow ^ new.allow) | (old.deny ^ new.deny);
    if changed & perm::MANAGE_ROLES != 0 {
        return Some(ADMIN_ONLY);
    }
    if changed & !object_perms != 0 {
        return Some(roles_ui::NO_PERM);
    }
    // в своей строке разрешения можно снимать и без роли
    target_block(model, server, target).filter(|why| *why != OWN_ROW || added != 0 || new.deny != old.deny)
}

/// Почему право bit нельзя перевести из now в to (None — можно).
pub fn bit_block(model: &Model, server: i64, object_perms: u32, target: AccessTarget, bit: u32, now: Tri, to: Tri) -> Option<&'static str> {
    let old = patched(Overwrite::default(), patch_for(bit, now));
    change_block(model, server, object_perms, target, old, patched(old, patch_for(bit, to)))
}

/// Что настраивается — как это сейчас видно в раскладке.
struct Subject {
    kind: ObjectKind,
    name: String,
    /// Лимит голосового канала.
    limit: Option<u32>,
    /// Мои права здесь.
    perms: u32,
    /// Бэкенд умеет права каналов.
    supports: bool,
    /// Категория канала.
    category: Option<i64>,
}

fn subject(model: &Model, server: i64, obj: AccessObject) -> Option<Subject> {
    let layout = model.layouts.get(&server)?;
    Some(match obj {
        AccessObject::Channel(id) => {
            let c = layout.channels.iter().find(|c| c.id == id)?;
            Subject {
                kind: if c.kind == ChannelKind::Voice { ObjectKind::Voice } else { ObjectKind::Text },
                name: c.name.clone(),
                limit: c.user_limit,
                perms: model.channel_perms(c),
                supports: model.supports_access(c),
                category: c.category_id,
            }
        }
        AccessObject::Category(id) => {
            let c = layout.categories.iter().find(|c| c.id == id)?;
            Subject {
                kind: ObjectKind::Category,
                name: c.name.clone(),
                limit: None,
                perms: model.category_perms(server, c),
                supports: c.my_perms.is_some(),
                category: None,
            }
        }
    })
}

/// Доступные вкладки окна (пусто — настраивать нечего).
pub fn tabs(model: &Model, server: i64, obj: AccessObject) -> Vec<Tab> {
    let Some(s) = subject(model, server, obj) else { return Vec::new() };
    let mut out = Vec::new();
    if perm::has(s.perms, perm::MANAGE_CHANNELS) {
        out.push(Tab::Main);
    }
    if perm::has(s.perms, perm::MANAGE_ROLES) && s.supports {
        out.push(Tab::Access);
    }
    out
}

const fn pi(bit: u32, name: &'static str, desc: &'static str) -> PermInfo {
    PermInfo { bit, name, desc }
}

const CHANNEL_COMMON: &[PermInfo] = &[
    pi(perm::VIEW_CHANNEL, "Видеть канал", "Канал есть в списке, его можно открыть."),
    pi(perm::MANAGE_CHANNELS, "Управлять каналом", "Менять название и удалять канал."),
    pi(perm::MANAGE_ROLES, "Управлять правами", "Менять доступ к этому каналу."),
];

const CATEGORY_COMMON: &[PermInfo] = &[
    pi(perm::VIEW_CHANNEL, "Видеть каналы", "Категория и связанные с ней каналы есть в списке."),
    pi(perm::MANAGE_CHANNELS, "Управлять категорией", "Менять название, удалять категорию и создавать в ней каналы."),
    pi(perm::MANAGE_ROLES, "Управлять правами", "Менять доступ к этой категории."),
];

/// Права, которые здесь настраиваются, по группам.
fn groups(kind: ObjectKind) -> Vec<(&'static str, &'static [PermInfo])> {
    let common = if kind == ObjectKind::Category { CATEGORY_COMMON } else { CHANNEL_COMMON };
    let mut out = vec![("Общие", common)];
    if kind != ObjectKind::Voice {
        out.push(("Текст", roles_ui::TEXT));
    }
    if kind != ObjectKind::Text {
        out.push(("Голос", roles_ui::VOICE));
    }
    out
}

// ------------------------------------------------------------ строки прав

pub fn row_of(rows: &[AccessOverwrite], target: AccessTarget) -> Overwrite {
    rows.iter().find(|r| r.target == target).map(|r| Overwrite { allow: r.allow, deny: r.deny }).unwrap_or_default()
}

fn put_row(rows: &mut Vec<AccessOverwrite>, target: AccessTarget, new: Overwrite) {
    match rows.iter_mut().find(|r| r.target == target) {
        Some(r) => (r.allow, r.deny) = (new.allow, new.deny),
        None => rows.push(AccessOverwrite { target, allow: new.allow, deny: new.deny, user: None }),
    }
    rows.retain(|r| r.allow | r.deny != 0);
}

/// Замок: у человека с одним @everyone нет «Видеть канал» (расчёт — как на бэкенде).
pub fn is_private(model: &Model, server: i64, rows: &[AccessOverwrite]) -> bool {
    let Some(AccessTarget::Role(id)) = everyone(model, server) else { return true };
    let base = role(model, server, id).map_or(0, |r| perm::effective(r.permissions, [], false));
    let row = row_of(rows, AccessTarget::Role(id));
    !perm::has(perm::in_channel(base, perm::CATEGORY_BITS, row, [], Overwrite::default()), perm::VIEW_CHANNEL)
}

/// Правка доступа.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Edit {
    Private(bool),
    Patch(AccessTarget, AccessPatch),
    Delete(AccessTarget),
    Sync,
}

impl Edit {
    async fn run(self, api: &Api, obj: AccessObject) -> ApiResult<AccessInfo> {
        match (self, obj) {
            (Edit::Private(on), _) => api.set_private(obj, on).await,
            (Edit::Patch(target, patch), _) => api.patch_access(obj, target, &patch).await,
            (Edit::Delete(target), _) => api.delete_access(obj, target).await,
            (Edit::Sync, AccessObject::Channel(id)) => api.sync_access(id).await,
            // у категории синхронизировать нечего (кнопки нет)
            (Edit::Sync, AccessObject::Category(_)) => api.access(obj).await,
        }
    }
}

/// Показать правку, не дожидаясь ответа. Строк категории здесь нет, поэтому итог «Синхронизировать» даст только ответ.
fn apply_edit(model: &Model, server: i64, info: &mut AccessInfo, edit: Edit) {
    let Some(everyone) = everyone(model, server) else { return };
    let before = info.overwrites.clone();
    let (target, patch) = match edit {
        Edit::Private(on) => (everyone, patch_for(perm::VIEW_CHANNEL, if on { Tri::Deny } else { Tri::Neutral })),
        Edit::Patch(target, patch) => (target, patch),
        Edit::Delete(target) => (target, AccessPatch { clear: u32::MAX, ..Default::default() }),
        Edit::Sync => return,
    };
    let row = patched(row_of(&info.overwrites, target), patch);
    put_row(&mut info.overwrites, target, row);
    if info.overwrites != before {
        info.synced = false;
        info.private_set = perm::has(row_of(&info.overwrites, everyone).deny, perm::VIEW_CHANNEL);
        info.private = is_private(model, server, &info.overwrites);
    }
}

/// Человек из строки: свежие данные из модели, иначе то, что прислал бэкенд (ушедшего в модели может не быть).
fn user_of(model: &Model, id: i64, sent: Option<&PublicUser>) -> PublicUser {
    model.user(id).or(sent).cloned().unwrap_or_else(|| PublicUser { id, name: format!("#{id}"), ..Default::default() })
}

/// Строки для списка: роли сверху вниз, люди по имени, @everyone последней (есть всегда). Выбранный без строки тоже виден.
fn sorted_rows(model: &Model, server: i64, overwrites: &[AccessOverwrite], selected: Option<AccessTarget>) -> Vec<AccessOverwrite> {
    let everyone = everyone(model, server);
    let mut rows = overwrites.to_vec();
    let selected = selected.filter(|t| matches!(t, AccessTarget::User(id) if is_member(model, server, *id)) || matches!(t, AccessTarget::Role(_)));
    for target in everyone.into_iter().chain(selected) {
        if rows.iter().all(|r| r.target != target) {
            rows.push(AccessOverwrite { target, allow: 0, deny: 0, user: None });
        }
    }
    // роль могли удалить, а новые права ещё не пришли
    rows.retain(|r| matches!(r.target, AccessTarget::User(_)) || matches!(r.target, AccessTarget::Role(id) if role(model, server, id).is_some()));
    rows.sort_by_cached_key(|r| match r.target {
        AccessTarget::Role(id) if Some(r.target) == everyone => (2, Reverse(0), String::new(), id),
        AccessTarget::Role(id) => (0, Reverse(role(model, server, id).map_or(0, |r| r.position)), String::new(), id),
        AccessTarget::User(id) => (1, Reverse(0), user_of(model, id, r.user.as_ref()).shown_name().to_lowercase(), id),
    });
    rows
}

/// «У кого есть доступ»: роли, кроме @everyone, и люди с разрешением «Видеть канал».
fn quick_rows(model: &Model, server: i64, overwrites: &[AccessOverwrite]) -> Vec<AccessOverwrite> {
    let everyone = everyone(model, server);
    let mut rows = sorted_rows(model, server, overwrites, None);
    rows.retain(|r| Some(r.target) != everyone && perm::has(r.allow, perm::VIEW_CHANNEL));
    rows
}

/// Роли (сверху вниз, без @everyone) и участники (по имени), подходящие под поиск, кроме skip.
fn candidates(model: &Model, server: i64, query: &str, skip: &[AccessTarget]) -> Vec<AccessTarget> {
    let q = query.trim().to_lowercase();
    let hit = |s: &str| s.to_lowercase().contains(&q);
    let roles = model.server(server).map(|s| roles_ui::sorted_roles(&s.roles)).unwrap_or_default();
    let roles = roles.iter().filter(|r| !r.is_everyone && hit(&r.name)).map(|r| AccessTarget::Role(r.id));
    let mut people: Vec<&PublicUser> = model.members.get(&server).into_iter().flatten().map(|m| &m.user).collect();
    people.retain(|u| hit(&u.name) || u.display_name.as_deref().is_some_and(hit));
    people.sort_by_cached_key(|u| (u.shown_name().to_lowercase(), u.id));
    roles.chain(people.iter().map(|u| AccessTarget::User(u.id))).filter(|t| !skip.contains(t)).collect()
}

/// Название категории канала — если человек её видит.
fn category_name(model: &Model, server: i64, category: i64) -> Option<String> {
    let c = model.layouts.get(&server)?.categories.iter().find(|c| c.id == category)?;
    perm::has(model.category_perms(server, c), perm::VIEW_CHANNEL).then(|| c.name.clone())
}

/// Строка связи с категорией; у канала без категории (и у самой категории) её нет.
fn sync_line(model: &Model, server: i64, category: Option<i64>, synced: bool) -> Option<String> {
    let name = category_name(model, server, category?).map(|n| format!(" «{n}»")).unwrap_or_default();
    Some(if synced { format!("Права как в категории{name}") } else { format!("Права настроены отдельно от категории{name}") })
}

// ------------------------------------------------------------ «Основное»

/// Поле с черновиком: то, что печатают, не затирается, а нетронутое следует за раскладкой.
struct Draft {
    text: String,
    /// Сохранённое значение.
    base: String,
}

impl Draft {
    fn new(v: &str) -> Self {
        Self { text: v.into(), base: v.into() }
    }

    /// Пришла раскладка со значением v (возможно, прежним: поле могли изменить и вернуть).
    fn follow(&mut self, v: &str) {
        if self.text == self.base {
            self.text = v.into();
        }
        self.base = v.into();
    }

    /// Сохранено sent. newer — после отправки уже пришла раскладка: она важнее ответа.
    fn saved(&mut self, sent: &str, newer: bool) {
        if !newer {
            self.base = sent.into();
        }
        if self.text.trim() == sent {
            self.text = self.base.clone();
        }
    }
}

/// Изменённые поля; Err — что заполнено неверно.
fn changes(kind: ObjectKind, name: &Draft, limit: &Draft) -> Result<UpdateChannelRequest, String> {
    let new = name_of(&name.text)?;
    let user_limit = if kind == ObjectKind::Voice {
        let new = limit_of(&limit.text)?;
        (Ok(new) != limit_of(&limit.base)).then_some(new)
    } else {
        None
    };
    Ok(UpdateChannelRequest { name: (new != name.base).then_some(new), user_limit })
}

fn limit_text(limit: Option<u32>) -> String {
    limit.map(|l| l.to_string()).unwrap_or_default()
}

/// Отправленное сохранение.
struct Saving {
    req: u64,
    /// Раскладка (Model::layout_rev), с которой сверена форма при отправке.
    layout_rev: u64,
    name: Option<String>,
    limit: Option<String>,
}

// ------------------------------------------------------------ окно

enum Ev {
    Fetched(u64, AccessObject, ApiResult<AccessInfo>),
    Edited(u64, AccessObject, ApiResult<AccessInfo>),
    Saved(u64, AccessObject, Result<(), ApiError>),
}

/// Что нажали на вкладке.
enum Action {
    Edit(Edit),
    Save(UpdateChannelRequest),
    Reload,
}

/// Куда добавляет окошко поиска.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AddTo {
    Quick,
    Advanced,
}

#[derive(Default)]
struct AccessTab {
    /// Показываемое состояние (вместе с отправленной правкой).
    info: Option<AccessInfo>,
    /// Состояние до отправленной правки.
    before: Option<AccessInfo>,
    /// Номер отправленной правки (они идут по одной).
    edit: Option<u64>,
    /// Кого убирает отправленная правка: при ошибке он снова выбран.
    removed: Option<AccessTarget>,
    /// Номер последнего запроса прав.
    fetch: Option<u64>,
    /// Перечитать, когда правка закончится.
    refetch: bool,
    /// Ошибка правки (видна под вкладкой).
    error: Option<String>,
    /// Ошибка перечитывания (под ошибкой правки).
    read_error: Option<String>,
    /// Права не загрузились — показывать нечего.
    load_error: Option<String>,
    advanced: bool,
    selected: Option<AccessTarget>,
    search: String,
    focus_search: bool,
    confirm_sync: bool,
    /// Отладка: открыть окошко «Добавить» один раз (MURMUR_CHANNEL_ADD).
    debug_add: bool,
}

struct Window {
    obj: AccessObject,
    server: i64,
    tab: Tab,
    /// Черновики; None — ещё не взяты из модели.
    form: Option<(Draft, Draft)>,
    /// Раскладка (Model::layout_rev), с которой сверена форма.
    layout_rev: u64,
    /// Номер открытия: у каждого своя прокрутка, с начала.
    opened: u64,
    saving: Option<Saving>,
    save_error: Option<String>,
    access: AccessTab,
    /// Отладка: прокрутить вкладку один раз (MURMUR_CHANNEL_SCROLL).
    debug_scroll: Option<f32>,
}

pub struct ChannelSettings {
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    api: Api,
    tx: std_mpsc::Sender<Ev>,
    rx: std_mpsc::Receiver<Ev>,
    /// Номер последнего запроса (общий для всех окон: ответ прежнему окну не подойдёт новому).
    last_req: u64,
    window: Option<Window>,
    /// Демо без сервера: права каналов и категорий.
    #[cfg(debug_assertions)]
    demo: Option<Vec<(AccessObject, AccessInfo)>>,
}

impl ChannelSettings {
    pub fn new(rt: tokio::runtime::Handle, ctx: egui::Context, api: Api) -> Self {
        let (tx, rx) = std_mpsc::channel();
        Self {
            rt,
            ctx,
            api,
            tx,
            rx,
            last_req: 0,
            window: None,
            #[cfg(debug_assertions)]
            demo: None,
        }
    }

    pub fn set_api(&mut self, api: Api) {
        self.api = api;
        (self.tx, self.rx) = std_mpsc::channel();
        self.window = None;
    }

    pub fn is_open(&self) -> bool {
        self.window.is_some()
    }

    /// Открыть окно канала или категории на первой доступной вкладке. Отладка (скриншоты): MURMUR_CHANNEL_TAB=access,
    /// MURMUR_CHANNEL_ADVANCED=1, MURMUR_CHANNEL_SELECT=role:ID|user:ID, MURMUR_CHANNEL_ADD=1, MURMUR_CHANNEL_ERROR=1,
    /// MURMUR_CHANNEL_SCROLL=<px>.
    pub fn open(&mut self, obj: AccessObject, server: i64) {
        #[allow(unused_mut)]
        let mut w = Window {
            obj,
            server,
            tab: Tab::Main,
            form: None,
            layout_rev: 0,
            opened: self.next_req(),
            saving: None,
            save_error: None,
            access: AccessTab::default(),
            debug_scroll: None,
        };
        #[cfg(debug_assertions)]
        debug_setup(&mut w);
        self.window = Some(w);
    }

    /// Отладка: MURMUR_DEMO — права без сервера, запросы не отправляются.
    #[cfg(debug_assertions)]
    pub fn set_demo(&mut self, data: Vec<(AccessObject, AccessInfo)>) {
        self.demo = Some(data);
    }

    fn spawn(&self, fut: impl Future<Output = Ev> + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let _ = tx.send(fut.await);
            ctx.request_repaint();
        });
    }

    fn next_req(&mut self) -> u64 {
        self.last_req += 1;
        self.last_req
    }

    /// Запросить права. Прежний запрос, если он ещё идёт, уже не нужен.
    fn fetch(&mut self) {
        let req = self.next_req();
        let Some(w) = self.window.as_mut() else { return };
        let obj = w.obj;
        w.access.refetch = false;
        #[cfg(debug_assertions)]
        if let Some(demo) = &self.demo {
            w.access.info = w.access.info.take().or_else(|| demo.iter().find(|(o, _)| *o == obj).map(|(_, i)| i.clone()));
            if w.access.info.is_none() {
                w.access.load_error = Some("В демо прав этого канала нет".into());
            }
            return;
        }
        w.access.fetch = Some(req);
        w.access.load_error = None;
        let api = self.api.clone();
        self.spawn(async move { Ev::Fetched(req, obj, api.access(obj).await) });
    }

    /// Отправить правку и показать её сразу; пока идёт прежняя — ничего.
    fn send(&mut self, model: &Model, edit: Edit) {
        let req = self.next_req();
        let Some(w) = self.window.as_mut() else { return };
        let (obj, server, a) = (w.obj, w.server, &mut w.access);
        let Some(info) = a.info.as_mut().filter(|_| a.edit.is_none()) else { return };
        a.before = Some(info.clone());
        apply_edit(model, server, info, edit);
        a.error = None;
        a.removed = None;
        if let Edit::Delete(target) = edit {
            a.removed = Some(target);
            a.selected = None;
        }
        // ответ, собранный до правки, затёр бы её; после правки права перечитаются
        a.refetch |= a.fetch.take().is_some();
        #[cfg(debug_assertions)]
        if self.demo.is_some() {
            info.synced |= edit == Edit::Sync;
            a.before = None;
            return;
        }
        a.edit = Some(req);
        let api = self.api.clone();
        self.spawn(async move { Ev::Edited(req, obj, edit.run(&api, obj).await) });
    }

    fn save(&mut self, r: UpdateChannelRequest) {
        let req = self.next_req();
        let Some(w) = self.window.as_mut() else { return };
        if w.saving.is_some() {
            return;
        }
        w.save_error = None;
        let saving = Saving {
            req,
            layout_rev: w.layout_rev,
            name: r.name.clone(),
            limit: r.user_limit.map(limit_text),
        };
        let obj = w.obj;
        w.saving = Some(saving);
        #[cfg(debug_assertions)]
        if self.demo.is_some() {
            let _ = self.tx.send(Ev::Saved(req, obj, Ok(())));
            return;
        }
        let api = self.api.clone();
        self.spawn(async move {
            let res = match obj {
                AccessObject::Channel(id) => api.update_channel(id, &r).await.map(|_| ()),
                AccessObject::Category(id) => api.rename_category(id, r.name.as_deref().unwrap_or_default()).await.map(|_| ()),
            };
            Ev::Saved(req, obj, res)
        });
    }

    /// Раскладка сервера изменилась (приходит при любой правке доступа) — перечитать права открытого окна.
    pub fn on_layout(&mut self, server: i64) {
        let Some(w) = self.window.as_mut().filter(|w| w.server == server) else { return };
        let a = &mut w.access;
        if a.edit.is_some() {
            a.refetch = true;
        } else if a.info.is_some() || a.fetch.is_some() || a.load_error.is_some() {
            self.fetch();
        }
    }

    pub fn poll(&mut self, model: &Model) {
        // сначала раскладки: сохранённое сверяется с ними
        self.refresh(model);
        while let Ok(ev) = self.rx.try_recv() {
            let Some(w) = self.window.as_mut() else { continue };
            let a = &mut w.access;
            match ev {
                Ev::Fetched(req, obj, res) if obj == w.obj && a.fetch == Some(req) => {
                    a.fetch = None;
                    match res {
                        Ok(info) => {
                            a.info = Some(info);
                            a.read_error = None;
                        }
                        Err(e) if matches!(e.code.as_str(), "not_found" | "forbidden") => {
                            // доступ пропал, а раскладка ещё не пришла
                            w.access = AccessTab::default();
                            if tabs(model, w.server, w.obj).contains(&Tab::Main) {
                                w.tab = Tab::Main;
                            } else {
                                self.window = None;
                            }
                        }
                        Err(e) if a.info.is_none() => a.load_error = Some(e.explain()),
                        Err(e) => a.read_error = Some(e.explain()),
                    }
                }
                Ev::Edited(req, obj, res) if obj == w.obj && a.edit == Some(req) => {
                    a.edit = None;
                    let before = a.before.take();
                    match res {
                        Ok(info) => {
                            // ответ на правку — тоже свежее состояние
                            a.info = Some(info);
                            a.read_error = None;
                        }
                        Err(e) => {
                            a.info = before;
                            a.selected = a.removed.or(a.selected);
                            a.error = Some(e.explain());
                            // правка могла и записаться (обрыв сети), а объект — пропасть
                            a.refetch = true;
                        }
                    }
                    if a.refetch {
                        self.fetch();
                    }
                }
                Ev::Saved(req, obj, res) if obj == w.obj && w.saving.as_ref().is_some_and(|s| s.req == req) => {
                    let saving = w.saving.take();
                    match (res, saving, &mut w.form) {
                        (Ok(()), Some(s), Some((name, limit))) => {
                            for (draft, sent) in [(name, s.name), (limit, s.limit)] {
                                if let Some(sent) = sent {
                                    draft.saved(&sent, w.layout_rev != s.layout_rev);
                                }
                            }
                        }
                        (Err(e), ..) => w.save_error = Some(e.explain()),
                        _ => {}
                    }
                }
                _ => {} // ответ прежнему окну или на отменённый запрос
            }
        }
        self.refresh(model);
    }

    /// Привести окно к модели: объект или обе вкладки пропали — закрыть, пропала одна — другая; обновить нетронутые поля.
    fn refresh(&mut self, model: &Model) {
        let Some(w) = self.window.as_mut() else { return };
        let tabs = tabs(model, w.server, w.obj);
        let (Some(first), Some(s)) = (tabs.first(), subject(model, w.server, w.obj)) else {
            self.window = None;
            return;
        };
        if !tabs.contains(&w.tab) {
            w.tab = *first;
        }
        if !tabs.contains(&Tab::Access) {
            w.access = AccessTab::default();
        }
        let limit_now = limit_text(s.limit);
        match &mut w.form {
            Some((name, limit)) if w.layout_rev != model.layout_rev() => {
                name.follow(&s.name);
                limit.follow(&limit_now);
            }
            Some(_) => {}
            None => w.form = Some((Draft::new(&s.name), Draft::new(&limit_now))),
        }
        w.layout_rev = model.layout_rev();
        let a = &w.access;
        if w.tab == Tab::Access && a.info.is_none() && a.fetch.is_none() && a.load_error.is_none() {
            self.fetch();
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context, model: &Model, people: &People, supports_mentions: bool) {
        self.refresh(model);
        let Some(mut w) = self.window.take() else { return };
        let (Some(s), tabs) = (subject(model, w.server, w.obj), tabs(model, w.server, w.obj)) else { return };
        let icon = match s.kind {
            ObjectKind::Text => ph::HASH,
            ObjectKind::Voice => ph::SPEAKER_HIGH,
            ObjectKind::Category => ph::FOLDER_SIMPLE,
        };
        // щелчок мимо или Esc при открытом окошке поиска или подтверждении закрывают только их
        let covered = egui::Popup::is_any_open(ctx) || w.access.confirm_sync;
        let screen = ctx.content_rect().size();
        let width = (screen.x - 60.0).clamp(640.0, 860.0);
        // рамка, отступы и заголовок окна — около 110
        let height = (screen.y - 130.0).clamp(280.0, 520.0);
        let mut action = None;
        let res = kit::modal(ctx, "channel-settings", &format!("{icon}  {}", s.name), width, |ui| {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(150.0);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for tab in &tabs {
                        let (icon, label) = match tab {
                            Tab::Main => (ph::GEAR_SIX, "Основное"),
                            Tab::Access => (ph::LOCK_SIMPLE, "Доступ"),
                        };
                        if kit::row(ui, icon, label, w.tab == *tab, None, true).clicked() {
                            w.tab = *tab;
                        }
                    }
                });
                ui.add_space(6.0);
                let (sep, _) = ui.allocate_exact_size(vec2(1.0, height), Sense::hover());
                ui.painter().vline(sep.center().x, sep.y_range(), Stroke::new(1.0, t::p().border));
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    // ошибка — под прокруткой: видна при любой прокрутке
                    let errors: Vec<String> = if w.tab == Tab::Access { w.access.errors().map(str::to_string).collect() } else { Vec::new() };
                    let reserve = 48.0 * errors.len() as f32;
                    let mut area = egui::ScrollArea::vertical().id_salt(("channel-settings", w.opened, w.tab == Tab::Main)).max_height(height - reserve).auto_shrink([false, true]);
                    if let Some(px) = w.debug_scroll.take() {
                        area = area.vertical_scroll_offset(px);
                    }
                    area.show(ui, |ui| {
                        // место под полосу прокрутки
                        let wide = ui.available_width() - 10.0;
                        ui.set_max_width(wide);
                        action = match w.tab {
                            Tab::Main => w.ui_main(ui, &s),
                            Tab::Access => w.ui_access(ui, model, people, &s, supports_mentions),
                        };
                    });
                    for e in &errors {
                        ui.add_space(4.0);
                        error_line(ui, e);
                    }
                });
            });
        });
        if let Some(edit) = w.ui_confirm(ctx, model, &s) {
            action = Some(Action::Edit(edit));
        }
        if res == kit::ModalResult::Closed && !covered {
            return;
        }
        self.window = Some(w);
        match action {
            Some(Action::Edit(edit)) => self.send(model, edit),
            Some(Action::Save(req)) => self.save(req),
            Some(Action::Reload) => self.fetch(),
            None => {}
        }
    }
}

impl Window {
    fn ui_main(&mut self, ui: &mut Ui, s: &Subject) -> Option<Action> {
        let (name, limit) = self.form.as_mut()?;
        let w = ui.available_width().min(420.0);
        let mut enter = false;
        let mut field = |ui: &mut Ui, label: &str, text: &mut String, width: f32, hint: &str, max: usize| {
            ui.label(RichText::new(label).font(t::semibold(13.0)).color(t::p().text_muted));
            let r = ui.add(kit::text_field(text, width).hint_text(hint).char_limit(max));
            enter |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        };
        let max = if s.kind == ObjectKind::Category { limits::CATEGORY_NAME_MAX } else { limits::CHANNEL_NAME_MAX };
        field(ui, "Название", &mut name.text, w, "", max);
        if s.kind == ObjectKind::Voice {
            ui.add_space(10.0);
            field(ui, "Лимит участников (пусто — без лимита)", &mut limit.text, 80.0, "∞", 2);
        }
        let changes = changes(s.kind, name, limit);
        if let Some(e) = changes.as_ref().err().or(self.save_error.as_ref()) {
            ui.add_space(8.0);
            error_line(ui, e);
        }
        ui.add_space(16.0);
        let busy = self.saving.is_some();
        let req = changes.ok().filter(|r| !busy && (r.name.is_some() || r.user_limit.is_some()));
        let text = if busy { "Подождите…" } else { "Сохранить" };
        let clicked = kit::button_ex(ui, ButtonKind::Primary, text, None, req.is_some()).clicked();
        req.filter(|_| clicked || enter).map(Action::Save)
    }

    fn ui_access(&mut self, ui: &mut Ui, model: &Model, people: &People, s: &Subject, supports_mentions: bool) -> Option<Action> {
        let Some(info) = self.access.info.clone() else {
            let Some(e) = &self.access.load_error else {
                kit::spinner(ui, 18.0);
                return None;
            };
            error_line(ui, e);
            ui.add_space(8.0);
            return kit::button(ui, ButtonKind::Secondary, "Повторить", None).clicked().then_some(Action::Reload);
        };
        let busy = self.access.edit.is_some();
        let mut action = None;
        if let Some(line) = sync_line(model, self.server, s.category, info.synced) {
            self.access.confirm_sync |= sync_row(ui, &line, info.synced, busy);
            ui.add_space(6.0);
        }
        if let Some(on) = self.private_card(ui, model, s, &info) {
            action = Some(Edit::Private(on));
        }
        if info.private {
            ui.add_space(12.0);
            action = self.quick_list(ui, model, people, s, &info).or(action);
        }
        ui.add_space(14.0);
        if section(ui, "Точные настройки", self.access.advanced) {
            self.access.advanced = !self.access.advanced;
        }
        if self.access.advanced {
            action = self.advanced(ui, model, people, s, &info, supports_mentions).or(action);
        }
        action.map(Action::Edit)
    }

    /// «Закрытый канал»; возвращает новое положение переключателя.
    fn private_card(&self, ui: &mut Ui, model: &Model, s: &Subject, info: &AccessInfo) -> Option<bool> {
        let p = t::p();
        let target = everyone(model, self.server)?;
        let old = row_of(&info.overwrites, target);
        let new = patched(old, patch_for(perm::VIEW_CHANNEL, if info.private_set { Tri::Neutral } else { Tri::Deny }));
        let block = change_block(model, self.server, s.perms, target, old, new);
        let (title, desc, hidden) = if s.kind == ObjectKind::Category {
            (
                "Закрытая категория",
                "Категорию и связанные с ней каналы видят только те, кого вы добавите. Владелец и роли с правом «Администратор» видят их всегда.",
                "Сейчас категория скрыта правами сервера",
            )
        } else {
            (
                "Закрытый канал",
                "Канал видят только те, кого вы добавите. Владелец и роли с правом «Администратор» видят его всегда.",
                "Сейчас канал скрыт правами сервера",
            )
        };
        let mut on = info.private_set;
        let mut changed = false;
        Frame::new().fill(p.bg).stroke(Stroke::new(1.0, p.border)).corner_radius(CornerRadius::same(kit::R_ROW)).inner_margin(Margin::symmetric(14, 12)).show(ui, |ui| {
            let w = ui.available_width();
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(w - 64.0);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(format!("{}  {title}", ph::LOCK_SIMPLE)).font(t::bold(14.5)).color(p.text));
                    ui.add(egui::Label::new(RichText::new(desc).size(12.5).color(p.text_muted)).wrap());
                    if info.private && !info.private_set {
                        ui.label(RichText::new(hidden).font(t::semibold(12.5)).color(p.text));
                    }
                    if let Some(why) = block {
                        note(ui, why);
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let free = block.is_none() && self.access.edit.is_none();
                    changed = ui.add_enabled_ui(free, |ui| kit::switch(ui, &mut on).changed()).inner;
                });
            });
        });
        changed.then_some(on)
    }

    /// «У кого есть доступ».
    fn quick_list(&mut self, ui: &mut Ui, model: &Model, people: &People, s: &Subject, info: &AccessInfo) -> Option<Edit> {
        let p = t::p();
        let busy = self.access.edit.is_some();
        let server = self.server;
        let bits = quick_bits(s.kind);
        let rows = quick_rows(model, server, &info.overwrites);
        let mut action = None;
        ui.horizontal(|ui| {
            caption(ui, "У кого есть доступ");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let button = kit::button_ex(ui, ButtonKind::Secondary, "Добавить", Some(ph::PLUS), !busy);
                let skip: Vec<AccessTarget> = rows.iter().map(|r| r.target).collect();
                let add = patch_for(bits, Tri::Allow);
                let block = |target| {
                    let old = row_of(&info.overwrites, target);
                    change_block(model, server, s.perms, target, old, patched(old, add))
                };
                if let Some(target) = self.access.add_popup(&button, AddTo::Quick, model, people, server, &skip, block) {
                    action = Some(Edit::Patch(target, add));
                }
            });
        });
        if rows.is_empty() {
            ui.label(RichText::new("Пока никого не добавили.").size(13.0).color(p.text_muted));
        }
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for r in &rows {
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::hover());
                ui.painter().hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, p.border));
                let shown = Shown::of(model, people, server, r);
                let end = shown.paint(ui, people, rect.left() + 18.0, rect.center().y, t::semibold(14.5), p.text, rect.width() - 190.0);
                let what = match r.target {
                    AccessTarget::Role(_) => "роль",
                    AccessTarget::User(_) if shown.departed => NOT_HERE,
                    AccessTarget::User(_) => "участник",
                };
                ui.painter().text(pos2(end + 8.0, rect.center().y), Align2::LEFT_CENTER, what, t::font(12.5), p.text_muted);
                let reset = patch_for(bits, Tri::Neutral);
                let old = Overwrite { allow: r.allow, deny: r.deny };
                let block = change_block(model, server, s.perms, r.target, old, patched(old, reset));
                let free = block.is_none() && !busy;
                let x = Rect::from_center_size(pos2(rect.right() - 18.0, rect.center().y), vec2(28.0, 28.0));
                let x_resp = ui.interact(x, resp.id.with("remove"), if free { Sense::click() } else { Sense::hover() });
                if free && x_resp.hovered() {
                    ui.painter().rect_filled(x, CornerRadius::same(8), p.row_active);
                }
                let color = match (free, x_resp.hovered()) {
                    (false, _) => p.text_faint.gamma_multiply(0.5),
                    (true, true) => p.text,
                    (true, false) => p.text_muted,
                };
                ui.painter().text(x.center(), Align2::CENTER_CENTER, ph::X, t::font(15.0), color);
                let clicked = x_resp.clicked();
                x_resp.on_hover_text(block.unwrap_or("Убрать доступ"));
                if clicked {
                    action = Some(Edit::Patch(r.target, reset));
                }
            }
        });
        if rows.iter().any(|r| matches!(r.target, AccessTarget::Role(_))) {
            ui.add_space(4.0);
            let hint = "Роль могут выдать те, кто управляет ролями. Чтобы этого избежать, добавляйте людей по одному";
            ui.add(egui::Label::new(RichText::new(hint).size(12.5).color(p.text_muted)).wrap());
        }
        action
    }

    /// «Точные настройки»: слева роли и люди, справа права выбранного.
    fn advanced(&mut self, ui: &mut Ui, model: &Model, people: &People, s: &Subject, info: &AccessInfo, supports_mentions: bool) -> Option<Edit> {
        let p = t::p();
        let server = self.server;
        let mut rows = sorted_rows(model, server, &info.overwrites, self.access.selected);
        if !rows.iter().any(|r| Some(r.target) == self.access.selected) {
            self.access.selected = rows.first().map(|r| r.target);
        }
        let mut action = None;
        let mut split = 0.0;
        let area = ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(180.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    caption(ui, "Роли и люди");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let button = kit::icon_button(ui, ph::PLUS, kit::IconState::Normal, "Добавить роль или человека");
                        let skip: Vec<AccessTarget> = rows.iter().map(|r| r.target).collect();
                        let block = |target| target_block(model, server, target);
                        if let Some(target) = self.access.add_popup(&button, AddTo::Advanced, model, people, server, &skip, block) {
                            // строка появится на сервере при первом изменении права
                            self.access.selected = Some(target);
                        }
                    });
                });
                rows = sorted_rows(model, server, &info.overwrites, self.access.selected);
                for r in &rows {
                    let active = Some(r.target) == self.access.selected;
                    if target_row(ui, model, people, server, r, active).clicked() {
                        self.access.selected = Some(r.target);
                    }
                }
            });
            split = ui.cursor().left() + 4.0;
            ui.add_space(16.0);
            ui.vertical(|ui| {
                if let Some(r) = rows.iter().find(|r| Some(r.target) == self.access.selected) {
                    action = self.editor(ui, model, s, info, r, supports_mentions);
                }
            });
        });
        ui.painter().vline(split, area.response.rect.y_range(), Stroke::new(1.0, p.border));
        action
    }

    /// Права выбранной роли или человека.
    fn editor(&mut self, ui: &mut Ui, model: &Model, s: &Subject, info: &AccessInfo, r: &AccessOverwrite, supports_mentions: bool) -> Option<Edit> {
        let server = self.server;
        let busy = self.access.edit.is_some();
        let old = Overwrite { allow: r.allow, deny: r.deny };
        let mut action = None;
        // общая причина — одна сверху, у прав — только своя
        let common = target_block(model, server, r.target);
        if let Some(why) = common {
            note(ui, why);
        } else if matches!(r.target, AccessTarget::User(id) if !is_member(model, server, id)) {
            note(ui, DEPARTED);
        }
        for (name, list) in groups(s.kind) {
            ui.add_space(8.0);
            caption(ui, name);
            for perm in roles_ui::visible_perms(list, supports_mentions) {
                let now = tri_of(old, perm.bit);
                let blocks = Tri::ALL.map(|to| bit_block(model, server, s.perms, r.target, perm.bit, now, to).filter(|_| to != now));
                if let Some(to) = perm_row(ui, perm, now, !busy, blocks, common) {
                    action = Some(Edit::Patch(r.target, patch_for(perm.bit, to)));
                }
            }
        }
        if Some(r.target) != everyone(model, server) {
            ui.add_space(12.0);
            let block = change_block(model, server, s.perms, r.target, old, Overwrite::default());
            let resp = kit::button_ex(ui, ButtonKind::Secondary, "Убрать настройки", Some(ph::TRASH), block.is_none() && !busy);
            let clicked = resp.clicked();
            if let Some(why) = block {
                resp.on_hover_text(why);
            }
            if clicked {
                if info.overwrites.iter().any(|o| o.target == r.target) {
                    action = Some(Edit::Delete(r.target));
                } else {
                    // выбрали, но ничего не меняли: строки на сервере ещё нет
                    self.access.selected = None;
                }
            }
        }
        action
    }

    /// Подтверждение «Синхронизировать».
    fn ui_confirm(&mut self, ctx: &egui::Context, model: &Model, s: &Subject) -> Option<Edit> {
        let a = &mut self.access;
        // пока окно открыто, канал могли связать или вынести из категории
        let Some(category) = s.category.filter(|_| a.info.as_ref().is_some_and(|i| !i.synced)) else {
            a.confirm_sync = false;
            return None;
        };
        if !a.confirm_sync {
            return None;
        }
        let name = category_name(model, self.server, category).map(|n| format!(" «{n}»")).unwrap_or_default();
        let (mut go, mut cancel) = (false, false);
        let busy = a.edit.is_some();
        let res = kit::modal(ctx, "channel-sync", "Синхронизировать права", 400.0, |ui| {
            ui.label(RichText::new(format!("Синхронизировать с категорией{name}?")).size(14.0));
            ui.label(RichText::new("Личные настройки канала заменятся правами категории.").size(13.0).color(t::p().text_muted));
            ui.add_space(18.0);
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                go = kit::button_ex(ui, ButtonKind::Primary, if busy { "Подождите…" } else { "Синхронизировать" }, None, !busy).clicked();
                cancel = kit::button(ui, ButtonKind::Ghost, "Отмена", None).clicked();
            });
        });
        if go || cancel || res == kit::ModalResult::Closed {
            a.confirm_sync = false;
        }
        go.then_some(Edit::Sync)
    }
}

impl AccessTab {
    /// Ошибки под вкладкой: сначала причина, почему правка не прошла.
    fn errors(&self) -> impl Iterator<Item = &str> {
        self.error.iter().chain(&self.read_error).map(String::as_str)
    }

    /// Окошко поиска под кнопкой; возвращает выбранное. block — почему роль или человека добавить нельзя.
    #[allow(clippy::too_many_arguments)]
    fn add_popup(
        &mut self,
        button: &Response,
        to: AddTo,
        model: &Model,
        people: &People,
        server: i64,
        skip: &[AccessTarget],
        block: impl Fn(AccessTarget) -> Option<&'static str>,
    ) -> Option<AccessTarget> {
        let id = egui::Id::new(("channel-add", to));
        let busy = self.edit.is_some();
        if button.clicked() {
            self.search.clear();
            self.focus_search = true;
        }
        if self.debug_add && (to == AddTo::Advanced) == self.advanced {
            self.debug_add = false;
            egui::Popup::open_id(&button.ctx, id);
        }
        let mut picked = None;
        egui::Popup::from_toggle_button_response(button).id(id).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            ui.set_width(300.0);
            let field = ui.add(kit::text_field(&mut self.search, 300.0).hint_text("Роль или участник"));
            if self.focus_search && !ui.is_sizing_pass() {
                self.focus_search = false;
                field.request_focus();
            }
            // размер постоянный: иначе окошко прыгало бы при поиске
            egui::ScrollArea::vertical().id_salt(to).max_height(230.0).min_scrolled_height(230.0).auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let found = candidates(model, server, &self.search, skip);
                if found.is_empty() {
                    ui.label(RichText::new("Никого не нашлось").size(13.0).color(t::p().text_muted));
                }
                for &target in found.iter().take(FOUND_MAX) {
                    if found_row(ui, model, people, server, target, block(target), busy) {
                        picked = Some(target);
                    }
                }
                if found.len() > FOUND_MAX {
                    ui.label(RichText::new(format!("Показаны первые {FOUND_MAX} — уточните поиск")).size(12.5).color(t::p().text_muted));
                }
                if !model.members.contains_key(&server) {
                    kit::spinner(ui, 18.0);
                }
            });
        });
        if picked.is_some() {
            egui::Popup::close_id(&button.ctx, id);
        }
        picked
    }
}

// ------------------------------------------------------------ детали

/// Роль или человек для показа.
struct Shown {
    name: String,
    /// None — роль.
    user: Option<PublicUser>,
    color: Option<u32>,
    departed: bool,
}

impl Shown {
    fn of(model: &Model, people: &People, server: i64, r: &AccessOverwrite) -> Self {
        match r.target {
            AccessTarget::Role(id) => {
                let role = role(model, server, id);
                Self { name: role.map(|r| r.name.clone()).unwrap_or_default(), user: None, color: role.and_then(|r| r.color), departed: false }
            }
            AccessTarget::User(id) => {
                let user = people.resolve(user_of(model, id, r.user.as_ref()));
                Self { name: user.shown_name().to_string(), departed: !is_member(model, server, id), user: Some(user), color: None }
            }
        }
    }

    /// Точка роли или аватар (центр — x) и имя не шире max_w; возвращает правый край имени.
    #[allow(clippy::too_many_arguments)]
    fn paint(&self, ui: &Ui, people: &People, x: f32, y: f32, font: egui::FontId, color: Color32, max_w: f32) -> f32 {
        let painter = ui.painter();
        match &self.user {
            Some(u) => people.paint(painter, pos2(x, y), 11.0, u, 0.0, self.departed),
            None => {
                painter.circle_filled(pos2(x, y), 5.0, self.color.map(t::rgb).unwrap_or(t::p().text_faint));
            }
        }
        let left = x + 18.0;
        left + crate::banner::paint_truncated(painter, pos2(left, y), Align2::LEFT_CENTER, &self.name, font, color, max_w)
    }
}

/// Строка списка слева в точных настройках.
fn target_row(ui: &mut Ui, model: &Model, people: &People, server: i64, r: &AccessOverwrite, active: bool) -> Response {
    let p = t::p();
    let shown = Shown::of(model, people, server, r);
    let h = if shown.departed { 46.0 } else { 36.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), kit::HOVER_S);
    let bg = if active { p.row_active } else { Color32::TRANSPARENT.lerp_to_gamma(p.row_hover, hover) };
    ui.painter().rect_filled(rect, CornerRadius::same(kit::R_ROW), bg);
    let fg = if active { p.text } else { p.text_muted.lerp_to_gamma(p.text, hover) };
    let font = if active { t::bold(14.5) } else { t::semibold(14.5) };
    let y = if shown.departed { rect.center().y - 8.0 } else { rect.center().y };
    shown.paint(ui, people, rect.left() + 18.0, y, font, fg, rect.width() - 46.0);
    if shown.departed {
        ui.painter().text(pos2(rect.left() + 36.0, y + 17.0), Align2::LEFT_CENTER, NOT_HERE, t::font(12.0), p.text_faint);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Найденная роль или человек; недоступное — серым с причиной. true — выбрали.
fn found_row(ui: &mut Ui, model: &Model, people: &People, server: i64, target: AccessTarget, block: Option<&str>, busy: bool) -> bool {
    let p = t::p();
    let free = block.is_none() && !busy;
    let h = if block.is_some() { 46.0 } else { 36.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), if free { Sense::click() } else { Sense::hover() });
    if free && resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(kit::R_ROW), p.row_hover);
    }
    let shown = Shown::of(model, people, server, &AccessOverwrite { target, allow: 0, deny: 0, user: None });
    let y = if block.is_some() { rect.center().y - 8.0 } else { rect.center().y };
    shown.paint(ui, people, rect.left() + 18.0, y, t::semibold(14.5), if free { p.text } else { p.text_faint }, rect.width() - 46.0);
    if let Some(why) = block {
        crate::banner::paint_truncated(ui.painter(), pos2(rect.left() + 36.0, y + 17.0), Align2::LEFT_CENTER, why, t::font(12.0), p.text_faint, rect.width() - 46.0);
    }
    let clicked = resp.clicked();
    match block {
        Some(why) => {
            resp.on_hover_text(why);
        }
        None if free => {
            resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        None => {}
    }
    clicked
}

/// Право: название и описание, справа — переключатель. common — причина, уже показанная сверху.
fn perm_row(ui: &mut Ui, perm: &PermInfo, now: Tri, enabled: bool, blocks: [Option<&str>; 3], common: Option<&str>) -> Option<Tri> {
    let p = t::p();
    let w = ui.available_width();
    // закрыты оба других положения — причина видна сразу, иначе она в подсказке
    let closed = Tri::ALL.iter().zip(blocks).all(|(to, b)| *to == now || b.is_some());
    let why = blocks.into_iter().flatten().next().filter(|why| closed && Some(*why) != common);
    let mut out = None;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width((w - kit::TRI_W - 20.0).max(120.0));
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.label(RichText::new(perm.name).font(t::semibold(14.5)).color(p.text));
            ui.add(egui::Label::new(RichText::new(perm.desc).size(12.5).color(p.text_muted)).wrap());
            if let Some(why) = why {
                note(ui, why);
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| out = kit::tri_switch(ui, now, enabled, blocks));
    });
    out
}

/// Строка связи с категорией; true — нажали «Синхронизировать» (кнопка есть только у несвязанного канала).
fn sync_row(ui: &mut Ui, text: &str, synced: bool, busy: bool) -> bool {
    let p = t::p();
    if synced {
        ui.add(egui::Label::new(RichText::new(text).size(13.0).color(p.text_muted)).wrap());
        return false;
    }
    let mut clicked = false;
    Frame::new().fill(p.warn_bg).stroke(Stroke::new(1.0, p.warn_border)).corner_radius(CornerRadius::same(kit::R_ROW)).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
        // текст переносится левее кнопки (для неё 200 px, высота 40) и стоит с ней по центру
        let w = ui.available_width();
        let text = ui.painter().layout(text.to_string(), t::font(13.0), p.text, w - 200.0);
        let (rect, _) = ui.allocate_exact_size(vec2(w, text.size().y.max(40.0)), Sense::hover());
        ui.painter().galley(pos2(rect.left(), rect.center().y - text.size().y / 2.0), text, p.text);
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::right_to_left(Align::Center)), |ui| {
            clicked = kit::button_ex(ui, ButtonKind::Secondary, "Синхронизировать", None, !busy).clicked();
        });
    });
    clicked
}

/// Заголовок раскрываемого раздела; true — нажали.
fn section(ui: &mut Ui, text: &str, open: bool) -> bool {
    let p = t::p();
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
    let color = if resp.hovered() { p.text } else { p.text_muted };
    let caret = if open { ph::CARET_DOWN } else { ph::CARET_RIGHT };
    ui.painter().text(pos2(rect.left() + 8.0, rect.center().y), Align2::CENTER_CENTER, caret, t::font(14.0), color);
    ui.painter().text(pos2(rect.left() + 22.0, rect.center().y), Align2::LEFT_CENTER, text, t::bold(14.5), p.text);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn caption(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text.to_uppercase()).font(t::bold(12.0)).color(t::p().text_faint));
}

/// Почему недоступно.
fn note(ui: &mut Ui, text: &str) {
    let text = RichText::new(format!("{}  {text}", ph::LOCK_SIMPLE)).size(12.0).color(t::p().text_faint);
    ui.add(egui::Label::new(text).wrap());
}

fn error_line(ui: &mut Ui, text: &str) {
    let text = RichText::new(format!("{}  {text}", ph::WARNING_CIRCLE)).size(13.0).color(t::p().danger_text);
    ui.add(egui::Label::new(text).wrap());
}

// ------------------------------------------------------------ отладка

/// «5» — канал, «cat:10» — категория (MURMUR_OPEN_CHANNEL_SETTINGS).
#[cfg(debug_assertions)]
pub fn debug_object(v: &str) -> Option<AccessObject> {
    match v.strip_prefix("cat:") {
        Some(id) => id.parse().ok().map(AccessObject::Category),
        None => v.parse().ok().map(AccessObject::Channel),
    }
}

#[cfg(debug_assertions)]
fn debug_setup(w: &mut Window) {
    let var = |name: &str| std::env::var(name).ok();
    if var("MURMUR_CHANNEL_TAB").as_deref() == Some("access") {
        w.tab = Tab::Access;
    }
    w.access.advanced = var("MURMUR_CHANNEL_ADVANCED").is_some();
    w.access.debug_add = var("MURMUR_CHANNEL_ADD").is_some();
    w.access.selected = var("MURMUR_CHANNEL_SELECT").and_then(|v| match v.split_once(':')? {
        ("role", id) => id.parse().ok().map(AccessTarget::Role),
        ("user", id) => id.parse().ok().map(AccessTarget::User),
        _ => None,
    });
    if var("MURMUR_CHANNEL_ERROR").is_some() {
        let text = "Так вы потеряете доступ к этим настройкам";
        w.access.error = Some(text.into());
        w.save_error = Some(text.into());
    }
    w.debug_scroll = var("MURMUR_CHANNEL_SCROLL").and_then(|v| v.parse().ok());
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{Category, Channel, ChannelKind, ChannelLayout, Member, Server};

    const ME: i64 = 5;
    const OWNER: i64 = 9;
    const VIEW: u32 = perm::VIEW_CHANNEL;
    const SEND: u32 = perm::SEND_MESSAGES;
    /// Мои права в объекте.
    const BITS: u32 = VIEW | SEND | perm::MANAGE_ROLES;
    const NONE: Overwrite = Overwrite { allow: 0, deny: 0 };
    const OBJ: AccessObject = AccessObject::Channel(1);
    use Tri::{Allow, Deny, Neutral};

    fn ov(allow: u32, deny: u32) -> Overwrite {
        Overwrite { allow, deny }
    }

    fn ch(id: i64, kind: ChannelKind, my_perms: Option<u32>) -> Channel {
        Channel { id, name: format!("c{id}"), kind, server_id: 1, category_id: None, position: 0, user_limit: None, my_perms, private: false, synced: false }
    }

    fn cat(id: i64, my_perms: Option<u32>) -> Category {
        Category { id, name: format!("k{id}"), position: 0, my_perms, private: false }
    }

    fn member(id: i64, name: &str, role_ids: Vec<i64>) -> Member {
        Member { user: PublicUser { id, name: name.into(), display_name: None, avatar: None }, role_ids, ..Default::default() }
    }

    /// Я (5) с ролями my_roles; владелец — 9; у 6 роль выше всех, у 7 — низшая, у 10 ролей нет.
    fn model(my_roles: &[i64]) -> Model {
        let role = |id: i64, name: &str, position: i32, permissions: u32| Role { id, name: name.into(), position, permissions, is_everyone: position == 0, ..Default::default() };
        let mut m = Model::with_me(ME);
        let roles = vec![
            role(8, "@everyone", 0, perm::EVERYONE_DEFAULT),
            role(13, "Гость", 1, 0),
            role(12, "Модератор", 2, perm::MANAGE_ROLES),
            role(11, "Начальник", 3, 0),
            role(14, "Администратор", 4, perm::ADMINISTRATOR),
        ];
        m.set_servers(vec![Server { id: 1, name: "s".into(), owner_id: OWNER, roles, my_role_ids: my_roles.to_vec(), ..Default::default() }]);
        m.set_members(1, vec![
            member(ME, "me", my_roles.to_vec()),
            member(6, "Борис", vec![11]),
            member(7, "анна", vec![13]),
            member(OWNER, "owner", vec![]),
            member(10, "вера", vec![]),
        ]);
        m
    }

    fn owner() -> Model {
        let mut m = model(&[]);
        m.me = Some(OWNER);
        m
    }

    fn set_channels(m: &mut Model, channels: Vec<Channel>) {
        m.set_layout(1, ChannelLayout { categories: vec![], channels });
    }

    fn row(target: AccessTarget, allow: u32, deny: u32) -> AccessOverwrite {
        AccessOverwrite { target, allow, deny, user: None }
    }

    fn info(overwrites: Vec<AccessOverwrite>) -> AccessInfo {
        AccessInfo { private: false, private_set: false, synced: true, overwrites }
    }

    const EVERYONE: AccessTarget = AccessTarget::Role(8);
    const GUEST: AccessTarget = AccessTarget::Role(13);

    #[test]
    fn tri_patch_roundtrip() {
        for start in [NONE, ov(SEND, 0), ov(0, SEND), ov(VIEW, perm::CONNECT)] {
            for to in Tri::ALL {
                let new = patched(start, patch_for(SEND, to));
                assert_eq!(tri_of(new, SEND), to, "{start:?} → {to:?}");
                assert_eq!(new.allow & new.deny, 0);
                assert_eq!((new.allow & !SEND, new.deny & !SEND), (start.allow & !SEND, start.deny & !SEND), "чужие биты не тронуты");
            }
        }
        assert_eq!(patch_for(SEND, Neutral), AccessPatch { allow: 0, deny: 0, clear: SEND });
    }

    #[test]
    fn quick_bits_by_kind() {
        assert_eq!(quick_bits(ObjectKind::Text), VIEW);
        assert_eq!(quick_bits(ObjectKind::Voice), VIEW | perm::CONNECT);
        assert_eq!(quick_bits(ObjectKind::Category), VIEW | perm::CONNECT);
    }

    #[test]
    fn groups_cover_object_bits() {
        for (kind, bits) in [
            (ObjectKind::Text, perm::channel_bits(ChannelKind::Text)),
            (ObjectKind::Voice, perm::channel_bits(ChannelKind::Voice)),
            (ObjectKind::Category, perm::CATEGORY_BITS),
        ] {
            let list: Vec<u32> = groups(kind).iter().flat_map(|(_, g)| g.iter().map(|p| p.bit)).collect();
            assert_eq!(list.iter().fold(0, |a, b| a | b), bits, "{kind:?}");
            assert_eq!(list.len() as u32, bits.count_ones(), "каждое право — один раз");
            let old = groups(kind).into_iter().flat_map(|(_, g)| roles_ui::visible_perms(g, false)).fold(0, |a, p| a | p.bit);
            assert_eq!(old, bits & !perm::MENTION_EVERYONE, "{kind:?}");
        }
    }

    /// Те же случаи, что в юнитах check_change на бэкенде.
    #[test]
    fn bit_block_matches_server_rules() {
        let m = model(&[12]);
        let block = |target, bit, now, to| bit_block(&m, 1, BITS, target, bit, now, to);
        let moves = [(Neutral, Allow), (Neutral, Deny), (Allow, Neutral), (Deny, Neutral), (Allow, Deny), (Deny, Allow)];
        let user = AccessTarget::User;
        let gone = user(77);
        for (now, to) in moves {
            // только свои биты — и права считаются в объекте, а не на сервере
            assert_eq!(block(GUEST, SEND, now, to), None, "{now:?} → {to:?}");
            assert_eq!(block(GUEST, perm::CONNECT, now, to), Some(roles_ui::NO_PERM));
            assert_eq!(bit_block(&m, 1, BITS | perm::CONNECT, GUEST, perm::CONNECT, now, to), None);
            // «Управлять правами» — только владелец и ADMINISTRATOR
            for target in [EVERYONE, GUEST, user(7), user(ME)] {
                assert_eq!(block(target, perm::MANAGE_ROLES, now, to), Some(ADMIN_ONLY));
            }
            // строго ниже меня
            for target in [AccessTarget::Role(12), AccessTarget::Role(11), user(6), user(OWNER)] {
                assert_eq!(block(target, SEND, now, to), Some(NOT_BELOW), "{target:?}");
            }
            for target in [EVERYONE, user(7), user(10)] {
                assert_eq!(block(target, SEND, now, to), None, "{target:?}");
            }
            // без единой роли
            let bare = model(&[]);
            assert_eq!(bit_block(&bare, 1, BITS, EVERYONE, SEND, now, to), Some(NEED_ROLE));
            assert_eq!(bit_block(&bare, 1, BITS, user(10), SEND, now, to), Some(NOT_BELOW));
            // в своей строке — только снять allow (роль для этого не нужна)
            let own = (now, to) != (Allow, Neutral);
            assert_eq!(block(user(ME), SEND, now, to), own.then_some(OWN_ROW), "{now:?} → {to:?}");
            assert_eq!(bit_block(&bare, 1, BITS, user(ME), SEND, now, to), own.then_some(OWN_ROW));
            assert_eq!(block(user(ME), perm::CONNECT, now, to), Some(roles_ui::NO_PERM), "чужой бит — и в своей строке");
            // владелец и ADMINISTRATOR — всё, кроме нового allow ушедшему
            for exempt in [owner(), model(&[14])] {
                for target in [EVERYONE, AccessTarget::Role(14), user(OWNER), user(ME)] {
                    for bit in [SEND, perm::MANAGE_ROLES] {
                        assert_eq!(bit_block(&exempt, 1, perm::ALL, target, bit, now, to), None);
                    }
                }
                assert_eq!(bit_block(&exempt, 1, perm::ALL, gone, SEND, now, to), (to == Allow).then_some(DEPARTED));
            }
            assert_eq!(block(gone, SEND, now, to), (to == Allow).then_some(DEPARTED));
        }
        assert_eq!(block(AccessTarget::Role(99), SEND, Neutral, Allow), Some(NO_ROLE));
    }

    #[test]
    fn target_block_by_position() {
        let m = model(&[12]);
        assert_eq!(target_block(&m, 1, GUEST), None);
        assert_eq!(target_block(&m, 1, EVERYONE), None);
        assert_eq!(target_block(&m, 1, AccessTarget::User(6)), Some(NOT_BELOW));
        assert_eq!(target_block(&m, 1, AccessTarget::User(ME)), Some(OWN_ROW));
        assert_eq!(target_block(&model(&[]), 1, EVERYONE), Some(NEED_ROLE));
        assert_eq!(target_block(&owner(), 1, AccessTarget::User(OWNER)), None);
    }

    #[test]
    fn departed_needs_loaded_members() {
        let mut m = model(&[12]);
        assert!(!is_member(&m, 1, 77));
        assert!(is_member(&m, 1, 7) && is_member(&m, 1, OWNER));
        m.members.clear();
        assert!(is_member(&m, 1, 77), "список ещё не загружен — решает сервер");
    }

    #[test]
    fn tabs_follow_channel_perms() {
        let mut m = owner(); // права сервера есть все — решают права объекта
        let mc = perm::MANAGE_CHANNELS;
        let mr = perm::MANAGE_ROLES;
        for (perms, expect) in [
            (Some(VIEW), vec![]),
            (Some(VIEW | mc), vec![Tab::Main]),
            (Some(VIEW | mr), vec![Tab::Access]),
            (Some(VIEW | mc | mr), vec![Tab::Main, Tab::Access]),
            (None, vec![Tab::Main]), // старый бэкенд: права сервера, «Доступа» нет
        ] {
            m.set_layout(1, ChannelLayout { categories: vec![cat(2, perms)], channels: vec![ch(1, ChannelKind::Text, perms)] });
            assert_eq!(tabs(&m, 1, OBJ), expect, "{perms:?}");
            assert_eq!(tabs(&m, 1, AccessObject::Category(2)), expect, "{perms:?}");
        }
        assert!(tabs(&m, 1, AccessObject::Channel(99)).is_empty());
    }

    #[test]
    fn rows_sorted_everyone_last() {
        let m = model(&[12]);
        let u = AccessTarget::User;
        let mut gone = row(u(77), 0, SEND);
        gone.user = Some(PublicUser { id: 77, name: "Гена".into(), ..Default::default() });
        let list = vec![row(EVERYONE, 0, VIEW), row(u(6), VIEW, 0), row(GUEST, VIEW, 0), gone, row(AccessTarget::Role(11), VIEW, 0), row(u(7), VIEW, 0), row(AccessTarget::Role(99), VIEW, 0)];
        let order = |selected| sorted_rows(&m, 1, &list, selected).iter().map(|r| r.target).collect::<Vec<_>>();
        let all = vec![AccessTarget::Role(11), GUEST, u(7), u(6), u(77), EVERYONE];
        assert_eq!(order(None), all, "роли сверху вниз, люди по имени, @everyone; удалённой роли нет");
        assert_eq!(order(Some(AccessTarget::Role(12)))[1], AccessTarget::Role(12), "выбранный без строки тоже виден");
        assert_eq!(order(Some(u(88))), all, "выбранный, которого нет на сервере, не появляется");
        let only: Vec<_> = sorted_rows(&m, 1, &[], None);
        assert_eq!(only, vec![row(EVERYONE, 0, 0)], "@everyone есть всегда");
        let quick: Vec<_> = quick_rows(&m, 1, &list).iter().map(|r| r.target).collect();
        assert_eq!(quick, vec![AccessTarget::Role(11), GUEST, u(7), u(6)]);
    }

    #[test]
    fn search_ignores_case_and_skips_listed() {
        let mut m = model(&[12]);
        m.members.get_mut(&1).unwrap()[4].user.display_name = Some("Василиса".into());
        let find = |q: &str, skip: &[AccessTarget]| candidates(&m, 1, q, skip);
        assert_eq!(find(" ВЕР", &[]), vec![AccessTarget::User(10)], "по логину");
        assert_eq!(find("василиса", &[]), vec![AccessTarget::User(10)], "и по имени");
        assert_eq!(find("гость", &[]), vec![GUEST]);
        assert!(find("гость", &[GUEST]).is_empty());
        assert!(!find("", &[]).contains(&EVERYONE));
        assert_eq!(find("", &[])[0], AccessTarget::Role(14), "сначала роли сверху вниз");
    }

    #[test]
    fn sync_line_hides_invisible_category() {
        let mut m = model(&[12]);
        let line = |m: &Model, category, synced| sync_line(m, 1, category, synced);
        m.set_layout(1, ChannelLayout { categories: vec![cat(2, Some(VIEW)), cat(3, Some(0))], channels: vec![] });
        assert_eq!(line(&m, None, false), None);
        assert_eq!(line(&m, Some(2), true), Some("Права как в категории «k2»".into()));
        assert_eq!(line(&m, Some(2), false), Some("Права настроены отдельно от категории «k2»".into()));
        assert_eq!(line(&m, Some(3), false), Some("Права настроены отдельно от категории".into()));
        assert_eq!(line(&m, Some(99), false), Some("Права настроены отдельно от категории".into()));
    }

    #[test]
    fn optimistic_edit_matches_backend() {
        let mut m = model(&[12]);
        let mut i = info(vec![row(GUEST, VIEW, 0)]);
        apply_edit(&m, 1, &mut i, Edit::Private(true));
        assert!(i.private && i.private_set && !i.synced);
        assert_eq!(row_of(&i.overwrites, EVERYONE), ov(0, VIEW));
        apply_edit(&m, 1, &mut i, Edit::Private(false));
        assert!(!i.private && !i.private_set);
        assert!(i.overwrites.iter().all(|r| r.target != EVERYONE), "пустая строка удаляется");
        // «Видеть каналы» снято на сервере: переключатель выключен, замок остаётся
        m.servers[0].roles[0].permissions &= !VIEW;
        apply_edit(&m, 1, &mut i, Edit::Private(true));
        apply_edit(&m, 1, &mut i, Edit::Private(false));
        assert!(i.private && !i.private_set);
        apply_edit(&m, 1, &mut i, Edit::Patch(GUEST, patch_for(VIEW, Neutral)));
        assert!(i.overwrites.is_empty());
        let mut same = info(vec![row(GUEST, VIEW, 0)]);
        apply_edit(&m, 1, &mut same, Edit::Patch(GUEST, patch_for(VIEW, Allow)));
        assert!(same.synced, "ничего не изменилось — связь осталась");
        apply_edit(&m, 1, &mut same, Edit::Delete(GUEST));
        assert!(same.overwrites.is_empty() && !same.synced);
    }

    #[test]
    fn draft_keeps_typing_and_follows_untouched() {
        let mut d = Draft::new("старое");
        d.follow("новое");
        assert_eq!(d.text, "новое", "нетронутое поле следует за моделью");
        d.text = "печатаю".into();
        d.follow("чужое");
        assert_eq!((d.text.as_str(), d.base.as_str()), ("печатаю", "чужое"));
        d.text = " моё ".into();
        d.saved("моё", false);
        assert_eq!((d.text.as_str(), d.base.as_str()), ("моё", "моё"));
        // раскладка новее ответа не затирается, а напечатанное после отправки остаётся
        d.text = "ещё".into();
        d.follow("другое");
        d.saved("ещё", true);
        assert_eq!((d.text.as_str(), d.base.as_str()), ("другое", "другое"));
        d.text = "печатаю".into();
        d.saved("ещё", true);
        assert_eq!((d.text.as_str(), d.base.as_str()), ("печатаю", "другое"));
    }

    #[test]
    fn only_changed_fields_are_sent() {
        let (mut name, mut limit) = (Draft::new("имя"), Draft::new("8"));
        let req = |name: &Draft, limit: &Draft| changes(ObjectKind::Voice, name, limit);
        let r = req(&name, &limit).unwrap();
        assert!(r.name.is_none() && r.user_limit.is_none());
        name.text = " новое ".into();
        let r = req(&name, &limit).unwrap();
        assert_eq!((r.name.as_deref(), r.user_limit), (Some("новое"), None), "лимит не трогаем");
        limit.text = "".into();
        assert_eq!(req(&name, &limit).unwrap().user_limit, Some(None), "снять лимит");
        limit.text = "100".into();
        assert!(req(&name, &limit).is_err());
        assert!(changes(ObjectKind::Text, &name, &limit).is_ok(), "у текстового лимита нет");
        name.text = "  ".into();
        assert!(changes(ObjectKind::Text, &name, &limit).is_err());
    }

    // ------------------------------------------------------------ окно

    const BOTH: u32 = VIEW | perm::MANAGE_CHANNELS | perm::MANAGE_ROLES;

    /// Окно канала 1 на вкладке «Доступ»; рантайм не крутится — запросы никуда не уходят.
    fn opened(perms: u32) -> (tokio::runtime::Runtime, ChannelSettings, Model) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut s = ChannelSettings::new(rt.handle().clone(), egui::Context::default(), Api::new("http://127.0.0.1:9", None));
        let mut m = model(&[12]);
        set_channels(&mut m, vec![ch(1, ChannelKind::Text, Some(perms))]);
        s.open(OBJ, 1);
        s.window.as_mut().unwrap().tab = Tab::Access;
        s.poll(&m);
        (rt, s, m)
    }

    fn access(s: &ChannelSettings) -> &AccessTab {
        &s.window.as_ref().unwrap().access
    }

    fn fetched(s: &mut ChannelSettings, m: &Model, req: u64, res: ApiResult<AccessInfo>) {
        s.tx.send(Ev::Fetched(req, OBJ, res)).unwrap();
        s.poll(m);
    }

    fn errors(s: &ChannelSettings) -> Vec<&str> {
        access(s).errors().collect()
    }

    fn fail(code: &str, detail: &str) -> ApiError {
        ApiError { code: code.into(), message: "общий текст".into(), detail: detail.into() }
    }

    #[test]
    fn stale_access_responses_are_ignored() {
        let (_rt, mut s, m) = opened(BOTH);
        let first = access(&s).fetch.expect("доступ грузится при открытии вкладки");
        s.on_layout(2);
        assert_eq!(access(&s).fetch, Some(first), "чужой сервер");
        s.on_layout(1);
        let second = access(&s).fetch.unwrap();
        assert_ne!(first, second);
        fetched(&mut s, &m, first, Ok(info(vec![])));
        assert!(access(&s).info.is_none(), "ответ на прежний запрос");
        s.tx.send(Ev::Fetched(second, AccessObject::Category(1), Ok(info(vec![])))).unwrap();
        s.poll(&m);
        assert!(access(&s).info.is_none(), "другой объект");
        fetched(&mut s, &m, second, Ok(info(vec![])));
        assert!(access(&s).info.is_some());
        // окно открыли заново — ответы прежнего не подходят
        s.open(OBJ, 1);
        fetched(&mut s, &m, second, Ok(info(vec![])));
        assert!(access(&s).info.is_none());
    }

    #[test]
    fn failed_edit_rolls_back_and_layout_waits_for_it() {
        let (_rt, mut s, m) = opened(BOTH);
        let saved = info(vec![row(GUEST, VIEW, 0)]);
        let req = access(&s).fetch.unwrap();
        fetched(&mut s, &m, req, Ok(saved.clone()));
        s.window.as_mut().unwrap().access.selected = Some(GUEST);
        s.send(&m, Edit::Delete(GUEST));
        let edit = access(&s).edit.unwrap();
        assert_eq!(access(&s).selected, None);
        assert!(access(&s).info.as_ref().unwrap().overwrites.is_empty(), "видно сразу");
        s.send(&m, Edit::Private(true));
        assert_eq!(access(&s).edit, Some(edit), "правки — по одной");
        s.on_layout(1);
        assert!(access(&s).fetch.is_none(), "перечитать — после правки");
        s.tx.send(Ev::Edited(edit, OBJ, Err(fail("validation", "так вы потеряете доступ")))).unwrap();
        s.poll(&m);
        let a = access(&s);
        assert_eq!((a.info.as_ref(), a.edit), (Some(&saved), None));
        assert_eq!(a.selected, Some(GUEST), "неубранный снова выбран");
        assert_eq!(a.error.as_deref(), Some("Так вы потеряете доступ"), "текст сервера, с большой буквы");
        let refetch = a.fetch.expect("после ошибки состояние перечитывается");
        fetched(&mut s, &m, refetch, Ok(saved));
        assert!(access(&s).error.is_some(), "перечитывание не прячет ошибку");
        // успешный ответ заменяет состояние
        s.send(&m, Edit::Private(true));
        assert!(access(&s).error.is_none());
        let edit = access(&s).edit.unwrap();
        let answer = AccessInfo { private: true, private_set: true, synced: false, overwrites: vec![row(AccessTarget::User(ME), VIEW, 0)] };
        s.tx.send(Ev::Edited(edit, OBJ, Ok(answer.clone()))).unwrap();
        s.poll(&m);
        assert_eq!(access(&s).info.as_ref(), Some(&answer));
        assert!(access(&s).fetch.is_none(), "раскладка не приходила — перечитывать нечего");
    }

    #[test]
    fn edit_supersedes_running_fetch() {
        let (_rt, mut s, m) = opened(BOTH);
        let req = access(&s).fetch.unwrap();
        fetched(&mut s, &m, req, Ok(info(vec![])));
        s.on_layout(1);
        let old = access(&s).fetch.unwrap();
        s.send(&m, Edit::Private(true));
        fetched(&mut s, &m, old, Ok(info(vec![])));
        assert!(access(&s).info.as_ref().unwrap().private_set, "ответ до правки её не затирает");
        let edit = access(&s).edit.unwrap();
        s.tx.send(Ev::Edited(edit, OBJ, Ok(info(vec![])))).unwrap();
        s.poll(&m);
        assert!(access(&s).fetch.is_some(), "отменённое чтение повторяется");
    }

    #[test]
    fn denied_fetch_leaves_access_tab() {
        for code in ["not_found", "forbidden"] {
            let (_rt, mut s, m) = opened(BOTH);
            let req = access(&s).fetch.unwrap();
            fetched(&mut s, &m, req, Err(fail(code, "")));
            assert_eq!(s.window.as_ref().map(|w| w.tab), Some(Tab::Main), "{code}");
            let (_rt, mut s, m) = opened(VIEW | perm::MANAGE_ROLES);
            let req = access(&s).fetch.unwrap();
            fetched(&mut s, &m, req, Err(fail(code, "")));
            assert!(!s.is_open(), "{code}");
        }
        let (_rt, mut s, m) = opened(BOTH);
        let req = access(&s).fetch.unwrap();
        fetched(&mut s, &m, req, Err(fail("network", "")));
        assert_eq!(access(&s).load_error.as_deref(), Some("общий текст"));
        assert!(access(&s).fetch.is_none(), "сам не повторяет");
    }

    #[test]
    fn failed_reload_keeps_edit_error() {
        let (_rt, mut s, m) = opened(BOTH);
        let req = access(&s).fetch.unwrap();
        fetched(&mut s, &m, req, Ok(info(vec![])));
        s.send(&m, Edit::Private(true));
        let edit = access(&s).edit.unwrap();
        s.tx.send(Ev::Edited(edit, OBJ, Err(fail("forbidden", "нельзя")))).unwrap();
        s.poll(&m);
        let req = access(&s).fetch.unwrap();
        fetched(&mut s, &m, req, Err(fail("network", "")));
        assert_eq!(errors(&s), ["Нельзя", "общий текст"], "причина отказа не затёрта");
        s.on_layout(1);
        let req = access(&s).fetch.unwrap();
        fetched(&mut s, &m, req, Ok(info(vec![])));
        assert_eq!(errors(&s), ["Нельзя"], "успешное чтение убирает только ошибку чтения");
    }

    /// Канал 1 с таким названием — как после события раскладки.
    fn rename(m: &mut Model, name: &str) {
        set_channels(m, vec![Channel { name: name.into(), ..ch(1, ChannelKind::Text, Some(BOTH)) }]);
    }

    fn name_draft(s: &ChannelSettings) -> (&str, &str) {
        let (name, _) = s.window.as_ref().unwrap().form.as_ref().unwrap();
        (&name.text, &name.base)
    }

    #[test]
    fn quick_rename_back_resets_base() {
        for events_first in [false, true] {
            let (_rt, mut s, mut m) = opened(BOTH);
            rename(&mut m, "А");
            s.poll(&m);
            s.window.as_mut().unwrap().form.as_mut().unwrap().0.text = " Б ".into();
            s.save(UpdateChannelRequest { name: Some("Б".into()), user_limit: None });
            let saved = Ev::Saved(s.last_req, OBJ, Ok(()));
            if events_first {
                // обе раскладки и ответ — в одном кадре
                rename(&mut m, "Б");
                rename(&mut m, "А");
                s.tx.send(saved).unwrap();
            } else {
                s.tx.send(saved).unwrap();
                s.poll(&m);
                assert_eq!(name_draft(&s), ("Б", "Б"), "ответ раньше раскладки: старое название не возвращается");
                rename(&mut m, "Б");
                rename(&mut m, "А");
            }
            s.poll(&m);
            assert_eq!(name_draft(&s), ("А", "А"), "раскладки раньше ответа: {events_first}");
        }
    }

    #[test]
    fn window_follows_rights() {
        let (_rt, mut s, mut m) = opened(BOTH);
        set_channels(&mut m, vec![ch(1, ChannelKind::Text, Some(VIEW | perm::MANAGE_CHANNELS))]);
        s.poll(&m);
        assert_eq!(s.window.as_ref().map(|w| w.tab), Some(Tab::Main));
        set_channels(&mut m, vec![ch(1, ChannelKind::Text, Some(VIEW | perm::MANAGE_ROLES))]);
        s.poll(&m);
        assert_eq!(s.window.as_ref().map(|w| w.tab), Some(Tab::Access));
        assert!(access(&s).fetch.is_some(), "доступ вернулся — грузим заново");
        set_channels(&mut m, vec![ch(1, ChannelKind::Text, Some(VIEW))]);
        s.poll(&m);
        assert!(!s.is_open(), "обеих вкладок нет");
        let (_rt, mut s, mut m) = opened(BOTH);
        set_channels(&mut m, vec![]);
        s.poll(&m);
        assert!(!s.is_open(), "канала нет");
    }

    // ------------------------------------------------------------ вёрстка

    /// Окно рисуется без экрана, на демо-данных (они есть только в отладочной сборке).
    #[cfg(debug_assertions)]
    mod layout {
        use super::*;

        const MIN: egui::Vec2 = vec2(880.0, 560.0); // наименьший размер окна программы

        /// Окно с демо-данными; перед показом его можно настроить.
        struct Screen {
            _rt: tokio::runtime::Runtime,
            ctx: egui::Context,
            settings: ChannelSettings,
            model: Model,
            people: People,
            out: egui::FullOutput,
        }

        impl Screen {
            fn new(obj: AccessObject, setup: impl FnOnce(&mut Window)) -> Self {
                let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
                let ctx = egui::Context::default();
                t::install_for_test(&ctx);
                let api = Api::new("http://127.0.0.1:9", None);
                let mut settings = ChannelSettings::new(rt.handle().clone(), ctx.clone(), api.clone());
                let people = People::new(rt.handle().clone(), ctx.clone(), api);
                let mut model = model(&[12]);
                model.me = Some(OWNER);
                for (role, id) in model.servers[0].roles.iter_mut().zip([1, 2, 3, 4, 5]) {
                    role.id = id; // роли демо-данных
                }
                let (layout, access) = crate::channel_demo::data(&model, 1);
                model.set_layout(1, layout);
                settings.set_demo(access);
                settings.open(obj, 1);
                setup(settings.window.as_mut().unwrap());
                let mut s = Self { _rt: rt, ctx, settings, model, people, out: Default::default() };
                s.frames(vec![]);
                s
            }

            /// Кадр с событиями и ещё пара — чтобы всё встало на места.
            fn frames(&mut self, events: Vec<egui::Event>) {
                let mut events = Some(events);
                for _ in 0..4 {
                    let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), MIN)), events: events.take().unwrap_or_default(), ..Default::default() };
                    let (settings, model, people) = (&mut self.settings, &self.model, &self.people);
                    self.out = self.ctx.run_ui(input, |ui| settings.ui(ui.ctx(), model, people, true));
                    self.out.textures_delta.clear(); // рисовать нечем
                }
            }

            fn esc(&mut self) {
                let key = |pressed| egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed, repeat: false, modifiers: Default::default() };
                self.frames(vec![key(true), key(false)]);
            }

            fn click(&mut self, pos: egui::Pos2) {
                let button = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
                self.frames(vec![egui::Event::PointerMoved(pos)]);
                self.frames(vec![button(true)]);
                self.frames(vec![button(false)]);
            }

            /// Где нарисован текст, начинающийся с `start`.
            fn text(&self, start: &str) -> Rect {
                fn find(shape: &egui::Shape, start: &str) -> Option<Rect> {
                    match shape {
                        egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, start)),
                        egui::Shape::Text(tx) if tx.galley.text().starts_with(start) => Some(tx.galley.rect.translate(tx.pos.to_vec2())),
                        _ => None,
                    }
                }
                self.out.shapes.iter().find_map(|s| find(&s.shape, start)).unwrap_or_else(|| panic!("нет текста «{start}»"))
            }

            fn rect(&self) -> Rect {
                self.ctx.memory(|m| m.area_rect(egui::Id::new("channel-settings"))).unwrap()
            }
        }

        #[test]
        fn window_fits_minimum_size() {
            let long = "очень длинная ошибка сервера ".repeat(5);
            for obj in [AccessObject::Channel(5), AccessObject::Channel(7), AccessObject::Category(12)] {
                for tab in [Tab::Main, Tab::Access] {
                    for advanced in [false, true] {
                        let s = Screen::new(obj, |w| {
                            w.tab = tab;
                            w.access.advanced = advanced;
                            w.access.error = Some(long.clone());
                        w.access.read_error = Some(long.clone());
                            w.save_error = Some(long.clone());
                        });
                        let screen = Rect::from_min_size(pos2(0.0, 0.0), MIN);
                        assert!(screen.contains_rect(s.rect()), "{obj:?} {tab:?} {advanced}: {:?}", s.rect());
                    }
                }
            }
        }

        #[test]
        fn opened_window_starts_at_top() {
            let access = |w: &mut Window| {
                w.tab = Tab::Access;
                w.access.advanced = true;
            };
            let title = |s: &Screen| s.text("У КОГО ЕСТЬ ДОСТУП").top();
            let top = title(&Screen::new(AccessObject::Channel(5), access));
            let mut s = Screen::new(AccessObject::Channel(5), |w| {
                access(w);
                w.debug_scroll = Some(150.0);
            });
            assert!(title(&s) < top - 100.0, "прокручено");
            s.settings.open(AccessObject::Channel(8), 1);
            access(s.settings.window.as_mut().unwrap());
            s.frames(vec![]);
            let other = title(&s);
            let fresh = title(&Screen::new(AccessObject::Channel(8), access));
            assert_eq!(other, fresh, "другой канал — сверху");
            s.settings.open(AccessObject::Channel(5), 1);
            access(s.settings.window.as_mut().unwrap());
            s.frames(vec![]);
            assert_eq!(title(&s), top, "тот же канал заново — тоже");
        }

        #[test]
        fn sync_text_is_centred_and_clear_of_button() {
            let long = "Ш".repeat(limits::CATEGORY_NAME_MAX);
            for name in ["Команда", "Очень длинное название категории из многих слов", long.as_str()] {
                let mut s = Screen::new(AccessObject::Channel(5), |w| w.tab = Tab::Access);
                s.model.layouts.get_mut(&1).unwrap().categories.iter_mut().find(|c| c.id == 10).unwrap().name = name.into();
                s.frames(vec![]);
                let (text, button) = (s.text("Права настроены отдельно"), s.text("Синхронизировать"));
                assert!((text.center().y - button.center().y).abs() < 1.0, "{name}: {text:?} {button:?}");
                // у кнопки 18 px полей вокруг текста
                assert!(text.right() <= button.left() - 18.0, "{name}: {text:?} {button:?}");
            }
        }

        #[test]
        fn search_popup_closes_before_window() {
            for advanced in [false, true] {
                let open = || {
                    let s = Screen::new(AccessObject::Channel(5), |w| {
                        w.tab = Tab::Access;
                        w.access.advanced = advanced;
                        w.access.debug_add = true;
                    });
                    assert!(egui::Popup::is_any_open(&s.ctx));
                    s
                };
                let mut s = open();
                s.esc();
                assert!(!egui::Popup::is_any_open(&s.ctx) && s.settings.is_open(), "первый Esc — окошко");
                s.esc();
                assert!(!s.settings.is_open(), "второй — окно");
                let mut s = open();
                s.click(pos2(4.0, 4.0));
                assert!(!egui::Popup::is_any_open(&s.ctx) && s.settings.is_open(), "щелчок мимо — тоже");
                s.click(pos2(4.0, 4.0));
                assert!(!s.settings.is_open());
            }
        }

        #[test]
        fn confirm_closes_before_window() {
            let mut s = Screen::new(AccessObject::Channel(5), |w| {
                w.tab = Tab::Access;
                w.access.confirm_sync = true;
            });
            s.esc();
            assert!(s.settings.window.as_ref().is_some_and(|w| !w.access.confirm_sync));
            s.esc();
            assert!(!s.settings.is_open());
        }
    }
}

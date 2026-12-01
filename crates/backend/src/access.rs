//! Доступ к каналам и категориям (роли, этап 2). Снимок сервера читается в одной транзакции; из него считаются
//! права человека, список видящих канал и раскладка. Кэша между запросами нет; сам расчёт — proto::perm::in_channel.
//! Здесь же — кому уходят события каналов (`publish_channel`, `publish_roster`) и пересчёт после изменений (`changed`).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError, Weak},
};

use proto::{
    AccessTarget, Category, Channel, ChannelKind, ChannelLayout, Message, ServerEvent, VoiceRoster,
    perm::{self, Overwrite},
};
use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};

use crate::{
    AppState,
    db::ChannelRow,
    error::{AppError, AppResult},
    events::{Audience, publish},
    now,
    perm::{MemberCtx, mask},
    voice,
};

/// То, у чего есть свои права: канал или категория сервера.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Object {
    Channel(i64),
    Category(i64),
}

/// Права одного объекта.
struct Node {
    /// Биты, которые его строки вправе менять.
    bits: u32,
    rows: Vec<(AccessTarget, Overwrite)>,
}

/// Снимок доступа одного сервера.
pub struct Access {
    server_id: i64,
    owner_id: i64,
    everyone_id: i64,
    everyone_perms: u32,
    /// Роли без @everyone: id → (позиция, права).
    roles: HashMap<i64, (i32, u32)>,
    /// Участники: id → роли без @everyone, по убыванию позиции.
    members: BTreeMap<i64, Vec<i64>>,
    /// Каналы и категории по порядку, уже с `private`; `my_perms` заполняется при выдаче человеку.
    channels: Vec<Channel>,
    categories: Vec<Category>,
    nodes: HashMap<Object, Node>,
}

/// Строка прав из базы: (id объекта, role_id, user_id, allow, deny).
type OverwriteRow = (i64, Option<i64>, Option<i64>, i64, i64);

impl Access {
    /// Прочитать снимок через `conn`. Чтобы он был цельным, вызывающий держит открытую транзакцию. Нет сервера — NotFound.
    pub async fn load(conn: &mut SqliteConnection, server_id: i64) -> AppResult<Access> {
        let head: Option<(i64, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT s.owner_id, e.id, e.permissions
             FROM servers s LEFT JOIN server_roles e ON e.server_id = s.id AND e.is_default = 1
             WHERE s.id = ?",
        )
        .bind(server_id)
        .fetch_optional(&mut *conn)
        .await?;
        let (owner_id, everyone_id, everyone_perms) = head.ok_or(AppError::NotFound)?;
        // NotFound — только «сервера нет»: испорченный сервер нельзя принять за удалённый
        let (Some(everyone_id), Some(everyone_perms)) = (everyone_id, everyone_perms) else {
            return Err(AppError::Internal(anyhow::anyhow!("у сервера {server_id} нет @everyone")));
        };
        let roles: Vec<(i64, i32, i64)> =
            sqlx::query_as("SELECT id, position, permissions FROM server_roles WHERE server_id = ? AND is_default = 0")
                .bind(server_id)
                .fetch_all(&mut *conn)
                .await?;
        let ids: Vec<i64> = sqlx::query_scalar("SELECT user_id FROM server_members WHERE server_id = ?")
            .bind(server_id)
            .fetch_all(&mut *conn)
            .await?;
        let mut members: BTreeMap<i64, Vec<i64>> = ids.into_iter().map(|id| (id, Vec::new())).collect();
        let pairs: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT mr.user_id, mr.role_id
             FROM server_member_roles mr JOIN server_roles r ON r.id = mr.role_id
             WHERE mr.server_id = ?1 AND r.server_id = ?1 AND r.is_default = 0
             ORDER BY r.position DESC",
        )
        .bind(server_id)
        .fetch_all(&mut *conn)
        .await?;
        for (user, role) in pairs {
            if let Some(list) = members.get_mut(&user) {
                list.push(role);
            }
        }
        let channels: Vec<ChannelRow> = sqlx::query_as(
            "SELECT id, name, kind, server_id, category_id, position, user_limit, perms_synced
             FROM channels WHERE server_id = ? ORDER BY position, id",
        )
        .bind(server_id)
        .fetch_all(&mut *conn)
        .await?;
        let channels = channels.into_iter().map(Channel::try_from).collect::<AppResult<Vec<_>>>()?;
        let categories: Vec<(i64, String, i32)> =
            sqlx::query_as("SELECT id, name, position FROM channel_categories WHERE server_id = ? ORDER BY position, id")
                .bind(server_id)
                .fetch_all(&mut *conn)
                .await?;
        let categories: Vec<Category> = categories
            .into_iter()
            .map(|(id, name, position)| Category { id, name, position, my_perms: None, private: false })
            .collect();

        let node = |bits| Node { bits, rows: Vec::new() };
        let mut nodes: HashMap<Object, Node> = HashMap::new();
        nodes.extend(channels.iter().map(|c| (Object::Channel(c.id), node(perm::channel_bits(c.kind)))));
        nodes.extend(categories.iter().map(|c| (Object::Category(c.id), node(perm::CATEGORY_BITS))));
        let rows: Vec<OverwriteRow> = sqlx::query_as(
            "SELECT o.channel_id, o.role_id, o.user_id, o.allow, o.deny
             FROM channel_overwrites o JOIN channels c ON c.id = o.channel_id WHERE c.server_id = ? ORDER BY o.rowid",
        )
        .bind(server_id)
        .fetch_all(&mut *conn)
        .await?;
        add_rows(&mut nodes, Object::Channel, rows)?;
        let rows: Vec<OverwriteRow> = sqlx::query_as(
            "SELECT o.category_id, o.role_id, o.user_id, o.allow, o.deny
             FROM category_overwrites o JOIN channel_categories c ON c.id = o.category_id WHERE c.server_id = ? ORDER BY o.rowid",
        )
        .bind(server_id)
        .fetch_all(&mut *conn)
        .await?;
        add_rows(&mut nodes, Object::Category, rows)?;

        let mut access = Access {
            server_id,
            owner_id,
            everyone_id,
            everyone_perms: mask(everyone_perms, everyone_id)?,
            roles: roles.into_iter().map(|(id, pos, perms)| Ok((id, (pos, mask(perms, id)?)))).collect::<AppResult<_>>()?,
            members,
            channels: Vec::new(),
            categories: Vec::new(),
            nodes,
        };
        // Замок от человека не зависит — считается один раз на снимок.
        access.channels = channels.into_iter().map(|c| Channel { private: access.is_private(Object::Channel(c.id)), ..c }).collect();
        access.categories = categories.into_iter().map(|c| Category { private: access.is_private(Object::Category(c.id)), ..c }).collect();
        Ok(access)
    }

    /// Снимок в своей транзакции чтения.
    pub async fn read(db: &SqlitePool, server_id: i64) -> AppResult<Access> {
        let mut tx = db.begin().await?;
        let access = Self::load(&mut tx, server_id).await?;
        tx.commit().await?;
        Ok(access)
    }

    /// Участник с правами сервера (не канала).
    pub fn member(&self, user: i64) -> Option<MemberCtx> {
        let roles: Vec<(i64, i32, u32)> =
            self.members.get(&user)?.iter().filter_map(|id| self.roles.get(id).map(|&(pos, perms)| (*id, pos, perms))).collect();
        Some(MemberCtx::new(self.server_id, user, self.owner_id == user, (self.everyone_id, self.everyone_perms), &roles))
    }

    pub fn member_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.members.keys().copied()
    }

    /// Права человека в канале или категории; не участник, нет объекта или нет VIEW_CHANNEL — 0.
    pub fn perms(&self, user: i64, obj: Object) -> u32 {
        self.member(user).map_or(0, |m| self.perms_of(&m, obj))
    }

    /// Какими были бы права человека в объекте, если бы строки объекта были такими.
    pub fn perms_with(&self, user: i64, obj: Object, rows: &[(AccessTarget, Overwrite)]) -> u32 {
        self.member(user).map_or(0, |m| self.perms_by(&m, self.bits(obj), rows))
    }

    fn perms_of(&self, m: &MemberCtx, obj: Object) -> u32 {
        self.nodes.get(&obj).map_or(0, |n| self.perms_by(m, n.bits, &n.rows))
    }

    fn perms_by(&self, m: &MemberCtx, bits: u32, rows: &[(AccessTarget, Overwrite)]) -> u32 {
        let roles = m.role_ids.iter().map(|r| row_of(rows, AccessTarget::Role(*r)));
        perm::in_channel(m.perms, bits, row_of(rows, self.everyone()), roles, row_of(rows, AccessTarget::User(m.user_id)))
    }

    /// Строка @everyone в правах объектов.
    pub fn everyone(&self) -> AccessTarget {
        AccessTarget::Role(self.everyone_id)
    }

    /// Позиция роли этого сервера (у @everyone — 0); чужая или несуществующая — None.
    pub fn role_position(&self, role: i64) -> Option<i32> {
        if role == self.everyone_id { Some(0) } else { self.roles.get(&role).map(|r| r.0) }
    }

    /// Биты, которые настраиваются в объекте; нет объекта — никакие.
    pub fn bits(&self, obj: Object) -> u32 {
        self.nodes.get(&obj).map_or(0, |n| n.bits)
    }

    /// Не видит объект — NotFound (как будто его нет), видит без права `p` — Forbidden.
    pub fn require(&self, user: i64, obj: Object, p: u32) -> AppResult<()> {
        let perms = self.perms(user, obj);
        if !perm::has(perms, perm::VIEW_CHANNEL) {
            Err(AppError::NotFound)
        } else if !perm::has(perms, p) {
            Err(AppError::Forbidden)
        } else {
            Ok(())
        }
    }

    /// Участники, которые видят канал (по возрастанию id).
    pub fn viewers(&self, channel: i64) -> Vec<i64> {
        self.member_ids().filter(|u| perm::has(self.perms(*u, Object::Channel(channel)), perm::VIEW_CHANNEL)).collect()
    }

    /// Голосовые каналы по порядку.
    pub fn voice_channels(&self) -> impl Iterator<Item = i64> + '_ {
        self.channels.iter().filter(|c| c.kind == ChannelKind::Voice).map(|c| c.id)
    }

    /// Замок: у человека с одним @everyone нет VIEW_CHANNEL. Неизвестный объект закрыт.
    pub fn is_private(&self, obj: Object) -> bool {
        self.nodes.get(&obj).is_none_or(|n| {
            let base = perm::effective(self.everyone_perms, [], false);
            let perms = perm::in_channel(base, n.bits, row_of(&n.rows, self.everyone()), [], Overwrite::default());
            !perm::has(perms, perm::VIEW_CHANNEL)
        })
    }

    /// Переключатель «Закрытый»: у @everyone явный запрет VIEW_CHANNEL.
    pub fn private_set(&self, obj: Object) -> bool {
        self.nodes.get(&obj).is_some_and(|n| perm::has(row_of(&n.rows, self.everyone()).deny, perm::VIEW_CHANNEL))
    }

    pub fn rows(&self, obj: Object) -> Vec<(AccessTarget, Overwrite)> {
        self.nodes.get(&obj).map(|n| n.rows.clone()).unwrap_or_default()
    }

    /// Раскладка глазами человека: видимые каналы; категории — видимые или с видимым каналом (тогда `my_perms = 0`).
    /// Номера (`position`) идут подряд, отдельно у каналов и категорий: пропуски выдали бы скрытые.
    pub fn layout_for(&self, user: i64) -> ChannelLayout {
        let m = self.member(user);
        let mut channels: Vec<Channel> = self
            .channels
            .iter()
            .map(|c| self.channel_for(m.as_ref(), c))
            .filter(|c| c.my_perms.is_some_and(|p| perm::has(p, perm::VIEW_CHANNEL)))
            .collect();
        let mut categories: Vec<Category> = self
            .categories
            .iter()
            .map(|c| self.category_for(m.as_ref(), c))
            .filter(|c| {
                c.my_perms.is_some_and(|p| perm::has(p, perm::VIEW_CHANNEL)) || channels.iter().any(|ch| ch.category_id == Some(c.id))
            })
            .collect();
        for (n, c) in (0..).zip(&mut channels) {
            c.position = n;
        }
        for (n, c) in (0..).zip(&mut categories) {
            c.position = n;
        }
        ChannelLayout { categories, channels }
    }

    /// Все каналы по порядку, в том числе скрытые: только для записи порядка.
    pub fn channel_ids(&self) -> Vec<i64> {
        self.channels.iter().map(|c| c.id).collect()
    }

    /// Все категории по порядку, в том числе скрытые: только для записи порядка.
    pub fn category_ids(&self) -> Vec<i64> {
        self.categories.iter().map(|c| c.id).collect()
    }

    /// Канал с правами человека для ответа на его же правку (видимость не проверяется). Номер — как в его раскладке;
    /// у канала, который он не видит, — сколько видимых стоит раньше.
    pub fn channel(&self, user: i64, id: i64) -> Option<Channel> {
        let at = self.channels.iter().position(|c| c.id == id)?;
        let visible: HashSet<i64> = self.layout_for(user).channels.iter().map(|c| c.id).collect();
        let position = self.channels[..at].iter().filter(|c| visible.contains(&c.id)).count() as i32;
        Some(Channel { position, ..self.channel_for(self.member(user).as_ref(), &self.channels[at]) })
    }

    /// Категория для ответа на правку — по тем же правилам, что и `channel`.
    pub fn category(&self, user: i64, id: i64) -> Option<Category> {
        let at = self.categories.iter().position(|c| c.id == id)?;
        let visible: HashSet<i64> = self.layout_for(user).categories.iter().map(|c| c.id).collect();
        let position = self.categories[..at].iter().filter(|c| visible.contains(&c.id)).count() as i32;
        Some(Category { position, ..self.category_for(self.member(user).as_ref(), &self.categories[at]) })
    }

    fn channel_for(&self, m: Option<&MemberCtx>, c: &Channel) -> Channel {
        Channel { my_perms: Some(m.map_or(0, |m| self.perms_of(m, Object::Channel(c.id)))), ..c.clone() }
    }

    fn category_for(&self, m: Option<&MemberCtx>, c: &Category) -> Category {
        Category { my_perms: Some(m.map_or(0, |m| self.perms_of(m, Object::Category(c.id)))), ..c.clone() }
    }
}

/// Строка прав этой роли или человека (нет строки — ничего не меняет).
pub(crate) fn row_of(rows: &[(AccessTarget, Overwrite)], target: AccessTarget) -> Overwrite {
    rows.iter().find(|(t, _)| *t == target).map(|(_, o)| *o).unwrap_or_default()
}

/// Заменить все строки прав объекта (пустые не пишутся). Права и связь с категорией — на вызывающем.
pub async fn replace_rows(conn: &mut SqliteConnection, obj: Object, rows: &[(AccessTarget, Overwrite)]) -> AppResult<()> {
    let (delete, insert, id) = match obj {
        Object::Channel(id) => (
            "DELETE FROM channel_overwrites WHERE channel_id = ?",
            "INSERT INTO channel_overwrites (channel_id, role_id, user_id, allow, deny) VALUES (?, ?, ?, ?, ?)",
            id,
        ),
        Object::Category(id) => (
            "DELETE FROM category_overwrites WHERE category_id = ?",
            "INSERT INTO category_overwrites (category_id, role_id, user_id, allow, deny) VALUES (?, ?, ?, ?, ?)",
            id,
        ),
    };
    sqlx::query(delete).bind(id).execute(&mut *conn).await?;
    for (target, row) in rows.iter().filter(|(_, o)| *o != Overwrite::default()) {
        let (role, user) = match target {
            AccessTarget::Role(id) => (Some(id), None),
            AccessTarget::User(id) => (None, Some(id)),
        };
        sqlx::query(insert)
            .bind(id)
            .bind(role)
            .bind(user)
            .bind(i64::from(row.allow))
            .bind(i64::from(row.deny))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Скопировать строки категории во все связанные с ней каналы.
pub async fn push_to_synced(conn: &mut SqliteConnection, category: i64) -> AppResult<()> {
    sqlx::query("DELETE FROM channel_overwrites WHERE channel_id IN (SELECT id FROM channels WHERE category_id = ? AND perms_synced = 1)")
        .bind(category)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO channel_overwrites (channel_id, role_id, user_id, allow, deny)
         SELECT c.id, o.role_id, o.user_id, o.allow, o.deny
         FROM channels c JOIN category_overwrites o ON o.category_id = c.category_id
         WHERE c.category_id = ? AND c.perms_synced = 1 ORDER BY c.id, o.rowid",
    )
    .bind(category)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Человек уходит с сервера: в его строках прав здесь allow обнуляется, deny остаётся, пустые строки удаляются.
/// Вернувшись, он не получит прежний личный доступ и не обойдёт запрет; копии в связанных каналах остаются одинаковыми.
pub async fn clear_allow(conn: &mut SqliteConnection, server_id: i64, user_id: i64) -> AppResult<()> {
    for sql in [
        "DELETE FROM channel_overwrites
         WHERE user_id = ? AND deny = 0 AND channel_id IN (SELECT id FROM channels WHERE server_id = ?)",
        "UPDATE channel_overwrites SET allow = 0
         WHERE user_id = ? AND channel_id IN (SELECT id FROM channels WHERE server_id = ?)",
        "DELETE FROM category_overwrites
         WHERE user_id = ? AND deny = 0 AND category_id IN (SELECT id FROM channel_categories WHERE server_id = ?)",
        "UPDATE category_overwrites SET allow = 0
         WHERE user_id = ? AND category_id IN (SELECT id FROM channel_categories WHERE server_id = ?)",
    ] {
        sqlx::query(sql).bind(user_id).bind(server_id).execute(&mut *conn).await?;
    }
    Ok(())
}

/// Разложить строки прав по объектам. Испорченная строка — ошибка: лучше отказать, чем открыть лишнее.
fn add_rows(nodes: &mut HashMap<Object, Node>, object: fn(i64) -> Object, rows: Vec<OverwriteRow>) -> AppResult<()> {
    for (id, role, user, allow, deny) in rows {
        let target = match (role, user) {
            (Some(r), None) => AccessTarget::Role(r),
            (None, Some(u)) => AccessTarget::User(u),
            _ => return Err(AppError::Internal(anyhow::anyhow!("строка прав без цели: {:?}", object(id)))),
        };
        let row = Overwrite { allow: mask(allow, object(id))?, deny: mask(deny, object(id))? };
        if let Some(n) = nodes.get_mut(&object(id)) {
            n.rows.push((target, row));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- события и пересчёт

/// Блокировки по id (сервера или канала): что делается под одной блокировкой, идёт строго по очереди.
/// Не брать, пока открыта транзакция базы. Хранятся только те, что сейчас кому-то нужны.
#[derive(Default)]
pub struct Locks(Mutex<HashMap<i64, Weak<tokio::sync::Mutex<()>>>>);

impl Locks {
    pub fn of(&self, id: i64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, l| l.strong_count() > 0);
        if let Some(lock) = locks.get(&id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::default();
        locks.insert(id, Arc::downgrade(&lock));
        lock
    }
}

/// Доступ посчитать не удалось: событие не получает никто, а участники сервера перечитывают данные сами.
fn resync(state: &AppState, server_id: i64, error: AppError) {
    tracing::error!(server_id, ?error, "не удалось посчитать доступ к каналам");
    publish(state, Audience::Server(server_id), ServerEvent::Resync);
}

/// Снимок доступа сервера, которому принадлежит канал. None — отправлять событие некому: канала уже нет
/// или доступ не посчитать (тогда участники получили Resync).
async fn channel_access(state: &AppState, channel_id: i64) -> Option<Access> {
    // Сервер канала и снимок — из одной транзакции чтения.
    let read = async {
        let mut tx = state.inner.db.begin().await?;
        let server_id: Option<Option<i64>> =
            sqlx::query_scalar("SELECT server_id FROM channels WHERE id = ?").bind(channel_id).fetch_optional(&mut *tx).await?;
        let Some(server_id) = server_id.flatten() else { return Ok(None) };
        Ok::<_, AppError>(Some((server_id, Access::load(&mut tx, server_id).await)))
    };
    match read.await {
        Ok(Some((_, Ok(access)))) => Some(access),
        Ok(Some((server_id, Err(e)))) => {
            resync(state, server_id, e);
            None
        }
        Ok(None) => None,
        Err(e) => {
            tracing::error!(channel_id, error = ?e, "не удалось найти сервер канала — событие не отправлено");
            None
        }
    }
}

/// Отправить событие канала сервера тем, кто видит канал прямо сейчас. Канала уже нет — никому.
/// Очерёдность событий не гарантирует: события чата отправляет `chat::ChatTarget::publish` под блокировкой канала.
pub async fn publish_channel(state: &AppState, channel_id: i64, event: ServerEvent) {
    // у нового сообщения цитата положена не всем
    if let ServerEvent::MessageCreated { message } = event {
        return publish_message(state, message, None).await;
    }
    if let Some(access) = channel_access(state, channel_id).await {
        publish(state, Audience::Users(access.viewers(channel_id)), event);
    }
}

/// То же для нового сообщения. Цитату получают только те, у кого есть READ_HISTORY; `ping` — кому пометить его
/// как «ответ мне» (если он видит канал). Все — из одного снимка, каждому уходит ровно одно событие.
pub async fn publish_message(state: &AppState, message: Message, ping: Option<i64>) {
    let channel_id = message.channel_id;
    let Some(access) = channel_access(state, channel_id).await else { return };
    let reads = |uid: &i64| perm::has(access.perms(*uid, Object::Channel(channel_id)), perm::READ_HISTORY);
    let viewers = access.viewers(channel_id);
    // Пара запоминается до отправки: получив событие, человек сразу может запросить вложение. Она же нужна правкам.
    for &uid in viewers.iter().filter(|uid| state.inner.online.is_online(**uid) && !reads(uid)) {
        state.inner.live_grants.add(uid, channel_id, message.id, now());
    }
    if message.reply_to.is_none() {
        return publish(state, Audience::Users(viewers), ServerEvent::MessageCreated { message });
    }
    let (readers, others): (Vec<i64>, Vec<i64>) = viewers.into_iter().partition(reads);
    let closed = Message { quote: None, ..message.clone() };
    for (users, message) in [(readers, message), (others, closed)] {
        let (pinged, rest): (Vec<i64>, Vec<i64>) = users.into_iter().partition(|uid| Some(*uid) == ping);
        for (users, reply_ping) in [(pinged, true), (rest, false)] {
            if !users.is_empty() {
                publish(state, Audience::Users(users), ServerEvent::MessageCreated { message: Message { reply_ping, ..message.clone() } });
            }
        }
    }
}

/// То же для правки. Новый текст получают те, кто видит канал и может прочитать это сообщение: с READ_HISTORY, автор
/// и те, кому оно пришло вживую. Иначе правка открыла бы старое сообщение тому, от кого история закрыта.
pub async fn publish_edit(state: &AppState, channel_id: i64, message_id: i64, author: Option<i64>, event: ServerEvent) {
    let Some(access) = channel_access(state, channel_id).await else { return };
    let at = now();
    let mut users = access.viewers(channel_id);
    users.retain(|uid| {
        Some(*uid) == author
            || perm::has(access.perms(*uid, Object::Channel(channel_id)), perm::READ_HISTORY)
            || state.inner.live_grants.allows(*uid, message_id, at)
    });
    publish(state, Audience::Users(users), event);
}

/// Отправить нынешний состав голосового канала тем, кто его видит. Под той же блокировкой, что и `changed`:
/// старый состав не придёт после нового.
pub async fn publish_roster(state: &AppState, server_id: i64, channel_id: i64) {
    let lock = state.inner.access_locks.of(server_id);
    let _turn = lock.lock().await;
    match Access::read(&state.inner.db, server_id).await {
        Ok(access) => send_roster(state, server_id, channel_id, access.viewers(channel_id)),
        Err(AppError::NotFound) => {} // сервер удалён
        Err(e) => resync(state, server_id, e),
    }
}

fn send_roster(state: &AppState, server_id: i64, channel_id: i64, viewers: Vec<i64>) {
    let user_ids = state.inner.presence.roster(&voice::room_name(server_id, channel_id));
    publish(state, Audience::Users(viewers), ServerEvent::Voice { server_id, roster: VoiceRoster { channel_id, user_ids } });
}

/// Записать изменение, от которого зависит доступ, и довести всё до конца, даже если клиент отключился (тогда axum
/// бросает обработчик): COMMIT, затем `publish` (ServerUpserted, MemberUpserted и прочее), затем `changed` для
/// `servers` — в отдельной задаче. COMMIT тоже там: оборванное ожидание его не отменяет, и пересчёт бы потерялся.
/// Ошибка или паника `publish` пересчёту не мешает: она попадает в лог и возвращается после него. Задача запускается
/// сразу, а не при первом ожидании.
pub fn commit<T: Send + 'static>(
    state: &AppState,
    tx: Transaction<'static, Sqlite>,
    servers: Vec<i64>,
    publish: impl Future<Output = AppResult<T>> + Send + 'static,
) -> impl Future<Output = AppResult<T>> + Send {
    let state = state.clone();
    let task = tokio::spawn(async move {
        tx.commit().await?;
        // своя задача: паника в ней не обрывает эту
        let published = tokio::spawn(publish).await.unwrap_or_else(|e| Err(e.into()));
        if let Err(e) = &published {
            tracing::error!(?servers, error = ?e, "изменение записано, но действия после записи не удались");
        }
        for server_id in servers {
            changed(&state, server_id).await;
        }
        published
    });
    async move { task.await? }
}

/// Доступ на сервере мог измениться (обработчикам — только через `commit`; вызывать после записи и после ServerUpserted/MemberUpserted): каждому — его
/// раскладка, потом составы видимых голосовых каналов; лишние пары вложений удаляются. Права в голосе — в фоне.
pub async fn changed(state: &AppState, server_id: i64) {
    {
        let lock = state.inner.access_locks.of(server_id);
        let _turn = lock.lock().await;
        match Access::read(&state.inner.db, server_id).await {
            Ok(access) => announce(state, &access),
            Err(AppError::NotFound) => {} // сервер удалён
            Err(e) => {
                // Кто потерял доступ, неизвестно, а потерянные пары возвращаться не должны.
                state.inner.live_grants.clear();
                resync(state, server_id, e);
            }
        }
    }
    let state = state.clone();
    tokio::spawn(async move { voice::refresh_server(&state, server_id).await });
}

fn announce(state: &AppState, access: &Access) {
    let server_id = access.server_id;
    for uid in access.member_ids() {
        publish(state, Audience::User(uid), ServerEvent::LayoutChanged { server_id, layout: access.layout_for(uid) });
    }
    for ch in access.voice_channels() {
        send_roster(state, server_id, ch, access.viewers(ch));
    }
    // вложения бывают только в текстовых каналах
    for ch in access.channels.iter().filter(|c| c.kind == ChannelKind::Text) {
        let viewers: HashSet<i64> = access.viewers(ch.id).into_iter().collect();
        state.inner.live_grants.prune(ch.id, &viewers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_are_shared_and_not_kept() {
        let locks = Locks::default();
        let held = locks.of(1);
        assert!(Arc::ptr_eq(&held, &locks.of(1)), "пока блокировка кому-то нужна, она одна на всех");
        assert!(!Arc::ptr_eq(&held, &locks.of(2)));
        drop(held);
        let _other = locks.of(3);
        assert_eq!(locks.0.lock().unwrap().keys().copied().collect::<Vec<_>>(), vec![3], "ненужные не копятся");
    }
}

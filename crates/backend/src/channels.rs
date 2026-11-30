//! Каналы и категории сервера: раскладка, создание, правка, порядок; вход в голос.

use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use livekit_api::access_token::{AccessToken, VideoGrants};
use proto::{
    Category, CategoryRequest, Channel, ChannelKind, ChannelLayout, ChannelPlace, CreateChannelRequest, JoinResponse,
    LayoutRequest, ServerEvent, UpdateChannelRequest, limits, perm,
};

use sqlx::{Sqlite, SqliteConnection, Transaction};

use crate::{
    AppState, LIVEKIT_TOKEN_TTL,
    access::{self, Access, Object},
    access_api,
    error::{AppError, AppResult},
    events::publish,
    extract::{ApiJson, AuthUser},
    now,
    perm::{self as p},
    servers::{self, validate_name},
    voice,
};

/// Раскладка глазами участника. Не участник — NotFound.
async fn layout_of(db: &sqlx::SqlitePool, server_id: i64, user_id: i64) -> AppResult<ChannelLayout> {
    let access = Access::read(db, server_id).await?;
    access.member(user_id).ok_or(AppError::NotFound)?;
    Ok(access.layout_for(user_id))
}

/// Начать правку каналов: проверки и запись идут одной транзакцией, право записи берётся сразу.
async fn begin(state: &AppState) -> AppResult<Transaction<'static, Sqlite>> {
    Ok(state.inner.db.begin_with("BEGIN IMMEDIATE").await?)
}

/// Записать изменение каналов и разослать раскладки (`access::commit`). Возвращает снимок для ответа — он прочитан
/// до COMMIT, поэтому записанная правка не может закончиться ошибкой чтения.
async fn commit(state: &AppState, mut tx: Transaction<'static, Sqlite>, server_id: i64) -> AppResult<Access> {
    let access = Access::load(&mut tx, server_id).await?;
    access::commit(state, tx, vec![server_id], async { Ok(()) }).await?;
    Ok(access)
}

/// Закрыть только что созданный объект (строки категории в канал уже скопированы). Права «до правки» — те, что у
/// автора были бы в открытом объекте. false — он и так явно закрыт. Автор должен сохранить доступ.
async fn close_new(conn: &mut SqliteConnection, server_id: i64, user_id: i64, obj: Object) -> AppResult<bool> {
    let access = Access::load(&mut *conn, server_id).await?;
    let me = access.member(user_id).ok_or(AppError::NotFound)?;
    let changed = access_api::set_private(&mut *conn, &access, &me, obj, true).await?;
    access_api::check_lockout(&Access::load(conn, server_id).await?, user_id, obj)?;
    Ok(changed)
}

/// Права, нужные для создания: закрытый объект сразу меняет права, поэтому для него нужно ещё MANAGE_ROLES.
fn create_rights(private: bool) -> u32 {
    if private { perm::MANAGE_CHANNELS | perm::MANAGE_ROLES } else { perm::MANAGE_CHANNELS }
}

/// Новый порядок всех объектов: скрытые остаются на своих местах, видимые занимают свои места в порядке `visible_new`.
/// None — в нём повтор или id не из `all`. Что в нём ровно все видимые, проверяет вызывающий.
pub fn merge_visible(all: &[i64], visible_new: &[i64]) -> Option<Vec<i64>> {
    let visible: HashSet<i64> = visible_new.iter().copied().collect();
    if visible.len() != visible_new.len() || !visible.iter().all(|id| all.contains(id)) {
        return None;
    }
    let mut next = visible_new.iter().copied();
    all.iter().map(|id| if visible.contains(id) { next.next() } else { Some(*id) }).collect()
}

fn check_limit(kind: ChannelKind, limit: Option<u32>) -> AppResult<()> {
    match limit {
        None => Ok(()),
        Some(_) if kind != ChannelKind::Voice => Err(AppError::Validation("лимит участников — только у голосовых каналов".into())),
        Some(n) if !(1..=limits::USER_LIMIT_MAX).contains(&n) => {
            Err(AppError::Validation(format!("лимит: от 1 до {}", limits::USER_LIMIT_MAX)))
        }
        Some(_) => Ok(()),
    }
}

/// `GET /servers/{id}/channels`
pub async fn list(State(state): State<AppState>, user: AuthUser, Path(id): Path<i64>) -> AppResult<Json<ChannelLayout>> {
    Ok(Json(layout_of(&state.inner.db, id, user.id).await?))
}

/// `GET /channels/{id}/viewers` — id участников, которые видят канал.
pub async fn viewers(State(state): State<AppState>, user: AuthUser, Path(id): Path<i64>) -> AppResult<Json<Vec<i64>>> {
    let (access, _, _) = p::channel_access(&state.inner.db, id, user.id).await?;
    Ok(Json(access.viewers(id)))
}

/// Создать канал: копия прав категории (и связь с ней) и закрытие — одной транзакцией, поэтому закрытый канал
/// ни на миг не открыт. В категории права нужны в ней, вне категории — на сервере.
async fn create_channel(state: &AppState, server_id: i64, user_id: i64, req: CreateChannelRequest) -> AppResult<Channel> {
    let mut tx = begin(state).await?;
    let access = Access::load(&mut tx, server_id).await?;
    let need = create_rights(req.private);
    match req.category_id {
        Some(cat) => access.require(user_id, Object::Category(cat), need)?,
        None => access.member(user_id).ok_or(AppError::NotFound)?.require(need)?,
    }
    let name = validate_name(&req.name, limits::CHANNEL_NAME_MAX, "название")?;
    check_limit(req.kind, req.user_limit)?;
    let id = sqlx::query(
        "INSERT INTO channels (name, kind, created_at, server_id, category_id, user_limit, perms_synced, position)
         VALUES (?, ?, ?, ?, ?, ?, ?, (SELECT COALESCE(MAX(position) + 1, 0) FROM channels WHERE server_id = ?))",
    )
    .bind(&name)
    .bind(req.kind.as_str())
    .bind(now())
    .bind(server_id)
    .bind(req.category_id)
    .bind(req.user_limit.map(i64::from))
    .bind(req.category_id.is_some())
    .bind(server_id)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    let obj = Object::Channel(id);
    if let Some(cat) = req.category_id {
        access::replace_rows(&mut tx, obj, &access.rows(Object::Category(cat))).await?;
    }
    if req.private && close_new(&mut tx, server_id, user_id, obj).await? {
        sqlx::query("UPDATE channels SET perms_synced = 0 WHERE id = ?").bind(id).execute(&mut *tx).await?;
    }
    commit(state, tx, server_id).await?.channel(user_id, id).ok_or(AppError::NotFound)
}

/// `POST /servers/{id}/channels` — в категории нужно MANAGE_CHANNELS в ней, вне категории — на сервере; для закрытого
/// канала — ещё и MANAGE_ROLES там же.
pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<CreateChannelRequest>,
) -> AppResult<(StatusCode, Json<Channel>)> {
    Ok((StatusCode::CREATED, Json(create_channel(&state, id, user.id, req).await?)))
}

/// `PATCH /channels/{id}`
pub async fn update(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<UpdateChannelRequest>,
) -> AppResult<Json<Channel>> {
    let mut tx = begin(&state).await?;
    let (_, m, row) = p::channel_access_in(&mut tx, id, user.id).await?;
    m.require(perm::MANAGE_CHANNELS)?;
    let kind = ChannelKind::parse(&row.kind).unwrap_or(ChannelKind::Text);
    // Сначала проверки, потом запись — без частичного применения.
    let name = req.name.map(|n| validate_name(&n, limits::CHANNEL_NAME_MAX, "название")).transpose()?;
    if let Some(limit) = req.user_limit {
        check_limit(kind, limit)?;
    }
    if let Some(name) = name {
        sqlx::query("UPDATE channels SET name = ? WHERE id = ?").bind(name).bind(id).execute(&mut *tx).await?;
    }
    if let Some(limit) = req.user_limit {
        sqlx::query("UPDATE channels SET user_limit = ? WHERE id = ?")
            .bind(limit.map(i64::from))
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    let ch = commit(&state, tx, m.server_id).await?.channel(user.id, id);
    Ok(Json(ch.ok_or(AppError::NotFound)?))
}

/// `DELETE /channels/{id}` — файлы вложений удаляются, голосовая комната очищается (после записи и в фоне: LiveKit
/// удалению и раскладкам не мешает, а зайти в удалённый канал уже нельзя). Кто войдёт между списком и записью, того
/// выкинет пересчёт прав в голосе.
pub async fn delete(State(state): State<AppState>, user: AuthUser, Path(id): Path<i64>) -> AppResult<StatusCode> {
    let mut tx = begin(&state).await?;
    let (_, m, _) = p::channel_access_in(&mut tx, id, user.id).await?;
    m.require(perm::MANAGE_CHANNELS)?;
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT a.storage_key FROM attachments a JOIN messages m ON m.id = a.message_id WHERE m.channel_id = ?",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let (st, server_id) = (state.clone(), m.server_id);
    // у текстового канала комнаты нет — список пуст
    let room = voice::room_name(server_id, id);
    let people = state.inner.presence.roster(&room).into_iter().map(|uid| (room.clone(), uid)).collect();
    sqlx::query("DELETE FROM channels WHERE id = ?").bind(id).execute(&mut *tx).await?;
    let cleanup = async move {
        st.inner.live_grants.drop_channel(id);
        voice::remove_in_background(&st, people);
        crate::chat::remove_files(&st, &keys).await;
        Ok(())
    };
    access::commit(&state, tx, vec![server_id], cleanup).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /servers/{id}/categories` — MANAGE_CHANNELS на сервере, для закрытой — ещё и MANAGE_ROLES.
pub async fn create_category(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<CategoryRequest>,
) -> AppResult<(StatusCode, Json<Category>)> {
    let mut tx = begin(&state).await?;
    p::member_in(&mut tx, id, user.id).await?.require(create_rights(req.private))?;
    let name = validate_name(&req.name, limits::CATEGORY_NAME_MAX, "название категории")?;
    let cid: i64 = sqlx::query_scalar(
        "INSERT INTO channel_categories (server_id, name, position)
         VALUES (?, ?, (SELECT COALESCE(MAX(position) + 1, 0) FROM channel_categories WHERE server_id = ?))
         RETURNING id",
    )
    .bind(id)
    .bind(&name)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if req.private {
        close_new(&mut tx, id, user.id, Object::Category(cid)).await?;
    }
    let cat = commit(&state, tx, id).await?.category(user.id, cid);
    Ok((StatusCode::CREATED, Json(cat.ok_or(AppError::NotFound)?)))
}

/// Сервер категории, если в ней есть MANAGE_CHANNELS. Категория без VIEW_CHANNEL — NotFound, как несуществующая.
async fn category_server(conn: &mut SqliteConnection, cat: i64, user: &AuthUser) -> AppResult<i64> {
    let sid: Option<i64> = sqlx::query_scalar("SELECT server_id FROM channel_categories WHERE id = ?")
        .bind(cat)
        .fetch_optional(&mut *conn)
        .await?;
    let sid = sid.ok_or(AppError::NotFound)?;
    Access::load(conn, sid).await?.require(user.id, Object::Category(cat), perm::MANAGE_CHANNELS)?;
    Ok(sid)
}

/// `PATCH /categories/{id}` — только название: `private` не учитывается.
pub async fn rename_category(
    State(state): State<AppState>,
    user: AuthUser,
    Path(cat): Path<i64>,
    ApiJson(req): ApiJson<CategoryRequest>,
) -> AppResult<Json<ChannelLayout>> {
    let mut tx = begin(&state).await?;
    let sid = category_server(&mut tx, cat, &user).await?;
    let name = validate_name(&req.name, limits::CATEGORY_NAME_MAX, "название категории")?;
    sqlx::query("UPDATE channel_categories SET name = ? WHERE id = ?").bind(name).bind(cat).execute(&mut *tx).await?;
    Ok(Json(commit(&state, tx, sid).await?.layout_for(user.id)))
}

/// `DELETE /categories/{id}` — каналы (в том числе скрытые от автора) остаются без категории, с прежними правами.
pub async fn delete_category(State(state): State<AppState>, user: AuthUser, Path(cat): Path<i64>) -> AppResult<StatusCode> {
    let mut tx = begin(&state).await?;
    let sid = category_server(&mut tx, cat, &user).await?;
    // До удаления: после него category_id уже NULL (внешний ключ) и каналы категории не найти.
    sqlx::query("UPDATE channels SET perms_synced = 0 WHERE category_id = ?").bind(cat).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM channel_categories WHERE id = ?").bind(cat).execute(&mut *tx).await?;
    access::commit(&state, tx, vec![sid], async { Ok(()) }).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /servers/{id}/layout` — новый порядок: все видимые тебе категории и каналы, ровно по разу. Скрытые остаются
/// на своих местах и в своих категориях. Канал, сменивший категорию, сохраняет свои права и теряет связь с ней.
/// Нужно MANAGE_CHANNELS на сервере, а для переноса — ещё в самом канале и в новой категории.
pub async fn put_layout(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<LayoutRequest>,
) -> AppResult<Json<ChannelLayout>> {
    let mut tx = begin(&state).await?;
    let access = Access::load(&mut tx, id).await?;
    access.member(user.id).ok_or(AppError::NotFound)?.require(perm::MANAGE_CHANNELS)?;

    let current = access.layout_for(user.id);
    let cats: HashSet<i64> = current.categories.iter().map(|c| c.id).collect();
    let chans: HashMap<i64, Option<i64>> = current.channels.iter().map(|c| (c.id, c.category_id)).collect();
    let req_chans: Vec<i64> = req.channels.iter().map(|c| c.id).collect();
    // Повторы и чужие id отсекает merge_visible, поэтому одинаковой длины и «все видимы» хватает для равенства наборов.
    let exact = req.categories.len() == cats.len()
        && req.categories.iter().all(|c| cats.contains(c))
        && req_chans.len() == chans.len()
        && req_chans.iter().all(|c| chans.contains_key(c))
        && req.channels.iter().all(|c| c.category_id.is_none_or(|k| cats.contains(&k)));
    let merged = merge_visible(&access.category_ids(), &req.categories).zip(merge_visible(&access.channel_ids(), &req_chans));
    let Some((categories, channels)) = merged.filter(|_| exact) else {
        return Err(AppError::BadRequest("раскладка устарела или чужая — обновите список каналов".into()));
    };
    let moved: Vec<&ChannelPlace> = req.channels.iter().filter(|c| chans.get(&c.id) != Some(&c.category_id)).collect();
    // Всё это человек уже видит, поэтому отказ — всегда 403 (и для категории, видной только из-за канала внутри).
    let can_manage = |obj| perm::has(access.perms(user.id, obj), perm::MANAGE_CHANNELS);
    if !moved.iter().all(|c| can_manage(Object::Channel(c.id)) && c.category_id.is_none_or(|k| can_manage(Object::Category(k)))) {
        return Err(AppError::Forbidden);
    }

    for (pos, cid) in (0i64..).zip(categories) {
        sqlx::query("UPDATE channel_categories SET position = ? WHERE id = ?").bind(pos).bind(cid).execute(&mut *tx).await?;
    }
    for (pos, cid) in (0i64..).zip(channels) {
        sqlx::query("UPDATE channels SET position = ? WHERE id = ?").bind(pos).bind(cid).execute(&mut *tx).await?;
    }
    for c in moved {
        sqlx::query("UPDATE channels SET category_id = ?, perms_synced = 0 WHERE id = ?")
            .bind(c.category_id)
            .bind(c.id)
            .execute(&mut *tx)
            .await?;
    }
    Ok(Json(commit(&state, tx, id).await?.layout_for(user.id)))
}

/// `POST /channels/{id}/join` — токен LiveKit для голосового канала.
pub async fn join(State(state): State<AppState>, user: AuthUser, Path(id): Path<i64>) -> AppResult<Json<JoinResponse>> {
    let (m, row) = p::channel_member(&state.inner.db, id, user.id).await?;
    if row.kind != "voice" {
        return Err(AppError::BadRequest("в текстовый канал нельзя зайти голосом".into()));
    }
    m.require(perm::CONNECT)?;
    let room = voice::room_name(m.server_id, row.id);
    if let Some(limit) = row.user_limit {
        let roster = state.inner.presence.roster(&room);
        if !roster.contains(&user.id) && roster.len() as i64 >= limit {
            return Err(AppError::ChannelFull);
        }
    }
    let me = servers::public_user(&state.inner.db, user.id).await?;
    let lk = &state.inner.livekit;
    let sources = voice::sources_for(m.perms);
    let grants = VideoGrants {
        room_join: true,
        room: room.clone(),
        // что публиковать — по правам (SPEAK/CAMERA/STREAM); без них — только слушать
        can_publish: Some(!sources.is_empty()),
        can_subscribe: Some(true),
        can_publish_data: Some(true),
        can_publish_sources: sources.into_iter().map(String::from).collect(),
        // имя задаёт только сервер (из токена) — участник не может переименоваться
        can_update_own_metadata: Some(false),
        ..Default::default()
    };
    let token = AccessToken::with_api_key(&lk.api_key, &lk.api_secret)
        .with_identity(&user.id.to_string())
        .with_name(me.shown_name())
        .with_grants(grants)
        .with_ttl(LIVEKIT_TOKEN_TTL)
        .to_jwt()?;
    tracing::info!(user_id = user.id, %room, "livekit token issued");
    Ok(Json(JoinResponse { livekit_url: lk.public_url.clone(), livekit_token: token, room }))
}

/// `POST /channels/{id}/summon` — позвать участника сервера в голосовой канал (ему приходит `summon`).
/// Позвать можно только того, кто сам может войти в этот канал.
pub async fn summon(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<proto::SummonRequest>,
) -> AppResult<StatusCode> {
    state.inner.chat_limiter.check(user.id).map_err(|retry_after_secs| AppError::RateLimited { retry_after_secs })?;
    // До проверки доступа: между ней и отправкой не должно быть ожиданий.
    let from = servers::public_user(&state.inner.db, user.id).await?;
    let (access, m, row) = p::channel_access(&state.inner.db, id, user.id).await?;
    if row.kind != "voice" {
        return Err(AppError::BadRequest("позвать можно только в голосовой канал".into()));
    }
    if req.user_id == user.id {
        return Err(AppError::BadRequest("нельзя позвать самого себя".into()));
    }
    // цель — тоже участник сервера (иначе 404, не раскрываем)
    access.member(req.user_id).ok_or(AppError::NotFound)?;
    if !perm::has(access.perms(req.user_id, Object::Channel(id)), perm::VIEW_CHANNEL | perm::CONNECT) {
        return Err(AppError::Denied("У этого человека нет доступа к каналу".into()));
    }
    tracing::info!(from = user.id, to = req.user_id, channel_id = id, "summon");
    publish(&state, crate::events::Audience::User(req.user_id), ServerEvent::Summon { from, server_id: m.server_id, channel_id: id });
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- совместимость 0.2.x (сервер №1)

/// `GET /channels` (0.2.x): видимые тебе каналы сервера №1, если ты его участник.
pub async fn legacy_list(State(state): State<AppState>, user: AuthUser) -> AppResult<Json<Vec<Channel>>> {
    match layout_of(&state.inner.db, 1, user.id).await {
        Ok(l) => Ok(Json(l.channels)),
        Err(AppError::NotFound) => Ok(Json(Vec::new())),
        Err(e) => Err(e),
    }
}

/// `POST /channels` (0.2.x): канал на сервере №1, всегда вне категории.
pub async fn legacy_create(
    State(state): State<AppState>,
    user: AuthUser,
    ApiJson(req): ApiJson<CreateChannelRequest>,
) -> AppResult<(StatusCode, Json<Channel>)> {
    let created = create_channel(&state, 1, user.id, CreateChannelRequest { category_id: None, ..req }).await;
    // не участник сервера №1 — 403, как раньше
    let ch = created.map_err(|e| if matches!(e, AppError::NotFound) { AppError::Forbidden } else { e })?;
    Ok((StatusCode::CREATED, Json(ch)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: i64 = 100;
    const H2: i64 = 200;

    #[test]
    fn merge_keeps_hidden_in_place() {
        assert_eq!(merge_visible(&[1, H, 2, 3], &[3, 1, 2]), Some(vec![3, H, 1, 2]));
        assert_eq!(merge_visible(&[H, 1, 2, H2], &[2, 1]), Some(vec![H, 2, 1, H2]), "скрытые в начале и в конце");
        assert_eq!(merge_visible(&[H, H2, 1], &[1]), Some(vec![H, H2, 1]));
        assert_eq!(merge_visible(&[H, H2], &[]), Some(vec![H, H2]), "видимых нет");
        assert_eq!(merge_visible(&[], &[]), Some(vec![]));
    }

    #[test]
    fn merge_rejects_repeats_and_unknown() {
        assert_eq!(merge_visible(&[1, H, 2], &[1, 1]), None, "повтор");
        assert_eq!(merge_visible(&[1, H, 2], &[2, 1, 2]), None, "повтор сверх всех");
        assert_eq!(merge_visible(&[1, H, 2], &[1, 2, 3]), None, "чужой id");
        assert_eq!(merge_visible(&[], &[1]), None);
    }
}

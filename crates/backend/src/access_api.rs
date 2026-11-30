//! Правка прав каналов и категорий (роли, этап 2). Любая правка — одна транзакция с правом записи: снимок → проверки →
//! запись → новый снимок и проверка, что автор не закрыл доступ самому себе → COMMIT и пересчёт (`access::commit`).
//! Что кому можно менять, решает `check_change` — по каждой изменённой строке, каким бы запросом её ни меняли.

use std::{cmp::Reverse, collections::HashMap};

use axum::{
    Json,
    extract::{Path, State},
};
use proto::{
    AccessInfo, AccessOverwrite, AccessPatch, AccessTarget, PrivateRequest, PublicUser, limits,
    perm::{self, Overwrite},
};
use sqlx::{Sqlite, SqliteConnection, SqliteExecutor, Transaction};

use crate::{
    AppState,
    access::{self, Access, Object, row_of},
    error::{AppError, AppResult},
    extract::{ApiJson, AuthUser},
    perm::MemberCtx,
};

/// Чьи права в адресе запроса (параметр обработчиков): канала или категории.
pub const CHANNEL: bool = false;
pub const CATEGORY: bool = true;

fn object<const IS_CATEGORY: bool>(id: i64) -> Object {
    if IS_CATEGORY { Object::Category(id) } else { Object::Channel(id) }
}

type Rows = Vec<(AccessTarget, Overwrite)>;

// ---------------------------------------------------------------- правила

/// Чья строка меняется.
#[derive(Debug, Clone, Copy)]
pub struct TargetInfo {
    pub target: AccessTarget,
    /// Позиция роли или человека; у @everyone и у ушедшего с сервера — 0.
    pub position: i32,
    pub is_everyone: bool,
    /// false — человек ушёл с сервера, осталась только строка (у ролей всегда true).
    pub is_member: bool,
}

/// Можно ли поменять строку прав объекта с `old` на `new`. `me` — с правами сервера, `object_perms` — права автора
/// в этом объекте до правки. Владельцу и ADMINISTRATOR нельзя только дать новый allow ушедшему.
pub fn check_change(me: &MemberCtx, object_perms: u32, t: TargetInfo, old: Overwrite, new: Overwrite) -> AppResult<()> {
    check_departed(t, old, new)?;
    if me.is_owner || perm::has(me.perms, perm::ADMINISTRATOR) {
        return Ok(());
    }
    let denied = |m: &str| Err(AppError::Denied(m.into()));
    let changed = (old.allow ^ new.allow) | (old.deny ^ new.deny);
    if changed & perm::MANAGE_ROLES != 0 {
        return denied("«Управлять правами» меняют только владелец и администраторы");
    }
    if changed & !object_perms != 0 {
        return denied("Можно менять только те права, которые есть у вас");
    }
    if t.target == AccessTarget::User(me.user_id) {
        if new.allow & !old.allow != 0 || new.deny != old.deny {
            return denied("В своих правах можно только снимать разрешения");
        }
        return Ok(());
    }
    if t.position >= me.position {
        return denied(if t.is_everyone {
            "Чтобы менять права @everyone, нужна хотя бы одна роль"
        } else {
            "Можно менять права только тех, кто ниже вас"
        });
    }
    Ok(())
}

/// Ушедшему с сервера нельзя дать новый allow (это ошибка в запросе, а не нехватка прав).
fn check_departed(t: TargetInfo, old: Overwrite, new: Overwrite) -> AppResult<()> {
    if !t.is_member && new.allow & !old.allow != 0 {
        return Err(AppError::Validation("этого человека нет на сервере: разрешить ему ничего нельзя".into()));
    }
    Ok(())
}

fn target_info(access: &Access, target: AccessTarget) -> AppResult<TargetInfo> {
    let (position, is_member) = match target {
        AccessTarget::Role(id) => {
            let position = access.role_position(id).ok_or_else(|| AppError::Validation("на этом сервере нет такой роли".into()))?;
            (position, true)
        }
        AccessTarget::User(id) => access.member(id).map_or((0, false), |m| (m.position, true)),
    };
    Ok(TargetInfo { target, position, is_everyone: target == access.everyone(), is_member })
}

/// Цель запроса: роль этого сервера, его участник или ушедший, у которого здесь осталась строка.
fn require_target(access: &Access, obj: Object, target: AccessTarget) -> AppResult<()> {
    if !target_info(access, target)?.is_member && access.rows(obj).iter().all(|(t, _)| *t != target) {
        return Err(AppError::Validation("этого человека нет на сервере".into()));
    }
    Ok(())
}

/// Проверить каждую строку, которую изменит замена строк объекта на `new`: сначала все — на ошибки в запросе (422),
/// потом — на права автора (403), чтобы ответ не зависел от порядка строк. false — не изменится ни одна.
fn check_rows(access: &Access, me: &MemberCtx, obj: Object, new: &Rows) -> AppResult<bool> {
    let old = access.rows(obj);
    let object_perms = access.perms(me.user_id, obj);
    let added = new.iter().filter(|(t, _)| old.iter().all(|(o, _)| o != t));
    let mut changes = Vec::new();
    for &(target, _) in old.iter().chain(added) {
        let (before, after) = (row_of(&old, target), row_of(new, target));
        if before != after {
            let info = target_info(access, target)?;
            check_departed(info, before, after)?;
            changes.push((info, before, after));
        }
    }
    for &(info, before, after) in &changes {
        check_change(me, object_perms, info, before, after)?;
    }
    Ok(!changes.is_empty())
}

/// Заменить в наборе строку цели; пустая строка удаляется, новая сверх лимита — ошибка.
fn put_row(rows: &mut Rows, target: AccessTarget, row: Overwrite) -> AppResult<()> {
    let empty = row == Overwrite::default();
    match rows.iter().position(|(t, _)| *t == target) {
        Some(i) if empty => {
            rows.remove(i);
        }
        Some(i) => rows[i].1 = row,
        None if empty => {}
        None if rows.len() >= limits::OVERWRITES_MAX => {
            return Err(AppError::Validation(format!("ролей и людей в правах — не больше {}", limits::OVERWRITES_MAX)));
        }
        None => rows.push((target, row)),
    }
    Ok(())
}

/// Включить или выключить «Закрытый»: явный запрет VIEW_CHANNEL у @everyone. Если автор перестал бы видеть объект,
/// ему добавляется личный доступ — только из прав, которые у него здесь были, и без `check_change`.
/// Строки берутся из `access`; false — уже так, ничего не записано. Связь с категорией и копии в связанных каналах
/// (`push_to_synced`) — на вызывающем, как и право MANAGE_ROLES и проверка `check_lockout` после записи.
pub async fn set_private(conn: &mut SqliteConnection, access: &Access, me: &MemberCtx, obj: Object, on: bool) -> AppResult<bool> {
    if access.private_set(obj) == on {
        return Ok(false);
    }
    let view = perm::VIEW_CHANNEL;
    let object_perms = access.perms(me.user_id, obj);
    let everyone = access.everyone();
    let mut rows = access.rows(obj);
    let old = row_of(&rows, everyone);
    let new = if on { Overwrite { allow: old.allow & !view, deny: old.deny | view } } else { Overwrite { deny: old.deny & !view, ..old } };
    put_row(&mut rows, everyone, new)?;
    if on && !perm::has(access.perms_with(me.user_id, obj, &rows), view) {
        let own = AccessTarget::User(me.user_id);
        let row = row_of(&rows, own);
        // CONNECT настраивается только в голосовом канале и категории; свой запрет остаётся
        let add = (view | perm::CONNECT) & access.bits(obj) & object_perms & !row.deny;
        put_row(&mut rows, own, Overwrite { allow: row.allow | add, ..row })?;
    }
    check_change(me, object_perms, target_info(access, everyone)?, old, new)?;
    access::replace_rows(conn, obj, &rows).await?;
    Ok(true)
}

/// Автор правки не должен закрыть доступ самому себе (`access` — снимок после записи).
/// У владельца и ADMINISTRATOR права есть всегда, поэтому их это не касается.
pub fn check_lockout(access: &Access, user: i64, obj: Object) -> AppResult<()> {
    if perm::has(access.perms(user, obj), perm::VIEW_CHANNEL | perm::MANAGE_ROLES) {
        Ok(())
    } else {
        Err(AppError::Validation("Так вы потеряете доступ к этим настройкам".into()))
    }
}

// ---------------------------------------------------------------- запросы

/// Сервер объекта; нет объекта (или это ЛС) — NotFound.
async fn server_of(db: impl SqliteExecutor<'_>, obj: Object) -> AppResult<i64> {
    let (sql, id) = match obj {
        Object::Channel(id) => ("SELECT server_id FROM channels WHERE id = ?", id),
        Object::Category(id) => ("SELECT server_id FROM channel_categories WHERE id = ?", id),
    };
    let server_id: Option<Option<i64>> = sqlx::query_scalar(sql).bind(id).fetch_optional(db).await?;
    server_id.flatten().ok_or(AppError::NotFound)
}

/// Права объекта по снимку; люди из строк читаются через ту же транзакцию. Право автора — на вызывающем.
async fn info(conn: &mut SqliteConnection, access: &Access, user: i64, obj: Object) -> AppResult<Json<AccessInfo>> {
    let (sql, id) = match obj {
        Object::Channel(id) => (
            "SELECT u.id, u.name, u.display_name, u.avatar_key
             FROM channel_overwrites o JOIN users u ON u.id = o.user_id WHERE o.channel_id = ?",
            id,
        ),
        Object::Category(id) => (
            "SELECT u.id, u.name, u.display_name, u.avatar_key
             FROM category_overwrites o JOIN users u ON u.id = o.user_id WHERE o.category_id = ?",
            id,
        ),
    };
    let people: Vec<(i64, String, Option<String>, Option<String>)> = sqlx::query_as(sql).bind(id).fetch_all(conn).await?;

    let mut people: HashMap<i64, PublicUser> =
        people.into_iter().map(|(id, name, display_name, avatar)| (id, PublicUser { id, name, display_name, avatar })).collect();
    let (mut roles, mut users) = (Vec::new(), Vec::new());
    for (target, Overwrite { allow, deny }) in access.rows(obj) {
        match target {
            AccessTarget::Role(_) => roles.push(AccessOverwrite { target, allow, deny, user: None }),
            AccessTarget::User(id) => users.push(AccessOverwrite { target, allow, deny, user: people.remove(&id) }),
        }
    }
    // роли сверху вниз (@everyone с позицией 0 — последняя), затем люди по имени
    roles.sort_by_key(|o| match o.target {
        AccessTarget::Role(id) => Reverse(access.role_position(id)),
        AccessTarget::User(_) => Reverse(None),
    });
    users.sort_by_cached_key(|o| o.user.as_ref().map(|u| (u.shown_name().to_lowercase(), u.id)));
    roles.append(&mut users);
    let synced = match obj {
        Object::Channel(id) => access.channel(user, id).is_some_and(|c| c.synced),
        Object::Category(_) => false,
    };
    Ok(Json(AccessInfo { private: access.is_private(obj), private_set: access.private_set(obj), synced, overwrites: roles }))
}

/// Начатая правка: право записи взято, автор видит объект и управляет его правами. Пока она не завершена,
/// базу читать только через `tx`. Брошенная правка откатывается.
struct Edit {
    tx: Transaction<'static, Sqlite>,
    access: Access,
    me: MemberCtx,
    obj: Object,
}

impl Edit {
    async fn begin(state: &AppState, user: &AuthUser, obj: Object) -> AppResult<Edit> {
        let mut tx = state.inner.db.begin_with("BEGIN IMMEDIATE").await?;
        let server_id = server_of(&mut *tx, obj).await?;
        let access = Access::load(&mut tx, server_id).await?;
        let me = access.member(user.id).ok_or(AppError::NotFound)?;
        access.require(user.id, obj, perm::MANAGE_ROLES)?;
        Ok(Edit { tx, access, me, obj })
    }

    /// Проверить и записать новые строки объекта; false — ничего не изменилось.
    async fn replace(&mut self, rows: &Rows) -> AppResult<bool> {
        let changed = check_rows(&self.access, &self.me, self.obj, rows)?;
        if changed {
            access::replace_rows(&mut self.tx, self.obj, rows).await?;
        }
        Ok(changed)
    }

    /// Завершить правку и вернуть новое состояние. Ответ собирается до COMMIT и права заново не проверяет: записанная
    /// правка не может ответить 403 или 404. Канал получает связь `synced`, строки категории — её связанные каналы.
    async fn finish(mut self, state: &AppState, changed: bool, synced: bool) -> AppResult<Json<AccessInfo>> {
        let (user, obj, server_id) = (self.me.user_id, self.obj, self.me.server_id);
        if !changed {
            return info(&mut self.tx, &self.access, user, obj).await;
        }
        match obj {
            Object::Channel(id) => {
                sqlx::query("UPDATE channels SET perms_synced = ? WHERE id = ?").bind(synced).bind(id).execute(&mut *self.tx).await?;
            }
            Object::Category(id) => access::push_to_synced(&mut self.tx, id).await?,
        }
        let access = Access::load(&mut self.tx, server_id).await?;
        check_lockout(&access, user, obj)?;
        let answer = info(&mut self.tx, &access, user, obj).await?;
        access::commit(state, self.tx, vec![server_id], async { Ok(()) }).await?;
        tracing::info!(server_id, by = user, ?obj, "access changed");
        Ok(answer)
    }
}

/// Цель из адреса: `role` или `user` и id.
fn parse_target(kind: &str, id: i64) -> AppResult<AccessTarget> {
    match kind {
        "role" => Ok(AccessTarget::Role(id)),
        "user" => Ok(AccessTarget::User(id)),
        _ => Err(AppError::NotFound),
    }
}

/// `GET /channels/{id}/access`, `GET /categories/{id}/access`
pub async fn get<const IS_CATEGORY: bool>(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Json<AccessInfo>> {
    let obj = object::<IS_CATEGORY>(id);
    let mut tx = state.inner.db.begin().await?;
    let server_id = server_of(&mut *tx, obj).await?;
    let access = Access::load(&mut tx, server_id).await?;
    access.require(user.id, obj, perm::MANAGE_ROLES)?;
    info(&mut tx, &access, user.id, obj).await
}

/// `PATCH …/access/{role|user}/{target_id}` — меняются только указанные биты, остальные (в том числе биты другого
/// типа канала, скопированные из категории) остаются.
pub async fn patch<const IS_CATEGORY: bool>(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, kind, target_id)): Path<(i64, String, i64)>,
    ApiJson(AccessPatch { allow, deny, clear }): ApiJson<AccessPatch>,
) -> AppResult<Json<AccessInfo>> {
    let target = parse_target(&kind, target_id)?;
    let mut edit = Edit::begin(&state, &user, object::<IS_CATEGORY>(id)).await?;
    if allow & deny != 0 || allow & clear != 0 || deny & clear != 0 {
        return Err(AppError::Validation("одно и то же право указано дважды".into()));
    }
    if (allow | deny | clear) & !edit.access.bits(edit.obj) != 0 {
        return Err(AppError::Validation("эти права здесь не настраиваются".into()));
    }
    require_target(&edit.access, edit.obj, target)?;
    let mut rows = edit.access.rows(edit.obj);
    let old = row_of(&rows, target);
    let new = Overwrite { allow: old.allow & !(deny | clear) | allow, deny: old.deny & !(allow | clear) | deny };
    put_row(&mut rows, target, new)?;
    let changed = edit.replace(&rows).await?;
    edit.finish(&state, changed, false).await
}

/// `DELETE …/access/{role|user}/{target_id}` — сбросить все биты строки; строку @everyone удалить нельзя.
pub async fn delete<const IS_CATEGORY: bool>(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, kind, target_id)): Path<(i64, String, i64)>,
) -> AppResult<Json<AccessInfo>> {
    let target = parse_target(&kind, target_id)?;
    let mut edit = Edit::begin(&state, &user, object::<IS_CATEGORY>(id)).await?;
    require_target(&edit.access, edit.obj, target)?;
    if target == edit.access.everyone() {
        return Err(AppError::Validation("@everyone удалить нельзя".into()));
    }
    let mut rows = edit.access.rows(edit.obj);
    put_row(&mut rows, target, Overwrite::default())?;
    let changed = edit.replace(&rows).await?;
    edit.finish(&state, changed, false).await
}

/// `PUT …/private` — «Закрытый канал» или «Закрытая категория».
pub async fn private<const IS_CATEGORY: bool>(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<PrivateRequest>,
) -> AppResult<Json<AccessInfo>> {
    let mut edit = Edit::begin(&state, &user, object::<IS_CATEGORY>(id)).await?;
    let changed = set_private(&mut edit.tx, &edit.access, &edit.me, edit.obj, req.private).await?;
    edit.finish(&state, changed, false).await
}

/// `POST /channels/{id}/access/sync` — заменить строки канала строками его категории и связать с ней. Видеть категорию
/// не нужно: проверяются только строки, которые изменятся, и если хоть одну менять нельзя — отказ целиком.
pub async fn sync(State(state): State<AppState>, user: AuthUser, Path(id): Path<i64>) -> AppResult<Json<AccessInfo>> {
    let mut edit = Edit::begin(&state, &user, Object::Channel(id)).await?;
    let channel = edit.access.channel(user.id, id).ok_or(AppError::NotFound)?;
    let category = channel.category_id.ok_or_else(|| AppError::Validation("канал не в категории".into()))?;
    let rows = edit.access.rows(Object::Category(category));
    let changed = edit.replace(&rows).await?;
    edit.finish(&state, changed || !channel.synced, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: i64 = 7;
    const BITS: u32 = perm::VIEW_CHANNEL | perm::SEND_MESSAGES | perm::MANAGE_ROLES;

    fn me(position: i32, perms: u32, is_owner: bool) -> MemberCtx {
        let position = if is_owner { i32::MAX } else { position };
        MemberCtx { server_id: 1, user_id: ME, role_ids: vec![], top_role_id: 0, position, perms, is_owner }
    }

    fn ov(allow: u32, deny: u32) -> Overwrite {
        Overwrite { allow, deny }
    }

    fn role(position: i32) -> TargetInfo {
        TargetInfo { target: AccessTarget::Role(10), position, is_everyone: position == 0, is_member: true }
    }

    fn user(id: i64, position: i32) -> TargetInfo {
        TargetInfo { target: AccessTarget::User(id), position, is_everyone: false, is_member: true }
    }

    fn gone() -> TargetInfo {
        TargetInfo { is_member: false, ..user(8, 0) }
    }

    /// Управляющий с позицией 2 и правами `BITS` в объекте.
    fn try_change(t: TargetInfo, old: Overwrite, new: Overwrite) -> AppResult<()> {
        check_change(&me(2, BITS, false), BITS, t, old, new)
    }

    fn denied(r: AppResult<()>) -> bool {
        matches!(r, Err(AppError::Denied(_) | AppError::Forbidden))
    }

    const SEND: u32 = perm::SEND_MESSAGES;
    const NONE: Overwrite = Overwrite { allow: 0, deny: 0 };

    #[test]
    fn only_own_bits() {
        assert!(try_change(role(1), NONE, ov(SEND, 0)).is_ok());
        assert!(try_change(role(1), ov(SEND, 0), ov(0, SEND)).is_ok());
        let foreign = perm::CONNECT;
        for (old, new) in [(NONE, ov(foreign, 0)), (NONE, ov(0, foreign)), (ov(foreign, 0), NONE), (ov(0, foreign), NONE), (ov(foreign, 0), ov(0, foreign))] {
            assert!(denied(try_change(role(1), old, new)), "{old:?} → {new:?}");
            assert!(denied(try_change(role(1), old, ov(new.allow | SEND, new.deny))), "вместе со своим битом: {old:?} → {new:?}");
        }
        assert!(try_change(role(1), ov(foreign, 0), ov(foreign, SEND)).is_ok(), "чужой бит не тронут");
        // права считаются в объекте, а не на сервере
        assert!(denied(check_change(&me(2, BITS | foreign, false), BITS, role(1), NONE, ov(foreign, 0))));
        assert!(check_change(&me(2, BITS, false), BITS | foreign, role(1), NONE, ov(foreign, 0)).is_ok());
    }

    #[test]
    fn manage_roles_only_for_administrator() {
        let bit = perm::MANAGE_ROLES;
        for (old, new) in [(NONE, ov(bit, 0)), (NONE, ov(0, bit)), (ov(bit, 0), NONE), (ov(0, bit), NONE)] {
            for t in [role(0), role(1), user(8, 0), user(ME, 2)] {
                assert!(denied(try_change(t, old, new)), "{old:?} → {new:?}");
            }
        }
    }

    #[test]
    fn strictly_lower_targets() {
        for position in [2, 3] {
            assert!(denied(try_change(role(position), NONE, ov(0, SEND))));
            assert!(denied(try_change(user(8, position), NONE, ov(0, SEND))));
        }
        assert!(denied(try_change(user(8, i32::MAX), NONE, ov(0, SEND))), "владелец");
        assert!(try_change(user(8, 1), NONE, ov(0, SEND)).is_ok());
        assert!(try_change(role(0), NONE, ov(0, SEND)).is_ok(), "@everyone, когда есть роль");
        let no_roles = me(0, BITS, false);
        for t in [role(0), user(8, 0), gone()] {
            assert!(denied(check_change(&no_roles, BITS, t, NONE, ov(0, SEND))), "без единой роли");
        }
    }

    #[test]
    fn own_row_only_loses_allow() {
        let own = || user(ME, 2);
        let view = perm::VIEW_CHANNEL;
        assert!(try_change(own(), ov(SEND | view, 0), ov(view, 0)).is_ok());
        assert!(try_change(own(), ov(SEND, view), ov(0, view)).is_ok(), "deny не тронут");
        assert!(denied(try_change(own(), NONE, ov(SEND, 0))));
        assert!(denied(try_change(own(), ov(view, 0), ov(SEND, 0))), "снять один и добавить другой");
        assert!(denied(try_change(own(), NONE, ov(0, SEND))));
        assert!(denied(try_change(own(), ov(0, SEND), NONE)));
        assert!(denied(try_change(own(), ov(SEND, 0), ov(0, SEND))));
        assert!(denied(try_change(own(), ov(SEND, view), NONE)), "удаление строки с deny");
        assert!(denied(try_change(own(), ov(perm::CONNECT, 0), NONE)), "чужой бит — и в своей строке");
        assert!(check_change(&me(0, BITS, false), BITS, user(ME, 0), ov(SEND, 0), NONE).is_ok(), "роль для этого не нужна");
    }

    #[test]
    fn departed_gets_no_new_allow() {
        assert!(try_change(gone(), ov(0, SEND), NONE).is_ok());
        assert!(try_change(gone(), ov(SEND, 0), NONE).is_ok());
        assert!(try_change(gone(), NONE, ov(0, SEND)).is_ok());
        for m in [me(2, BITS, false), me(1, perm::ALL, false), me(0, perm::ALL, true)] {
            for old in [NONE, ov(0, SEND), ov(perm::VIEW_CHANNEL, 0)] {
                let r = check_change(&m, m.perms, gone(), old, ov(old.allow | SEND, 0));
                assert!(matches!(r, Err(AppError::Validation(_))), "{old:?}: {r:?}");
            }
        }
    }

    #[test]
    fn owner_and_administrator_are_exempt() {
        for m in [me(0, perm::ALL, true), me(1, perm::ALL, false)] {
            for t in [role(0), role(1), role(5), user(8, i32::MAX), user(ME, 1)] {
                for (old, new) in [(NONE, ov(perm::CATEGORY_BITS, 0)), (NONE, ov(0, perm::CATEGORY_BITS)), (ov(0, perm::CATEGORY_BITS), NONE)] {
                    assert!(check_change(&m, perm::ALL, t, old, new).is_ok());
                }
            }
        }
    }
}

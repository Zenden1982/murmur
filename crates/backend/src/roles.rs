//! Роли сервера (этап 1): список, создание, правка, удаление, порядок, выдача людям.
//! Действовать можно только с MANAGE_ROLES и только над ролями строго ниже своей высшей (см. perm.rs).

use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use proto::{CreateRoleRequest, Member, Role, RolesOrderRequest, SetMemberRolesRequest, UpdateRoleRequest, limits, perm};

use crate::{
    AppState,
    error::{AppError, AppResult},
    extract::{ApiJson, AuthUser},
    perm::{self as p, MemberCtx},
    servers::{member_json, publish_member, publish_server, roles_of, validate_name},
};

/// Самый большой цвет роли (0xRRGGBB).
const COLOR_MAX: u32 = 0xFF_FFFF;

async fn me_on(state: &AppState, server_id: i64, user: &AuthUser) -> AppResult<MemberCtx> {
    p::member(&state.inner.db, server_id, user.id).await
}

/// Роль этого сервера: (позиция, права, @everyone ли). Чужая или несуществующая — NotFound.
async fn role_row(db: impl sqlx::SqliteExecutor<'_>, server_id: i64, role_id: i64) -> AppResult<(i32, u32, bool)> {
    let row: Option<(i32, i64, bool)> =
        sqlx::query_as("SELECT position, permissions, is_default FROM server_roles WHERE id = ? AND server_id = ?")
            .bind(role_id)
            .bind(server_id)
            .fetch_optional(db)
            .await?;
    let (pos, perms, everyone) = row.ok_or(AppError::NotFound)?;
    Ok((pos, perms as u32, everyone))
}

async fn role_json(db: &sqlx::SqlitePool, server_id: i64, role_id: i64) -> AppResult<Role> {
    roles_of(db, server_id).await?.into_iter().find(|r| r.id == role_id).ok_or(AppError::NotFound)
}

/// Пересчитать права в голосе всех, кто там на сервере, — в фоне: по запросу к LiveKit на человека,
/// HTTP-ответ этого не ждёт.
fn refresh_voice_later(state: &AppState, server_id: i64) {
    let state = state.clone();
    tokio::spawn(async move { crate::voice::refresh_server(&state, server_id).await });
}

/// Разослать высшую роль людям, у которых она поменялась (до → после).
async fn publish_changed_members(state: &AppState, server_id: i64, before: &[(i64, i64)]) -> AppResult<()> {
    let after: Vec<(i64, i64)> = sqlx::query_as("SELECT user_id, role_id FROM server_members WHERE server_id = ?")
        .bind(server_id)
        .fetch_all(&state.inner.db)
        .await?;
    for (uid, rid) in after {
        if !before.contains(&(uid, rid)) {
            publish_member(state, server_id, uid).await?;
        }
    }
    Ok(())
}

/// `GET /servers/{id}/roles` — роли сверху вниз (@everyone последняя); видит любой участник.
pub async fn list(State(state): State<AppState>, user: AuthUser, Path(id): Path<i64>) -> AppResult<Json<Vec<Role>>> {
    me_on(&state, id, &user).await?;
    Ok(Json(roles_of(&state.inner.db, id).await?))
}

/// `POST /servers/{id}/roles` — новая роль сразу над @everyone (позиция 1), без прав и цвета.
pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<CreateRoleRequest>,
) -> AppResult<(StatusCode, Json<Role>)> {
    let me = me_on(&state, id, &user).await?;
    // Новая роль встаёт на позицию 1 — значит, ниже любой моей роли (свою я сдвину вверх вместе с остальными).
    if !me.can_manage_role(0) {
        return Err(AppError::Forbidden);
    }
    let name = validate_name(&req.name, limits::ROLE_NAME_MAX, "название роли")?;
    let db = &state.inner.db;
    let mut tx = db.begin().await?;
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_roles WHERE server_id = ? AND is_default = 0")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if count as usize >= limits::ROLES_MAX {
        return Err(AppError::Validation(format!("ролей на сервере — не больше {}", limits::ROLES_MAX)));
    }
    sqlx::query("UPDATE server_roles SET position = position + 1 WHERE server_id = ? AND position >= 1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let rid = sqlx::query("INSERT INTO server_roles (server_id, name, position, permissions, is_default) VALUES (?, ?, 1, 0, 0)")
        .bind(id)
        .bind(&name)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
    tx.commit().await?;
    tracing::info!(server_id = id, by = user.id, role_id = rid, "role created");
    publish_server(&state, id).await?;
    Ok((StatusCode::CREATED, Json(role_json(db, id, rid).await?)))
}

/// `PATCH /servers/{id}/roles/{rid}` — имя, цвет, «показывать отдельно», права. У @everyone — только права.
pub async fn update(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, rid)): Path<(i64, i64)>,
    ApiJson(req): ApiJson<UpdateRoleRequest>,
) -> AppResult<Json<Role>> {
    let me = me_on(&state, id, &user).await?;
    let db = &state.inner.db;
    // Позицию и права роли читаем в транзакции: параллельное удаление ролей сдвигает позиции.
    let mut tx = db.begin().await?;
    let (pos, old_perms, is_everyone) = role_row(&mut *tx, id, rid).await?;
    if !me.can_manage_role(pos) {
        return Err(AppError::Forbidden);
    }
    if is_everyone && (req.name.is_some() || req.color.is_some() || req.hoist.is_some()) {
        return Err(AppError::Validation("у @everyone меняются только права".into()));
    }
    // Сначала проверяем все поля, потом пишем — чтобы при ошибке не применялась половина правки.
    let name = req.name.map(|n| validate_name(&n, limits::ROLE_NAME_MAX, "название роли")).transpose()?;
    if let Some(Some(c)) = req.color
        && c > COLOR_MAX
    {
        return Err(AppError::Validation("цвет роли: от 0 до 0xFFFFFF".into()));
    }
    if let Some(new) = req.permissions {
        if new & !perm::ALL != 0 {
            return Err(AppError::Validation("неизвестные права".into()));
        }
        if !me.can_change_bits(old_perms, new) {
            return Err(AppError::Forbidden);
        }
    }
    if let Some(name) = name {
        sqlx::query("UPDATE server_roles SET name = ? WHERE id = ?").bind(name).bind(rid).execute(&mut *tx).await?;
    }
    if let Some(color) = req.color {
        sqlx::query("UPDATE server_roles SET color = ? WHERE id = ?").bind(color.map(i64::from)).bind(rid).execute(&mut *tx).await?;
    }
    if let Some(hoist) = req.hoist {
        sqlx::query("UPDATE server_roles SET hoist = ? WHERE id = ?").bind(hoist).bind(rid).execute(&mut *tx).await?;
    }
    if let Some(perms) = req.permissions {
        sqlx::query("UPDATE server_roles SET permissions = ? WHERE id = ?").bind(i64::from(perms)).bind(rid).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    tracing::info!(server_id = id, by = user.id, role_id = rid, "role updated");
    publish_server(&state, id).await?;
    if req.permissions.is_some_and(|p| p != old_perms) {
        refresh_voice_later(&state, id);
    }
    Ok(Json(role_json(db, id, rid).await?))
}

/// `DELETE /servers/{id}/roles/{rid}` — люди остаются на сервере, их высшая роль пересчитывается.
pub async fn delete(State(state): State<AppState>, user: AuthUser, Path((id, rid)): Path<(i64, i64)>) -> AppResult<StatusCode> {
    let me = me_on(&state, id, &user).await?;
    let db = &state.inner.db;
    // Позицию читаем в транзакции: иначе параллельное удаление другой роли сдвинуло бы её, и сдвиг ниже был бы неверным.
    let mut tx = db.begin().await?;
    let (pos, _, is_everyone) = role_row(&mut *tx, id, rid).await?;
    if !me.can_manage_role(pos) {
        return Err(AppError::Forbidden);
    }
    if is_everyone {
        return Err(AppError::Validation("@everyone удалить нельзя".into()));
    }
    // Держатели — и по server_member_roles, и по server_members.role_id (если они разошлись, второй иначе
    // каскадом вылетел бы с сервера).
    let holders: Vec<i64> = sqlx::query_scalar(
        "SELECT user_id FROM server_member_roles WHERE role_id = ?1
         UNION SELECT user_id FROM server_members WHERE server_id = ?2 AND role_id = ?1",
    )
    .bind(rid)
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // server_members.role_id ссылается на роль с ON DELETE CASCADE: сначала снять роль и пересчитать высшую,
    // иначе удаление роли удалило бы её держателей с сервера.
    sqlx::query("DELETE FROM server_member_roles WHERE role_id = ?").bind(rid).execute(&mut *tx).await?;
    for &uid in &holders {
        p::sync_top_role(&mut tx, id, uid).await?;
    }
    sqlx::query("DELETE FROM server_roles WHERE id = ?").bind(rid).execute(&mut *tx).await?;
    sqlx::query("UPDATE server_roles SET position = position - 1 WHERE server_id = ? AND position > ?")
        .bind(id)
        .bind(pos)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(server_id = id, by = user.id, role_id = rid, holders = holders.len(), "role deleted");
    publish_server(&state, id).await?;
    for uid in holders {
        publish_member(&state, id, uid).await?;
    }
    refresh_voice_later(&state, id);
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /servers/{id}/roles/order` — все роли, кроме @everyone, сверху вниз. Роли на уровне моей и выше
/// (не владельцу) должны остаться на своих местах.
pub async fn reorder(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<RolesOrderRequest>,
) -> AppResult<Json<Vec<Role>>> {
    let me = me_on(&state, id, &user).await?;
    me.require(perm::MANAGE_ROLES)?;
    let db = &state.inner.db;
    let current: Vec<(i64, i32)> = sqlx::query_as("SELECT id, position FROM server_roles WHERE server_id = ? AND is_default = 0")
        .bind(id)
        .fetch_all(db)
        .await?;
    let wanted: HashSet<i64> = req.role_ids.iter().copied().collect();
    if wanted.len() != req.role_ids.len()
        || wanted.len() != current.len()
        || !current.iter().all(|(rid, _)| wanted.contains(rid))
    {
        return Err(AppError::BadRequest("нужен список всех ролей, кроме @everyone, без повторов".into()));
    }
    let n = req.role_ids.len() as i32;
    let new_pos = |rid: i64| n - req.role_ids.iter().position(|&x| x == rid).unwrap_or_default() as i32;
    if !me.is_owner && current.iter().any(|&(rid, pos)| pos >= me.position && new_pos(rid) != pos) {
        return Err(AppError::Forbidden);
    }
    let before: Vec<(i64, i64)> = sqlx::query_as("SELECT user_id, role_id FROM server_members WHERE server_id = ?")
        .bind(id)
        .fetch_all(db)
        .await?;
    let mut tx = db.begin().await?;
    for &rid in &req.role_ids {
        sqlx::query("UPDATE server_roles SET position = ? WHERE id = ?").bind(new_pos(rid)).bind(rid).execute(&mut *tx).await?;
    }
    // Высшая роль у людей могла смениться.
    for &(uid, _) in &before {
        p::sync_top_role(&mut tx, id, uid).await?;
    }
    tx.commit().await?;
    tracing::info!(server_id = id, by = user.id, "roles reordered");
    publish_server(&state, id).await?;
    publish_changed_members(&state, id, &before).await?;
    refresh_voice_later(&state, id);
    Ok(Json(roles_of(db, id).await?))
}

/// `PUT /servers/{id}/members/{uid}/roles` — полный набор ролей человека (без @everyone).
/// Себе — можно (только роли ниже своей высшей), другому — если он ниже меня.
pub async fn set_member_roles(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, uid)): Path<(i64, i64)>,
    ApiJson(req): ApiJson<SetMemberRolesRequest>,
) -> AppResult<Json<Member>> {
    let me = me_on(&state, id, &user).await?;
    me.require(perm::MANAGE_ROLES)?;
    let db = &state.inner.db;
    let target = p::member(db, id, uid).await?;
    if uid != me.user_id && !me.can_act_on(&target) {
        return Err(AppError::Forbidden);
    }
    let positions: std::collections::HashMap<i64, i32> =
        sqlx::query_as::<_, (i64, i32)>("SELECT id, position FROM server_roles WHERE server_id = ? AND is_default = 0")
            .bind(id)
            .fetch_all(db)
            .await?
            .into_iter()
            .collect();
    let wanted: HashSet<i64> = req.role_ids.iter().copied().collect();
    if let Some(bad) = wanted.iter().find(|r| !positions.contains_key(r)) {
        return Err(AppError::BadRequest(format!("нет такой роли на сервере: {bad}")));
    }
    let had: HashSet<i64> = target.role_ids.iter().copied().collect();
    let added: Vec<i64> = wanted.difference(&had).copied().collect();
    let removed: Vec<i64> = had.difference(&wanted).copied().collect();
    if added.iter().chain(&removed).any(|r| !me.can_manage_role(positions[r])) {
        return Err(AppError::Forbidden);
    }
    // Выдавать (себе тоже) можно только роли без битов, которых нет у меня (владельцу и ADMINISTRATOR — любые).
    if me.perms != perm::ALL && !added.is_empty() {
        let mut lacking = false;
        for rid in &added {
            let (_, role_perms, _) = role_row(db, id, *rid).await?;
            lacking |= role_perms & !me.perms != 0;
        }
        if lacking {
            return Err(AppError::Forbidden);
        }
    }
    let mut tx = db.begin().await?;
    for rid in &removed {
        sqlx::query("DELETE FROM server_member_roles WHERE server_id = ? AND user_id = ? AND role_id = ?")
            .bind(id)
            .bind(uid)
            .bind(rid)
            .execute(&mut *tx)
            .await?;
    }
    for rid in &added {
        sqlx::query("INSERT OR IGNORE INTO server_member_roles (server_id, user_id, role_id) VALUES (?, ?, ?)")
            .bind(id)
            .bind(uid)
            .bind(rid)
            .execute(&mut *tx)
            .await?;
    }
    p::sync_top_role(&mut tx, id, uid).await?;
    tx.commit().await?;
    tracing::info!(server_id = id, by = user.id, user_id = uid, ?added, ?removed, "member roles set");
    publish_server(&state, id).await?;
    publish_member(&state, id, uid).await?;
    crate::voice::refresh_member(&state, id, uid).await;
    Ok(Json(member_json(&state, id, uid).await?))
}

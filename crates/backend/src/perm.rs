//! Права на сервере: кто ты на этом сервере и что тебе можно (proto::perm, иерархия ролей).
//! Права в канале — `channel_member` (расчёт — access.rs).

use proto::perm;
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    access::{Access, Object},
    db::ChannelRow,
    error::{AppError, AppResult},
};

/// Участник сервера: его роли и итоговые права.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberCtx {
    pub server_id: i64,
    pub user_id: i64,
    /// Роли человека без @everyone, по убыванию позиции.
    pub role_ids: Vec<i64>,
    /// Высшая роль (или @everyone, если ролей нет) — для старых клиентов (`role_id`).
    pub top_role_id: i64,
    /// Позиция в иерархии: высшая из его ролей; 0 — только @everyone; у владельца — `i32::MAX`.
    pub position: i32,
    /// Итоговые права: на сервере (`perm::effective`), а из `channel_member` — в канале.
    pub perms: u32,
    pub is_owner: bool,
}

impl MemberCtx {
    /// `everyone` — (id, права) роли @everyone; `roles` — (id, позиция, права) остальных ролей по убыванию позиции.
    pub(crate) fn new(server_id: i64, user_id: i64, is_owner: bool, everyone: (i64, u32), roles: &[(i64, i32, u32)]) -> Self {
        let top = roles.first().map(|&(id, pos, _)| (id, pos)).unwrap_or((everyone.0, 0));
        Self {
            server_id,
            user_id,
            role_ids: roles.iter().map(|r| r.0).collect(),
            top_role_id: top.0,
            position: if is_owner { i32::MAX } else { top.1 },
            perms: perm::effective(everyone.1, roles.iter().map(|r| r.2), is_owner),
            is_owner,
        }
    }

    pub fn require(&self, p: u32) -> AppResult<()> {
        if perm::has(self.perms, p) { Ok(()) } else { Err(AppError::Forbidden) }
    }

    pub fn require_owner(&self) -> AppResult<()> {
        if self.is_owner { Ok(()) } else { Err(AppError::Forbidden) }
    }

    /// Действовать над человеком (кик, бан, роли, выкинуть из голоса) — только если его позиция строго ниже;
    /// над собой и над владельцем — никогда.
    pub fn can_act_on(&self, t: &MemberCtx) -> bool {
        !t.is_owner && t.user_id != self.user_id && t.position < self.position
    }

    /// Создавать/править/двигать/выдавать роль — с MANAGE_ROLES и только строго ниже своей высшей
    /// (@everyone с позицией 0 — если у тебя есть хоть одна роль или ты владелец).
    pub fn can_manage_role(&self, role_position: i32) -> bool {
        perm::has(self.perms, perm::MANAGE_ROLES) && role_position < self.position
    }

    /// Поменять права роли с `old` на `new`: трогать можно только биты, которые есть у тебя самого
    /// (владельцу и ADMINISTRATOR — любые).
    pub fn can_change_bits(&self, old: u32, new: u32) -> bool {
        self.is_owner || perm::has(self.perms, perm::ADMINISTRATOR) || (old ^ new) & !self.perms == 0
    }
}

/// Маска прав из базы. Испорченная (не u32) — ошибка: приведение `as u32` превратило бы -1 во все права.
pub(crate) fn mask(v: i64, of: impl std::fmt::Debug) -> AppResult<u32> {
    u32::try_from(v).map_err(|_| AppError::Internal(anyhow::anyhow!("неверная маска прав: {of:?}")))
}

/// Кто ты на сервере (права — сервера). Не участник — NotFound (не раскрываем, что сервер есть).
pub async fn member(db: &SqlitePool, server_id: i64, user_id: i64) -> AppResult<MemberCtx> {
    member_in(&mut *db.acquire().await?, server_id, user_id).await
}

/// То же через `conn` — например, внутри открытой транзакции.
pub async fn member_in(conn: &mut SqliteConnection, server_id: i64, user_id: i64) -> AppResult<MemberCtx> {
    let row: Option<(i64, i64, i64)> = sqlx::query_as(
        "SELECT s.owner_id, e.id, e.permissions
         FROM server_members m
         JOIN servers s ON s.id = m.server_id
         JOIN server_roles e ON e.server_id = m.server_id AND e.is_default = 1
         WHERE m.server_id = ? AND m.user_id = ?",
    )
    .bind(server_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (owner_id, everyone_id, everyone) = row.ok_or(AppError::NotFound)?;
    let roles: Vec<(i64, i32, i64)> = sqlx::query_as(
        "SELECT r.id, r.position, r.permissions
         FROM server_member_roles mr JOIN server_roles r ON r.id = mr.role_id
         WHERE mr.server_id = ? AND mr.user_id = ? AND r.is_default = 0
         ORDER BY r.position DESC",
    )
    .bind(server_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    let roles = roles.into_iter().map(|(id, pos, perms)| Ok((id, pos, mask(perms, id)?))).collect::<AppResult<Vec<_>>>()?;
    Ok(MemberCtx::new(server_id, user_id, owner_id == user_id, (everyone_id, mask(everyone, everyone_id)?), &roles))
}

/// `server_members.role_id` = высшая роль человека (или @everyone) — её видят старые клиенты.
pub async fn sync_top_role(conn: &mut SqliteConnection, server_id: i64, user_id: i64) -> AppResult<()> {
    sqlx::query(
        "UPDATE server_members SET role_id = COALESCE(
             (SELECT r.id FROM server_member_roles mr JOIN server_roles r ON r.id = mr.role_id
              WHERE mr.server_id = ?1 AND mr.user_id = ?2 ORDER BY r.position DESC LIMIT 1),
             (SELECT id FROM server_roles WHERE server_id = ?1 AND is_default = 1))
         WHERE server_id = ?1 AND user_id = ?2",
    )
    .bind(server_id)
    .bind(user_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Канал сервера и ты в нём: `perms` — права **в канале**, остальное — как на сервере.
/// Канал чужого сервера или без VIEW_CHANNEL — NotFound, как несуществующий.
pub async fn channel_member(db: &SqlitePool, channel_id: i64, user_id: i64) -> AppResult<(MemberCtx, ChannelRow)> {
    let (_, m, ch) = channel_access(db, channel_id, user_id).await?;
    Ok((m, ch))
}

/// То же вместе со снимком доступа сервера (канал и снимок прочитаны одной транзакцией).
pub(crate) async fn channel_access(db: &SqlitePool, channel_id: i64, user_id: i64) -> AppResult<(Access, MemberCtx, ChannelRow)> {
    let mut tx = db.begin().await?;
    let found = channel_access_in(&mut tx, channel_id, user_id).await?;
    tx.commit().await?;
    Ok(found)
}

/// То же внутри открытой транзакции.
pub(crate) async fn channel_access_in(
    conn: &mut SqliteConnection,
    channel_id: i64,
    user_id: i64,
) -> AppResult<(Access, MemberCtx, ChannelRow)> {
    let ch: Option<ChannelRow> =
        sqlx::query_as(crate::db::CHANNEL_SELECT_BY_ID).bind(channel_id).fetch_optional(&mut *conn).await?;
    let ch = ch.ok_or(AppError::NotFound)?;
    let server_id = ch.server_id.ok_or(AppError::NotFound)?;
    let access = Access::load(conn, server_id).await?;
    let mut m = access.member(user_id).ok_or(AppError::NotFound)?;
    m.perms = access.perms(user_id, Object::Channel(channel_id));
    if !perm::has(m.perms, perm::VIEW_CHANNEL) {
        return Err(AppError::NotFound);
    }
    Ok((access, m, ch))
}

pub async fn is_banned(db: impl sqlx::SqliteExecutor<'_>, server_id: i64, user_id: i64) -> AppResult<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_bans WHERE server_id = ? AND user_id = ?")
        .bind(server_id)
        .bind(user_id)
        .fetch_one(db)
        .await?;
    Ok(n > 0)
}

/// id стандартных ролей нового сервера.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct DefaultRoles {
    pub admin: i64,
    pub moderator: i64,
    pub everyone: i64,
}

/// Стандартные роли нового сервера. «Владельца» как роли нет — его определяет `servers.owner_id`.
pub const STANDARD_ROLES: [(&str, i32, u32, bool); 3] = [
    ("@everyone", 0, perm::EVERYONE_DEFAULT, true),
    ("Админ", 2, perm::ALL & !perm::ADMINISTRATOR, false),
    ("Модератор", 1, perm::KICK | perm::BAN | perm::DISCONNECT | perm::MANAGE_MESSAGES | perm::MENTION_EVERYONE, false),
];

pub async fn create_default_roles(tx: &mut sqlx::SqliteConnection, server_id: i64) -> AppResult<DefaultRoles> {
    let mut ids = [0i64; 3];
    for (i, (name, position, perms, is_default)) in STANDARD_ROLES.iter().enumerate() {
        ids[i] = sqlx::query(
            "INSERT INTO server_roles (server_id, name, position, permissions, is_default) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(server_id)
        .bind(name)
        .bind(position)
        .bind(*perms as i64)
        .bind(is_default)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
    }
    Ok(DefaultRoles { everyone: ids[0], admin: ids[1], moderator: ids[2] })
}

/// Роль «по умолчанию» (для вступающих).
pub async fn default_role(db: impl sqlx::SqliteExecutor<'_>, server_id: i64) -> AppResult<i64> {
    let id: Option<i64> = sqlx::query_scalar("SELECT id FROM server_roles WHERE server_id = ? AND is_default = 1 LIMIT 1")
        .bind(server_id)
        .fetch_optional(db)
        .await?;
    id.ok_or_else(|| AppError::Internal(anyhow::anyhow!("server {server_id} has no default role")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(user_id: i64, position: i32, perms: u32, is_owner: bool) -> MemberCtx {
        let perms = perm::effective(perm::EVERYONE_DEFAULT, [perms], is_owner);
        MemberCtx { server_id: 1, user_id, role_ids: vec![], top_role_id: 0, position: if is_owner { i32::MAX } else { position }, perms, is_owner }
    }

    const MOD: u32 = perm::KICK | perm::BAN | perm::DISCONNECT | perm::MANAGE_MESSAGES | perm::MENTION_EVERYONE;

    #[test]
    fn hierarchy() {
        let owner = m(1, 0, 0, true);
        let admin = m(2, 2, perm::ALL & !perm::ADMINISTRATOR, false);
        let admin2 = m(3, 2, perm::ALL & !perm::ADMINISTRATOR, false);
        let moder = m(4, 1, MOD, false);
        let member = m(5, 0, 0, false);
        assert!(owner.can_act_on(&admin), "владелец над всеми");
        assert!(owner.can_act_on(&member));
        assert!(!owner.can_act_on(&owner), "над собой — нельзя");
        assert!(!admin.can_act_on(&admin), "над собой — нельзя");
        assert!(!admin.can_act_on(&admin2), "равные позиции — нельзя");
        assert!(admin.can_act_on(&moder));
        assert!(moder.can_act_on(&member));
        assert!(!member.can_act_on(&m(6, 0, 0, false)));
        for x in [&admin, &moder, &member] {
            assert!(!x.can_act_on(&owner), "над владельцем — никто");
        }
    }

    #[test]
    fn can_manage_role_needs_perm_and_lower() {
        let owner = m(1, 0, 0, true);
        let admin = m(2, 2, perm::MANAGE_ROLES, false);
        let moder = m(3, 1, MOD, false);
        let low = m(4, 1, perm::MANAGE_ROLES, false);
        assert!(owner.can_manage_role(5) && owner.can_manage_role(0));
        assert!(admin.can_manage_role(1));
        assert!(admin.can_manage_role(0), "@everyone — ниже любой роли");
        assert!(!admin.can_manage_role(2), "свою позицию — нельзя");
        assert!(!admin.can_manage_role(3));
        assert!(!moder.can_manage_role(0), "без MANAGE_ROLES — нельзя");
        assert!(low.can_manage_role(0));
        let everyone_only = m(5, 0, 0, false);
        let mut ctx = everyone_only.clone();
        ctx.perms |= perm::MANAGE_ROLES;
        assert!(!ctx.can_manage_role(0), "без ролей нельзя править даже @everyone");
    }

    #[test]
    fn can_change_bits_only_own_bits() {
        let moder = m(3, 1, perm::KICK | perm::BAN | perm::MANAGE_ROLES, false);
        let old = perm::KICK;
        assert!(!moder.can_change_bits(old, old | perm::MANAGE_SERVER), "не может добавить бит, которого нет у себя");
        assert!(!moder.can_change_bits(perm::MANAGE_SERVER, 0), "и снять тоже");
        assert!(moder.can_change_bits(old, 0), "свой бит KICK — можно переключить");
        assert!(moder.can_change_bits(0, perm::KICK | perm::BAN));
        assert!(moder.can_change_bits(perm::MANAGE_SERVER, perm::MANAGE_SERVER | perm::KICK), "чужой бит не трогаем — можно");
    }

    #[test]
    fn administrator_can_change_any_bits() {
        let admin = m(2, 2, perm::ADMINISTRATOR, false);
        assert!(admin.can_change_bits(0, perm::ALL));
        assert!(m(1, 0, 0, true).can_change_bits(perm::ALL, 0), "владелец — любые");
    }

    #[test]
    fn require() {
        let member = m(5, 0, 0, false);
        assert!(member.require(perm::INVITE).is_ok());
        assert!(matches!(member.require(perm::KICK), Err(AppError::Forbidden)));
        assert!(m(2, 2, perm::ADMINISTRATOR, false).require(perm::MANAGE_SERVER).is_ok(), "ADMINISTRATOR — все права");
        assert!(m(1, 0, 0, true).require_owner().is_ok());
        assert!(matches!(m(2, 2, perm::ADMINISTRATOR, false).require_owner(), Err(AppError::Forbidden)));
    }
}

//! Настройки уведомлений на человека (C1): `GET /notify-settings` — все мои строки, `PUT /notify-settings` —
//! записать одну (пустая — удалить). Цель обязана быть моей: сервер, где я участник, канал, который я вижу,
//! или моё ЛС. Событие `notify_settings` уходит всем моим открытым потокам.

use axum::{
    Json,
    extract::State,
    http::StatusCode,
};
use proto::{NotifyKind, NotifyLevel, NotifySetting, ServerEvent};

use crate::{
    AppState,
    dm::dm_member,
    error::{AppError, AppResult},
    events::{Audience, publish},
    extract::{ApiJson, AuthUser},
    perm,
};

/// `GET /notify-settings` — все мои настройки (в том числе с покинутых серверов: клиент сам не показывает то,
/// чего у него нет).
pub async fn list(State(state): State<AppState>, user: AuthUser) -> AppResult<Json<Vec<NotifySetting>>> {
    type Row = (String, i64, Option<String>, Option<i64>, i64);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT kind, target_id, level, muted_until, suppress_everyone
         FROM notify_settings WHERE user_id = ? ORDER BY target_id",
    )
    .bind(user.id)
    .fetch_all(&state.inner.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|(kind, target_id, level, muted_until, suppress)| {
                Ok(NotifySetting {
                    kind: parse(kind.as_str(), kind_parse)?,
                    target_id,
                    level: level.map(|l| parse(l.as_str(), level_parse)).transpose()?,
                    muted_until,
                    suppress_everyone: suppress != 0,
                })
            })
            .collect::<AppResult<Vec<_>>>()?,
    ))
}

/// `PUT /notify-settings` — записать настройку (пустая — удалить) и разослать её моим клиентам. Ответ — 204.
pub async fn put(
    State(state): State<AppState>,
    user: AuthUser,
    ApiJson(req): ApiJson<NotifySetting>,
) -> AppResult<StatusCode> {
    let db = &state.inner.db;
    if req.muted_until.is_some_and(|until| until < 0) {
        return Err(AppError::BadRequest("muted_until не может быть отрицательным".into()));
    }
    // Цель должна быть моей, иначе это способ прощупать чужие id: чужой сервер, невидимый канал и чужое ЛС
    // отвечают одинаково — «не найдено». В ЛС уровень и «не будить @все» не имеют смысла — не сохраняем их.
    let mut setting = req;
    let mut dm = false;
    match setting.kind {
        NotifyKind::Server => {
            let mine: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM servers s JOIN server_members m ON m.server_id = s.id WHERE s.id = ? AND m.user_id = ?",
            )
            .bind(setting.target_id)
            .bind(user.id)
            .fetch_optional(db)
            .await?;
            mine.ok_or(AppError::NotFound)?;
        }
        NotifyKind::Channel => {
            let ch: crate::db::ChannelRow = sqlx::query_as(crate::db::CHANNEL_SELECT_BY_ID)
                .bind(setting.target_id)
                .fetch_optional(db)
                .await?
                .ok_or(AppError::NotFound)?;
            if ch.server_id.is_none() {
                dm_member(db, setting.target_id, user.id).await?.ok_or(AppError::NotFound)?;
                dm = true;
            } else {
                // VIEW_CHANNEL есть — цель видна; канал без права, как чужой, — «не найдено»
                perm::channel_member(db, setting.target_id, user.id).await?;
            }
        }
    }
    if dm {
        setting.level = None;
        setting.suppress_everyone = false;
    }
    let empty = setting.level.is_none() && setting.muted_until.is_none() && !setting.suppress_everyone;
    if empty {
        sqlx::query("DELETE FROM notify_settings WHERE user_id = ? AND kind = ? AND target_id = ?")
            .bind(user.id)
            .bind(kind_of(setting.kind))
            .bind(setting.target_id)
            .execute(db)
            .await?;
    } else {
        sqlx::query(
            "INSERT INTO notify_settings (user_id, kind, target_id, level, muted_until, suppress_everyone)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (user_id, kind, target_id) DO UPDATE
             SET level = excluded.level, muted_until = excluded.muted_until,
                 suppress_everyone = excluded.suppress_everyone",
        )
        .bind(user.id)
        .bind(kind_of(setting.kind))
        .bind(setting.target_id)
        .bind(setting.level.map(level_of))
        .bind(setting.muted_until)
        .bind(i64::from(setting.suppress_everyone))
        .execute(db)
        .await?;
    }
    // пустая тоже уходит: клиенты убирают настройку у себя
    publish(&state, Audience::Users(vec![user.id]), ServerEvent::NotifySettings { setting });
    Ok(StatusCode::NO_CONTENT)
}

fn kind_of(kind: NotifyKind) -> &'static str {
    match kind {
        NotifyKind::Server => "server",
        NotifyKind::Channel => "channel",
    }
}

fn level_of(level: NotifyLevel) -> &'static str {
    match level {
        NotifyLevel::All => "all",
        NotifyLevel::Mentions => "mentions",
        NotifyLevel::None => "none",
    }
}

fn kind_parse(s: &str) -> Option<NotifyKind> {
    match s {
        "server" => Some(NotifyKind::Server),
        "channel" => Some(NotifyKind::Channel),
        _ => None,
    }
}

fn level_parse(s: &str) -> Option<NotifyLevel> {
    match s {
        "all" => Some(NotifyLevel::All),
        "mentions" => Some(NotifyLevel::Mentions),
        "none" => Some(NotifyLevel::None),
        _ => None,
    }
}

/// Значение из базы: CHECK миграции не даёт других, но строку читаем без разбора.
fn parse<T>(value: &str, f: fn(&str) -> Option<T>) -> AppResult<T> {
    f(value).ok_or_else(|| AppError::Internal(anyhow::anyhow!("notify_settings: неожиданное значение {value:?}")))
}

//! Чат текстовых каналов: история, отправка, картинки, поток событий (SSE).
//!
//! Новые сообщения доставляются через `GET /events` (Server-Sent Events), а не WebSocket: обычный HTTP-ответ
//! проходит через системный прокси клиента и reverse proxy без особых настроек (`X-Accel-Buffering: no`).

use std::{
    collections::{HashMap, HashSet},
    path::Path as FsPath,
    time::Duration,
};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State, rejection::BytesRejection, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use proto::{EditMessageRequest, Attachment, Author, Message, QuoteKind, Reaction, ReplyQuote, SendMessageRequest, ServerEvent, limits};
use serde::Deserialize;

use crate::{
    AppState, access,
    error::{AppError, AppResult},
    events::{Audience, publish},
    perm,
    extract::{ApiJson, AuthUser},
    now, security,
};

/// Сколько живёт загруженная, но не отправленная картинка.
pub const PENDING_TTL_SECS: i64 = 3600;
/// Неотправленных картинок на пользователя.
const PENDING_MAX: i64 = 20;

/// Литерал (а не const), чтобы склеивать запросы через `concat!` — sqlx принимает только статические строки.
macro_rules! select_messages {
    () => {
        "SELECT m.id, m.channel_id, m.author_id, u.name AS author_name, u.display_name AS author_display, u.avatar_key AS author_avatar, m.content,
        m.created_at, m.edited_at, m.reply_to, m.sticker
     FROM messages m JOIN users u ON u.id = m.author_id
     WHERE m.channel_id = ? AND m.deleted_at IS NULL"
    };
}

#[derive(sqlx::FromRow)]
pub(crate) struct MessageRow {
    id: i64,
    channel_id: i64,
    author_id: i64,
    author_name: String,
    author_display: Option<String>,
    author_avatar: Option<String>,
    content: String,
    created_at: i64,
    edited_at: Option<i64>,
    reply_to: Option<i64>,
    sticker: Option<String>,
}

#[derive(sqlx::FromRow)]
struct AttachmentRow {
    id: i64,
    message_id: Option<i64>,
    file_name: String,
    mime: String,
    size: i64,
    width: Option<i64>,
    height: Option<i64>,
}

impl From<&AttachmentRow> for Attachment {
    fn from(r: &AttachmentRow) -> Self {
        Attachment {
            id: r.id,
            name: r.file_name.clone(),
            mime: r.mime.clone(),
            size: r.size.max(0) as u64,
            width: r.width.unwrap_or(0).max(0) as u32,
            height: r.height.unwrap_or(0).max(0) as u32,
        }
    }
}

/// Куда относится чат: текстовый канал сервера или ЛС.
pub(crate) struct ChatTarget {
    /// ЛС: кому рассылать события. У канала сервера — None: получатели считаются при отправке.
    pub audience: Option<Audience>,
    /// ЛС: (собеседник, кто открыл диалог).
    pub dm: Option<(i64, i64)>,
    /// Участник сервера с правами **в этом канале** (Some — канал сервера, None — ЛС).
    pub member: Option<perm::MemberCtx>,
    /// Новое сообщение — ответ: кого уведомить (автора исходного).
    ping: Option<i64>,
    /// Чьё сообщение правят: автору правка приходит и без READ_HISTORY.
    author: Option<i64>,
}

impl ChatTarget {
    /// Право в канале сервера; в ЛС права не действуют.
    fn require(&self, p: u32) -> AppResult<()> {
        self.member.as_ref().map_or(Ok(()), |m| m.require(p))
    }

    /// Отправить событие этого чата: в ЛС — двоим, в канале — тем, кто видит его сейчас. События одного чата идут по
    /// очереди, а `event` читает базу уже в свою очередь: старые данные не придут после новых. None — отправлять
    /// нечего (сообщение уже удалено). Не удалось прочитать — вместо события Resync. Вызывать вне транзакции.
    async fn publish(
        self,
        state: &AppState,
        channel_id: i64,
        event: impl Future<Output = AppResult<Option<ServerEvent>>>,
    ) -> AppResult<()> {
        let lock = state.inner.publish_locks.of(channel_id);
        let _turn = lock.lock().await;
        let event = match event.await {
            Ok(Some(event)) => event,
            Ok(None) => return Ok(()),
            Err(e) => {
                tracing::error!(channel_id, error = ?e, "не удалось собрать событие чата");
                if let Some(audience) = self.audience.or(self.member.map(|m| Audience::Server(m.server_id))) {
                    publish(state, audience, ServerEvent::Resync);
                }
                return Err(e);
            }
        };
        match (self.audience, event) {
            (Some(audience), event) => publish(state, audience, event),
            (None, ServerEvent::MessageCreated { message }) => access::publish_message(state, message, self.ping).await,
            (None, event @ ServerEvent::MessageEdited { message_id, .. }) => {
                access::publish_edit(state, channel_id, message_id, self.author, event).await;
            }
            (None, event) => access::publish_channel(state, channel_id, event).await,
        }
        Ok(())
    }
}

/// Текстовый канал сервера, который ты видишь, или твой ЛС. Чужой или невидимый — NotFound.
pub(crate) async fn chat_target(state: &AppState, id: i64, user_id: i64) -> AppResult<ChatTarget> {
    let db = &state.inner.db;
    let ch: crate::db::ChannelRow = sqlx::query_as(crate::db::CHANNEL_SELECT_BY_ID)
        .bind(id)
        .fetch_optional(db)
        .await?
        .ok_or(AppError::NotFound)?;
    if ch.server_id.is_none() {
        let (other, opened_by) = crate::dm::dm_member(db, id, user_id).await?.ok_or(AppError::NotFound)?;
        return Ok(ChatTarget { audience: Some(Audience::Users(vec![user_id, other])), dm: Some((other, opened_by)), member: None, ping: None, author: None });
    }
    let (m, ch) = perm::channel_member(db, id, user_id).await?;
    if ch.kind != "text" {
        return Err(AppError::BadRequest("это не текстовый канал".into()));
    }
    Ok(ChatTarget { audience: None, dm: None, member: Some(m), ping: None, author: None })
}

/// Реакции на сообщения (одним запросом): message_id → реакции в порядке первой постановки.
async fn load_reactions(db: &sqlx::SqlitePool, ids: &[i64]) -> AppResult<HashMap<i64, Vec<Reaction>>> {
    let mut out: HashMap<i64, Vec<Reaction>> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT message_id, user_id, name FROM message_reactions WHERE message_id IN (");
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(*id);
    }
    qb.push(") ORDER BY created_at, rowid");
    let rows: Vec<(i64, i64, String)> = qb.build_query_as().fetch_all(db).await?;
    for (mid, uid, name) in rows {
        let list = out.entry(mid).or_default();
        match list.iter_mut().find(|r| r.name == name) {
            Some(r) => r.users.push(uid),
            None => list.push(Reaction { name, users: vec![uid] }),
        }
    }
    Ok(out)
}

#[derive(sqlx::FromRow)]
struct QuoteRow {
    id: i64,
    channel_id: i64,
    author_id: i64,
    name: String,
    display_name: Option<String>,
    avatar_key: Option<String>,
    content: String,
    sticker: Option<String>,
    edited_at: Option<i64>,
}

/// Цитаты исходных сообщений (одним запросом): id исходного → (его канал, цитата). Удалённых здесь нет; цитату из
/// чужого канала отсекает вызывающий (строки поиска — из разных каналов).
async fn load_quotes(db: &sqlx::SqlitePool, rows: &[MessageRow]) -> AppResult<HashMap<i64, (i64, ReplyQuote)>> {
    let ids: HashSet<i64> = rows.iter().filter_map(|r| r.reply_to).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT m.id, m.channel_id, m.author_id, u.name, u.display_name, u.avatar_key, m.content, m.sticker, m.edited_at
         FROM messages m JOIN users u ON u.id = m.author_id
         WHERE m.deleted_at IS NULL AND m.id IN (",
    );
    let mut sep = qb.separated(", ");
    for id in ids {
        sep.push_bind(id);
    }
    qb.push(")");
    let list: Vec<QuoteRow> = qb.build_query_as().fetch_all(db).await?;
    Ok(list
        .into_iter()
        .map(|q| {
            let (kind, text) = if q.sticker.is_some() {
                (QuoteKind::Sticker, String::new())
            } else {
                proto::quote_text(&q.content)
            };
            let author = Author { id: q.author_id, name: q.name, display_name: q.display_name, avatar: q.avatar_key };
            (q.id, (q.channel_id, ReplyQuote::Message { author, kind, text, edited_at: q.edited_at }))
        })
        .collect())
}

/// Строки сообщений → `Message` с вложениями, реакциями и цитатами (каждое — одним запросом на всю страницу). Цитата —
/// только из канала самого сообщения; кому она недоступна, решает вызывающий.
pub(crate) async fn with_attachments(state: &AppState, rows: Vec<MessageRow>) -> AppResult<Vec<Message>> {
    let mut by_msg: HashMap<i64, Vec<Attachment>> = HashMap::new();
    if !rows.is_empty() {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT id, message_id, file_name, mime, size, width, height FROM attachments WHERE message_id IN (",
        );
        let mut sep = qb.separated(", ");
        for r in &rows {
            sep.push_bind(r.id);
        }
        qb.push(") ORDER BY id");
        let atts: Vec<AttachmentRow> = qb.build_query_as().fetch_all(&state.inner.db).await?;
        for a in &atts {
            if let Some(mid) = a.message_id {
                by_msg.entry(mid).or_default().push(a.into());
            }
        }
    }
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let mut reactions = load_reactions(&state.inner.db, &ids).await?;
    let quotes = load_quotes(&state.inner.db, &rows).await?;
    Ok(rows
        .into_iter()
        .map(|r| Message {
            attachments: by_msg.remove(&r.id).unwrap_or_default(),
            reactions: reactions.remove(&r.id).unwrap_or_default(),
            sticker: r.sticker,
            id: r.id,
            channel_id: r.channel_id,
            author: Author {
                display_name: r.author_display,
                avatar: r.author_avatar,
                id: r.author_id,
                name: r.author_name,
            },
            content: r.content,
            created_at: r.created_at,
            edited_at: r.edited_at,
            reply_to: r.reply_to,
            quote: r.reply_to.map(|id| {
                quotes.get(&id).filter(|(ch, _)| *ch == r.channel_id).map_or(ReplyQuote::Deleted, |(_, q)| q.clone())
            }),
            reply_ping: false,
            mention_everyone: None,
        })
        .collect())
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    /// Сообщения старше этого id (подгрузка при прокрутке вверх).
    before: Option<i64>,
    /// Сообщения новее этого id (дозапрос после переподключения).
    after: Option<i64>,
    /// Сообщение с этим id и по половине `limit` до и после него (переход к сообщению).
    around: Option<i64>,
    limit: Option<u32>,
}

/// `GET /channels/{id}/messages?before=|after=|around=&limit=` — страница истории, всегда по возрастанию id.
/// Без параметров — последние `limit` сообщений. Без READ_HISTORY — всегда пусто.
/// `around`: сообщения нет в этом канале или оно удалено — NotFound.
pub async fn list_messages(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    q: Result<Query<HistoryQuery>, QueryRejection>,
) -> AppResult<Json<Vec<Message>>> {
    let Query(q) = q.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let target = chat_target(&state, id, user.id).await?;
    if target.require(proto::perm::READ_HISTORY).is_err() {
        return Ok(Json(Vec::new()));
    }
    let limit = q
        .limit
        .unwrap_or(limits::HISTORY_PAGE)
        .clamp(1, limits::HISTORY_PAGE_MAX) as i64;
    if let Some(around) = q.around {
        if q.before.is_some() || q.after.is_some() {
            return Err(AppError::BadRequest("around вместе с before и after не поддерживается".into()));
        }
        return Ok(Json(with_attachments(&state, rows_around(&state, id, around, limit / 2).await?).await?));
    }
    let rows: Vec<MessageRow> = match (q.before, q.after) {
        (Some(_), Some(_)) => {
            return Err(AppError::BadRequest(
                "before и after вместе не поддерживаются".into(),
            ));
        }
        (None, Some(after)) => {
            sqlx::query_as(concat!(
                select_messages!(),
                " AND m.id > ? ORDER BY m.id ASC LIMIT ?"
            ))
            .bind(id)
            .bind(after)
            .bind(limit)
            .fetch_all(&state.inner.db)
            .await?
        }
        (before, None) => {
            let mut rows: Vec<MessageRow> = sqlx::query_as(concat!(
                select_messages!(),
                " AND m.id < ? ORDER BY m.id DESC LIMIT ?"
            ))
            .bind(id)
            .bind(before.unwrap_or(i64::MAX))
            .bind(limit)
            .fetch_all(&state.inner.db)
            .await?;
            rows.reverse();
            rows
        }
    };
    Ok(Json(with_attachments(&state, rows).await?))
}

/// Сообщение `id` и до `half` сообщений с каждой стороны — из одного снимка базы.
async fn rows_around(state: &AppState, channel_id: i64, id: i64, half: i64) -> AppResult<Vec<MessageRow>> {
    let mut tx = state.inner.db.begin().await?;
    let mut rows: Vec<MessageRow> = sqlx::query_as(concat!(select_messages!(), " AND m.id <= ? ORDER BY m.id DESC LIMIT ?"))
        .bind(channel_id)
        .bind(id)
        .bind(half + 1)
        .fetch_all(&mut *tx)
        .await?;
    if rows.first().is_none_or(|r| r.id != id) {
        return Err(AppError::NotFound);
    }
    rows.reverse();
    let newer: Vec<MessageRow> = sqlx::query_as(concat!(select_messages!(), " AND m.id > ? ORDER BY m.id ASC LIMIT ?"))
        .bind(channel_id)
        .bind(id)
        .bind(half)
        .fetch_all(&mut *tx)
        .await?;
    rows.extend(newer);
    Ok(rows)
}

async fn load_message(state: &AppState, channel_id: i64, id: i64) -> AppResult<Message> {
    let rows: Vec<MessageRow> = sqlx::query_as(concat!(select_messages!(), " AND m.id = ?"))
        .bind(channel_id)
        .bind(id)
        .fetch_all(&state.inner.db)
        .await?;
    with_attachments(state, rows)
        .await?
        .pop()
        .ok_or(AppError::NotFound)
}

/// `POST /channels/{id}/messages` — отправить. Событие `message_created` получают все, кто видит канал (и сам автор).
/// Ответ (`reply_to`) — только с READ_HISTORY и пока исходное сообщение не удалено (иначе `reply_gone`).
pub async fn send_message(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    ApiJson(req): ApiJson<SendMessageRequest>,
) -> AppResult<(StatusCode, Json<Message>)> {
    let mut target = chat_target(&state, id, user.id).await?;
    if let Some((other, opened_by)) = target.dm
        && !crate::dm::can_write(&state.inner.db, user.id, other, Some(opened_by)).await?
    {
        return Err(crate::dm::not_allowed());
    }
    state
        .inner
        .chat_limiter
        .check(user.id)
        .map_err(|retry_after_secs| AppError::RateLimited { retry_after_secs })?;
    target.require(proto::perm::SEND_MESSAGES)?;
    if req.reply_to.is_some() {
        target.require(proto::perm::READ_HISTORY)?;
    }
    let content = req.content.trim().to_string();
    if content.chars().count() > limits::MESSAGE_MAX {
        return Err(AppError::Validation(format!(
            "сообщение длиннее {} символов",
            limits::MESSAGE_MAX
        )));
    }
    let mut ids = req.attachments;
    ids.sort_unstable();
    ids.dedup();
    if ids.len() > limits::ATTACHMENTS_MAX {
        return Err(AppError::Validation(format!(
            "не больше {} картинок в сообщении",
            limits::ATTACHMENTS_MAX
        )));
    }
    let sticker = req.sticker.filter(|s| !s.is_empty());
    if let Some(s) = &sticker
        && !proto::STICKERS.iter().any(|(id, _)| id == s)
    {
        return Err(AppError::Validation("нет такого стикера".into()));
    }
    if content.is_empty() && ids.is_empty() && sticker.is_none() {
        return Err(AppError::Validation("пустое сообщение".into()));
    }

    // свои файлы и картинки — только с ATTACH_FILES (GIF из поиска и стикеры — без него); до вставки сообщения
    if target.member.is_some() && !ids.is_empty() {
        let mut q = sqlx::QueryBuilder::new("SELECT COUNT(*) FROM attachments WHERE source IS NULL AND uploader_id = ");
        q.push_bind(user.id).push(" AND id IN (");
        let mut sep = q.separated(", ");
        for aid in &ids {
            sep.push_bind(*aid);
        }
        q.push(")");
        let own: i64 = q.build_query_scalar().fetch_one(&state.inner.db).await?;
        if own > 0 {
            target.require(proto::perm::ATTACH_FILES)?;
        }
    }

    let mut tx = state.inner.db.begin().await?;
    // исходное проверяет сама вставка: удалить его между проверкой и записью ответа нельзя
    let inserted = sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, created_at, sticker, reply_to)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE ?6 IS NULL OR EXISTS (SELECT 1 FROM messages WHERE id = ?6 AND channel_id = ?1 AND deleted_at IS NULL)",
    )
    .bind(id)
    .bind(user.id)
    .bind(&content)
    .bind(now())
    .bind(&sticker)
    .bind(req.reply_to)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(AppError::ReplyGone);
    }
    let mid = inserted.last_insert_rowid();
    if let Some(orig) = req.reply_to.filter(|_| req.reply_ping && target.member.is_some()) {
        let author: i64 = sqlx::query_scalar("SELECT author_id FROM messages WHERE id = ?").bind(orig).fetch_one(&mut *tx).await?;
        // 0 — удалённый аккаунт
        target.ping = Some(author).filter(|a| *a != user.id && *a != 0);
    }
    for aid in &ids {
        let n = sqlx::query(
            "UPDATE attachments SET message_id = ? WHERE id = ? AND uploader_id = ? AND message_id IS NULL",
        )
        .bind(mid)
        .bind(aid)
        .bind(user.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n != 1 {
            return Err(AppError::BadRequest(
                "вложение не найдено или уже отправлено".into(),
            ));
        }
    }
    tx.commit().await?;
    // своё сообщение — прочитано
    crate::dm::mark_read(&state.inner.db, user.id, id, mid).await?;

    let msg = load_message(&state, id, mid).await?;
    // Есть ли право «Упоминать @все» и упоминание всех в тексте: личный признак события (в ЛС права нет — Some(false)).
    // Пока ждали очереди, сообщение могли удалить или поставить реакцию: в событие идёт то, что есть сейчас.
    let mention_everyone = Some(
        target.member.as_ref().is_some_and(|m| proto::perm::has(m.perms, proto::perm::MENTION_EVERYONE))
            && proto::mentions_everyone(&content),
    );
    let event = async {
        match load_message(&state, id, mid).await {
            Ok(mut message) => {
                message.mention_everyone = mention_everyone;
                Ok(Some(ServerEvent::MessageCreated { message }))
            }
            Err(AppError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    };
    // Сообщение уже записано: сбой рассылки (он в логе, участники получили Resync) запрос не проваливает.
    let _ = target.publish(&state, id, event).await;
    Ok((StatusCode::CREATED, Json(msg)))
}

/// `PUT /messages/{id}/reactions/{name}` — поставить реакцию (повтор — без ошибки). Нужно READ_HISTORY,
/// для нового эмодзи — ещё ADD_REACTIONS.
pub async fn put_reaction(
    State(state): State<AppState>,
    user: AuthUser,
    Path((mid, name)): Path<(i64, String)>,
) -> AppResult<StatusCode> {
    react(&state, user.id, mid, &name, true).await
}

/// `DELETE /messages/{id}/reactions/{name}` — убрать свою реакцию.
pub async fn delete_reaction(
    State(state): State<AppState>,
    user: AuthUser,
    Path((mid, name)): Path<(i64, String)>,
) -> AppResult<StatusCode> {
    react(&state, user.id, mid, &name, false).await
}

async fn react(state: &AppState, user_id: i64, mid: i64, name: &str, on: bool) -> AppResult<StatusCode> {
    if !proto::reaction_valid(name) {
        return Err(AppError::Validation("нет такой реакции".into()));
    }
    let db = &state.inner.db;
    let channel_id: i64 = sqlx::query_scalar("SELECT channel_id FROM messages WHERE id = ? AND deleted_at IS NULL")
        .bind(mid)
        .fetch_optional(db)
        .await?
        .ok_or(AppError::NotFound)?;
    // доступ к каналу (чужой или невидимый — NotFound, как и для истории)
    let target = chat_target(state, channel_id, user_id).await?;
    if on
        && let Some((other, opened_by)) = target.dm
        && !crate::dm::can_write(&state.inner.db, user_id, other, Some(opened_by)).await?
    {
        return Err(crate::dm::not_allowed());
    }
    if on {
        target.require(proto::perm::READ_HISTORY)?;
    }
    state.inner.chat_limiter.check(user_id).map_err(|retry_after_secs| AppError::RateLimited { retry_after_secs })?;
    let changed = if on {
        // новый вид реакции — только пока их меньше лимита
        let (distinct, has): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(DISTINCT name), COALESCE(SUM(name = ?), 0) FROM message_reactions WHERE message_id = ?",
        )
        .bind(name)
        .bind(mid)
        .fetch_one(db)
        .await?;
        if has == 0 {
            target.require(proto::perm::ADD_REACTIONS)?;
        }
        if has == 0 && distinct >= proto::REACTIONS_PER_MESSAGE_MAX as i64 {
            return Err(AppError::Validation("слишком много разных реакций".into()));
        }
        sqlx::query("INSERT OR IGNORE INTO message_reactions (message_id, user_id, name, created_at) VALUES (?, ?, ?, ?)")
            .bind(mid)
            .bind(user_id)
            .bind(name)
            .bind(now())
            .execute(db)
            .await?
            .rows_affected()
    } else {
        sqlx::query("DELETE FROM message_reactions WHERE message_id = ? AND user_id = ? AND name = ?")
            .bind(mid)
            .bind(user_id)
            .bind(name)
            .execute(db)
            .await?
            .rows_affected()
    };
    if changed > 0 {
        let event = async {
            let reactions = load_reactions(db, &[mid]).await?.remove(&mid).unwrap_or_default();
            let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM messages WHERE id = ? AND deleted_at IS NULL")
                .bind(mid)
                .fetch_optional(db)
                .await?;
            Ok(exists.map(|_| ServerEvent::ReactionsChanged { channel_id, message_id: mid, reactions }))
        };
        target.publish(state, channel_id, event).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Тип картинки по сигнатуре (расширению/заголовку клиента не верим).
pub fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub(crate) fn storage_path(state: &AppState, key: &str) -> std::path::PathBuf {
    state.inner.uploads_dir.join(key)
}

pub(crate) async fn write_atomic(path: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let tmp = path.with_extension("part");
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await
}

#[derive(Deserialize)]
pub struct UploadQuery {
    /// Имя файла (для показа и сохранения).
    #[serde(default)]
    name: String,
    /// 1 — файл любого формата (без проверки и перекодирования), иначе картинка.
    #[serde(default)]
    file: u8,
}

/// `POST /uploads?name=&file=1` — тело запроса = файл. Без `file=1` — картинка (проверка, очистка, до 8 МБ),
/// с ним — файл любого формата до 50 МБ. Ответ — `Attachment` (id указать при отправке сообщения).
pub async fn upload(
    State(state): State<AppState>,
    user: AuthUser,
    q: Result<Query<UploadQuery>, QueryRejection>,
    body: Result<Bytes, BytesRejection>,
) -> AppResult<(StatusCode, Json<Attachment>)> {
    let Query(q) = q.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let as_file = q.file == 1;
    let max = if as_file { limits::FILE_MAX_BYTES } else { limits::IMAGE_MAX_BYTES };
    let too_big = || {
        AppError::Validation(format!(
            "{} больше {} МБ",
            if as_file { "файл" } else { "картинка" },
            max / (1024 * 1024)
        ))
    };
    let body = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_big()
        } else {
            AppError::BadRequest(e.body_text())
        }
    })?;
    state
        .inner
        .upload_limiter
        .check(user.id)
        .map_err(|retry_after_secs| AppError::RateLimited { retry_after_secs })?;
    if body.len() > max {
        return Err(too_big());
    }
    let name = file_name(&q.name);
    if as_file {
        if body.is_empty() {
            return Err(AppError::Validation("файл пустой".into()));
        }
        return save_file(&state, &user, body, &name).await;
    }
    save_upload(&state, &user, body, &name, None).await
}

/// Имя файла для показа: без пути и управляющих символов, не длиннее `FILE_NAME_MAX`; пустое — «file».
pub(crate) fn file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base.chars().filter(|c| !c.is_control() && *c != '"').take(limits::FILE_NAME_MAX).collect();
    let clean = clean.trim().trim_start_matches('.').trim().to_string();
    if clean.is_empty() { "file".into() } else { clean }
}

async fn pending_check(state: &AppState, user: &AuthUser) -> AppResult<()> {
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM attachments WHERE uploader_id = ? AND message_id IS NULL",
    )
    .bind(user.id)
    .fetch_one(&state.inner.db)
    .await?;
    if pending >= PENDING_MAX {
        return Err(AppError::Validation(
            "слишком много неотправленных файлов".into(),
        ));
    }
    Ok(())
}

/// Файл любого формата: хранится как есть, отдаётся только на скачивание (`Content-Disposition: attachment`).
async fn save_file(state: &AppState, user: &AuthUser, body: Bytes, name: &str) -> AppResult<(StatusCode, Json<Attachment>)> {
    pending_check(state, user).await?;
    let key = security::new_session_token();
    write_atomic(&storage_path(state, &key), &body)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("запись файла: {e}")))?;
    const MIME: &str = "application/octet-stream";
    let id = sqlx::query(
        "INSERT INTO attachments (uploader_id, kind, mime, size, file_name, storage_key, created_at)
         VALUES (?, 'file', ?, ?, ?, ?, ?)",
    )
    .bind(user.id)
    .bind(MIME)
    .bind(body.len() as i64)
    .bind(name)
    .bind(&key)
    .bind(now())
    .execute(&state.inner.db)
    .await?
    .last_insert_rowid();
    tracing::info!(user_id = user.id, id, size = body.len(), "file uploaded");
    Ok((
        StatusCode::CREATED,
        Json(Attachment { id, name: name.into(), mime: MIME.into(), size: body.len() as u64, width: 0, height: 0 }),
    ))
}

/// Проверить и сохранить картинку как неотправленное вложение (общая часть `POST /uploads` и GIF из Klipy).
/// `source` — откуда она (`Some("gif")` — из поиска GIF; для таких вложений ATTACH_FILES не нужен).
pub(crate) async fn save_upload(state: &AppState, user: &AuthUser, raw: Bytes, name: &str, source: Option<&str>) -> AppResult<(StatusCode, Json<Attachment>)> {
    // Проверка и очистка (EXIF/GPS, текстовые чанки, комментарии GIF), лимиты декодирования.
    let (body, mime, w, h) = tokio::task::spawn_blocking(move || crate::media::sanitize_chat(&raw))
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("обработка картинки: {e}")))?
        .map_err(AppError::Validation)?;
    let (w, h) = (w as u64, h as u64);
    pending_check(state, user).await?;

    let key = security::new_session_token();
    write_atomic(&storage_path(state, &key), &body)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("запись файла: {e}")))?;
    let id = sqlx::query(
        "INSERT INTO attachments (uploader_id, kind, mime, size, width, height, file_name, storage_key, created_at, source)
         VALUES (?, 'image', ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(user.id)
    .bind(mime)
    .bind(body.len() as i64)
    .bind(w as i64)
    .bind(h as i64)
    .bind(name)
    .bind(&key)
    .bind(now())
    .bind(source)
    .execute(&state.inner.db)
    .await?
    .last_insert_rowid();
    tracing::info!(user_id = user.id, id, mime, size = body.len(), "image uploaded");
    Ok((
        StatusCode::CREATED,
        Json(Attachment {
            id,
            name: name.into(),
            mime: mime.into(),
            size: body.len() as u64,
            width: w as u32,
            height: h as u32,
        }),
    ))
}

/// `GET /attachments/{id}` — файл (только с авторизацией). Неотправленный виден лишь загрузившему.
pub async fn get_attachment(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    let row: Option<(String, String, Option<i64>, i64, String, String)> = sqlx::query_as(
        "SELECT mime, storage_key, message_id, uploader_id, kind, file_name FROM attachments WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.inner.db)
    .await?;
    let (mime, key, message_id, uploader, kind, name) = row.ok_or(AppError::NotFound)?;
    match message_id {
        // не отправлено — видит только загрузивший
        None if uploader != user.id => return Err(AppError::NotFound),
        None => {}
        // отправлено — тем, кто видит канал сообщения (или двоим в ЛС); без READ_HISTORY — только автору
        // и тем, кому сообщение пришло вживую
        Some(mid) => {
            let channel_id: i64 = sqlx::query_scalar("SELECT channel_id FROM messages WHERE id = ?")
                .bind(mid)
                .fetch_one(&state.inner.db)
                .await?;
            let target = chat_target(&state, channel_id, user.id).await?;
            if uploader != user.id
                && target.require(proto::perm::READ_HISTORY).is_err()
                && !state.inner.live_grants.allows(user.id, mid, now())
            {
                return Err(AppError::NotFound);
            }
        }
    }
    let bytes = match tokio::fs::read(storage_path(&state, &key)).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(AppError::NotFound),
        Err(e) => return Err(AppError::Internal(anyhow::anyhow!("чтение файла: {e}"))),
    };
    let mut resp = bytes.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&mime).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if kind == "file" {
        // произвольный файл — только скачать, браузер не должен его открывать
        if let Ok(v) = HeaderValue::from_str(&content_disposition(&name)) {
            h.insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok(resp)
}

/// `attachment; filename="ascii"; filename*=UTF-8''процент-кодирование` (RFC 6266).
fn content_disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect();
    let mut enc = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

/// `DELETE /messages/{id}` — удалить сообщение: своё — пока видишь канал, чужое на сервере — с правом
/// MANAGE_MESSAGES в канале (в ЛС — только своё). Сообщение пропадает у всех (`message_deleted`), его файлы удаляются с диска.
pub async fn delete_message(State(state): State<AppState>, user: AuthUser, Path(mid): Path<i64>) -> AppResult<StatusCode> {
    let db = &state.inner.db;
    let (channel_id, author_id): (i64, i64) =
        sqlx::query_as("SELECT channel_id, author_id FROM messages WHERE id = ? AND deleted_at IS NULL")
            .bind(mid)
            .fetch_optional(db)
            .await?
            .ok_or(AppError::NotFound)?;
    // чужой или невидимый канал — NotFound, как и для истории
    let target = chat_target(&state, channel_id, user.id).await?;
    if author_id != user.id {
        target.member.as_ref().ok_or(AppError::Forbidden)?.require(proto::perm::MANAGE_MESSAGES)?;
    }
    let mut tx = db.begin().await?;
    let n = sqlx::query("UPDATE messages SET deleted_at = ?, content = '', sticker = NULL WHERE id = ? AND deleted_at IS NULL")
        .bind(now())
        .bind(mid)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(AppError::NotFound);
    }
    let keys: Vec<String> = sqlx::query_scalar("DELETE FROM attachments WHERE message_id = ? RETURNING storage_key")
        .bind(mid)
        .fetch_all(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM message_reactions WHERE message_id = ?").bind(mid).execute(&mut *tx).await?;
    tx.commit().await?;
    remove_files(&state, &keys).await;
    tracing::info!(user_id = user.id, message_id = mid, by_author = author_id == user.id, "message deleted");
    let event = async {
        // тоже в свою очередь: отправка самого сообщения, если она шла, уже закончилась и новых пар не добавит
        state.inner.live_grants.drop_message(mid);
        Ok(Some(ServerEvent::MessageDeleted { channel_id, message_id: mid }))
    };
    target.publish(&state, channel_id, event).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PATCH /messages/{id}` — изменить текст своего сообщения (чужое — никому, стикер нельзя). Права — как для отправки:
/// тот, кому запретили писать, не может переписывать старое. Вложения, ответ и реакции не меняются, уведомлений нет.
pub async fn edit_message(
    State(state): State<AppState>,
    user: AuthUser,
    Path(mid): Path<i64>,
    ApiJson(req): ApiJson<EditMessageRequest>,
) -> AppResult<Json<Message>> {
    let db = &state.inner.db;
    let (channel_id, author_id, sticker): (i64, i64, Option<String>) =
        sqlx::query_as("SELECT channel_id, author_id, sticker FROM messages WHERE id = ? AND deleted_at IS NULL")
            .bind(mid)
            .fetch_optional(db)
            .await?
            .ok_or(AppError::NotFound)?;
    let target = chat_target(&state, channel_id, user.id).await?;
    if author_id != user.id {
        return Err(AppError::Forbidden);
    }
    if let Some((other, opened_by)) = target.dm
        && !crate::dm::can_write(db, user.id, other, Some(opened_by)).await?
    {
        return Err(crate::dm::not_allowed());
    }
    state.inner.chat_limiter.check(user.id).map_err(|retry_after_secs| AppError::RateLimited { retry_after_secs })?;
    target.require(proto::perm::SEND_MESSAGES)?;
    if sticker.is_some() {
        return Err(AppError::Validation("стикер изменить нельзя".into()));
    }
    let content = req.content.trim();
    if content.chars().count() > limits::MESSAGE_MAX {
        return Err(AppError::Validation(format!("сообщение длиннее {} символов", limits::MESSAGE_MAX)));
    }
    if content.is_empty() {
        let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attachments WHERE message_id = ?").bind(mid).fetch_one(db).await?;
        if files == 0 {
            return Err(AppError::Validation("пустое сообщение".into()));
        }
    }
    // Запись и рассылка — в отдельной задаче: если автор отключится (тогда axum бросает обработчик), правка всё равно
    // придёт остальным. Повтор того же текста — не правка и события уже не отправил бы.
    let content = content.to_string();
    let task = tokio::spawn(async move { save_edit(&state, target, user.id, channel_id, mid, &content).await });
    Ok(Json(task.await??))
}

/// Записать новый текст и разослать его; возвращает сообщение, каким его видит автор.
async fn save_edit(state: &AppState, mut target: ChatTarget, user_id: i64, channel_id: i64, mid: i64, content: &str) -> AppResult<Message> {
    let db = &state.inner.db;
    // Тот же текст — не правка. Время строго растёт, даже если правок в секунду несколько: клиенты сравнивают по нему.
    let changed = sqlx::query(
        "UPDATE messages SET content = ?1, edited_at = MAX(?2, COALESCE(edited_at, 0) + 1)
         WHERE id = ?3 AND deleted_at IS NULL AND content <> ?1",
    )
    .bind(content)
    .bind(now())
    .bind(mid)
    .execute(db)
    .await?
    .rows_affected();
    let history = target.require(proto::perm::READ_HISTORY).is_ok();
    // сбой чтения рассылке не мешает
    let msg = load_message(state, channel_id, mid).await;
    if changed > 0 {
        target.author = Some(user_id);
        let event = async {
            let row: Option<(String, Option<i64>)> =
                sqlx::query_as("SELECT content, edited_at FROM messages WHERE id = ? AND deleted_at IS NULL")
                    .bind(mid)
                    .fetch_optional(db)
                    .await?;
            Ok(row.and_then(|(content, at)| Some(ServerEvent::MessageEdited { channel_id, message_id: mid, content, edited_at: at? })))
        };
        // Правка уже записана: сбой рассылки (он в логе, участники получили Resync) запрос не проваливает.
        let _ = target.publish(state, channel_id, event).await;
    }
    // удалили тем временем — NotFound
    let mut msg = msg?;
    if !history {
        msg.quote = None;
    }
    Ok(msg)
}

/// Удалить с диска файлы по ключам (после удаления строк из БД).
pub async fn remove_files(state: &AppState, keys: &[String]) {
    for k in keys {
        if let Err(e) = tokio::fs::remove_file(storage_path(state, k)).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(key = %k, error = %e, "не удалось удалить файл вложения");
        }
    }
}

/// Убрать загруженные, но не отправленные картинки старше `PENDING_TTL_SECS`.
pub async fn cleanup_pending(state: &AppState) -> anyhow::Result<usize> {
    let keys: Vec<String> = sqlx::query_scalar(
        "DELETE FROM attachments WHERE message_id IS NULL AND created_at < ? RETURNING storage_key",
    )
    .bind(now() - PENDING_TTL_SECS)
    .fetch_all(&state.inner.db)
    .await?;
    remove_files(state, &keys).await;
    Ok(keys.len())
}

/// Фоновая уборка раз в 10 минут.
pub fn spawn_janitor(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tick.tick().await;
            match cleanup_pending(&state).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(n, "removed stale uploads"),
                Err(e) => tracing::warn!(error = ?e, "cleanup of uploads failed"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{content_disposition, file_name, sniff_image};

    #[test]
    fn file_names() {
        assert_eq!(file_name("C:\\Users\\x\\отчёт.pdf"), "отчёт.pdf");
        assert_eq!(file_name("../../etc/passwd"), "passwd");
        assert_eq!(file_name("a\nb\"c.txt"), "abc.txt");
        assert_eq!(file_name(""), "file");
        assert_eq!(file_name(".."), "file");
        assert_eq!(file_name(&"я".repeat(500)).chars().count(), proto::limits::FILE_NAME_MAX);
    }

    #[test]
    fn disposition() {
        assert_eq!(content_disposition("a b.zip"), "attachment; filename=\"a b.zip\"; filename*=UTF-8''a%20b.zip");
        assert_eq!(content_disposition("я.txt"), "attachment; filename=\"_.txt\"; filename*=UTF-8''%D1%8F.txt");
    }

    #[test]
    fn sniff() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"<svg"), None);
        assert_eq!(sniff_image(b""), None);
    }
}

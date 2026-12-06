//! Поиск по сообщениям: разбор запроса для триграммного индекса (`messages_fts`) и эндпоинты с проверкой доступа.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use proto::{ChannelKind, SearchResults, limits, perm};
use rust_stemmers::{Algorithm, Stemmer};
use serde::Deserialize;
use sqlx::{QueryBuilder, Sqlite};

use crate::{
    AppState,
    access::{Access, Object},
    chat::{self, MessageRow},
    error::{AppError, AppResult},
    extract::AuthUser,
};

const MAX_TERMS: usize = 10;

pub fn terms(q: &str) -> Vec<String> {
    let russian = Stemmer::create(Algorithm::Russian);
    let english = Stemmer::create(Algorithm::English);
    let mut terms = Vec::new();

    for word in q.split(|c: char| !c.is_alphanumeric()) {
        if word.chars().nth(2).is_none() {
            continue;
        }

        let word = word.to_lowercase();
        let stemmer = if word.chars().any(|c| {
            matches!(
                c,
                '\u{0400}'..='\u{052f}' | '\u{1c80}'..='\u{1c8f}' | '\u{a640}'..='\u{a69f}' | '\u{1e030}'..='\u{1e08f}'
            )
        }) {
            &russian
        } else {
            &english
        };
        // Триграммы ищут подстроку, а Porter2 меняет окончание (happy → happi):
        // берём общее начало основы и слова.
        let stem: String = stemmer
            .stem(&word)
            .chars()
            .zip(word.chars())
            .take_while(|(s, w)| s == w)
            .map(|(s, _)| s)
            .collect();
        // Триграммному индексу нужны хотя бы три символа.
        let term = if stem.chars().nth(2).is_some() {
            stem.as_str()
        } else {
            word.as_str()
        };
        if !terms.iter().any(|existing| existing == term) {
            terms.push(term.to_owned());
            if terms.len() == MAX_TERMS {
                break;
            }
        }
    }

    terms
}

pub fn fts_match(terms: &[String]) -> Option<String> {
    if terms.is_empty() {
        return None;
    }

    let phrases: Vec<_> = terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect();
    Some(phrases.join(" "))
}

// ---------------------------------------------------------------- эндпоинты

/// Параметры `GET /servers/{id}/search` и `GET /dms/{channel_id}/search`.
#[derive(Deserialize)]
pub struct SearchQuery {
    #[serde(default)]
    q: String,
    author: Option<i64>,
    /// Только сервер: один канал из доступных (иначе пусто).
    channel: Option<i64>,
    /// `image`, `file`, `link` через запятую — нужны все перечисленные.
    #[serde(default)]
    has: String,
    /// `new` (по умолчанию) или `old`.
    order: Option<String>,
    #[serde(default)]
    offset: u32,
}

/// Разобранный запрос.
struct Filters {
    terms: Vec<String>,
    fts: Option<String>,
    author: Option<i64>,
    channel: Option<i64>,
    image: bool,
    file: bool,
    link: bool,
    newest_first: bool,
    offset: u32,
}

impl Filters {
    fn parse(q: SearchQuery) -> AppResult<Filters> {
        if q.q.chars().count() > limits::SEARCH_QUERY_MAX {
            return Err(AppError::BadRequest(format!("запрос: до {} символов", limits::SEARCH_QUERY_MAX)));
        }
        let (mut image, mut file, mut link) = (false, false, false);
        for kind in q.has.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            match kind {
                "image" => image = true,
                "file" => file = true,
                "link" => link = true,
                _ => return Err(AppError::BadRequest("has: только image, file, link".into())),
            }
        }
        let newest_first = match q.order.as_deref() {
            None | Some("new") => true,
            Some("old") => false,
            Some(_) => return Err(AppError::BadRequest("order: new или old".into())),
        };
        let terms = terms(&q.q);
        let fts = fts_match(&terms);
        if fts.is_none() && q.author.is_none() && q.channel.is_none() && !(image || file || link) {
            return Err(AppError::BadRequest("пустой запрос".into()));
        }
        Ok(Filters { terms, fts, author: q.author, channel: q.channel, image, file, link, newest_first, offset: q.offset })
    }

    /// Условия выборки по каналам `channels` (не пусто).
    fn push_where(&self, qb: &mut QueryBuilder<Sqlite>, channels: &[i64]) {
        qb.push(" WHERE m.deleted_at IS NULL AND m.channel_id IN (");
        let mut sep = qb.separated(", ");
        for id in channels {
            sep.push_bind(*id);
        }
        qb.push(")");
        if let Some(author) = self.author {
            qb.push(" AND m.author_id = ").push_bind(author);
        }
        if let Some(fts) = &self.fts {
            qb.push(" AND m.id IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ").push_bind(fts.clone()).push(")");
        }
        for (on, kind) in [(self.image, "image"), (self.file, "file")] {
            if on {
                qb.push(" AND EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = m.id AND a.kind = ").push_bind(kind).push(")");
            }
        }
        if self.link {
            qb.push(" AND (m.content LIKE '%http://%' OR m.content LIKE '%https://%')");
        }
    }
}

/// Одна страница результатов в каналах `allowed` (уже проверенных на доступ).
async fn run(state: &AppState, allowed: &[i64], f: &Filters) -> AppResult<SearchResults> {
    let channels: Vec<i64> = allowed.iter().copied().filter(|c| f.channel.is_none_or(|want| want == *c)).collect();
    if channels.is_empty() {
        return Ok(SearchResults { total: 0, terms: f.terms.clone(), messages: Vec::new() });
    }
    // Число и страница — из одного снимка базы.
    let mut tx = state.inner.db.begin().await?;
    let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM messages m");
    f.push_where(&mut count, &channels);
    let total: i64 = count.build_query_scalar().fetch_one(&mut *tx).await?;
    let mut page = QueryBuilder::<Sqlite>::new(
        "SELECT m.id, m.channel_id, m.author_id, u.name AS author_name, u.display_name AS author_display,
                u.avatar_key AS author_avatar, m.content, m.created_at, m.edited_at, m.reply_to, m.sticker
         FROM messages m JOIN users u ON u.id = m.author_id",
    );
    f.push_where(&mut page, &channels);
    page.push(if f.newest_first { " ORDER BY m.id DESC" } else { " ORDER BY m.id ASC" });
    page.push(" LIMIT ").push_bind(i64::from(limits::SEARCH_PAGE)).push(" OFFSET ").push_bind(i64::from(f.offset));
    let rows: Vec<MessageRow> = page.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(SearchResults {
        total: u32::try_from(total).unwrap_or(u32::MAX),
        terms: f.terms.clone(),
        messages: chat::with_attachments(state, rows).await?,
    })
}

fn parse(state: &AppState, user: &AuthUser, q: Result<Query<SearchQuery>, QueryRejection>) -> AppResult<Filters> {
    let Query(q) = q.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let f = Filters::parse(q)?;
    state.inner.search_limiter.check(user.id).map_err(|retry_after_secs| AppError::RateLimited { retry_after_secs })?;
    Ok(f)
}

/// `GET /servers/{id}/search` — по текстовым каналам, где у человека есть VIEW_CHANNEL и READ_HISTORY. Не участник —
/// NotFound (как `GET /servers/{id}/channels`); `channel` вне доступных — пустой ответ.
pub async fn server(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    q: Result<Query<SearchQuery>, QueryRejection>,
) -> AppResult<Json<SearchResults>> {
    let f = parse(&state, &user, q)?;
    let access = Access::read(&state.inner.db, id).await?;
    access.member(user.id).ok_or(AppError::NotFound)?;
    let need = perm::VIEW_CHANNEL | perm::READ_HISTORY;
    let channels: Vec<i64> = access
        .layout_for(user.id)
        .channels
        .iter()
        .filter(|c| c.kind == ChannelKind::Text && perm::has(access.perms(user.id, Object::Channel(c.id)), need))
        .map(|c| c.id)
        .collect();
    Ok(Json(run(&state, &channels, &f).await?))
}

/// `GET /dms/{channel_id}/search` — только участнику пары, иначе NotFound.
pub async fn dm(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<i64>,
    q: Result<Query<SearchQuery>, QueryRejection>,
) -> AppResult<Json<SearchResults>> {
    let f = parse(&state, &user, q)?;
    crate::dm::dm_member(&state.inner.db, id, user.id).await?.ok_or(AppError::NotFound)?;
    Ok(Json(run(&state, &[id], &f).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_deduplicates_stems() {
        assert_eq!(terms("Стримы, СТРИМА!"), ["стрим"]);
        assert_eq!(terms("RUNNING-running / Cats 123"), ["run", "cat", "123"]);
    }

    #[test]
    fn skips_short_words_and_keeps_words_with_short_stems() {
        assert!(terms("ok да").is_empty());
        assert_eq!(terms("усы"), ["усы"]);
    }

    #[test]
    fn english_stems_stay_prefixes_of_the_word() {
        // Porter2 меняет окончание (happy → happi), а триграммы ищут подстроку.
        assert_eq!(terms("happy party studies"), ["happ", "part", "studi"]);
    }

    #[test]
    fn takes_at_most_ten_distinct_terms_in_order() {
        assert_eq!(
            terms("100 100 101 102 103 104 105 106 107 108 109 110"),
            [
                "100", "101", "102", "103", "104", "105", "106", "107", "108", "109"
            ],
        );
    }

    #[test]
    fn quotes_match_phrases_and_joins_them_with_implicit_and() {
        assert_eq!(fts_match(&[]), None);
        assert_eq!(fts_match(&["a\"b".into()]).as_deref(), Some("\"a\"\"b\""));
        assert_eq!(
            fts_match(&["OR".into(), "NEAR(".into(), "abc*".into()]).as_deref(),
            Some("\"OR\" \"NEAR(\" \"abc*\""),
        );
    }
}

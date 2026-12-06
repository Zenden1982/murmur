//! Поисковый индекс сообщений на bundled SQLite.

mod common;

use axum::http::{Method, StatusCode};
use backend::{
    access::Object,
    search::{fts_match, terms},
};
use proto::{ChannelKind, ReplyQuote, SearchResults, limits, perm};
use serde_json::{Value, json};
use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};

async fn say(s: &common::S, content: &str) -> i64 {
    let (status, body) =
        s.t.call(
            Method::POST,
            &format!("/channels/{}/messages", s.text),
            Some(&s.owner.0),
            Some(json!({"content": content})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_i64().unwrap()
}

async fn matching(pool: &SqlitePool, query: &str) -> Vec<i64> {
    sqlx::query_scalar("SELECT rowid FROM messages_fts WHERE messages_fts MATCH ? ORDER BY rowid")
        .bind(fts_match(&terms(query)).unwrap())
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn finds_cyrillic_word_forms_regardless_of_case() {
    let s = common::stage().await;
    let first = say(&s, "Стрима сегодня не будет").await;
    let second = say(&s, "СТРИМЫ по выходным").await;
    let third = say(&s, "стримлю сегодня").await;
    let accent = say(&s, "CAFÉ").await;

    assert_eq!(matching(&s.t.pool, "стрим").await, [first, second, third]);
    assert_eq!(matching(&s.t.pool, "СТРИМЫ сегодня").await, [first, third]);
    assert_eq!(matching(&s.t.pool, "cafe").await, [accent]);
    assert!(matching(&s.t.pool, "\"* OR NEAR(-стрим").await.is_empty());
}

#[tokio::test]
async fn keeps_index_in_sync_after_update_and_delete() {
    let s = common::stage().await;
    let id = say(&s, "старый текст").await;
    let pool = &s.t.pool;
    assert_eq!(matching(pool, "старый").await, [id]);

    sqlx::query("UPDATE messages SET content = 'новое расписание' WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    assert!(matching(pool, "старый").await.is_empty());
    assert_eq!(matching(pool, "расписание").await, [id]);

    sqlx::query("DELETE FROM messages WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    assert!(matching(pool, "расписание").await.is_empty());
}

#[tokio::test]
async fn migration_indexes_existing_messages() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let migrations = sqlx::migrate!("./migrations");
    migrations.run_to(12, &pool).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO users (id, name, password_hash, created_at) VALUES (1, 'user', 'x', 0);
         INSERT INTO servers (id, name, owner_id, created_at) VALUES (1, 'server', 1, 0);
         INSERT INTO channels (id, name, kind, created_at, server_id) VALUES (1, 'general', 'text', 0, 1);
         INSERT INTO messages (id, channel_id, author_id, content, created_at) VALUES (42, 1, 1, 'Старый СТРИМ', 0);",
    )
    .execute(&pool)
    .await
    .unwrap();

    migrations.run(&pool).await.unwrap();

    assert_eq!(matching(&pool, "стрим").await, [42]);
}

// ---------------------------------------------------------------- эндпоинты поиска

/// `q=` с закодированным текстом.
fn q(text: &str) -> String {
    let enc: String = text
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    format!("q={enc}")
}

/// Сообщение от имени `tok`; `extra` — остальные поля запроса (вложения, ответ).
async fn post(s: &common::S, tok: &str, ch: i64, content: &str, extra: Value) -> i64 {
    let mut body = json!({"content": content});
    body.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    let (status, v) = s.t.call(Method::POST, &format!("/channels/{ch}/messages"), Some(tok), Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    v["id"].as_i64().unwrap()
}

async fn search_at(s: &common::S, tok: &str, path: &str, query: &str) -> (StatusCode, Value) {
    s.t.call(Method::GET, &format!("{path}/search?{query}"), Some(tok), None).await
}

/// Поиск по серверу №1: 200 и ответ.
async fn found(s: &common::S, tok: &str, query: &str) -> SearchResults {
    let (status, v) = search_at(s, tok, &format!("/servers/{}", s.srv), query).await;
    assert_eq!(status, StatusCode::OK, "{query}: {v}");
    serde_json::from_value(v).unwrap()
}

async fn ids(s: &common::S, tok: &str, query: &str) -> Vec<i64> {
    found(s, tok, query).await.messages.iter().map(|m| m.id).collect()
}

#[tokio::test]
async fn server_search_skips_channels_without_view_or_history() {
    let s = common::stage().await;
    let hidden = s.channel("тайная", "text", None).await;
    let open = post(&s, &s.owner.0, s.text, "открытый стрим", json!({})).await;
    let secret = post(&s, &s.owner.0, hidden, "тайный стрим", json!({})).await;
    assert_eq!(ids(&s, &s.user.0, &q("стрим")).await, [secret, open]);

    common::set_row(&s.t, Object::Channel(hidden), s.everyone, 0, perm::READ_HISTORY).await;
    let r = found(&s, &s.user.0, &q("стрим")).await;
    assert_eq!((r.total, r.messages.iter().map(|m| m.id).collect::<Vec<_>>()), (1, vec![open]), "нет READ_HISTORY");
    assert!(ids(&s, &s.user.0, &format!("{}&channel={hidden}", q("стрим"))).await.is_empty());
    assert_eq!(ids(&s, &s.owner.0, &q("стрим")).await, [secret, open], "владелец видит всё");

    common::set_row(&s.t, Object::Channel(hidden), s.everyone, 0, perm::VIEW_CHANNEL).await;
    assert_eq!(ids(&s, &s.user.0, &q("стрим")).await, [open], "нет VIEW_CHANNEL");
    assert!(ids(&s, &s.user.0, &format!("{}&channel={hidden}", q("стрим"))).await.is_empty());
}

#[tokio::test]
async fn foreign_servers_and_dms_are_closed() {
    let s = common::stage().await;
    let kurisu = s.t.user("kurisu").await;
    let other = s.t.create_server(&kurisu.0, "Чужой").await;
    let layout = common::layout(&s.t, &kurisu.0, other.id).await;
    let theirs = layout.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
    post(&s, &kurisu.0, theirs, "чужой стрим", json!({})).await;

    let (status, _) = search_at(&s, &s.user.0, &format!("/servers/{}", other.id), &q("стрим")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "не участник");
    let (status, _) = search_at(&s, &s.user.0, &format!("/servers/{}", common::MISSING), &q("стрим")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let r = found(&s, &s.owner.0, &format!("{}&channel={theirs}", q("стрим"))).await;
    assert_eq!((r.total, r.messages.len()), (0, 0), "канал чужого сервера");

    // ЛС владельца и mayuri — напрямую в базу (открытие ЛС проверяет дружбу).
    let dm: i64 = sqlx::query_scalar("INSERT INTO channels (name, kind, created_at) VALUES ('', 'text', 0) RETURNING id")
        .fetch_one(&s.t.pool)
        .await
        .unwrap();
    let (a, b) = (s.owner.1.min(s.user.1), s.owner.1.max(s.user.1));
    sqlx::query("INSERT INTO dm_channels (channel_id, user_a, user_b, opened_by, created_at) VALUES (?, ?, ?, ?, 0)")
        .bind(dm)
        .bind(a)
        .bind(b)
        .bind(s.owner.1)
        .execute(&s.t.pool)
        .await
        .unwrap();
    let said: i64 = sqlx::query_scalar(
        "INSERT INTO messages (channel_id, author_id, content, created_at) VALUES (?, ?, 'личный стрим', 0) RETURNING id",
    )
    .bind(dm)
    .bind(s.owner.1)
    .fetch_one(&s.t.pool)
    .await
    .unwrap();

    for tok in [&s.owner.0, &s.user.0] {
        let (status, v) = search_at(&s, tok, &format!("/dms/{dm}"), &q("стрим")).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let r: SearchResults = serde_json::from_value(v).unwrap();
        assert_eq!((r.total, r.messages[0].id, r.terms), (1, said, vec!["стрим".to_string()]));
    }
    for (tok, path) in [(&s.admin.0, format!("/dms/{dm}")), (&s.owner.0, format!("/dms/{}", s.text)), (&s.owner.0, format!("/dms/{}", common::MISSING))] {
        let (status, v) = search_at(&s, tok, &path, &q("стрим")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {v}");
    }
    assert!(ids(&s, &s.owner.0, &q("личный")).await.is_empty(), "ЛС не попадают в поиск по серверу");
}

#[tokio::test]
async fn filters_by_author_channel_and_has_alone_and_together() {
    let s = common::stage().await;
    let other = s.channel("флуд", "text", None).await;
    let img = s.upload(&s.user.0).await;
    let (status, v, _, _) = s.t.call_raw(Method::POST, "/uploads?name=a.txt&file=1", Some(&s.owner.0), b"hello".to_vec()).await;
    assert_eq!(status, StatusCode::CREATED, "{v}");
    let file = v["id"].as_i64().unwrap();

    let a = post(&s, &s.owner.0, s.text, "кот на фото", json!({})).await;
    let b = post(&s, &s.user.0, s.text, "кот спит", json!({"attachments": [img], "reply_to": a})).await;
    let origin = post(&s, &s.owner.0, other, "исходник", json!({})).await;
    let c = post(&s, &s.owner.0, other, "кот тут https://example.com", json!({"attachments": [file], "reply_to": origin})).await;

    let r = found(&s, &s.owner.0, &q("кот")).await;
    assert_eq!(r.messages.iter().map(|m| m.id).collect::<Vec<_>>(), [c, b, a]);
    // выдача из двух каналов: у каждого ответа — цитата из его канала
    for m in &r.messages[..2] {
        assert!(matches!(m.quote, Some(ReplyQuote::Message { .. })), "{}: {:?}", m.id, m.quote);
    }
    assert_eq!(r.messages[1].attachments.len(), 1);
    assert_eq!(ids(&s, &s.owner.0, &format!("{}&order=old", q("кот"))).await, [a, b, c]);

    let cases: &[(String, &[i64])] = &[
        (format!("author={}", s.user.1), &[b]),
        (format!("{}&author={}", q("кот"), s.owner.1), &[c, a]),
        (format!("channel={other}"), &[c, origin]),
        (format!("channel={}&author={}", s.text, s.owner.1), &[a]),
        ("has=image".into(), &[b]),
        ("has=file".into(), &[c]),
        ("has=link".into(), &[c]),
        ("has=image,link".into(), &[]),
        (format!("has=file,link&author={}&channel={other}&{}", s.owner.1, q("кот")), &[c]),
    ];
    for (query, want) in cases {
        assert_eq!(ids(&s, &s.owner.0, query).await, *want, "{query}");
    }
    for bad in ["has=video", &format!("{}&order=random", q("кот"))] {
        let (status, v) = search_at(&s, &s.owner.0, &format!("/servers/{}", s.srv), bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
}

#[tokio::test]
async fn pages_total_deleted_and_edited() {
    let s = common::stage().await;
    let mut batch = Vec::new();
    for i in 0..30 {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO messages (channel_id, author_id, content, created_at) VALUES (?, ?, ?, 0) RETURNING id",
        )
        .bind(s.text)
        .bind(s.owner.1)
        .bind(format!("пачка {i}"))
        .fetch_one(&s.t.pool)
        .await
        .unwrap();
        batch.push(id);
    }
    let page = limits::SEARCH_PAGE as usize;
    let first = found(&s, &s.user.0, &q("пачка")).await;
    let newest: Vec<i64> = batch.iter().rev().copied().collect();
    assert_eq!((first.total, first.messages.iter().map(|m| m.id).collect::<Vec<_>>()), (30, newest[..page].to_vec()));
    let second = found(&s, &s.user.0, &format!("{}&offset=25", q("пачка"))).await;
    assert_eq!((second.total, second.messages.iter().map(|m| m.id).collect::<Vec<_>>()), (30, newest[page..].to_vec()));
    let old = ids(&s, &s.user.0, &format!("{}&order=old&offset=25", q("пачка"))).await;
    assert_eq!(old, batch[page..]);

    let (status, v) = s.t.call(Method::DELETE, &format!("/messages/{}", batch[0]), Some(&s.owner.0), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{v}");
    let r = found(&s, &s.user.0, &format!("{}&order=old", q("пачка"))).await;
    assert_eq!((r.total, r.messages[0].id), (29, batch[1]), "удалённое не находится");

    let id = post(&s, &s.owner.0, s.text, "старая новость", json!({})).await;
    let (status, v) = s.t.call(Method::PATCH, &format!("/messages/{id}"), Some(&s.owner.0), Some(json!({"content": "свежая новость"}))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(ids(&s, &s.user.0, &q("старая")).await.is_empty(), "старый текст после правки");
    assert_eq!(ids(&s, &s.user.0, &q("свежая")).await, [id]);
}

#[tokio::test]
async fn hostile_and_empty_queries() {
    let s = common::stage().await;
    let id = post(&s, &s.owner.0, s.text, "кот и пёс", json!({})).await;
    for text in ["\"", "\"кот", "кот*", "*", "кот OR пёс", "OR", "NEAR(кот пёс)", "NEAR(", "-кот", "кот -пёс", "\"* OR NEAR(-x"] {
        let (status, v) = search_at(&s, &s.owner.0, &format!("/servers/{}", s.srv), &format!("{}&author={}", q(text), s.owner.1)).await;
        assert_eq!(status, StatusCode::OK, "{text}: {v}");
    }
    assert_eq!(ids(&s, &s.owner.0, &q("NEAR(кот пёс)")).await, [] as [i64; 0], "near — обычное слово");
    assert_eq!(ids(&s, &s.owner.0, &q("\"кот\" OR")).await, [id]);

    for query in ["", "q=", &q("ok да"), &q(" , ! ")] {
        let (status, v) = search_at(&s, &s.owner.0, &format!("/servers/{}", s.srv), query).await;
        assert_eq!((status, v["message"].as_str()), (StatusCode::BAD_REQUEST, Some("пустой запрос")), "{query:?}");
    }
    let long = "к".repeat(limits::SEARCH_QUERY_MAX + 1);
    let (status, _) = search_at(&s, &s.owner.0, &format!("/servers/{}", s.srv), &q(&long)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, v) = search_at(&s, &s.owner.0, &format!("/servers/{}", s.srv), &q(&long[2..])).await;
    assert_eq!(status, StatusCode::OK, "ровно {} символов: {v}", limits::SEARCH_QUERY_MAX);
}

#[tokio::test]
async fn thirty_one_searches_a_minute_are_too_many() {
    let s = common::stage().await;
    for i in 0..30 {
        let (status, v) = search_at(&s, &s.user.0, &format!("/servers/{}", s.srv), &q("стрим")).await;
        assert_eq!(status, StatusCode::OK, "запрос {i}: {v}");
    }
    let (status, _) = search_at(&s, &s.user.0, &format!("/servers/{}", s.srv), &q("стрим")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // лимит личный: другому человеку можно
    assert!(ids(&s, &s.owner.0, &q("стрим")).await.is_empty());
}

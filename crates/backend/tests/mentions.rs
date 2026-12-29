//! Право «Упоминать @все»: флаг `mention_everyone` есть только в событии нового сообщения.

mod common;

use axum::http::{Method, StatusCode};
use backend::access::Object;
use common::*;
use proto::{Message, ServerEvent, perm};
use serde_json::json;

async fn say(s: &S, tok: &str, ch: i64, text: &str) -> Message {
    let (code, v) = s.t.call(Method::POST, &format!("/channels/{ch}/messages"), Some(tok), Some(json!({"content": text}))).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    serde_json::from_value(v).unwrap()
}

/// Все новые сообщения потока до `marker` (без него).
async fn until(st: &mut Stream, marker: i64) -> Vec<Message> {
    let mut got = Vec::new();
    loop {
        if let ServerEvent::MessageCreated { message } = st.next().await {
            if message.id == marker {
                return got;
            }
            got.push(message);
        }
    }
}

async fn open_dm(s: &S) -> i64 {
    sqlx::query("UPDATE users SET dm_from_servers = 1").execute(&s.t.pool).await.unwrap();
    let (code, v) = s.t.call(Method::POST, "/dms", Some(&s.owner.0), Some(json!({"user_id": s.user.1}))).await;
    assert!(code.is_success(), "{code} {v}");
    v["id"].as_i64().unwrap()
}

#[tokio::test]
async fn flag_follows_perm() {
    let s = stage().await;
    let mut st = Stream::open(&s.t, &s.user.0).await;
    let no_right = say(&s, &s.user.0, s.text, "встреча @все в 8").await;
    let plain = say(&s, &s.admin.0, s.text, "просто ответ").await;
    let with_right = say(&s, &s.admin.0, s.text, "@все, встреча!").await;
    let marker = say(&s, &s.owner.0, s.text, "конец").await;
    let events = until(&mut st, marker.id).await;
    assert_eq!(events.len(), 3);
    assert_eq!((events[0].id, events[0].mention_everyone), (no_right.id, Some(false)), "участник без права не будит");
    assert_eq!((events[1].id, events[1].mention_everyone), (plain.id, Some(false)), "без упоминания всех");
    assert_eq!((events[2].id, events[2].mention_everyone), (with_right.id, Some(true)), "админ с правом");
    for m in [&no_right, &plain, &with_right] {
        assert_eq!(m.mention_everyone, None, "ответ POST — без флага");
    }
    assert!(s.history(&s.user.0, s.text, "").await.iter().all(|m| m.mention_everyone.is_none()), "история — без флага");
}

/// Модератор стандартного сервера имеет право (STANDARD_ROLES), даже без строки прав в канале.
#[tokio::test]
async fn moderator_can_mention_everyone() {
    let s = stage().await;
    let (tok, uid) = s.t.user("suzuha").await;
    s.t.add_member(s.srv, uid, 1).await;
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    let m = say(&s, &tok, s.text, "@here!").await;
    let marker = say(&s, &s.owner.0, s.text, "конец").await;
    let events = until(&mut st, marker.id).await;
    assert_eq!((events.len(), events[0].id, events[0].mention_everyone), (1, m.id, Some(true)));
    assert_eq!(m.mention_everyone, None);
}

/// Строка прав канала разрешает бит роли @everyone — упоминание будит.
#[tokio::test]
async fn channel_allow_grants_mention() {
    let s = stage().await;
    set_row(&s.t, Object::Channel(s.text), s.everyone, perm::MENTION_EVERYONE, 0).await;
    let mut st = Stream::open(&s.t, &s.admin.0).await;
    let m = say(&s, &s.user.0, s.text, "аврал: @все!").await;
    let marker = say(&s, &s.owner.0, s.text, "конец").await;
    let events = until(&mut st, marker.id).await;
    assert_eq!((events.len(), events[0].mention_everyone), (1, Some(true)));
    assert_eq!(m.mention_everyone, None);
}

/// В ЛС права не бывает: флаг события — Some(false).
#[tokio::test]
async fn dm_is_never_everyone() {
    let s = stage().await;
    let dm = open_dm(&s).await;
    let mut st = Stream::open(&s.t, &s.user.0).await;
    let m = say(&s, &s.owner.0, dm, "звоним @все").await;
    let marker = say(&s, &s.owner.0, dm, "конец").await;
    let events = until(&mut st, marker.id).await;
    assert_eq!((events.len(), events[0].mention_everyone), (1, Some(false)));
    assert_eq!(m.mention_everyone, None);
}

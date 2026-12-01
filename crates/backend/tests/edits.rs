//! Правка сообщений: кто может, что меняется, кому приходит новый текст.

mod common;

use axum::http::{Method, StatusCode};
use backend::access::Object;
use common::*;
use proto::{AccessTarget, Message, ReplyQuote, ServerEvent, perm};
use serde_json::{Value, json};

async fn sent(s: &S, tok: &str, ch: i64, body: Value) -> Message {
    let (code, v) = s.t.call(Method::POST, &format!("/channels/{ch}/messages"), Some(tok), Some(body)).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn say(s: &S, tok: &str, ch: i64, text: &str) -> Message {
    sent(s, tok, ch, json!({"content": text})).await
}

async fn patch(s: &S, tok: &str, mid: i64, text: &str) -> (StatusCode, Value) {
    s.t.call(Method::PATCH, &format!("/messages/{mid}"), Some(tok), Some(json!({"content": text}))).await
}

async fn edited(s: &S, tok: &str, mid: i64, text: &str) -> Message {
    let (code, v) = patch(s, tok, mid, text).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn open_dm(s: &S) -> i64 {
    sqlx::query("UPDATE users SET dm_from_servers = 1").execute(&s.t.pool).await.unwrap();
    let (code, v) = s.t.call(Method::POST, "/dms", Some(&s.owner.0), Some(json!({"user_id": s.user.1}))).await;
    assert!(code.is_success(), "{code} {v}");
    v["id"].as_i64().unwrap()
}

/// Правки из потока до нового сообщения `marker`: (сообщение, текст, время правки).
async fn edits_until(st: &mut Stream, marker: i64) -> Vec<(i64, String, i64)> {
    let mut got = Vec::new();
    loop {
        match st.next().await {
            ServerEvent::MessageCreated { message } if message.id == marker => return got,
            ServerEvent::MessageEdited { message_id, content, edited_at, .. } => got.push((message_id, content, edited_at)),
            _ => {}
        }
    }
}

#[tokio::test]
async fn author_edits_in_channel_and_dm() {
    let s = stage().await;
    let dm = open_dm(&s).await;
    for ch in [s.text, dm] {
        let m = say(&s, &s.owner.0, ch, "превет").await;
        let mut st = Stream::open(&s.t, &s.user.0).await;
        let e = edited(&s, &s.owner.0, m.id, "  привет \n").await;
        assert_eq!((e.id, e.content.as_str(), e.created_at), (m.id, "привет", m.created_at));
        let at = e.edited_at.expect("время правки");
        let marker = say(&s, &s.owner.0, ch, "конец").await.id;
        assert_eq!(edits_until(&mut st, marker).await, vec![(m.id, "привет".to_string(), at)]);
        let h = s.history(&s.user.0, ch, "").await;
        let stored = h.iter().find(|x| x.id == m.id).unwrap();
        assert_eq!((stored.content.as_str(), stored.edited_at), ("привет", Some(at)));
    }
}

#[tokio::test]
async fn edited_at_strictly_grows() {
    let s = stage().await;
    let m = say(&s, &s.user.0, s.text, "0").await.id;
    let mut last = 0;
    for text in ["1", "2", "3"] {
        let at = edited(&s, &s.user.0, m, text).await.edited_at.unwrap();
        assert!(at > last, "{at} > {last}");
        last = at;
    }
}

#[tokio::test]
async fn same_text_is_not_an_edit() {
    let s = stage().await;
    let m = say(&s, &s.user.0, s.text, "то же").await.id;
    let mut st = Stream::open(&s.t, &s.owner.0).await;
    assert_eq!(edited(&s, &s.user.0, m, " то же ").await.edited_at, None);
    let marker = say(&s, &s.user.0, s.text, "конец").await.id;
    assert!(edits_until(&mut st, marker).await.is_empty());
}

#[tokio::test]
async fn only_author_edits() {
    let s = stage().await;
    let m = say(&s, &s.user.0, s.text, "моё").await.id;
    for tok in [&s.owner.0, &s.admin.0] {
        assert_eq!(patch(&s, tok, m, "чужое").await.0, StatusCode::FORBIDDEN, "даже с MANAGE_MESSAGES");
    }
    let (stranger, _) = s.t.user("stranger").await;
    assert_eq!(patch(&s, &stranger, m, "чужое").await.0, StatusCode::NOT_FOUND);
    assert_eq!(patch(&s, &s.user.0, MISSING, "x").await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.history(&s.user.0, s.text, "").await.pop().unwrap().content, "моё");
}

#[tokio::test]
async fn needs_send_rights() {
    let s = stage().await;
    let dm = open_dm(&s).await;
    let m = say(&s, &s.user.0, s.text, "текст").await.id;
    let private = say(&s, &s.owner.0, dm, "текст").await.id;
    let (text, me) = (Object::Channel(s.text), AccessTarget::User(s.user.1));
    set_row(&s.t, text, me, 0, perm::SEND_MESSAGES).await;
    assert_eq!(patch(&s, &s.user.0, m, "новый").await.0, StatusCode::FORBIDDEN);
    set_row(&s.t, text, me, 0, perm::VIEW_CHANNEL).await;
    assert_eq!(patch(&s, &s.user.0, m, "новый").await.0, StatusCode::NOT_FOUND);
    sqlx::query("UPDATE users SET dm_from_servers = 0").execute(&s.t.pool).await.unwrap();
    // ЛС открыл owner, они не друзья, а user закрыл ЛС: owner не может ни писать, ни править
    let friends: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM friendships").fetch_one(&s.t.pool).await.unwrap();
    assert_eq!(friends, 0);
    assert_invalid(s.t.call(Method::POST, &format!("/channels/{dm}/messages"), Some(&s.owner.0), Some(json!({"content": "x"}))).await, "отправка в ЛС");
    assert_invalid(patch(&s, &s.owner.0, private, "новый").await, "правка в ЛС");
}

#[tokio::test]
async fn deleted_message_stays_deleted() {
    let s = stage().await;
    let m = say(&s, &s.user.0, s.text, "удалю").await.id;
    assert_eq!(s.status(&s.user.0, Method::DELETE, &format!("/messages/{m}"), None).await, StatusCode::NO_CONTENT);
    assert_eq!(patch(&s, &s.user.0, m, "вернулось").await.0, StatusCode::NOT_FOUND);
    let left: String = sqlx::query_scalar("SELECT content FROM messages WHERE id = ?").bind(m).fetch_one(&s.t.pool).await.unwrap();
    assert_eq!(left, "");
}

#[tokio::test]
async fn content_rules() {
    let s = stage().await;
    let plain = say(&s, &s.user.0, s.text, "текст").await.id;
    let att = s.upload(&s.user.0).await;
    let file = sent(&s, &s.user.0, s.text, json!({"content": "подпись", "attachments": [att]})).await.id;
    let sticker = sent(&s, &s.user.0, s.text, json!({"content": "[стикер]", "sticker": "cat-hello"})).await.id;
    assert_invalid(patch(&s, &s.user.0, plain, " \n ").await, "пустой текст без вложений");
    assert_invalid(patch(&s, &s.user.0, plain, &"я".repeat(proto::limits::MESSAGE_MAX + 1)).await, "слишком длинный");
    assert_invalid(patch(&s, &s.user.0, sticker, "текст").await, "стикер");
    edited(&s, &s.user.0, plain, &"я".repeat(proto::limits::MESSAGE_MAX)).await;
    let e = edited(&s, &s.user.0, file, "").await;
    assert_eq!((e.content.as_str(), e.attachments.len()), ("", 1), "подпись можно убрать, вложение остаётся");
}

#[tokio::test]
async fn reply_keeps_target_and_quotes_follow() {
    let s = stage().await;
    let orig = say(&s, &s.user.0, s.text, "старое").await.id;
    let r = sent(&s, &s.owner.0, s.text, json!({"content": "ответ", "reply_to": orig})).await.id;
    let at = edited(&s, &s.user.0, orig, "новое").await.edited_at;
    assert!(at.is_some());
    let e = edited(&s, &s.owner.0, r, "ответ 2").await;
    assert_eq!((e.reply_to, e.reply_ping), (Some(orig), false));
    for m in [e, s.history(&s.admin.0, s.text, "").await.pop().unwrap()] {
        assert!(matches!(&m.quote, Some(ReplyQuote::Message { text, edited_at, .. }) if text == "новое" && *edited_at == at), "{:?}", m.quote);
    }
}

#[tokio::test]
async fn closed_history_gets_only_seen_messages() {
    let s = stage().await;
    set_row(&s.t, Object::Channel(s.text), AccessTarget::User(s.user.1), 0, perm::READ_HISTORY).await;
    let old = say(&s, &s.owner.0, s.text, "до входа").await.id;
    let mut blind = Stream::open(&s.t, &s.user.0).await;
    let mut sees = Stream::open(&s.t, &s.admin.0).await;
    let live = say(&s, &s.owner.0, s.text, "при нём").await.id;
    blind.message(live).await;
    sees.message(live).await;
    edited(&s, &s.owner.0, old, "тайное").await;
    edited(&s, &s.owner.0, live, "явное").await;
    let marker = say(&s, &s.owner.0, s.text, "конец").await.id;
    let ids = |v: Vec<(i64, String, i64)>| v.into_iter().map(|e| e.0).collect::<Vec<_>>();
    assert_eq!(ids(edits_until(&mut blind, marker).await), vec![live]);
    assert_eq!(ids(edits_until(&mut sees, marker).await), vec![old, live]);
}

#[tokio::test]
async fn author_without_history_edits_own_without_quote() {
    let s = stage().await;
    let orig = say(&s, &s.owner.0, s.text, "тайный план").await.id;
    let r = sent(&s, &s.user.0, s.text, json!({"content": "ответ", "reply_to": orig})).await.id;
    set_row(&s.t, Object::Channel(s.text), AccessTarget::User(s.user.1), 0, perm::READ_HISTORY).await;
    let mut me = Stream::open(&s.t, &s.user.0).await;
    let (code, v) = patch(&s, &s.user.0, r, "ответ 2").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(!v.to_string().contains("тайный план"), "{v}");
    let marker = say(&s, &s.owner.0, s.text, "конец").await.id;
    assert_eq!(edits_until(&mut me, marker).await.len(), 1, "другие клиенты автора тоже обновятся");
}

/// Автор отключился сразу после записи: правка всё равно приходит остальным (повтор того же текста её бы не отправил).
#[tokio::test]
async fn edit_is_published_after_disconnect() {
    let s = stage().await;
    let m = say(&s, &s.owner.0, s.text, "старый").await.id;
    let mut st = Stream::open(&s.t, &s.user.0).await;
    let lock = s.t.state.inner.publish_locks.of(s.text);
    let turn = lock.lock().await;
    {
        let request = patch(&s, &s.owner.0, m, "новый");
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1), request).await.is_err(), "ждёт очереди");
    }
    let stored: String = sqlx::query_scalar("SELECT content FROM messages WHERE id = ?").bind(m).fetch_one(&s.t.pool).await.unwrap();
    assert_eq!(stored, "новый", "уже записано");
    drop(turn);
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let ServerEvent::MessageEdited { content, .. } = st.next().await {
                return content;
            }
        }
    });
    assert_eq!(event.await.expect("правка не пришла"), "новый");
}

#[tokio::test]
async fn hidden_channel_gets_nothing() {
    let s = stage().await;
    let mut st = Stream::open(&s.t, &s.user.0).await;
    let m = say(&s, &s.owner.0, s.text, "текст").await.id;
    st.message(m).await;
    let (text, me) = (Object::Channel(s.text), AccessTarget::User(s.user.1));
    set_row(&s.t, text, me, 0, perm::VIEW_CHANNEL).await;
    edited(&s, &s.owner.0, m, "секрет").await;
    set_row(&s.t, text, me, 0, 0).await;
    let marker = say(&s, &s.owner.0, s.text, "конец").await.id;
    assert!(edits_until(&mut st, marker).await.is_empty());
}

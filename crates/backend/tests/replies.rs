//! Ответы на сообщения: цитата, кому она видна, уведомление автора, удалённое исходное.

mod common;

use axum::http::{Method, StatusCode};
use backend::access::Object;
use common::*;
use proto::{AccessTarget, Message, QuoteKind, ReplyQuote, ServerEvent, perm};
use serde_json::{Value, json};

async fn post(s: &S, tok: &str, ch: i64, body: Value) -> (StatusCode, Value) {
    s.t.call(Method::POST, &format!("/channels/{ch}/messages"), Some(tok), Some(body)).await
}

async fn sent(s: &S, tok: &str, ch: i64, body: Value) -> Message {
    let (code, v) = post(s, tok, ch, body).await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn say(s: &S, tok: &str, ch: i64, text: &str) -> Message {
    sent(s, tok, ch, json!({"content": text})).await
}

/// Ответ с включённым «@».
async fn reply(s: &S, tok: &str, ch: i64, to: i64) -> Message {
    sent(s, tok, ch, json!({"content": "ответ", "reply_to": to, "reply_ping": true})).await
}

async fn delete(s: &S, tok: &str, mid: i64) {
    assert_eq!(s.status(tok, Method::DELETE, &format!("/messages/{mid}"), None).await, StatusCode::NO_CONTENT);
}

async fn open_dm(s: &S) -> i64 {
    sqlx::query("UPDATE users SET dm_from_servers = 1").execute(&s.t.pool).await.unwrap();
    let (code, v) = s.t.call(Method::POST, "/dms", Some(&s.owner.0), Some(json!({"user_id": s.user.1}))).await;
    assert!(code.is_success(), "{code} {v}");
    v["id"].as_i64().unwrap()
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

async fn count(s: &S) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM messages").fetch_one(&s.t.pool).await.unwrap()
}

fn quoted(m: &Message) -> (i64, QuoteKind, &str) {
    match &m.quote {
        Some(ReplyQuote::Message { author, kind, text, .. }) => (author.id, *kind, text.as_str()),
        q => panic!("нет цитаты: {q:?}"),
    }
}

#[tokio::test]
async fn reply_has_quote_everywhere() {
    let s = stage().await;
    let dm = open_dm(&s).await;
    for ch in [s.text, dm] {
        let orig = say(&s, &s.user.0, ch, "Во сколько  собираемся?").await;
        assert_eq!((orig.reply_to, &orig.quote), (None, &None));
        let mut st = Stream::open(&s.t, &s.user.0).await;
        let r = reply(&s, &s.owner.0, ch, orig.id).await;
        let marker = say(&s, &s.owner.0, ch, "конец").await;
        let events = until(&mut st, marker.id).await;
        assert_eq!(events.len(), 1);
        let history = s.history(&s.user.0, ch, "").await;
        let stored = history.iter().find(|m| m.id == r.id).unwrap();
        for m in [&r, &events[0], stored] {
            assert_eq!(m.reply_to, Some(orig.id));
            assert_eq!(quoted(m), (s.user.1, QuoteKind::Text, "Во сколько собираемся?"));
        }
        assert_eq!(events[0].reply_ping, ch == s.text, "в ЛС отдельного уведомления об ответе нет");
    }
}

#[tokio::test]
async fn quote_kinds() {
    let s = stage().await;
    let sticker = sent(&s, &s.user.0, s.text, json!({"content": "[стикер: Кот машет]", "sticker": "cat-hello"})).await;
    let file = sent(&s, &s.user.0, s.text, json!({"content": " \n ", "attachments": [s.upload(&s.user.0).await]})).await;
    let both = sent(&s, &s.user.0, s.text, json!({"content": "смотри", "attachments": [s.upload(&s.user.0).await]})).await;
    for (orig, kind, text) in [(sticker, QuoteKind::Sticker, ""), (file, QuoteKind::Attachment, ""), (both, QuoteKind::Text, "смотри")] {
        assert_eq!(quoted(&reply(&s, &s.owner.0, s.text, orig.id).await), (s.user.1, kind, text));
    }
}

#[tokio::test]
async fn reply_to_reply_is_one_level() {
    let s = stage().await;
    let a = say(&s, &s.user.0, s.text, "первое-секретное").await;
    let b = sent(&s, &s.owner.0, s.text, json!({"content": "второе", "reply_to": a.id})).await;
    let c = reply(&s, &s.user.0, s.text, b.id).await;
    assert_eq!(quoted(&c), (s.owner.1, QuoteKind::Text, "второе"));
    assert!(!serde_json::to_string(&c).unwrap().contains("первое-секретное"));
}

#[tokio::test]
async fn reply_to_deleted_account() {
    let s = stage().await;
    let orig = say(&s, &s.user.0, s.text, "привет").await;
    // так делает удаление аккаунта
    sqlx::query("UPDATE messages SET author_id = 0 WHERE id = ?").bind(orig.id).execute(&s.t.pool).await.unwrap();
    let mut st = Stream::open(&s.t, &s.user.0).await;
    let r = reply(&s, &s.owner.0, s.text, orig.id).await;
    assert_eq!(quoted(&r), (0, QuoteKind::Text, "привет"));
    let marker = say(&s, &s.owner.0, s.text, "конец").await;
    let got = until(&mut st, marker.id).await;
    assert_eq!((got.len(), got[0].reply_ping), (1, false));
}

#[tokio::test]
async fn reply_gone() {
    let s = stage().await;
    let second = s.channel("второй", "text", None).await;
    let deleted = say(&s, &s.user.0, s.text, "удалю").await.id;
    delete(&s, &s.user.0, deleted).await;
    let foreign = say(&s, &s.user.0, second, "в другом канале").await.id;
    let att = s.upload(&s.owner.0).await;
    let before = count(&s).await;
    let mut bodies = Vec::new();
    for to in [deleted, foreign, MISSING] {
        let (code, v) = post(&s, &s.owner.0, s.text, json!({"content": "x", "reply_to": to, "attachments": [att]})).await;
        assert_eq!((code, err(&v)), (StatusCode::CONFLICT, "reply_gone".to_string()), "{to}");
        bodies.push(v);
    }
    assert!(bodies.windows(2).all(|w| w[0] == w[1]), "по ответу нельзя узнать, есть ли такое сообщение: {bodies:?}");
    assert_eq!(count(&s).await, before);
    let m = sent(&s, &s.owner.0, s.text, json!({"content": "x", "attachments": [att]})).await;
    assert_eq!(m.attachments.len(), 1, "вложение не пропало");
}

/// Исходное удаляют в разные моменты запроса: ответ не может быть записан после удаления.
#[tokio::test]
async fn reply_gone_in_race() {
    let mut d = setup_on_disk().await;
    let owner = d.t.user("okabe").await;
    let srv = d.t.create_server(&owner.0, "Лаб").await;
    let ch = layout(&d.t, &owner.0, srv.id).await.channels.iter().find(|c| c.kind == proto::ChannelKind::Text).unwrap().id;
    // deleted_at = последний id на момент удаления: видно, что было раньше — удаление или ответ
    const DELETE: &str = "UPDATE messages SET deleted_at = (SELECT MAX(id) FROM messages) WHERE content = 'цель' AND deleted_at IS NULL";
    let (mut refused, mut written) = (0, 0);
    for skip in 0.. {
        // свой человек на каждый проход: у отправки есть лимит частоты
        let (tok, uid) = d.t.user(&format!("user{skip}")).await;
        d.t.add_member(srv.id, uid, 0).await;
        let orig: i64 = sqlx::query_scalar("INSERT INTO messages (channel_id, author_id, content, created_at) VALUES (?, ?, 'цель', 0) RETURNING id")
            .bind(ch).bind(owner.1)
            .fetch_one(&d.t.pool).await.unwrap();
        let body = json!({"content": "ответ", "reply_to": orig});
        let ((code, v), _, waits) = d.call_with_writes_after(skip, Method::POST, &format!("/channels/{ch}/messages"), &tok, body, DELETE).await;
        let reply: Option<i64> = sqlx::query_scalar("SELECT id FROM messages WHERE reply_to = ?").bind(orig).fetch_optional(&d.t.pool).await.unwrap();
        let deleted: Option<i64> = sqlx::query_scalar("SELECT deleted_at FROM messages WHERE id = ?").bind(orig).fetch_one(&d.t.pool).await.unwrap();
        match reply {
            Some(id) => {
                assert_eq!(code, StatusCode::CREATED, "{v}");
                assert!(deleted.is_none_or(|last| last >= id), "пропуск {skip}: ответ записан после удаления");
                written += 1;
            }
            None => {
                assert_eq!((code, err(&v)), (StatusCode::CONFLICT, "reply_gone".to_string()), "пропуск {skip}");
                refused += 1;
            }
        }
        // чтобы следующее удаление задело только новую цель
        sqlx::query("UPDATE messages SET deleted_at = 1 WHERE id = ?").bind(orig).execute(&d.t.pool).await.unwrap();
        if waits <= skip {
            break;
        }
    }
    assert!(refused > 0 && written > 0, "отказов {refused}, ответов {written}");
    d.close().await;
}

#[tokio::test]
async fn reply_needs_rights() {
    let s = stage().await;
    let orig = say(&s, &s.owner.0, s.text, "привет").await.id;
    let me = AccessTarget::User(s.user.1);
    let body = json!({"content": "x", "reply_to": orig});
    set_row(&s.t, Object::Channel(s.text), me, 0, perm::READ_HISTORY).await;
    assert_eq!(post(&s, &s.user.0, s.text, body.clone()).await.0, StatusCode::FORBIDDEN);
    say(&s, &s.user.0, s.text, "обычное можно").await;
    set_row(&s.t, Object::Channel(s.text), me, 0, perm::SEND_MESSAGES).await;
    assert_eq!(post(&s, &s.user.0, s.text, body.clone()).await.0, StatusCode::FORBIDDEN);
    set_row(&s.t, Object::Channel(s.text), me, 0, 0).await;
    assert_eq!(post(&s, &s.user.0, s.text, body).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn no_history_no_quote() {
    let s = stage().await;
    let reader = s.t.user("kurisu").await;
    s.t.add_member(s.srv, reader.1, 0).await;
    let orig = say(&s, &s.admin.0, s.text, "тайный план").await;
    set_row(&s.t, Object::Channel(s.text), AccessTarget::User(s.user.1), 0, perm::READ_HISTORY).await;
    let mut blind = Stream::open(&s.t, &s.user.0).await;
    let mut sees = Stream::open(&s.t, &reader.0).await;
    let att = s.upload(&s.owner.0).await;
    let r = sent(&s, &s.owner.0, s.text, json!({"content": "ответ", "reply_to": orig.id, "attachments": [att]})).await;
    let marker = say(&s, &s.owner.0, s.text, "конец").await.id;

    let got = until(&mut blind, marker).await;
    assert_eq!(got.len(), 1, "ровно одно событие");
    assert_eq!((got[0].id, got[0].reply_to, &got[0].quote), (r.id, Some(orig.id), &None));
    let raw = serde_json::to_string(&got[0]).unwrap();
    assert!(!raw.contains("тайный план") && !raw.contains("daru") && !raw.contains("quote"), "{raw}");
    let file = s.status(&s.user.0, Method::GET, &format!("/attachments/{att}"), None).await;
    assert_eq!(file, StatusCode::OK, "вложение самого ответа пришло вживую");

    let got = until(&mut sees, marker).await;
    assert_eq!(got.len(), 1, "ровно одно событие");
    assert_eq!(quoted(&got[0]), (s.admin.1, QuoteKind::Text, "тайный план"));
}

#[tokio::test]
async fn reply_ping_rules() {
    let s = stage().await;
    let hidden = s.channel("скрытый", "text", None).await;
    let orig = say(&s, &s.user.0, s.text, "моё").await.id;
    let orig_hidden = say(&s, &s.user.0, hidden, "моё").await.id;
    let own = say(&s, &s.owner.0, s.text, "владельца").await.id;
    let mut author = Stream::open(&s.t, &s.user.0).await;
    let mut other = Stream::open(&s.t, &s.admin.0).await;
    let mut sender = Stream::open(&s.t, &s.owner.0).await;

    let on = reply(&s, &s.owner.0, s.text, orig).await;
    let off = sent(&s, &s.owner.0, s.text, json!({"content": "x", "reply_to": orig})).await;
    let to_self = reply(&s, &s.owner.0, s.text, own).await;
    let plain = sent(&s, &s.owner.0, s.text, json!({"content": "x", "reply_ping": true})).await;
    let marker = say(&s, &s.admin.0, s.text, "конец").await.id;
    let pinged = |list: Vec<Message>| list.into_iter().map(|m| (m.id, m.reply_ping)).collect::<Vec<_>>();
    let all = |first: bool| vec![(on.id, first), (off.id, false), (to_self.id, false), (plain.id, false)];
    assert_eq!(pinged(until(&mut author, marker).await), all(true));
    assert_eq!(pinged(until(&mut other, marker).await), all(false));
    assert_eq!(pinged(until(&mut sender, marker).await), all(false));
    assert!(!on.reply_ping, "в ответе на отправку — нет");
    assert!(s.history(&s.user.0, s.text, "").await.iter().all(|m| !m.reply_ping), "в истории — нет");

    // история закрыта: уведомление есть, цитаты нет
    set_row(&s.t, Object::Channel(s.text), AccessTarget::User(s.user.1), 0, perm::READ_HISTORY).await;
    let r = reply(&s, &s.owner.0, s.text, orig).await;
    // канал не виден: события нет совсем
    set_row(&s.t, Object::Channel(hidden), AccessTarget::User(s.user.1), 0, perm::VIEW_CHANNEL).await;
    reply(&s, &s.owner.0, hidden, orig_hidden).await;
    let marker = say(&s, &s.admin.0, s.text, "конец 2").await.id;
    let got = until(&mut author, marker).await;
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!((got[0].id, got[0].reply_ping, &got[0].quote), (r.id, true, &None));
}

#[tokio::test]
async fn deleted_original() {
    let s = stage().await;
    let orig = say(&s, &s.user.0, s.text, "исчезающий текст").await.id;
    let r = reply(&s, &s.owner.0, s.text, orig).await;
    delete(&s, &s.user.0, orig).await;
    let history = s.history(&s.owner.0, s.text, "").await;
    let m = history.iter().find(|m| m.id == r.id).unwrap();
    assert_eq!((m.reply_to, &m.quote), (Some(orig), &Some(ReplyQuote::Deleted)));
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE content LIKE '%исчезающий%'").fetch_one(&s.t.pool).await.unwrap();
    assert_eq!(left, 0);
}

/// Событие ответа ждало очередь, а исходное тем временем удалили.
#[tokio::test]
async fn late_reply_event_has_deleted_quote() {
    let s = stage().await;
    let orig = say(&s, &s.user.0, s.text, "исчезающий текст").await.id;
    let mut st = Stream::open(&s.t, &s.admin.0).await;
    let settle = || tokio::time::sleep(std::time::Duration::from_millis(150));
    let lock = s.t.state.inner.publish_locks.of(s.text);
    let turn = lock.lock().await;
    let remove = async {
        settle().await;
        assert_eq!(count(&s).await, 2, "ответ уже записан, событие ещё не отправлено");
        delete(&s, &s.user.0, orig).await;
    };
    let release = async {
        settle().await;
        settle().await;
        drop(turn);
    };
    let (r, (), ()) = tokio::join!(reply(&s, &s.owner.0, s.text, orig), remove, release);
    let ServerEvent::MessageCreated { message } = st.next().await else { panic!("сначала сам ответ") };
    assert_eq!((message.id, &message.quote), (r.id, &Some(ReplyQuote::Deleted)));
    assert_eq!(st.next().await, ServerEvent::MessageDeleted { channel_id: s.text, message_id: orig });
}

// ---------------------------------------------------------------- история вокруг сообщения

async fn around(s: &S, tok: &str, ch: i64, query: &str) -> (StatusCode, Value) {
    s.t.call(Method::GET, &format!("/channels/{ch}/messages?{query}"), Some(tok), None).await
}

#[tokio::test]
async fn around_pages() {
    let s = stage().await;
    let mut ids: Vec<i64> = Vec::new();
    for i in 0..60 {
        // каждое, кроме первого, — ответ на предыдущее
        let id = sqlx::query_scalar("INSERT INTO messages (channel_id, author_id, content, created_at, reply_to) VALUES (?, ?, ?, 0, ?) RETURNING id")
            .bind(s.text).bind(s.user.1).bind(format!("m{i}")).bind(ids.last().copied())
            .fetch_one(&s.t.pool).await.unwrap();
        ids.push(id);
    }
    let page = async |id: i64, limit: u32| -> Vec<Message> {
        let (code, v) = around(&s, &s.user.0, s.text, &format!("around={id}&limit={limit}")).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        serde_json::from_value(v).unwrap()
    };
    let got = |p: &[Message]| p.iter().map(|m| m.id).collect::<Vec<_>>();
    let middle = page(ids[30], 10).await;
    assert_eq!(got(&middle), ids[25..=35]);
    assert_eq!(quoted(&middle[0]).2, "m24", "цитаты есть, даже если исходное не на этой странице");
    assert_eq!(got(&page(ids[0], 10).await), ids[..=5]);
    assert_eq!(got(&page(ids[59], 10).await), ids[54..]);
    assert_eq!(got(&page(ids[30], 11).await), ids[25..=35], "половина — целая часть");
    assert_eq!(got(&page(ids[30], 1).await), [ids[30]]);
    // удалённые не занимают места на странице
    delete(&s, &s.user.0, ids[29]).await;
    delete(&s, &s.user.0, ids[31]).await;
    let want: Vec<i64> = ids[24..=36].iter().copied().filter(|id| *id != ids[29] && *id != ids[31]).collect();
    assert_eq!(got(&page(ids[30], 10).await), want);
}

#[tokio::test]
async fn around_bad_ids() {
    let s = stage().await;
    let second = s.channel("второй", "text", None).await;
    say(&s, &s.user.0, s.text, "есть").await;
    let foreign = say(&s, &s.user.0, second, "в другом канале").await.id;
    let deleted = say(&s, &s.user.0, s.text, "удалю").await.id;
    delete(&s, &s.user.0, deleted).await;
    for id in [0, -1, i64::MAX, i64::MIN, MISSING, foreign, deleted] {
        assert_eq!(around(&s, &s.user.0, s.text, &format!("around={id}")).await.0, StatusCode::NOT_FOUND, "{id}");
    }
}

#[tokio::test]
async fn around_rights() {
    let s = stage().await;
    let id = say(&s, &s.owner.0, s.text, "привет").await.id;
    let (stranger, _) = s.t.user("stranger").await;
    assert_eq!(around(&s, &stranger, s.text, &format!("around={id}")).await.0, StatusCode::NOT_FOUND);
    set_row(&s.t, Object::Channel(s.text), AccessTarget::User(s.user.1), 0, perm::READ_HISTORY).await;
    for id in [id, MISSING] {
        assert_eq!(around(&s, &s.user.0, s.text, &format!("around={id}")).await, (StatusCode::OK, json!([])), "{id}");
    }
}

#[tokio::test]
async fn around_with_before_or_after() {
    let s = stage().await;
    let id = say(&s, &s.owner.0, s.text, "привет").await.id;
    for extra in ["before", "after"] {
        assert_eq!(around(&s, &s.owner.0, s.text, &format!("around={id}&{extra}={id}")).await.0, StatusCode::BAD_REQUEST, "{extra}");
    }
}

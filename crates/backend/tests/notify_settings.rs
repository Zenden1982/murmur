//! Настройки уведомлений (C1b): `GET/PUT /notify-settings` — свои цели, пустая настройка, событие моим сеансам.

mod common;

use axum::http::{Method, StatusCode};
use backend::access::Object;
use common::*;
use proto::{NotifyKind, NotifyLevel, NotifySetting, ServerEvent, perm};
use serde_json::{Value, json};

async fn open_dm(s: &S) -> i64 {
    sqlx::query("UPDATE users SET dm_from_servers = 1").execute(&s.t.pool).await.unwrap();
    let (code, v) = s.t.call(Method::POST, "/dms", Some(&s.owner.0), Some(json!({"user_id": s.user.1}))).await;
    assert!(code.is_success(), "{code} {v}");
    v["id"].as_i64().unwrap()
}

async fn put(s: &S, tok: &str, body: Value) -> (StatusCode, Value) {
    s.t.call(Method::PUT, "/notify-settings", Some(tok), Some(body)).await
}

async fn mine(s: &S, tok: &str) -> Vec<NotifySetting> {
    let (code, v) = s.t.call(Method::GET, "/notify-settings", Some(tok), None).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

async fn row_count(s: &S, uid: i64) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM notify_settings WHERE user_id = ?")
        .bind(uid)
        .fetch_one(&s.t.pool)
        .await
        .unwrap()
}

fn setting(kind: NotifyKind, target: i64, level: Option<NotifyLevel>, muted_until: Option<i64>, suppress: bool) -> NotifySetting {
    NotifySetting { kind, target_id: target, level, muted_until, suppress_everyone: suppress }
}

/// Запись и чтение; повторная запись той же цели заменяет прежнюю; в ЛС уровень и «не будить @все»
/// не сохраняются — остаётся только заглушение.
#[tokio::test]
async fn upsert_and_list() {
    let s = stage().await;
    let dm = open_dm(&s).await;
    let (code, v) = put(&s, &s.user.0, json!({"kind": "server", "target_id": s.srv, "level": "mentions"})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{v}");
    put(&s, &s.user.0, json!({"kind": "channel", "target_id": s.text, "level": "none", "muted_until": 12345})).await;
    put(&s, &s.user.0, json!({"kind": "channel", "target_id": dm, "level": "all", "muted_until": 0, "suppress_everyone": true})).await;
    let mut got = mine(&s, &s.user.0).await;
    got.sort_by_key(|n| (n.kind == NotifyKind::Server, n.target_id));
    let mut want = vec![
        setting(NotifyKind::Channel, s.text, Some(NotifyLevel::None), Some(12345), false),
        setting(NotifyKind::Channel, dm, None, Some(0), false),
        setting(NotifyKind::Server, s.srv, Some(NotifyLevel::Mentions), None, false),
    ];
    want.sort_by_key(|n| (n.kind == NotifyKind::Server, n.target_id));
    assert_eq!(got, want);
    // upsert: та же цель — прежняя строка заменяется
    put(&s, &s.user.0, json!({"kind": "channel", "target_id": s.text, "suppress_everyone": true})).await;
    let list = mine(&s, &s.user.0).await;
    assert_eq!(
        list.iter().find(|n| n.kind == NotifyKind::Channel && n.target_id == s.text),
        Some(&setting(NotifyKind::Channel, s.text, None, None, true))
    );
    assert!(mine(&s, &s.admin.0).await.is_empty(), "у другого человека моих строк нет");
}

/// Пустая настройка (уровня нет, не заглушено, @все не подавлено) — строки нет: `PUT` удаляет прежнюю.
#[tokio::test]
async fn empty_put_deletes() {
    let s = stage().await;
    put(&s, &s.user.0, json!({"kind": "server", "target_id": s.srv, "muted_until": 0})).await;
    assert_eq!(row_count(&s, s.user.1).await, 1);
    let (code, v) = put(&s, &s.user.0, json!({"kind": "server", "target_id": s.srv})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{v}");
    assert_eq!(row_count(&s, s.user.1).await, 0, "строки нет");
    assert!(mine(&s, &s.user.0).await.is_empty());
}

/// Чужие цели — «не найдено»: чужой сервер, невидимый канал, чужое ЛС, несуществующие id. Ничего не записано.
#[tokio::test]
async fn foreign_targets_are_not_found() {
    let s = stage().await;
    let other = s.t.create_server(&s.admin.0, "Чужая").await;
    let secret = s.channel("секрет", "text", None).await;
    set_row(&s.t, Object::Channel(secret), s.everyone, 0, perm::VIEW_CHANNEL).await;
    sqlx::query("UPDATE users SET dm_from_servers = 1").execute(&s.t.pool).await.unwrap();
    let (code, v) = s.t.call(Method::POST, "/dms", Some(&s.owner.0), Some(json!({"user_id": s.admin.1}))).await;
    assert!(code.is_success(), "{code} {v}");
    let foreign_dm = v["id"].as_i64().unwrap();
    for body in [
        json!({"kind": "server", "target_id": other.id}),
        json!({"kind": "server", "target_id": MISSING}),
        json!({"kind": "channel", "target_id": secret}),
        json!({"kind": "channel", "target_id": foreign_dm}),
        json!({"kind": "channel", "target_id": MISSING}),
    ] {
        let (code, v) = put(&s, &s.user.0, body).await;
        assert_eq!((code, err(&v)), (StatusCode::NOT_FOUND, "not_found".to_string()), "{v}");
    }
    assert_eq!(row_count(&s, s.user.1).await, 0);
}

/// Событие настройки приходит каждому моему сеансу и не приходит другому человеку.
#[tokio::test]
async fn event_reaches_my_sessions_only() {
    let s = stage().await;
    let mut first = Stream::open(&s.t, &s.user.0).await;
    let second_tok = s.t.login("mayuri", "password123").await;
    let mut second = Stream::open(&s.t, &second_tok).await;
    let mut other = Stream::open(&s.t, &s.admin.0).await;
    let sent = setting(NotifyKind::Server, s.srv, None, Some(0), false);
    let (code, v) = put(&s, &s.user.0, json!({"kind": "server", "target_id": s.srv, "muted_until": 0})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{v}");
    // присутствие соседа по серверу может прийти в любой момент: открывали его поток — пропускаем
    for st in [&mut first, &mut second] {
        loop {
            match st.next().await {
                ServerEvent::Presence { .. } => continue,
                ServerEvent::NotifySettings { setting } => {
                    assert_eq!(setting, sent);
                    break;
                }
                e => panic!("мой сеанс: не ждали {e:?}"),
            }
        }
    }
    // другому человеку событие не ушло: до маркера никаких notify_settings
    let marker = s.say(&s.user.0, s.text, &[]).await;
    loop {
        match other.next().await {
            ServerEvent::Presence { .. } => continue,
            ServerEvent::NotifySettings { .. } => panic!("чужому человеку событие не ушло"),
            ServerEvent::MessageCreated { message } if message.id == marker.id => break,
            e => panic!("чужой сеанс: не ждали {e:?}"),
        }
    }
    loop {
        match first.next().await {
            ServerEvent::Presence { .. } => continue,
            ServerEvent::MessageCreated { .. } => break,
            e => panic!("мой сеанс после события: не ждали {e:?}"),
        }
    }
}

/// Удалённый канал и удалённый сервер убирают свои строки (триггеры миграции 0015).
#[tokio::test]
async fn deleted_targets_drop_rows() {
    let s = stage().await;
    let extra = s.channel("временный", "text", None).await;
    put(&s, &s.user.0, json!({"kind": "channel", "target_id": extra, "muted_until": 0})).await;
    put(&s, &s.user.0, json!({"kind": "server", "target_id": s.srv, "muted_until": 0})).await;
    assert_eq!(row_count(&s, s.user.1).await, 2);
    let (code, v) = s.t.call(Method::DELETE, &format!("/channels/{extra}"), Some(&s.owner.0), None).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{v}");
    assert_eq!(row_count(&s, s.user.1).await, 1, "строка канала ушла вместе с каналом");
    let (code, v) = s.t.call(Method::DELETE, &format!("/servers/{}", s.srv), Some(&s.owner.0), None).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{v}");
    assert_eq!(row_count(&s, s.user.1).await, 0, "строка сервера ушла вместе с сервером");
}

/// `muted_until < 0` — ошибка запроса, ничего не записано.
#[tokio::test]
async fn negative_mute_is_rejected() {
    let s = stage().await;
    let (code, v) = put(&s, &s.user.0, json!({"kind": "server", "target_id": s.srv, "muted_until": -5})).await;
    assert_eq!((code, err(&v)), (StatusCode::BAD_REQUEST, "bad_request".to_string()), "{v}");
    assert_eq!(row_count(&s, s.user.1).await, 0);
}
